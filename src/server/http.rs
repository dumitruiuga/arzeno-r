//! Port of `server/http/`: cookies, origins, security headers, sign-in throttling and static files of the built UI.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::config::ServerConfig;

// ===== Cookies =====

#[derive(Clone, Copy)]
pub struct CookieNames {
    pub access: &'static str,
    pub refresh: &'static str,
    pub setup: &'static str,
}

/// `__Host-` / `__Secure-` prefixes (no cookie injection from sibling subdomains), unless plain HTTP was allowed.
pub fn cookie_names(allow_insecure_http: bool) -> CookieNames {
    if allow_insecure_http {
        CookieNames { access: "arzeno_at", refresh: "arzeno_rt", setup: "arzeno_setup" }
    } else {
        CookieNames { access: "__Host-arzeno_at", refresh: "__Secure-arzeno_rt", setup: "__Host-arzeno_setup" }
    }
}

pub fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut cookies = HashMap::new();
    for value in headers.get_all(header::COOKIE) {
        for part in value.to_str().unwrap_or("").split(';') {
            let Some((name, value)) = part.split_once('=') else { continue };
            let name = name.trim();
            if name.is_empty() || cookies.contains_key(name) {
                continue;
            }
            if let Some(decoded) = percent_decode(value.trim()) {
                cookies.insert(name.to_string(), decoded);
            }
        }
    }
    cookies
}

pub fn serialize_cookie(name: &str, value: &str, path: &str, max_age_seconds: Option<u64>, secure: bool) -> String {
    let mut parts = vec![format!("{name}={}", percent_encode(value)), format!("Path={path}"), "HttpOnly".into(), "SameSite=Strict".into()];
    if secure {
        parts.push("Secure".into());
    }
    if let Some(age) = max_age_seconds {
        parts.push(format!("Max-Age={age}"));
    }
    parts.join("; ")
}

pub fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn percent_decode_path(value: &str) -> Option<String> {
    percent_decode(value)
}

// ===== Origins =====

fn request_scheme(headers: &HeaderMap, trust_proxy: bool) -> &'static str {
    if trust_proxy {
        let forwarded = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).unwrap_or("").split(',').next().unwrap_or("").trim().to_lowercase();
        if forwarded == "https" {
            return "https";
        }
    }
    "http"
}

/// The origins accepted for changes and WebSocket upgrades: the scheme and Host of the request, and `public_url`.
pub fn expected_origins(headers: &HeaderMap, config: &ServerConfig) -> Vec<String> {
    let mut origins = Vec::new();
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_lowercase();
    if !host.is_empty() {
        origins.push(format!("{}://{host}", request_scheme(headers, config.trust_proxy)));
    }
    if let Some(url) = &config.public_url {
        let url = url.to_lowercase();
        if !origins.contains(&url) {
            origins.push(url);
        }
    }
    origins
}

/// Changes and WebSocket upgrades must come from Arzeno's own page: SameSite cookies alone do not stop another
/// service on the same host (code-server on another port is "same site").
pub fn origin_allowed(headers: &HeaderMap, config: &ServerConfig) -> bool {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_lowercase();
    !origin.is_empty() && expected_origins(headers, config).contains(&origin)
}

pub fn is_https(headers: &HeaderMap, config: &ServerConfig) -> bool {
    expected_origins(headers, config).first().map(|o| o.starts_with("https://")).unwrap_or(false)
}

pub fn client_address(headers: &HeaderMap, peer: Option<std::net::SocketAddr>, trust_proxy: bool) -> String {
    if trust_proxy {
        let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()).unwrap_or("").split(',').next().unwrap_or("").trim().to_string();
        if !forwarded.is_empty() {
            return forwarded;
        }
    }
    peer.map(|p| p.ip().to_string()).unwrap_or_else(|| "unknown".into())
}

// ===== Headers =====

/// `embedded`: the page is shown in an editor's webview (`vscode-webview:`), so only that may frame it.
pub fn security_headers(headers: &mut HeaderMap, https: bool, embedded: bool) {
    const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";
    const CSP_EMBEDDED: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors vscode-webview: vscode-file:; base-uri 'none'; form-action 'self'; object-src 'none'";
    let list: [(&str, &str); 7] = [
        ("content-security-policy", if embedded { CSP_EMBEDDED } else { CSP }),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
    ];
    for (name, value) in list {
        // The embedding page is the one that frames; the old header has no way to name it.
        if embedded && name == "x-frame-options" {
            continue;
        }
        // A route may set its own (the raw file download has a stricter policy): the default only fills the gap.
        headers.entry(HeaderName::from_static(name)).or_insert(HeaderValue::from_static(value));
    }
    if https {
        headers.insert(HeaderName::from_static("strict-transport-security"), HeaderValue::from_static("max-age=31536000"));
    }
}

// ===== Rate limiting =====

#[derive(Clone, Copy)]
pub struct RateLimitOptions {
    pub max_failures: usize,
    pub window_ms: u64,
    pub lock_ms: u64,
    pub free_failures: u32,
    pub max_delay_ms: u64,
}

pub const LOGIN_LIMITS: RateLimitOptions = RateLimitOptions { max_failures: 10, window_ms: 15 * 60_000, lock_ms: 15 * 60_000, free_failures: 5, max_delay_ms: 60_000 };
pub const ONE_TIME_PASSWORD_LIMITS: RateLimitOptions = RateLimitOptions { max_failures: 5, window_ms: 15 * 60_000, lock_ms: 15 * 60_000, free_failures: 5, max_delay_ms: 60_000 };

#[derive(Default)]
struct AddressState {
    failures: Vec<u64>,
    locked_until: u64,
}

#[derive(Default)]
struct AccountState {
    consecutive: u32,
    next_allowed: u64,
}

#[derive(Default)]
struct Tables {
    by_address: HashMap<String, AddressState>,
    by_account: HashMap<String, AccountState>,
}

/// Sign-in throttling, in memory: per client address a lock after too many failures, and per account a delay that
/// doubles up to a limit (stops attacks spread over many addresses without locking the owner out for long).
pub struct RateLimiter {
    options: RateLimitOptions,
    tables: Mutex<Tables>,
}

impl RateLimiter {
    pub fn new(options: RateLimitOptions) -> Self {
        Self { options, tables: Mutex::new(Tables::default()) }
    }

    /// Milliseconds to wait before this attempt may be checked (0: go ahead).
    pub fn retry_after(&self, address: &str, account: Option<&str>, now: u64) -> u64 {
        let tables = self.tables.lock().unwrap();
        let locked = tables.by_address.get(address).map(|s| s.locked_until).unwrap_or(0);
        let delayed = account.and_then(|a| tables.by_account.get(&a.to_lowercase())).map(|s| s.next_allowed).unwrap_or(0);
        locked.max(delayed).saturating_sub(now)
    }

    pub fn fail(&self, address: &str, account: Option<&str>, now: u64) {
        let mut tables = self.tables.lock().unwrap();
        let options = self.options;
        let client = tables.by_address.entry(address.to_string()).or_default();
        client.failures.retain(|at| *at + options.window_ms > now);
        client.failures.push(now);
        if client.failures.len() >= options.max_failures {
            client.locked_until = now + options.lock_ms;
            client.failures.clear();
        }
        if let Some(account) = account {
            let state = tables.by_account.entry(account.to_lowercase()).or_default();
            state.consecutive += 1;
            if state.consecutive >= options.free_failures {
                let over = state.consecutive - options.free_failures;
                state.next_allowed = now + options.max_delay_ms.min(1000u64.saturating_mul(1u64 << over.min(20)));
            }
        }
        // Bounded memory: forget addresses that are neither locked nor recently failing.
        if tables.by_address.len() > 10_000 {
            tables.by_address.retain(|_, s| s.locked_until > now || s.failures.iter().any(|at| *at + options.window_ms > now));
        }
    }

    pub fn succeed(&self, address: &str, account: Option<&str>) {
        let mut tables = self.tables.lock().unwrap();
        tables.by_address.remove(address);
        if let Some(account) = account {
            tables.by_account.remove(&account.to_lowercase());
        }
    }
}

// ===== Static files =====

pub fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// `web_root/relative`, only when it stays inside `web_root` (no `..`, no absolute parts, no drive letters).
pub fn static_path(web_root: &Path, relative: &str) -> Option<PathBuf> {
    let relative = relative.trim_start_matches('/');
    let mut target = web_root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => {
                // A backslash or colon in a segment would be a separator or a stream name on Windows.
                if part.to_string_lossy().contains(['\\', ':']) {
                    return None;
                }
                target.push(part)
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(target)
}

/// Icons and content-hashed chunks never change under the same name; the rest revalidates on every load.
fn lasting(relative: &str) -> bool {
    let relative = relative.trim_start_matches('/');
    if relative.starts_with("assets/icons/") {
        return true;
    }
    let re = regex::Regex::new(r"^assets/.+\.[0-9a-f]{8}\.js$").unwrap();
    re.is_match(relative)
}

/// Serves a file of the built UI; `None` when there is no such file.
pub async fn serve_static(web_root: &Path, relative: &str) -> Option<Response> {
    let target = static_path(web_root, relative)?;
    let meta = tokio::fs::metadata(&target).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let bytes = tokio::fs::read(&target).await.ok()?;
    let cache = if lasting(relative) { "public, max-age=604800" } else { "no-cache" };
    Some((StatusCode::OK, [(header::CONTENT_TYPE, content_type(&target)), (header::CACHE_CONTROL, cache)], bytes).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_roundtrip() {
        let line = serialize_cookie("__Host-arzeno_at", "a.b c/é", "/", Some(900), true);
        assert!(line.contains("HttpOnly") && line.contains("SameSite=Strict") && line.contains("Secure") && line.contains("Max-Age=900"));
        let mut headers = HeaderMap::new();
        let value = line.split(';').next().unwrap().to_string();
        headers.insert(header::COOKIE, HeaderValue::from_str(&format!("x=1; {value}; x=2")).unwrap());
        let cookies = parse_cookies(&headers);
        assert_eq!(cookies["__Host-arzeno_at"], "a.b c/é");
        assert_eq!(cookies["x"], "1", "the first value wins");
    }

    #[test]
    fn static_paths_stay_inside() {
        let root = Path::new("/srv/web");
        assert!(static_path(root, "assets/web.js").unwrap().ends_with("web.js"));
        assert!(static_path(root, "/index.html").is_some());
        assert!(static_path(root, "../secret").is_none());
        assert!(static_path(root, "assets/../../secret").is_none());
        assert!(static_path(root, "C:/Windows/win.ini").is_none());
        assert!(static_path(root, "assets\\..\\x").is_none());
    }

    #[test]
    fn rate_limiter_locks_and_delays() {
        let limiter = RateLimiter::new(LOGIN_LIMITS);
        assert_eq!(limiter.retry_after("1.1.1.1", Some("bob"), 0), 0);
        for _ in 0..4 {
            limiter.fail("1.1.1.1", Some("bob"), 1000);
        }
        assert_eq!(limiter.retry_after("1.1.1.1", Some("bob"), 1000), 0, "five failures are free");
        limiter.fail("1.1.1.1", Some("bob"), 1000);
        assert_eq!(limiter.retry_after("2.2.2.2", Some("bob"), 1000), 1000, "the account is slowed from any address");
        limiter.succeed("1.1.1.1", Some("bob"));
        assert_eq!(limiter.retry_after("1.1.1.1", Some("bob"), 1000), 0);
        for _ in 0..10 {
            limiter.fail("9.9.9.9", None, 5);
        }
        assert!(limiter.retry_after("9.9.9.9", None, 6) > 0, "the address is locked");
    }

    #[test]
    fn origin_rules() {
        let config = crate::config::test_config("origin");
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("localhost:8765"));
        assert!(!origin_allowed(&headers, &config), "no Origin header");
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://localhost:8765"));
        assert!(origin_allowed(&headers, &config));
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://localhost:3000"));
        assert!(!origin_allowed(&headers, &config), "another port is another origin");
    }
}
