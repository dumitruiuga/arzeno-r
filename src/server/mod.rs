//! Port of `server/ArzenoServer.ts`: HTTP routes, sign-in, the built UI and the WebSocket.
//!
//! Every route needs a valid session unless it is public; every change and every WebSocket must come from Arzeno's
//! own page (same origin plus an `X-Arzeno: 1` header a cross-site form or image cannot send).

pub mod archive;
pub mod auth;
pub mod browser_stream;
pub mod file_service;
pub mod git;
pub mod http;
pub mod project_hub;
pub mod updates;
pub mod user_shell;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, ws::{Message, WebSocket}, ConnectInfo, Path, Query, Request, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Router,
};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::config::ServerConfig;
use crate::server::auth::{AccessClaims, AuthService, IssuedSession, ScryptParams, DEFAULT_SCRYPT};
use crate::server::file_service::FileService;
use crate::server::http::{
    client_address, cookie_names, is_https, origin_allowed, parse_cookies, percent_decode_path, security_headers, serialize_cookie, serve_static, CookieNames,
    RateLimiter, LOGIN_LIMITS, ONE_TIME_PASSWORD_LIMITS,
};
use crate::server::git::{GitCredentials, GitService};
use crate::server::project_hub::{PageSignal, ProjectHub};

const JSON_BODY_LIMIT: usize = 1024 * 1024;
/// Saving from the editor: the largest text the editor takes, plus its JSON wrapping.
const EDIT_BODY_LIMIT: usize = 30 * 1024 * 1024;
/// Uploads are cut at the file service's limit (100 MB) plus a little.
const UPLOAD_BODY_LIMIT: usize = 101 * 1024 * 1024;
const SESSION_CHECK: Duration = Duration::from_secs(60);
const HEARTBEAT: Duration = Duration::from_secs(30);

/// Shared state of the routes.
#[derive(Clone)]
pub struct ServerState {
    pub config: Arc<ServerConfig>,
    pub auth: Arc<Mutex<AuthService>>,
    pub hub: ProjectHub,
    pub files: FileService,
    pub archives: archive::ArchiveService,
    /// The largest archive accepted to create a project (bytes).
    pub max_import_bytes: u64,
    pub git: GitService,
    pub creds: GitCredentials,
    cookies: CookieNames,
    login_limiter: Arc<RateLimiter>,
    /// Places for sign-ins waiting for their password check, and the one check that runs at a time (128 MiB each).
    login_places: Arc<tokio::sync::Semaphore>,
    login_check: Arc<tokio::sync::Semaphore>,
    otp_limiter: Arc<RateLimiter>,
    /// The agent's browser in the page's Browser tab, made when the first page asks for it.
    browser: Arc<std::sync::OnceLock<Arc<browser_stream::BrowserStream>>>,
}

impl ServerState {
    fn browser_stream(&self) -> Arc<browser_stream::BrowserStream> {
        self.browser
            .get_or_init(|| {
                let env = crate::config::agent_environment(&self.config.agent_home, &self.config.agent_temp);
                browser_stream::BrowserStream::new(crate::agent::browser::shared(env))
            })
            .clone()
    }

    pub fn new(config: ServerConfig, auth: AuthService, hub: ProjectHub) -> Self {
        let cookies = cookie_names(config.allow_insecure_http);
        let config_trash = config.projects_root.join(project_hub::TRASH_FOLDER);
        let (agent_home, agent_temp) = (config.agent_home.clone(), config.agent_temp.clone());
        Self {
            config: Arc::new(config),
            auth: Arc::new(Mutex::new(auth)),
            hub,
            files: FileService::default().with_trash(config_trash),
            archives: archive::ArchiveService::new(FileService::default(), archive::DEFAULT_EXTRACT_LIMITS),
            max_import_bytes: 1024 * 1024 * 1024,
            git: GitService::new(agent_home.clone()).with_temp(agent_temp),
            creds: GitCredentials::new(&agent_home),
            cookies,
            login_limiter: Arc::new(RateLimiter::new(LOGIN_LIMITS)),
            login_places: Arc::new(tokio::sync::Semaphore::new(MAX_WAITING_SIGN_INS)),
            login_check: Arc::new(tokio::sync::Semaphore::new(1)),
            otp_limiter: Arc::new(RateLimiter::new(ONE_TIME_PASSWORD_LIMITS)),
            browser: Arc::default(),
        }
    }

    fn secure(&self) -> bool {
        !self.config.allow_insecure_http
    }

    fn auth(&self) -> std::sync::MutexGuard<'_, AuthService> {
        self.auth.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The client's address, set by the guard.
#[derive(Clone)]
struct ClientAddr(String);

/// An error with the status and the `{ "error": ... }` body the UI expects.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    retry_after: Option<u64>,
    /// More fields of the error body.
    extra: Option<Value>,
}

impl ApiError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), message: message.into(), retry_after: None, extra: None }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.message });
        if let (Some(Value::Object(extra)), Some(map)) = (self.extra, body.as_object_mut()) {
            map.extend(extra);
        }
        let mut response = json_response(self.status, body);
        if let Some(seconds) = self.retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

impl From<file_service::FileError> for ApiError {
    fn from(error: file_service::FileError) -> Self {
        let mut api = ApiError::new(error.status, error.message);
        api.extra = error.detail;
        api
    }
}

impl From<git::GitError> for ApiError {
    fn from(error: git::GitError) -> Self {
        ApiError::new(error.status, error.message)
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], body.to_string()).into_response()
}

fn json_with_cookies(body: Value, cookies: Vec<String>) -> Response {
    let mut response = json_response(StatusCode::OK, body);
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

fn json_body(headers: &HeaderMap, body: &Bytes) -> Result<serde_json::Map<String, Value>, ApiError> {
    json_body_limited(headers, body, JSON_BODY_LIMIT)
}

fn json_body_limited(headers: &HeaderMap, body: &Bytes, limit: usize) -> Result<serde_json::Map<String, Value>, ApiError> {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    if !content_type.starts_with("application/json") {
        return Err(ApiError::new(415, "Send JSON."));
    }
    if body.len() > limit {
        return Err(ApiError::new(413, "Request too large."));
    }
    let text = if body.is_empty() { "{}" } else { std::str::from_utf8(body).map_err(|_| ApiError::new(400, "Invalid JSON."))? };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(ApiError::new(400, "Invalid JSON.")),
    }
}

fn text(body: &serde_json::Map<String, Value>, key: &str) -> String {
    match body.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn now_ms() -> u64 {
    auth::now_ms()
}

/// Build the router (the route table of `ArzenoServer.buildRoutes`).
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/local-login", get(local_login))
        .route("/healthz", get(|| async { json_response(StatusCode::OK, json!({ "ok": true })) }))
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/assets/{*path}", get(asset))
        .route("/api/auth/state", get(auth_state))
        .route("/api/auth/first-run", post(first_run))
        .route("/api/auth/setup", post(setup))
        .route("/api/auth/login", post(login))
        .route("/api/auth/refresh", post(refresh))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/logout-all", post(logout_all))
        .route("/api/auth/password", post(change_password))
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/{name}", delete(trash_project))
        .route("/api/search", get(search_history))
        .route("/api/history/delete", post(delete_history))
        .route("/api/projects/{name}/conversation", post(select_conversation))
        .route("/api/projects/{name}/trust", post(project_trust))
        .route("/api/projects/{name}/visibility", post(project_visibility))
        .route("/api/projects/{name}/tree", get(file_tree))
        .route("/api/projects/{name}/find", get(find_files))
        .route("/api/projects/{name}/file", get(read_file).post(write_file).layer(DefaultBodyLimit::max(EDIT_BODY_LIMIT + 1024)))
        .route("/api/projects/{name}/fs", post(file_operation))
        .route("/api/projects/{name}/raw", get(raw_file))
        .route("/api/projects/import", post(import_project).layer(DefaultBodyLimit::disable()))
        .route("/api/projects/{name}/archive", get(download_archive))
        .route("/api/projects/{name}/upload", post(upload).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)))
        .route("/api/projects/{name}/git/status", get(git_status))
        .route("/api/projects/{name}/git/committed", get(git_committed))
        .route("/api/projects/{name}/git/commit", post(git_commit))
        .route("/api/projects/{name}/git/suggest", post(git_suggest))
        .route("/api/projects/{name}/git/identity", post(git_identity))
        .route("/api/projects/{name}/git/branches", get(git_branches))
        .route("/api/projects/{name}/git/log", get(git_log))
        .route("/api/projects/{name}/git/{action}", post(git_action))
        .route("/api/git-credentials", get(list_credentials).post(save_credential))
        .route("/api/git-credentials/{host}", delete(remove_credential))
        .route("/ws", get(websocket))
        .fallback(|| async { ApiError::new(404, "Not found.") })
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Security headers on every response; changes only from Arzeno's own page; a session on every non-public API route.
async fn guard(State(state): State<ServerState>, mut request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let https = is_https(request.headers(), &state.config);
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let address = client_address(request.headers(), peer, state.config.trust_proxy);
    request.extensions_mut().insert(ClientAddr(address));

    let mut response = 'checked: {
        if method != Method::GET && method != Method::HEAD && method != Method::OPTIONS {
            let marked = request.headers().get("x-arzeno").and_then(|v| v.to_str().ok()) == Some("1");
            if !origin_allowed(request.headers(), &state.config) || !marked {
                break 'checked ApiError::new(403, "Request refused: it does not come from the Arzeno page.").into_response();
            }
        }
        if path.starts_with("/api/") && !is_public(&method, &path) {
            let cookies = parse_cookies(request.headers());
            let claims = state.auth().verify_access(cookies.get(state.cookies.access).map(String::as_str));
            match claims {
                Some(claims) => {
                    request.extensions_mut().insert(claims);
                }
                None => break 'checked ApiError::new(401, "Sign in.").into_response(),
            }
        }
        next.run(request).await
    };
    if state.config.embedded {
        // Inside an editor the browser's side of a problem is invisible: this line shows how far a page got.
        eprintln!("server: {method} {path} -> {}", response.status().as_u16());
    }
    security_headers(response.headers_mut(), https, state.config.embedded);
    response
}

fn is_public(method: &Method, path: &str) -> bool {
    (method == Method::GET && path == "/api/auth/state")
        || (method == Method::POST && matches!(path, "/api/auth/first-run" | "/api/auth/setup" | "/api/auth/login" | "/api/auth/refresh"))
}

// ===== The built UI =====

async fn index(State(state): State<ServerState>) -> Response {
    serve_static(&state.config.web_root, "index.html").await.unwrap_or_else(|| ApiError::new(404, "Not found.").into_response())
}

async fn asset(State(state): State<ServerState>, Path(path): Path<String>) -> Response {
    // axum has already decoded the path once; a second decode would turn "%252e" into "..".
    let relative = format!("assets/{path}");
    serve_static(&state.config.web_root, &relative).await.unwrap_or_else(|| ApiError::new(404, "Not found.").into_response())
}

// ===== Sign-in =====

async fn auth_state(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    let cookies = parse_cookies(&headers);
    let auth = state.auth();
    let claims = auth.verify_access(cookies.get(state.cookies.access).map(String::as_str));
    json_response(
        StatusCode::OK,
        json!({ "setupRequired": !auth.has_account(), "authenticated": claims.is_some(), "username": claims.map(|c| c.sub), "insecureHttp": state.config.allow_insecure_http }),
    )
}

fn throttled(limiter: &RateLimiter, address: &str, account: Option<&str>) -> Result<(), ApiError> {
    let wait = limiter.retry_after(address, account, now_ms());
    if wait == 0 {
        return Ok(());
    }
    let seconds = wait.div_ceil(1000);
    let mut error = ApiError::new(429, format!("Too many attempts. Try again in {seconds} s."));
    error.retry_after = Some(seconds);
    Err(error)
}

/// In an editor's webview the page is framed by another origin, so its cookies must be sent cross-site (SameSite=None, which
/// needs Secure; browsers accept that on 127.0.0.1).
fn embed_cookie(state: &ServerState, cookie: String) -> String {
    if !state.config.embedded {
        return cookie;
    }
    let cross_site = cookie.replace("SameSite=Strict", "SameSite=None");
    if cross_site.contains("; Secure") { cross_site } else { format!("{cross_site}; Secure") }
}

fn session_cookies(state: &ServerState, session: &IssuedSession) -> Vec<String> {
    let refresh_age = session.persistent.then(|| session.expires_at.saturating_sub(now_ms()) / 1000);
    vec![
        embed_cookie(state, serialize_cookie(state.cookies.access, &session.access_token, "/", Some(state.auth().access_token_seconds()), state.secure())),
        embed_cookie(state, serialize_cookie(state.cookies.refresh, &session.refresh_token, "/api/auth", refresh_age, state.secure())),
    ]
}

fn clear_cookie(name: &str, path: &str, secure: bool) -> String {
    serialize_cookie(name, "", path, Some(0), secure)
}

fn clear_session_cookies(state: &ServerState) -> Vec<String> {
    vec![embed_cookie(state, clear_cookie(state.cookies.access, "/", state.secure())), embed_cookie(state, clear_cookie(state.cookies.refresh, "/api/auth", state.secure()))]
}

#[derive(serde::Deserialize)]
struct LocalLoginQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    project: String,
}

/// Signs in the program that launched this server (an editor), with the secret it was started with: no password, and only
/// on a server that listens on this machine alone (the configuration refuses anything else). The first sign-in makes the
/// account; its password is random and never shown.
async fn local_login(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, Query(query): Query<LocalLoginQuery>) -> Result<Response, ApiError> {
    let Some(expected) = state.config.local_token.clone() else { return Err(ApiError::new(404, "Not found.")) };
    throttled(&state.otp_limiter, &addr.0, None)?;
    if !auth::same_hash(&auth::sha256_hex(&query.token), &auth::sha256_hex(&expected)) {
        state.otp_limiter.fail(&addr.0, None, now_ms());
        eprintln!("server: local sign-in refused (wrong token) from {}", addr.0);
        return Err(ApiError::new(401, "That is not this server's local token."));
    }
    state.otp_limiter.succeed(&addr.0, None);
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).map(str::to_string);
    let session = {
        let mut auth = state.auth();
        if !auth.has_account() {
            auth.start_first_run();
            let setup = auth.issue_setup_token();
            let name = std::env::var("ARZENO_LOCAL_USER").ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "vscode".into());
            auth.create_account(Some(&setup), &name, &auth::random_token(24)).map_err(|e| ApiError::new(500, e.error))?;
        }
        auth.create_session(true, agent.as_deref(), Some(&addr.0))
    };
    eprintln!("server: local sign-in for project \"{}\" from {}", query.project, addr.0);
    let target = if project_hub::project_name_ok(&query.project) { format!("/?project={}", http::percent_encode(&query.project)) } else { "/".to_string() };
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::FOUND;
    response.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&target).unwrap_or_else(|_| HeaderValue::from_static("/")));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    for cookie in session_cookies(&state, &session) {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    Ok(response)
}

async fn first_run(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    if state.auth().has_account() {
        return Err(ApiError::new(409, "The account already exists. Sign in."));
    }
    throttled(&state.otp_limiter, &addr.0, None)?;
    let body = json_body(&headers, &body)?;
    if !state.auth().check_one_time_password(&text(&body, "password")) {
        state.otp_limiter.fail(&addr.0, None, now_ms());
        eprintln!("server: wrong one-time password from {}", addr.0);
        return Err(ApiError::new(401, "That is not the one-time password. Copy it from the server log."));
    }
    state.otp_limiter.succeed(&addr.0, None);
    let token = state.auth().issue_setup_token();
    Ok(json_with_cookies(json!({ "ok": true }), vec![embed_cookie(&state, serialize_cookie(state.cookies.setup, &token, "/", Some(600), state.secure()))]))
}

async fn setup(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    let cookies = parse_cookies(&headers);
    let token = cookies.get(state.cookies.setup).cloned();
    let (username, password) = (text(&body, "username"), text(&body, "password"));
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).map(str::to_string);
    let auth = state.auth.clone();
    let address = addr.0.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut auth = auth.lock().unwrap_or_else(|e| e.into_inner());
        auth.create_account(token.as_deref(), &username, &password)?;
        Ok::<_, auth::AuthFailure>(auth.create_session(true, agent.as_deref(), Some(&address)))
    })
    .await
    .map_err(|_| ApiError::new(500, "Something went wrong on the server."))?;
    let session = result.map_err(|f| ApiError::new(f.status, f.error))?;
    let name = state.auth().username().unwrap_or_default();
    eprintln!("server: account {name} created from {}", addr.0);
    let mut cookies = session_cookies(&state, &session);
    cookies.push(embed_cookie(&state, clear_cookie(state.cookies.setup, "/", state.secure())));
    Ok(json_with_cookies(json!({ "ok": true, "username": name }), cookies))
}

const MAX_WAITING_SIGN_INS: usize = 10;

async fn login(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    if !state.auth().has_account() {
        return Err(ApiError::new(409, "Create the account first, with the one-time password from the server log."));
    }
    let body = json_body(&headers, &body)?;
    let username: String = text(&body, "username").trim().to_lowercase().chars().take(64).collect();
    throttled(&state.login_limiter, &addr.0, Some(&username))?;
    let password = text(&body, "password");

    let Ok(place) = state.login_places.clone().try_acquire_owned() else {
        let mut error = ApiError::new(429, "Too many sign-ins at once. Try again in a few seconds.");
        error.retry_after = Some(5);
        return Err(error);
    };
    let turn = state.login_check.clone().acquire_owned().await.map_err(|_| ApiError::new(500, "Something went wrong on the server."))?;
    // Looked at again right before the check: attempts sent together count each other's failures.
    throttled(&state.login_limiter, &addr.0, Some(&username))?;

    // The slow scrypt runs outside the lock, on a blocking thread.
    let (stored, params) = state.auth().credential_plan(&username, password.chars().count());
    let checked = password.clone();
    let (limiter, address, account) = (state.login_limiter.clone(), addr.0.clone(), username.clone());
    let ok = tokio::task::spawn_blocking(move || {
        // Held until the check ends, even when the client has gone: its memory is still in use.
        let _held = (place, turn);
        let ok = match stored {
            Some(hash) => auth::verify_password(&checked, &hash),
            None => {
                // Spends the time of a real check, so response times do not reveal which names exist.
                let _ = auth::hash_password(&checked.chars().take(256).collect::<String>(), ScryptParams { log_n: params.log_n.min(DEFAULT_SCRYPT.log_n), ..params });
                false
            }
        };
        if !ok {
            limiter.fail(&address, Some(&account), now_ms());
        }
        ok
    })
    .await
    .unwrap_or(false);
    if !ok {
        eprintln!("server: failed sign-in for \"{username}\" from {}", addr.0);
        return Err(ApiError::new(401, "Wrong user name or password."));
    }
    state.login_limiter.succeed(&addr.0, Some(&username));
    let remember = body.get("remember").map(|v| v != &Value::Bool(false)).unwrap_or(true);
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let (session, name) = {
        let mut auth = state.auth();
        auth.upgrade_hash(&password);
        (auth.create_session(remember, agent, Some(&addr.0)), auth.username().unwrap_or_default())
    };
    eprintln!("server: {name} signed in from {}", addr.0);
    Ok(json_with_cookies(json!({ "ok": true, "username": name }), session_cookies(&state, &session)))
}

async fn refresh(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    let cookies = parse_cookies(&headers);
    let session = state.auth().refresh(cookies.get(state.cookies.refresh).map(String::as_str));
    match session {
        None => {
            let mut response = ApiError::new(401, "Sign in.").into_response();
            for cookie in clear_session_cookies(&state) {
                response.headers_mut().append(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
            }
            response
        }
        Some(session) => {
            let name = state.auth().username().unwrap_or_default();
            json_with_cookies(json!({ "ok": true, "username": name }), session_cookies(&state, &session))
        }
    }
}

async fn logout(State(state): State<ServerState>, Extension(claims): Extension<AccessClaims>) -> Response {
    state.auth().revoke_session(&claims.sid);
    state.hub.close_pages(|session| session == claims.sid, "Signed out");
    json_with_cookies(json!({ "ok": true }), clear_session_cookies(&state))
}

async fn logout_all(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>) -> Response {
    state.auth().revoke_all();
    state.hub.close_pages(|_| true, "Signed out everywhere");
    eprintln!("server: every session ended from {}", addr.0);
    json_with_cookies(json!({ "ok": true }), clear_session_cookies(&state))
}

async fn change_password(State(state): State<ServerState>, Extension(addr): Extension<ClientAddr>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    let (current, next) = (text(&body, "current"), text(&body, "next"));
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).map(str::to_string);
    let auth = state.auth.clone();
    let address = addr.0.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut auth = auth.lock().unwrap_or_else(|e| e.into_inner());
        auth.change_password(&current, &next)?;
        // This device stays signed in with a new session.
        Ok::<_, auth::AuthFailure>(auth.create_session(true, agent.as_deref(), Some(&address)))
    })
    .await
    .map_err(|_| ApiError::new(500, "Something went wrong on the server."))?;
    let session = result.map_err(|f| ApiError::new(f.status, f.error))?;
    state.hub.close_pages(|_| true, "Password changed");
    eprintln!("server: password changed from {}; every other session ended", addr.0);
    Ok(json_with_cookies(json!({ "ok": true }), session_cookies(&state, &session)))
}

// ===== Projects and files =====

fn project_folder(state: &ServerState, name: &str) -> Result<std::path::PathBuf, ApiError> {
    let name = percent_decode_path(name).unwrap_or_else(|| name.to_string());
    state.hub.project_path(&name).ok_or_else(|| ApiError::new(404, format!("There is no project named {name}.")))
}

async fn list_projects(State(state): State<ServerState>) -> Response {
    let projects: Vec<Value> = state.hub.project_names().into_iter().map(|name| json!({ "name": name, "working": state.hub.is_working(&name), "hidden": state.hub.is_hidden(&name), "trusted": state.hub.is_trusted(&name) })).collect();
    json_response(StatusCode::OK, json!({ "projects": projects, "root": state.config.projects_root }))
}

#[derive(serde::Deserialize)]
struct TreeQuery {
    #[serde(default)]
    dir: String,
}

#[derive(serde::Deserialize)]
struct FindQuery {
    #[serde(default)]
    q: String,
}

async fn find_files(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<FindQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let files = state.files.clone();
    let q: String = query.q.chars().take(200).collect();
    let (entries, truncated) = tokio::task::spawn_blocking(move || files.find(&folder, &q)).await.map_err(blocking_failed)?;
    Ok(json_response(StatusCode::OK, json!({ "entries": entries, "truncated": truncated })))
}

async fn file_tree(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<TreeQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let files = state.files.clone();
    let entries = tokio::task::spawn_blocking(move || files.tree(&folder, &query.dir)).await.map_err(|_| ApiError::new(500, "Something went wrong on the server."))??;
    Ok(json_response(StatusCode::OK, json!({ "entries": entries })))
}

#[derive(serde::Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
}

async fn read_file(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<FileQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let files = state.files.clone();
    let result = tokio::task::spawn_blocking(move || files.read(&folder, &query.path)).await.map_err(|_| ApiError::new(500, "Something went wrong on the server."))??;
    Ok(json_response(StatusCode::OK, serde_json::to_value(result).unwrap_or(Value::Null)))
}

fn body_text(body: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    body.get(key).and_then(Value::as_str).map(str::to_string)
}

fn string_list(body: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {
    body.get(key).and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).take(5000).collect())
}

fn blocking_failed<E>(_: E) -> ApiError {
    ApiError::new(500, "Something went wrong on the server.")
}

async fn create_project(State(state): State<ServerState>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    let name = text(&body, "name").trim().to_string();
    let mut git_url = body_text(&body, "gitUrl").filter(|u| !u.is_empty());
    if let (Some(url), Some(user)) = (git_url.clone(), body_text(&body, "gitUser").filter(|u| !u.is_empty())) {
        // A chosen account: the user name goes into the address, so git takes that account's token.
        let host = git::repository_host(&url);
        match host {
            Some(host) if state.creds.has(&host, Some(&user)) => git_url = Some(git::with_user(&url, &user)),
            other => return Err(ApiError::new(400, format!("There is no saved account {user} for {}.", other.unwrap_or_else(|| "that host".into())))),
        }
    }
    match state.hub.create_project(&name, git_url.as_deref(), &state.git).await {
        Ok(_) => {
            eprintln!("server: created project {name}");
            Ok(json_response(StatusCode::OK, json!({ "ok": true, "name": name })))
        }
        Err(error) => match error.needs_token {
            Some(host) if state.creds.has(&host, None) => {
                let accounts: Vec<String> = state.creds.list().into_iter().filter(|c| c.host == host).map(|c| c.username).collect();
                Err(ApiError::new(400, format!("{host} refused access to this repository with the saved account ({}). That token cannot read it: give the token this repository on {host} (repository selected, Contents permission), or add or choose another account.", accounts.join(", "))))
            }
            Some(host) => {
                let has_token = state.creds.has(&host, None);
                let mut failure = ApiError::new(400, error.message);
                failure.extra = Some(json!({ "needsToken": host, "hasToken": has_token }));
                Err(failure)
            }
            None => Err(ApiError::new(400, error.message)),
        },
    }
}

async fn trash_project(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, ApiError> {
    let name = percent_decode_path(&name).unwrap_or(name);
    state.hub.trash_project(&name).map_err(|e| ApiError::new(400, e.message))?;
    eprintln!("server: moved project {name} to the trash");
    Ok(json_response(StatusCode::OK, json!({ "ok": true })))
}

async fn project_trust(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    project_folder(&state, &name)?;
    let body = json_body(&headers, &body)?;
    let trusted = body.get("trusted") != Some(&Value::Bool(false));
    state.hub.set_trusted(&percent_decode_path(&name).unwrap_or(name), trusted);
    Ok(json_response(StatusCode::OK, json!({ "ok": true })))
}

async fn search_history(State(state): State<ServerState>, Query(query): Query<std::collections::HashMap<String, String>>) -> Result<Response, ApiError> {
    let q: String = query.get("q").cloned().unwrap_or_default().chars().take(200).collect();
    Ok(json_response(StatusCode::OK, state.hub.search_history(&q)))
}

async fn delete_history(State(state): State<ServerState>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    let id = body.get("workspaceId").and_then(Value::as_str).unwrap_or("");
    state.hub.delete_history(id).map_err(|e| ApiError::new(400, e))?;
    Ok(json_response(StatusCode::OK, json!({ "ok": true })))
}

async fn select_conversation(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    let name = percent_decode_path(&name).unwrap_or(name);
    if !state.hub.select_conversation(&name, body.get("conversationId").and_then(Value::as_str).unwrap_or("")) {
        return Err(ApiError::new(404, format!("There is no project named {name}.")));
    }
    Ok(json_response(StatusCode::OK, json!({ "ok": true })))
}

async fn project_visibility(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    project_folder(&state, &name)?;
    let body = json_body(&headers, &body)?;
    state.hub.set_hidden(&percent_decode_path(&name).unwrap_or(name), body.get("hidden") == Some(&Value::Bool(true)));
    Ok(json_response(StatusCode::OK, json!({ "ok": true })))
}

async fn write_file(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    if body.len() > EDIT_BODY_LIMIT {
        return Err(ApiError::new(413, "Request too large."));
    }
    let body = json_body_limited(&headers, &body, EDIT_BODY_LIMIT)?;
    let content = match body.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(ApiError::new(400, "content must be text.")),
    };
    let path = text(&body, "path");
    let etag = body_text(&body, "etag");
    let (crlf, bom) = (body_text(&body, "eol").as_deref() == Some("crlf"), body.get("bom") == Some(&Value::Bool(true)));
    let files = state.files.clone();
    let result = tokio::task::spawn_blocking(move || files.write(&folder, &path, &content, etag.as_deref(), crlf, bom)).await.map_err(blocking_failed)??;
    Ok(json_response(StatusCode::OK, serde_json::to_value(result).unwrap_or(Value::Null)))
}

async fn file_operation(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let project = percent_decode_path(&name).unwrap_or(name);
    let body = json_body(&headers, &body)?;
    let (op, target, to, trash) = (text(&body, "op"), text(&body, "path"), text(&body, "to"), text(&body, "trash"));
    if op == "extract" {
        let state = state.clone();
        let extracted = tokio::task::spawn_blocking(move || extract_in_project(&state, &folder, &target)).await.map_err(blocking_failed)??;
        return Ok(json_response(StatusCode::OK, extracted));
    }
    let files = state.files.clone();
    let result = tokio::task::spawn_blocking(move || match op.as_str() {
        "create-file" => files.create_file(&folder, &target).map(|_| None),
        "mkdir" => files.create_folder(&folder, &target).map(|_| None),
        "rename" => files.rename(&folder, &target, &to).map(|_| None),
        "copy" => files.copy(&folder, &target, &to).map(|_| None),
        "delete" => files.remove(&folder, &project, &target).map(Some),
        "restore" => files.restore(&folder, &project, &target, &trash).map(|_| None),
        _ => Err(file_service::FileError::new(400, "Unknown operation.")),
    })
    .await
    .map_err(blocking_failed)?;
    let mut answer = json!({ "ok": true });
    if let Some(trash) = result? {
        answer["trash"] = json!(trash);
    }
    Ok(json_response(StatusCode::OK, answer))
}

#[derive(serde::Deserialize)]
struct RawQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    download: String,
}

/// A file as it is on disk. Images may show inline; everything else downloads, under a sandbox policy, so an HTML or
/// SVG file from a project can never run as a page of Arzeno's own origin.
async fn raw_file(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<RawQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let files = state.files.clone();
    let path = query.path.clone();
    let file = tokio::task::spawn_blocking(move || files.open_for_download(&folder, &path)).await.map_err(blocking_failed)??;
    let inline = file.content_type.is_some() && query.download != "1";
    let handle = tokio::fs::File::open(&file.path).await.map_err(|_| ApiError::new(404, "File not found."))?;
    let disposition = format!("{}; filename*=UTF-8''{}", if inline { "inline" } else { "attachment" }, http::percent_encode(&file.name));
    let mut response = Response::new(axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(handle)));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(if inline { file.content_type.unwrap_or("application/octet-stream") } else { "application/octet-stream" }));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(file.size));
    headers.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("attachment")));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'; img-src 'self'; style-src 'unsafe-inline'"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(serde::Deserialize)]
struct UploadQuery {
    #[serde(default)]
    dir: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    overwrite: String,
}

async fn upload(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<UploadQuery>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    if !content_type.starts_with("application/octet-stream") {
        return Err(ApiError::new(415, "Send the file as application/octet-stream."));
    }
    let limit = state.files.upload_limit();
    if body.len() as u64 > limit {
        return Err(ApiError::new(413, format!("Uploads are limited to {} MB.", limit / 1_048_576)));
    }
    let files = state.files.clone();
    let result = tokio::task::spawn_blocking(move || {
        let target = files.upload_target(&folder, &query.dir, &query.name, query.overwrite == "1")?;
        let size = files.save_upload(&folder, &target, &body)?;
        Ok::<_, file_service::FileError>(json!({ "ok": true, "path": files.relative(&folder, &target), "size": size }))
    })
    .await
    .map_err(blocking_failed)??;
    Ok(json_response(StatusCode::OK, result))
}

async fn git_status(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    Ok(json_response(StatusCode::OK, state.git.status(&folder).await?))
}

async fn git_committed(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<FileQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    Ok(json_response(StatusCode::OK, json!({ "content": state.git.committed_content(&folder, &query.path).await? })))
}

async fn git_branches(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    Ok(json_response(StatusCode::OK, state.git.branches(&folder).await?))
}

async fn git_log(State(state): State<ServerState>, Path(name): Path<String>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    Ok(json_response(StatusCode::OK, state.git.log(&folder).await?))
}

async fn git_commit(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let body = json_body(&headers, &body)?;
    let paths = string_list(&body, "paths");
    let mut output = state.git.commit(&folder, &text(&body, "message"), paths.as_deref()).await?;
    let push = body.get("push") == Some(&Value::Bool(true));
    if push {
        output = format!("{output}\n{}", state.git.push(&folder).await?);
    }
    eprintln!("server: commit in {name}{}", if push { " and push" } else { "" });
    Ok(json_response(StatusCode::OK, json!({ "ok": true, "output": output })))
}

async fn git_suggest() -> ApiError {
    ApiError::new(501, "Commit message suggestions are not available here.")
}

async fn git_action(State(state): State<ServerState>, Path((name, action)): Path<(String, String)>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    // The body is optional here (pull options): a missing or invalid one counts as empty.
    let options = json_body(&headers, &body).unwrap_or_default();
    let output = match action.as_str() {
        "pull" if options.get("merge") == Some(&Value::Bool(true)) => state.git.pull_merge(&folder).await?,
        "pull" => state.git.pull(&folder, options.get("rebase") == Some(&Value::Bool(true))).await?,
        "merge-abort" => state.git.abort_merge(&folder).await?,
        "push" => state.git.push(&folder).await?,
        "fetch" => state.git.fetch(&folder).await?,
        "init" => state.git.init(&folder).await?,
        "abort" => state.git.abort_operation(&folder).await?,
        "continue" => state.git.continue_operation(&folder, &text(&options, "message")).await?,
        "skip" => state.git.skip(&folder).await?,
        "resolve" => state.git.resolve(&folder, &text(&options, "path"), &text(&options, "side")).await?,
        "discard" => state.git.discard(&folder, &string_list(&options, "paths").unwrap_or_default()).await?,
        "switch" => state.git.switch_branch(&folder, &text(&options, "name"), options.get("create") == Some(&Value::Bool(true))).await?,
        "stash" => state.git.stash(&folder).await?,
        "stash-pop" => state.git.stash_pop(&folder).await?,
        "undo-commit" => state.git.undo_commit(&folder).await?,
        "unlock" => state.git.unlock(&folder).await?,
        _ => return Err(ApiError::new(404, "Not found.")),
    };
    eprintln!("server: git {action} in {name}");
    Ok(json_response(StatusCode::OK, json!({ "ok": true, "output": output })))
}

async fn git_identity(State(state): State<ServerState>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let body = json_body(&headers, &body)?;
    state.git.set_identity(&folder, &text(&body, "name"), &text(&body, "email")).await?;
    Ok(json_response(StatusCode::OK, json!({ "ok": true, "identity": state.git.identity(&folder).await? })))
}

async fn list_credentials(State(state): State<ServerState>) -> Response {
    json_response(StatusCode::OK, json!({ "credentials": state.creds.list() }))
}

async fn save_credential(State(state): State<ServerState>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let body = json_body(&headers, &body)?;
    state.creds.save(&text(&body, "host"), &text(&body, "username"), &text(&body, "token")).map_err(|e| ApiError::new(400, e))?;
    eprintln!("server: Git access token saved for {}", text(&body, "host").to_lowercase());
    Ok(json_response(StatusCode::OK, json!({ "credentials": state.creds.list() })))
}

#[derive(serde::Deserialize)]
struct CredentialQuery {
    user: Option<String>,
}

async fn remove_credential(State(state): State<ServerState>, Path(host): Path<String>, Query(query): Query<CredentialQuery>) -> Result<Response, ApiError> {
    let host = percent_decode_path(&host).unwrap_or(host);
    state.creds.remove(&host, query.user.as_deref().filter(|u| !u.is_empty())).map_err(|e| ApiError::new(500, e))?;
    Ok(json_response(StatusCode::OK, json!({ "credentials": state.creds.list() })))
}

// ===== Archives =====

/// A private temporary file in the data folder (out of the agent's reach), removed by the caller.
fn incoming_file(state: &ServerState) -> std::io::Result<std::path::PathBuf> {
    let folder = state.config.data_dir.join("incoming");
    std::fs::create_dir_all(&folder)?;
    Ok(folder.join(format!("{}-{}", now_ms(), hex::encode(auth::random_token(8)))))
}

/// A writer that hands what it gets to the response in blocks. It blocks when the client is slow (back-pressure), and
/// fails when the client has gone, which ends the zip.
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    buffer: Vec<u8>,
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(data);
        if self.buffer.len() >= 64 * 1024 {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let block = Bytes::from(std::mem::take(&mut self.buffer));
        self.tx.blocking_send(Ok(block)).map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the download was closed"))
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = std::io::Write::flush(self);
    }
}

#[derive(serde::Deserialize)]
struct ArchiveQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    all: String,
}

/// Downloads a project, or one of its folders, as a zip (dependency and build folders left out unless all=1).
async fn download_archive(State(state): State<ServerState>, Path(name): Path<String>, Query(query): Query<ArchiveQuery>) -> Result<Response, ApiError> {
    let folder = project_folder(&state, &name)?;
    let project = percent_decode_path(&name).unwrap_or(name);
    let target = state.files.resolve(&folder, &query.path)?;
    if !target.is_dir() {
        return Err(ApiError::new(404, "Folder not found."));
    }
    let file_name = format!("{}.zip", if query.path.is_empty() { project.clone() } else { target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(project.clone()) });
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let archives = state.archives.clone();
    let all = query.all == "1";
    let relative = query.path.clone();
    let log_name = format!("{project}/{relative}");
    tokio::task::spawn_blocking(move || {
        let writer = ChannelWriter { tx: tx.clone(), buffer: Vec::new() };
        match archives.zip_folder(&folder, &relative, writer, all) {
            Ok(count) => eprintln!("server: downloaded {log_name} as a zip ({count} files)"),
            Err(error) => {
                eprintln!("server: zip download failed: {error}");
                // The response is already on its way: ending it with an error makes the client see a broken download.
                let _ = tx.blocking_send(Err(std::io::Error::new(std::io::ErrorKind::Other, error.message)));
            }
        }
    });
    let stream = futures::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut response = Response::new(axum::body::Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    headers.insert(header::CONTENT_DISPOSITION, HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{}", http::percent_encode(&file_name))).unwrap_or_else(|_| HeaderValue::from_static("attachment")));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(serde::Deserialize)]
struct ImportQuery {
    #[serde(default)]
    name: String,
}

/// Creates a project from an uploaded .zip, .tar.gz or .tar (one top folder in it is lifted to the project root).
async fn import_project(State(state): State<ServerState>, Query(query): Query<ImportQuery>, headers: HeaderMap, request: axum::extract::Request) -> Result<Response, ApiError> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    if !content_type.starts_with("application/octet-stream") {
        return Err(ApiError::new(415, "Send the archive as application/octet-stream."));
    }
    let limit = state.max_import_bytes;
    let too_big = || ApiError::new(413, format!("Archives are limited to {} MB.", limit / 1_048_576));
    if headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) > limit {
        return Err(too_big());
    }
    let name = query.name.trim().to_string();
    let folder = state.hub.create_project(&name, None, &state.git).await.map_err(|e| ApiError::new(400, e.message))?;
    let incoming = incoming_file(&state).map_err(|e| ApiError::new(500, e.to_string()))?;
    let work = async {
        let mut out = tokio::fs::File::create(&incoming).await.map_err(|e| ApiError::new(500, e.to_string()))?;
        let mut size = 0u64;
        let mut body = request.into_body().into_data_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| ApiError::new(400, format!("The upload was interrupted: {e}")))?;
            size += chunk.len() as u64;
            if size > limit {
                return Err(too_big());
            }
            out.write_all(&chunk).await.map_err(|e| ApiError::new(500, e.to_string()))?;
        }
        out.flush().await.map_err(|e| ApiError::new(500, e.to_string()))?;
        drop(out);
        let (archives, target, source) = (state.archives.clone(), folder.clone(), incoming.clone());
        let counters = tokio::task::spawn_blocking(move || {
            let counters = archives.extract(&source, &target, "")?;
            archives.lift_single_folder(&target)?;
            Ok::<_, file_service::FileError>(counters)
        })
        .await
        .map_err(blocking_failed)??;
        Ok::<_, ApiError>(counters)
    }
    .await;
    let _ = std::fs::remove_file(&incoming);
    match work {
        Ok(counters) => {
            // Something from outside is untrusted at first.
            state.hub.set_trusted(&name, false);
            eprintln!("server: project {name} created from an archive ({} files)", counters.files);
            Ok(json_response(StatusCode::OK, json!({ "ok": true, "name": name, "files": counters.files })))
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&folder);
            Err(error)
        }
    }
}

/// Extracts an archive of the project into a new folder beside it (site.zip -> site/, or site-2/ when taken).
fn extract_in_project(state: &ServerState, folder: &std::path::Path, relative: &str) -> Result<Value, ApiError> {
    let archive = state.files.resolve(folder, relative)?;
    if !archive.is_file() {
        return Err(ApiError::new(404, "Not found."));
    }
    let normalized = relative.replace('\\', "/");
    let parent = normalized.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    let base = archive::archive_base_name(&normalized);
    let destination = (1..1000)
        .map(|index| format!("{}{base}{}", if parent.is_empty() { String::new() } else { format!("{parent}/") }, if index > 1 { format!("-{index}") } else { String::new() }))
        .find(|candidate| !folder.join(candidate).exists())
        .ok_or_else(|| ApiError::new(409, "No free folder name for the extracted files."))?;
    // A private copy first: the archive in the project cannot be swapped for a link while it is being read.
    let copy = incoming_file(state).map_err(|e| ApiError::new(500, e.to_string()))?;
    std::fs::copy(&archive, &copy).map_err(|e| ApiError::new(500, format!("Could not read the archive: {e}")))?;
    let result = state.archives.extract(&copy, folder, &destination);
    let _ = std::fs::remove_file(&copy);
    match result {
        Ok(counters) => Ok(json!({ "ok": true, "folder": destination, "files": counters.files })),
        Err(error) => {
            let _ = std::fs::remove_dir_all(folder.join(&destination));
            Err(error.into())
        }
    }
}

// ===== WebSocket =====

#[derive(serde::Deserialize)]
struct WsQuery {
    #[serde(default)]
    project: String,
}

async fn websocket(State(state): State<ServerState>, headers: HeaderMap, Query(query): Query<WsQuery>, upgrade: WebSocketUpgrade) -> Response {
    // Cross-site WebSocket hijacking: browsers send cookies with any page's WebSocket, so the Origin decides.
    if !origin_allowed(&headers, &state.config) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cookies = parse_cookies(&headers);
    let Some(claims) = state.auth().verify_access(cookies.get(state.cookies.access).map(String::as_str)) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if state.hub.project_path(&query.project).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let project = query.project;
    upgrade.on_upgrade(move |socket| connect(state, socket, claims, project))
}

fn frame(channel: &str, msg: Value) -> String {
    json!({ "ch": channel, "msg": msg }).to_string()
}

async fn connect(state: ServerState, socket: WebSocket, claims: AccessClaims, project: String) {
    let (mut sink, mut stream) = socket.split();
    let (out, mut outbox) = mpsc::channel::<Message>(256);

    let writer = tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            let closing = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || closing {
                break;
            }
        }
    });

    eprintln!("server: chat opened for project {project} by {}", claims.sub);
    let _ = out.send(Message::Text(frame("srv", json!({ "type": "hello", "project": project, "username": claims.sub })).into())).await;

    // Attached before the controller is taken, so a removal in between is not missed. The first session check below
    // runs at once and covers a sign-out that came before this.
    let (page, mut signals) = state.hub.attach(&project, &claims.sid);
    let generation = state.hub.generation(&project);

    // What the agent does goes to every page open on the project, unchanged, on the "chat" channel; the answer to
    // this page's own request comes back only here.
    let controller = state.hub.controller(&project);
    let (reply, mut replies) = mpsc::unbounded_channel::<Value>();
    if let Some(controller) = &controller {
        let mut events = controller.subscribe();
        let out = out.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(value) => {
                        let (channel, body) = match value.get("__srv") { Some(srv) => ("srv", srv.clone()), None => ("chat", value) };
                        if out.send(Message::Text(frame(channel, body).into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }
    {
        let out = out.clone();
        tokio::spawn(async move {
            while let Some(value) = replies.recv().await {
                let (channel, body) = match value.get("__srv") { Some(srv) => ("srv", srv.clone()), None => ("chat", value) };
                        if out.send(Message::Text(frame(channel, body).into())).await.is_err() {
                    break;
                }
            }
        });
    }

    // The live browser view of this page: what the stream sends goes out on the "srv" channel, and the user's input
    // is applied in the order it was made.
    static NEXT_WATCHER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let watcher = NEXT_WATCHER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (watch_tx, mut watch_rx) = mpsc::channel::<Value>(64);
    {
        let out = out.clone();
        tokio::spawn(async move {
            while let Some(body) = watch_rx.recv().await {
                if out.send(Message::Text(frame("srv", body).into())).await.is_err() {
                    break;
                }
            }
        });
    }
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Value>();
    {
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(event) = input_rx.recv().await {
                state.browser_stream().input(&event).await;
            }
        });
    }

    // The shell of this page's Shell view, started when it asks for one.
    let shell: Arc<tokio::sync::Mutex<Option<user_shell::UserShell>>> = Arc::default();

    let mut session_check = tokio::time::interval(SESSION_CHECK);
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    let mut alive = true;
    // Set when this side closed the socket (the session ended).
    let mut closed = false;
    loop {
        tokio::select! {
            // In this order: a closed session has nothing more of its own handled.
            biased;
            Some(signal) = signals.recv() => match signal {
                PageSignal::Send(body) => {
                    let _ = out.send(Message::Text(frame("srv", body).into())).await;
                }
                PageSignal::Close(reason) => {
                    let close = axum::extract::ws::CloseFrame { code: 4401, reason: reason.into() };
                    let _ = out.send(Message::Close(Some(close))).await;
                    closed = true;
                    break;
                }
            },
            incoming = stream.next() => {
                let Some(Ok(message)) = incoming else { break };
                alive = true;
                let Message::Text(data) = message else {
                    if matches!(message, Message::Close(_)) { break; }
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(data.as_str()) else { continue };
                match value.get("ch").and_then(Value::as_str) {
                    // Liveness probe from the page: answered at once.
                    Some("srv") => {
                        let msg = value.get("msg").cloned().unwrap_or(Value::Null);
                        match msg["type"].as_str() {
                            Some("list-dir") => {
                                let answer = state.hub.list_dir(msg["requestId"].as_str().unwrap_or(""), msg["path"].as_str().unwrap_or(""));
                                let _ = watch_tx.send(answer).await;
                            }
                            Some("shell-open") if std::env::var("ARZENO_DISABLE_SHELL").map(|v| v == "1").unwrap_or(false) => {
                                let _ = watch_tx.send(json!({ "type": "shell-exit", "code": null, "message": "The shell is turned off on this server (ARZENO_DISABLE_SHELL=1)." })).await;
                            }
                            Some("shell-open") => {
                                let mut slot = shell.lock().await;
                                if slot.is_none() {
                                    match state.hub.project_path(&project) {
                                        Some(folder) => {
                                            let env = crate::config::agent_environment(&state.config.agent_home, &state.config.agent_temp);
                                            match user_shell::UserShell::start(&folder, &env, watch_tx.clone()) {
                                                Ok(started) => *slot = Some(started),
                                                Err(error) => { let _ = watch_tx.send(json!({ "type": "shell-exit", "code": null, "message": error })).await; }
                                            }
                                        }
                                        None => { let _ = watch_tx.send(json!({ "type": "shell-exit", "code": null, "message": "That project does not exist." })).await; }
                                    }
                                }
                            }
                            Some("shell-input") => {
                                if let Some(open) = shell.lock().await.as_ref() {
                                    open.write(msg["data"].as_str().unwrap_or("")).await;
                                }
                            }
                            Some("shell-interrupt") => {
                                if let Some(open) = shell.lock().await.as_ref() {
                                    open.interrupt().await;
                                }
                            }
                            Some("shell-close") => {
                                if let Some(open) = shell.lock().await.take() {
                                    open.close();
                                }
                            }
                            Some("browser-watch") => {
                                let (stream, tx, on) = (state.browser_stream(), watch_tx.clone(), msg["on"] == json!(true));
                                tokio::spawn(async move { stream.watch(watcher, tx, on).await });
                            }
                            Some("browser-input") => {
                                let _ = input_tx.send(msg["event"].clone());
                            }
                            Some("browser-nav") => {
                                let stream = state.browser_stream();
                                let (action, url) = (msg["action"].as_str().unwrap_or("").to_string(), msg["url"].as_str().map(str::to_string));
                                tokio::spawn(async move { stream.navigate(&action, url.as_deref()).await });
                            }
                            Some("browser-tab") => {
                                let stream = state.browser_stream();
                                let id = msg["id"].as_str().unwrap_or("").to_string();
                                tokio::spawn(async move { stream.focus_tab(&id).await });
                            }
                            Some("browser-viewport") => {
                                let (stream, phone) = (state.browser_stream(), msg["mode"] == "phone");
                                tokio::spawn(async move { stream.set_viewport(phone).await });
                            }
                            _ => {}
                        }
                        if msg["type"] == "host-dialog-answer" {
                            let current = controller.clone().filter(|_| state.hub.generation(&project) == generation);
                            if let (Some(controller), Some(id)) = (current, msg["id"].as_str()) {
                                controller.dialog_answer(id, msg["result"].clone());
                            }
                        }
                    }
                    Some("hb") => { let _ = out.send(Message::Text(r#"{"ch":"hb"}"#.into())).await; }
                    Some("chat") => {
                        let msg = value.get("msg").cloned().unwrap_or(Value::Null);
                        // A removed project's controller is never used again: it would save its conversations anew.
                        if let Some(controller) = controller.clone().filter(|_| state.hub.generation(&project) == generation) {
                            // Slow requests (a model test, compressing) must not hold up the next message.
                            let slow = matches!(msg.get("type").and_then(Value::as_str), Some("message-action" | "browser-open" | "browser-pick" | "pick-files" | "pick-folder" | "enhance-prompt" | "test-provider" | "list-provider-models" | "compress-context" | "search-store" | "install-store-item" | "check-store-update" | "update-store-item"));
                            if slow {
                                let reply = reply.clone();
                                tokio::spawn(async move { controller.handle(msg, &reply).await });
                            } else {
                                controller.handle(msg, &reply).await;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ = heartbeat.tick() => {
                if !alive { break; }
                alive = false;
                let _ = out.send(Message::Ping(Bytes::new())).await;
            }
            _ = session_check.tick() => {
                // Revoked sessions lose their sockets within a minute.
                if !state.auth().is_session_active(&claims.sid, claims.tv) {
                    let close = axum::extract::ws::CloseFrame { code: 4401, reason: "Session ended".into() };
                    let _ = out.send(Message::Close(Some(close))).await;
                    closed = true;
                    break;
                }
            }
        }
    }
    state.hub.detach(page);
    if let Some(open) = shell.lock().await.take() {
        open.close();
    }
    if state.browser.get().is_some() {
        let stream = state.browser_stream();
        tokio::spawn(async move { stream.unwatch(watcher).await });
    }
    drop(out);
    let _ = writer.await;
    if closed {
        // The page answers the close frame: read it (and drop whatever else it sent), or the connection is reset and
        // the page never learns why.
        let _ = tokio::time::timeout(Duration::from_secs(5), async { while let Some(Ok(_)) = stream.next().await {} }).await;
    }
}

// ===== Start =====

/// Build the state from the config: account, one-time password on first run, settings, the chat of every project.
pub fn open(config: ServerConfig, scrypt: ScryptParams) -> Result<(ServerState, Option<String>), anyhow::Error> {
    std::fs::create_dir_all(&config.data_dir)?;
    let mut auth = AuthService::with_scrypt(&config.data_dir, config.access_token_minutes, config.session_days, scrypt)?;
    let otp = auth.start_first_run();
    std::fs::create_dir_all(&config.agent_home)?;
    let state_store = crate::storage::StateStore::open(&config.data_dir);
    let mut hub = ProjectHub::new(config.projects_root.clone()).with_state(state_store.clone());
    if let Some(folder) = &config.fixed_project {
        hub = hub.with_fixed_project(folder.clone());
    }
    hub.purge_trash();
    let secrets = crate::secrets::Secrets::open(&config.data_dir, config.secret_key_file.as_deref())?;
    let (names, trust) = (hub.clone(), hub.clone());
    let config = Arc::new(config);
    hub.set_context(Arc::new(crate::controller::AppContext {
        settings: crate::settings::SettingsStore::new(state_store.clone(), secrets),
        state: state_store,
        config: config.clone(),
        shells: crate::agent::shell::BackgroundShells::default(),
        projects: Box::new(move || names.project_names().into_iter().filter_map(|n| names.project_path(&n).map(|path| (n, path))).collect()),
        trusted: Box::new(move |name| trust.is_trusted(name)),
        hide: { let hub = hub.clone(); Box::new(move |name| hub.set_hidden(name, true)) },
        resolve_in_root: { let hub = hub.clone(); Box::new(move |relative| hub.resolve_in_root(relative)) },
        delete_history: { let hub = hub.clone(); Box::new(move |id: &str, _path: Option<String>| { let (hub, id) = (hub.clone(), id.to_string()); Box::pin(async move { hub.delete_history(&id) }) }) },
        hidden: { let hub = hub.clone(); Box::new(move |name| hub.is_hidden(name)) },
        working: { let hub = hub.clone(); Box::new(move |name| hub.is_working(name)) },
        refresh_projects: { let hub = hub.clone(); Box::new(move || hub.refresh_project_lists()) },
        open_conversation: { let hub = hub.clone(); Box::new(move |name, id| { hub.set_hidden(name, false); if let Some(controller) = hub.controller(name) { controller.select_conversation(id); } }) },
        store_options: Default::default(),
    }));
    Ok((ServerState::new((*config).clone(), auth, hub), otp))
}

/// Start the server (port of `server/main.ts`).
pub async fn start(config: ServerConfig) -> Result<(), anyhow::Error> {
    let (state, otp) = open(config.clone(), DEFAULT_SCRYPT)?;
    if let Some(otp) = otp {
        println!("\nArzeno first start. One-time password to create the account: {otp}\n");
    }
    let hub = state.hub.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(86_400)).await;
            let hub = hub.clone();
            let _ = tokio::task::spawn_blocking(move || hub.purge_trash()).await;
        }
    });
    let address = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&address).await?;
    println!("server: listening on http://{address} (projects in {})", config.projects_root.display());
    axum::serve(listener, build_router(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
