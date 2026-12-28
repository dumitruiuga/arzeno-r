//! Settings of the self-hosted server, read once from the environment (port of `server/config.ts`).

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The only folder the agent and every file API can reach; each subfolder is a project.
    pub projects_root: PathBuf,
    /// Account, sessions, settings, conversations, secrets and logs (never readable by the agent's user).
    pub data_dir: PathBuf,
    /// HOME of the processes the agent starts; its tmp folder is the agent's scratchpad.
    pub agent_home: PathBuf,
    /// The home of the server's own user: the memory files are in its `.arzeno`, where the TypeScript server keeps them.
    pub server_home: PathBuf,
    pub agent_temp: PathBuf,
    pub host: String,
    pub port: u16,
    /// https://arzeno.example.com: the only Origin accepted for changes and WebSockets.
    pub public_url: Option<String>,
    /// Believe X-Forwarded-For / X-Forwarded-Proto (behind a reverse proxy).
    pub trust_proxy: bool,
    /// Cookies without the Secure flag, so sign-in works over plain HTTP on a trusted LAN.
    pub allow_insecure_http: bool,
    /// File holding the key that encrypts provider API keys; a generated key otherwise.
    pub secret_key_file: Option<PathBuf>,
    pub access_token_minutes: u32,
    pub session_days: u32,
    /// User and group the agent's processes run as (and own the files the server creates in projects).
    pub agent_uid: Option<u32>,
    pub agent_gid: Option<u32>,
    /// The built web UI (index.html and assets).
    pub web_root: PathBuf,
    /// One folder served as the only project (VS Code: the open workspace), instead of every folder of `projects_root`.
    pub fixed_project: Option<PathBuf>,
    /// Shown inside an editor's webview: the page may be framed by `vscode-webview:` and its cookies are sent cross-site.
    /// Only on loopback.
    pub embedded: bool,
    /// A secret the launching program shares with the server: `/local-login?token=` signs it in without a password.
    /// Only on loopback.
    pub local_token: Option<String>,
}

fn number(name: &str, fallback: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}

fn number_u16(name: &str, fallback: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}

fn optional_id(name: &str) -> Option<u32> {
    let value = std::env::var(name).ok()?;
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        trimmed.parse().ok()
    } else {
        None
    }
}

fn flag(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().map(|v| v.trim().to_lowercase()),
        Some(v) if v == "1" || v == "true" || v == "yes" || v == "on"
    )
}

/// The user's home folder: HOME, or USERPROFILE on Windows.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"))
}

/// The built UI: `./web` when it exists, else `web` next to the executable (so the binary works from any folder).
fn default_web_root() -> PathBuf {
    let local = PathBuf::from("web");
    if local.join("index.html").exists() {
        return local;
    }
    std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("web"))).filter(|dir| dir.join("index.html").exists()).unwrap_or(local)
}

pub fn read_server_config() -> ServerConfig {
    let home = home_dir();
    let data_dir = PathBuf::from(
        std::env::var("ARZENO_DATA_DIR")
            .unwrap_or_else(|_| home.join(".arzeno-server").to_string_lossy().into_owned()),
    );
    let agent_home = PathBuf::from(
        std::env::var("ARZENO_AGENT_HOME")
            .unwrap_or_else(|_| data_dir.join("agent-home").to_string_lossy().into_owned()),
    );
    let agent_temp_default = agent_home.join("tmp").to_string_lossy().into_owned();
    let public_url = std::env::var("ARZENO_PUBLIC_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty());
    if let Some(url) = &public_url {
        assert!(
            regex::Regex::new(r"^https?://[^/]+$").unwrap().is_match(url),
            "ARZENO_PUBLIC_URL must be an origin such as https://arzeno.example.com, not {url}"
        );
    }
    let embedded = flag("ARZENO_EMBEDDED");
    let local_token = std::env::var("ARZENO_LOCAL_TOKEN").ok().filter(|v| v.len() >= 16);
    let host = std::env::var("ARZENO_HOST").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "0.0.0.0".into());
    assert!(
        !(embedded || local_token.is_some()) || matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"),
        "ARZENO_EMBEDDED and ARZENO_LOCAL_TOKEN are for a server that listens on this machine only: set ARZENO_HOST=127.0.0.1"
    );
    ServerConfig {
        projects_root: PathBuf::from(
            std::env::var("ARZENO_PROJECTS_ROOT")
                .unwrap_or_else(|_| home.join("projects").to_string_lossy().into_owned()),
        ),
        data_dir,
        agent_home,
        // Node's os.homedir(), which on Windows is USERPROFILE also where a shell has set HOME.
        server_home: std::env::var_os("USERPROFILE").filter(|v| cfg!(windows) && !v.is_empty()).map(PathBuf::from).unwrap_or_else(home_dir),
        agent_temp: PathBuf::from(
            std::env::var("ARZENO_AGENT_TEMP")
                .unwrap_or_else(|_| agent_temp_default),
        ),
        host,
        port: number_u16("ARZENO_PORT", 8765),
        public_url,
        trust_proxy: flag("ARZENO_TRUST_PROXY"),
        // Inside an editor the page is plain HTTP on this machine, with cookies that are Secure and sent cross-site.
        allow_insecure_http: flag("ARZENO_ALLOW_INSECURE_HTTP") || embedded,
        secret_key_file: std::env::var("ARZENO_SECRET_KEY_FILE")
            .ok()
            .map(PathBuf::from)
            .filter(|p| !p.to_string_lossy().is_empty()),
        access_token_minutes: number("ARZENO_ACCESS_TOKEN_MINUTES", 15),
        session_days: number("ARZENO_SESSION_DAYS", 30),
        agent_uid: optional_id("PUID"),
        agent_gid: optional_id("PGID"),
        web_root: PathBuf::from(
            std::env::var("ARZENO_WEB_ROOT")
                .unwrap_or_else(|_| default_web_root().to_string_lossy().into_owned()),
        ),
        fixed_project: std::env::var("ARZENO_PROJECT_DIR").ok().filter(|v| !v.is_empty()).map(PathBuf::from),
        embedded,
        local_token,
    }
}

/// The environment of the processes the agent starts: its own HOME and temp folder, and none of the server's own
/// settings (ARZENO_*, PUID/PGID, NODE_ENV, npm_*).
pub fn agent_environment(agent_home: &PathBuf, agent_temp: &PathBuf) -> Vec<(String, String)> {
    let mut result: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| {
            !(name.starts_with("ARZENO_")
                || name == "PUID"
                || name == "PGID"
                || name == "NODE_ENV"
                || name.starts_with("npm_"))
        })
        .collect();
    result.push(("HOME".into(), agent_home.to_string_lossy().into_owned()));
    result.push(("TMPDIR".into(), agent_temp.to_string_lossy().into_owned()));
    result
}

/// A config for tests, pointing into a fresh temp folder.
#[cfg(test)]
pub fn test_config(name: &str) -> ServerConfig {
    let root = std::env::temp_dir().join(format!("arzeno-test-{name}-{}", std::process::id()));
    ServerConfig {
        projects_root: root.join("projects"),
        data_dir: root.join("data"),
        agent_home: root.join("home"),
        server_home: root.join("server-home"),
        agent_temp: root.join("tmp"),
        host: "127.0.0.1".into(),
        port: 0,
        public_url: None,
        trust_proxy: false,
        allow_insecure_http: true,
        secret_key_file: None,
        access_token_minutes: 15,
        session_days: 30,
        agent_uid: None,
        agent_gid: None,
        web_root: root.join("web"),
        fixed_project: None,
        embedded: false,
        local_token: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_environment_strips_server_settings() {
        std::env::set_var("ARZENO_PORT", "8765");
        std::env::set_var("NODE_ENV", "production");
        let env = agent_environment(&PathBuf::from("/home/agent"), &PathBuf::from("/tmp/agent"));
        assert!(!env.iter().any(|(k, _)| k == "ARZENO_PORT"));
        assert!(!env.iter().any(|(k, _)| k == "NODE_ENV"));
        assert!(env.iter().any(|(k, v)| k == "HOME" && v == "/home/agent"));
        assert!(env.iter().any(|(k, v)| k == "TMPDIR" && v == "/tmp/agent"));
        assert_eq!(env.iter().any(|(k, _)| k == "PATH"), std::env::var_os("PATH").is_some());
    }
}