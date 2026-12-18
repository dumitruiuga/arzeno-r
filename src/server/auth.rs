//! Port of `server/auth/`: the single account, sessions (JWT access token + rotating refresh token) and scrypt.
//!
//! The files on disk (`auth.json`, `sessions.json`, `secrets/jwt.key`) and the token and hash formats are the same as
//! the TypeScript server's, so a data folder works with either.

use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use unicode_normalization::UnicodeNormalization;

use crate::storage::{read_json, write_json};

const SETUP_TOKEN_SECONDS: u64 = 10 * 60;
const BROWSER_SESSION_MS: u64 = 12 * 60 * 60 * 1000;
const PREVIOUS_HASHES_KEPT: usize = 20;
const KEY_LENGTH: usize = 64;

/// OWASP's scrypt recommendation (about 128 MiB per hash).
pub const DEFAULT_SCRYPT: ScryptParams = ScryptParams { log_n: 17, r: 8, p: 1 };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScryptParams {
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FirstRun {
    pub otp_hash: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountFile {
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    /// Bumped by "sign out everywhere" and by password changes: older access tokens stop working at once.
    #[serde(default = "one")]
    pub token_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run: Option<FirstRun>,
}

fn one() -> u64 {
    1
}

impl Default for AccountFile {
    fn default() -> Self {
        Self { version: 1, username: None, password_hash: None, token_version: 1, first_run: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: String,
    pub hash: String,
    /// Hashes of refresh tokens this session already replaced (reuse detection).
    #[serde(default)]
    pub previous: Vec<String>,
    pub created_at: u64,
    pub last_used_at: u64,
    pub expires_at: u64,
    pub persistent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IssuedSession {
    pub session_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub persistent: bool,
    /// When the refresh token expires (ms).
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessClaims {
    pub iss: String,
    pub sub: String,
    pub sid: String,
    /// Token version of the account at issue time.
    pub tv: u64,
    /// `session` or `setup`.
    pub scope: String,
    pub iat: u64,
    pub exp: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AuthFailure {
    pub status: u16,
    pub error: String,
}

impl AuthFailure {
    fn new(status: u16, error: &str) -> Self {
        Self { status, error: error.to_string() }
    }
}

pub struct AuthService {
    account_path: PathBuf,
    sessions_path: PathBuf,
    account: AccountFile,
    sessions: Vec<SessionRecord>,
    key: Vec<u8>,
    access_token_minutes: u32,
    session_days: u32,
    scrypt: ScryptParams,
}

impl AuthService {
    pub fn new(data_dir: &Path, access_token_minutes: u32, session_days: u32) -> anyhow::Result<Self> {
        Self::with_scrypt(data_dir, access_token_minutes, session_days, DEFAULT_SCRYPT)
    }

    pub fn with_scrypt(data_dir: &Path, access_token_minutes: u32, session_days: u32, scrypt: ScryptParams) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let account_path = data_dir.join("auth.json");
        let sessions_path = data_dir.join("sessions.json");
        Ok(Self {
            account: read_json(&account_path, AccountFile::default()),
            sessions: read_json(&sessions_path, Vec::<SessionRecord>::new()),
            key: load_signing_key(data_dir)?,
            account_path,
            sessions_path,
            access_token_minutes,
            session_days,
            scrypt,
        })
    }

    pub fn has_account(&self) -> bool {
        self.account.username.is_some() && self.account.password_hash.is_some()
    }

    pub fn username(&self) -> Option<String> {
        self.account.username.clone()
    }

    /// At startup: with no account, a new one-time password replaces any earlier one and is returned to be shown.
    pub fn start_first_run(&mut self) -> Option<String> {
        if self.has_account() {
            return None;
        }
        let password = one_time_password();
        self.account.first_run = Some(FirstRun { otp_hash: sha256_hex(&normalize_one_time_password(&password)), created_at: now_ms() });
        self.save_account();
        Some(password)
    }

    pub fn check_one_time_password(&self, value: &str) -> bool {
        match &self.account.first_run {
            Some(first) if !self.has_account() => same_hash(&sha256_hex(&normalize_one_time_password(value)), &first.otp_hash),
            _ => false,
        }
    }

    pub fn issue_setup_token(&self) -> String {
        self.sign("", "setup", "setup", SETUP_TOKEN_SECONDS)
    }

    pub fn create_account(&mut self, setup_token: Option<&str>, username: &str, password: &str) -> Result<(), AuthFailure> {
        let claims = setup_token.and_then(|token| self.verify_token(token));
        let valid = matches!(&claims, Some(c) if c.scope == "setup" && c.tv == self.account.token_version) && !self.has_account() && self.account.first_run.is_some();
        if !valid {
            return Err(AuthFailure::new(401, "Enter the one-time password first."));
        }
        let name = username.trim().to_lowercase();
        if !username_ok(&name) {
            return Err(AuthFailure::new(400, "The user name needs 3 to 32 characters: letters, digits, dot, dash or underscore."));
        }
        if let Some(problem) = password_problem(password, Some(&name)) {
            return Err(AuthFailure::new(400, &problem));
        }
        self.account = AccountFile {
            version: 1,
            username: Some(name),
            password_hash: Some(hash_password(password, self.scrypt)),
            token_version: self.account.token_version + 1,
            first_run: None,
        };
        self.save_account();
        Ok(())
    }

    pub fn check_credentials(&mut self, username: &str, password: &str) -> bool {
        let name = username.trim().to_lowercase();
        let known = self.has_account() && password.len() <= 256 && Some(&name) == self.account.username.as_ref();
        if !known {
            // Spend the time of a real check, so response times do not reveal which names exist.
            let _ = hash_password(&password.chars().take(256).collect::<String>(), self.scrypt);
            return false;
        }
        let stored = self.account.password_hash.clone().unwrap_or_default();
        let ok = verify_password(password, &stored);
        if ok && needs_rehash(&stored, self.scrypt) {
            self.account.password_hash = Some(hash_password(password, self.scrypt));
            self.save_account();
        }
        ok
    }

    /// What a sign-in check needs, so the slow scrypt can run outside the lock: the stored hash when the user is known.
    pub fn credential_plan(&self, username: &str, password_len: usize) -> (Option<String>, ScryptParams) {
        let name = username.trim().to_lowercase();
        let known = self.has_account() && password_len <= 256 && Some(&name) == self.account.username.as_ref();
        (if known { self.account.password_hash.clone() } else { None }, self.scrypt)
    }

    /// After a good sign-in: stores a stronger hash when the cost parameters were raised.
    pub fn upgrade_hash(&mut self, password: &str) {
        let stored = self.account.password_hash.clone().unwrap_or_default();
        if needs_rehash(&stored, self.scrypt) {
            self.account.password_hash = Some(hash_password(password, self.scrypt));
            self.save_account();
        }
    }

    pub fn create_session(&mut self, persistent: bool, user_agent: Option<&str>, address: Option<&str>) -> IssuedSession {
        let time = now_ms();
        let id = random_token(12);
        let refresh_token = format!("{id}.{}", random_token(32));
        let expires_at = time + if persistent { self.session_days as u64 * 86_400_000 } else { BROWSER_SESSION_MS };
        let record = SessionRecord {
            id: id.clone(),
            hash: sha256_hex(&refresh_token),
            previous: Vec::new(),
            created_at: time,
            last_used_at: time,
            expires_at,
            persistent,
            user_agent: user_agent.map(|ua| ua.chars().take(200).collect()),
            address: address.map(str::to_string),
        };
        self.sessions.retain(|s| s.expires_at > time);
        self.sessions.push(record);
        self.save_sessions();
        IssuedSession { access_token: self.access_token(&id), session_id: id, refresh_token, persistent, expires_at }
    }

    /// Replaces a refresh token with a new one; `None` when it is unknown, expired or a replaced one (then revoked).
    pub fn refresh(&mut self, refresh_token: Option<&str>) -> Option<IssuedSession> {
        let token = refresh_token?;
        if !self.has_account() || token.is_empty() || token.len() > 200 {
            return None;
        }
        let id = token.split('.').next().unwrap_or("").to_string();
        let time = now_ms();
        let index = self.sessions.iter().position(|s| s.id == id && s.expires_at > time)?;
        let hash = sha256_hex(token);
        if !same_hash(&hash, &self.sessions[index].hash) {
            // A token this session already replaced: someone else holds a copy. End the session for both.
            if self.sessions[index].previous.iter().any(|old| same_hash(&hash, old)) {
                self.revoke_session(&id);
            }
            return None;
        }
        let next = format!("{id}.{}", random_token(32));
        let days = self.session_days as u64;
        let record = &mut self.sessions[index];
        record.previous.insert(0, record.hash.clone());
        record.previous.truncate(PREVIOUS_HASHES_KEPT);
        record.hash = sha256_hex(&next);
        record.last_used_at = time;
        if record.persistent {
            record.expires_at = time + days * 86_400_000;
        }
        let (persistent, expires_at) = (record.persistent, record.expires_at);
        self.save_sessions();
        Some(IssuedSession { access_token: self.access_token(&id), session_id: id, refresh_token: next, persistent, expires_at })
    }

    /// Claims of a valid access token whose session is still open.
    pub fn verify_access(&self, token: Option<&str>) -> Option<AccessClaims> {
        let claims = self.verify_token(token?)?;
        if claims.scope != "session" || Some(&claims.sub) != self.account.username.as_ref() {
            return None;
        }
        self.is_session_active(&claims.sid, claims.tv).then_some(claims)
    }

    pub fn is_session_active(&self, session_id: &str, token_version: u64) -> bool {
        let time = now_ms();
        token_version == self.account.token_version && self.sessions.iter().any(|s| s.id == session_id && s.expires_at > time)
    }

    pub fn revoke_session(&mut self, session_id: &str) {
        self.sessions.retain(|s| s.id != session_id);
        self.save_sessions();
    }

    /// Signs out every device: all sessions end and every access token already issued stops working.
    pub fn revoke_all(&mut self) {
        self.account.token_version += 1;
        self.save_account();
        self.sessions.clear();
        self.save_sessions();
    }

    pub fn change_password(&mut self, current: &str, next: &str) -> Result<(), AuthFailure> {
        let stored = self.account.password_hash.clone().unwrap_or_default();
        if !self.has_account() || !verify_password(current, &stored) {
            return Err(AuthFailure::new(403, "The current password is not correct."));
        }
        if let Some(problem) = password_problem(next, self.account.username.as_deref()) {
            return Err(AuthFailure::new(400, &problem));
        }
        self.account.password_hash = Some(hash_password(next, self.scrypt));
        self.revoke_all();
        Ok(())
    }

    pub fn access_token_seconds(&self) -> u64 {
        (self.access_token_minutes as f64 * 60.0).round() as u64
    }

    fn access_token(&self, session_id: &str) -> String {
        self.sign(self.account.username.as_deref().unwrap_or(""), session_id, "session", self.access_token_seconds())
    }

    fn sign(&self, sub: &str, sid: &str, scope: &str, ttl_seconds: u64) -> String {
        let iat = now_ms() / 1000;
        let claims = AccessClaims { iss: "arzeno".into(), sub: sub.into(), sid: sid.into(), tv: self.account.token_version, scope: scope.into(), iat, exp: iat + ttl_seconds };
        encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(&self.key)).expect("HS256 signing cannot fail")
    }

    fn verify_token(&self, token: &str) -> Option<AccessClaims> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        validation.set_issuer(&["arzeno"]);
        validation.set_required_spec_claims(&["exp", "iss"]);
        let claims = decode::<AccessClaims>(token, &DecodingKey::from_secret(&self.key), &validation).ok()?.claims;
        // A token issued in the future (beyond a minute of clock drift) is not one of ours.
        (claims.iat <= now_ms() / 1000 + 60 && matches!(claims.scope.as_str(), "session" | "setup")).then_some(claims)
    }

    fn save_account(&self) {
        if let Err(error) = write_json(&self.account_path, &self.account) {
            tracing::error!("auth: could not save the account: {error}");
        }
    }

    fn save_sessions(&self) {
        if let Err(error) = write_json(&self.sessions_path, &self.sessions) {
            tracing::error!("auth: could not save the sessions: {error}");
        }
    }
}

/// The HMAC key of the access tokens: `<data>/secrets/jwt.key` (base64), generated at the first start.
fn load_signing_key(data_dir: &Path) -> anyhow::Result<Vec<u8>> {
    let path = data_dir.join("secrets").join("jwt.key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(existing) = STANDARD.decode(text.trim()) {
            if existing.len() >= 32 {
                return Ok(existing);
            }
        }
    }
    let mut key = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    std::fs::create_dir_all(path.parent().unwrap())?;
    write_private(&path, STANDARD.encode(&key).as_bytes())?;
    Ok(key)
}

fn write_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
        file.write_all(data)?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, data)?;
    Ok(())
}

pub fn username_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    (3..=32).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn password_problem(password: &str, username: Option<&str>) -> Option<String> {
    let length = password.chars().count();
    if length < 12 {
        return Some("The password needs at least 12 characters.".into());
    }
    if length > 256 {
        return Some("The password can have at most 256 characters.".into());
    }
    if let Some(name) = username {
        if !name.is_empty() && password.to_lowercase().contains(&name.to_lowercase()) {
            return Some("The password must not contain the user name.".into());
        }
    }
    let unique: std::collections::HashSet<char> = password.chars().collect();
    if unique.len() < 4 {
        return Some("The password is too repetitive.".into());
    }
    None
}

fn derive(password: &str, salt: &[u8], params: ScryptParams, length: usize) -> Option<Vec<u8>> {
    let p = scrypt::Params::new(params.log_n, params.r, params.p, length).ok()?;
    let mut out = vec![0u8; length];
    let normalized: String = password.nfkc().collect();
    scrypt::scrypt(normalized.as_bytes(), salt, &p, &mut out).ok()?;
    Some(out)
}

/// `scrypt$<log2 N>$<r>$<p>$<salt>$<key>` (base64), the format of the TypeScript server.
pub fn hash_password(password: &str, params: ScryptParams) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let key = derive(password, &salt, params, KEY_LENGTH).expect("valid scrypt parameters");
    format!("scrypt${}${}${}${}${}", params.log_n, params.r, params.p, STANDARD.encode(salt), STANDARD.encode(key))
}

struct ParsedHash {
    params: ScryptParams,
    salt: Vec<u8>,
    key: Vec<u8>,
}

fn parse_hash(stored: &str) -> Option<ParsedHash> {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 6 || parts[0] != "scrypt" {
        return None;
    }
    let log_n: u8 = parts[1].parse().ok().filter(|n| (1..=22).contains(n))?;
    let r: u32 = parts[2].parse().ok().filter(|v| *v > 0)?;
    let p: u32 = parts[3].parse().ok().filter(|v| *v > 0)?;
    Some(ParsedHash { params: ScryptParams { log_n, r, p }, salt: STANDARD.decode(parts[4]).ok()?, key: STANDARD.decode(parts[5]).ok()? })
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let Some(parsed) = parse_hash(stored) else { return false };
    match derive(password, &parsed.salt, parsed.params, parsed.key.len()) {
        Some(key) => key.ct_eq(&parsed.key).into(),
        None => false,
    }
}

pub fn needs_rehash(stored: &str, wanted: ScryptParams) -> bool {
    match parse_hash(stored) {
        Some(parsed) => parsed.params.log_n < wanted.log_n || parsed.params.r < wanted.r || parsed.params.p < wanted.p,
        None => true,
    }
}

/// 20 Crockford base32 characters (100 bits), as XXXX-XXXX-XXXX-XXXX-XXXX.
pub fn one_time_password() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut bytes = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut bytes);
    let characters: Vec<char> = bytes.iter().map(|b| ALPHABET[(b % 32) as usize] as char).collect();
    characters.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

/// What the user typed, without case, spaces, dashes and look-alike letters.
pub fn normalize_one_time_password(value: &str) -> String {
    value
        .to_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c {
            'I' | 'L' => '1',
            'O' => '0',
            other => other,
        })
        .collect()
}

pub fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

pub fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub fn same_hash(a: &str, b: &str) -> bool {
    match (hex::decode(a), hex::decode(b)) {
        (Ok(left), Ok(right)) => !left.is_empty() && left.len() == right.len() && bool::from(left.ct_eq(&right)),
        _ => false,
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: ScryptParams = ScryptParams { log_n: 10, r: 8, p: 1 };
    const PASSWORD: &str = "correct horse battery staple";

    fn service(name: &str) -> (AuthService, PathBuf) {
        let dir = std::env::temp_dir().join(format!("arzeno-auth-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (AuthService::with_scrypt(&dir, 15, 30, FAST).unwrap(), dir)
    }

    fn account(auth: &mut AuthService) {
        let otp = auth.start_first_run().unwrap();
        assert!(auth.check_one_time_password(&otp.to_lowercase()));
        let setup = auth.issue_setup_token();
        auth.create_account(Some(&setup), "Admin", PASSWORD).unwrap();
    }

    #[test]
    fn password_rules() {
        assert!(password_problem("short", None).is_some());
        assert!(password_problem("abcdefghijklmno", Some("abc")).is_some());
        assert!(password_problem("aaaaaaaaaaaaaaa", None).is_some());
        assert!(password_problem(PASSWORD, None).is_none());
    }

    #[test]
    fn scrypt_roundtrip_and_rehash() {
        let hash = hash_password(PASSWORD, FAST);
        assert!(verify_password(PASSWORD, &hash));
        assert!(!verify_password("wrong password here ok", &hash));
        assert!(!needs_rehash(&hash, FAST));
        assert!(needs_rehash(&hash, DEFAULT_SCRYPT));
        assert!(!verify_password(PASSWORD, "scrypt$99$8$1$AAAA$AAAA"));
    }

    #[test]
    fn verifies_a_hash_made_by_the_typescript_server() {
        // Made by Node: scryptSync('pässword'.normalize('NFKC'), 16 zero bytes, 64, {N: 1024, r: 8, p: 1}).
        let key = "q23QeZOVMmi4v3gQgUPAdH2uBtL8Dcgt8HzShZiAl2LIODAPcaj9K4wFqKYiWmOCO7znKUmGUKpV8IL4N2DmYA==";
        let stored = format!("scrypt$10$8$1${}${}", STANDARD.encode([0u8; 16]), key);
        assert!(verify_password("p\u{e4}ssword", &stored));
        assert!(verify_password("pa\u{0308}ssword", &stored), "decomposed input matches after NFKC");
        assert!(!verify_password("password", &stored));
    }

    #[test]
    fn accepts_a_session_token_and_files_made_by_the_typescript_server() {
        let dir = std::env::temp_dir().join(format!("arzeno-auth-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("secrets").join("jwt.key"), STANDARD.encode([b'k'; 32])).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"version":1,"username":"admin","passwordHash":"x","tokenVersion":2}"#).unwrap();
        std::fs::write(dir.join("sessions.json"), r#"[{"id":"abc","hash":"00","previous":[],"createdAt":1,"lastUsedAt":1,"expiresAt":99999999999999,"persistent":true}]"#).unwrap();
        let auth = AuthService::with_scrypt(&dir, 15, 30, FAST).unwrap();
        // Made by Node with the same key: HS256, iss arzeno, sub admin, sid abc, tv 2, scope session.
        let token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJhcnplbm8iLCJzdWIiOiJhZG1pbiIsInNpZCI6ImFiYyIsInR2IjoyLCJzY29wZSI6InNlc3Npb24iLCJpYXQiOjE3OTc1ODUxNzgsImV4cCI6NTc5NzU4NTE3OH0.OsUOWUjLN6bDzeaAkzQ2G1hqfe8WeVZlViJoduEY5nI";
        assert_eq!(auth.verify_access(Some(token)).unwrap().sid, "abc");
    }

    #[test]
    fn one_time_password_is_normalised() {
        assert_eq!(normalize_one_time_password("ab-io lO"), "AB1010");
        let otp = one_time_password();
        assert_eq!(otp.len(), 24);
        assert!(otp.split('-').all(|g| g.len() == 4));
    }

    #[test]
    fn first_run_then_sign_in_and_tokens() {
        let (mut auth, dir) = service("flow");
        assert!(!auth.has_account());
        account(&mut auth);
        assert_eq!(auth.username().as_deref(), Some("admin"));
        assert!(auth.start_first_run().is_none());
        assert!(!auth.check_credentials("admin", "nope nope nope"));
        assert!(auth.check_credentials(" ADMIN ", PASSWORD));
        let session = auth.create_session(true, Some("test"), Some("127.0.0.1"));
        let claims = auth.verify_access(Some(&session.access_token)).unwrap();
        assert_eq!(claims.sub, "admin");
        assert!(claims.exp - claims.iat == 900, "exp is in seconds, 15 minutes after iat");
        // The data folder survives a restart.
        let again = AuthService::with_scrypt(&dir, 15, 30, FAST).unwrap();
        assert!(again.verify_access(Some(&session.access_token)).is_some());
        // A setup token is not a session.
        assert!(again.verify_access(Some(&again.issue_setup_token())).is_none());
    }

    #[test]
    fn setup_needs_the_one_time_password_token() {
        let (mut auth, _) = service("setup");
        auth.start_first_run().unwrap();
        assert_eq!(auth.create_account(None, "admin", PASSWORD).unwrap_err().status, 401);
        assert_eq!(auth.create_account(Some("garbage"), "admin", PASSWORD).unwrap_err().status, 401);
        let setup = auth.issue_setup_token();
        assert_eq!(auth.create_account(Some(&setup), "A!", PASSWORD).unwrap_err().status, 400);
        assert_eq!(auth.create_account(Some(&setup), "admin", "short").unwrap_err().status, 400);
        assert!(auth.create_account(Some(&setup), "admin", PASSWORD).is_ok());
        // The token cannot create a second account.
        assert_eq!(auth.create_account(Some(&setup), "other", PASSWORD).unwrap_err().status, 401);
    }

    #[test]
    fn refresh_rotates_and_detects_reuse() {
        let (mut auth, _) = service("refresh");
        account(&mut auth);
        let first = auth.create_session(true, None, None);
        let second = auth.refresh(Some(&first.refresh_token)).unwrap();
        assert_ne!(first.refresh_token, second.refresh_token);
        assert!(auth.verify_access(Some(&second.access_token)).is_some());
        // Replaying the replaced token ends the session for the thief and the owner.
        assert!(auth.refresh(Some(&first.refresh_token)).is_none());
        assert!(auth.refresh(Some(&second.refresh_token)).is_none());
        assert!(auth.verify_access(Some(&second.access_token)).is_none());
    }

    #[test]
    fn sign_out_everywhere_and_password_change() {
        let (mut auth, _) = service("revoke");
        account(&mut auth);
        let session = auth.create_session(false, None, None);
        assert!(auth.verify_access(Some(&session.access_token)).is_some());
        assert_eq!(auth.change_password("wrong wrong wrong", "another long password").unwrap_err().status, 403);
        auth.change_password(PASSWORD, "another long password").unwrap();
        assert!(auth.verify_access(Some(&session.access_token)).is_none());
        assert!(auth.check_credentials("admin", "another long password"));
    }

    #[test]
    fn tampered_and_foreign_tokens_are_refused() {
        let (mut auth, _) = service("tamper");
        account(&mut auth);
        let session = auth.create_session(false, None, None);
        let mut parts: Vec<String> = session.access_token.split('.').map(String::from).collect();
        parts[2] = "AAAA".into();
        assert!(auth.verify_access(Some(&parts.join("."))).is_none());
        // alg: none
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        assert!(auth.verify_access(Some(&format!("{header}.{}.", parts[1]))).is_none());
        assert!(auth.verify_access(None).is_none());
    }
}
