//! End-to-end tests of the HTTP routes, without a socket: requests go straight into the router.

use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::auth::ScryptParams;
use super::{build_router, open};

const FAST: ScryptParams = ScryptParams { log_n: 10, r: 8, p: 1 };
const PASSWORD: &str = "correct horse battery staple";

struct Harness {
    router: Router,
    otp: String,
    root: std::path::PathBuf,
}

fn harness(name: &str) -> Harness {
    harness_with(name, |_| {})
}

fn harness_with(name: &str, tweak: impl FnOnce(&mut super::ServerState)) -> Harness {
    harness_config(name, |_| {}, tweak)
}

fn harness_config(name: &str, configure: impl FnOnce(&mut crate::config::ServerConfig), tweak: impl FnOnce(&mut super::ServerState)) -> Harness {
    let mut config = crate::config::test_config(name);
    let root = config.projects_root.parent().unwrap().to_path_buf();
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(config.projects_root.join("demo/src")).unwrap();
    std::fs::write(config.projects_root.join("demo/src/main.txt"), "hello\n").unwrap();
    std::fs::create_dir_all(config.web_root.join("assets")).unwrap();
    std::fs::write(config.web_root.join("index.html"), "<!doctype html><title>Arzeno</title>").unwrap();
    std::fs::write(config.web_root.join("assets").join("web.js"), "console.log(1)").unwrap();
    std::fs::write(root.join("secret.txt"), "top secret").unwrap();
    config.allow_insecure_http = true;
    configure(&mut config);
    let (mut state, otp) = open(config, FAST).unwrap();
    tweak(&mut state);
    Harness { router: build_router(state), otp: otp.expect("first run"), root }
}

struct Call {
    method: Method,
    uri: String,
    body: Option<Value>,
    cookie: Option<String>,
    from_page: bool,
    bytes: Option<Vec<u8>>,
}

fn get(uri: &str) -> Call {
    Call { method: Method::GET, uri: uri.into(), body: None, cookie: None, from_page: true, bytes: None }
}

fn post(uri: &str, body: Value) -> Call {
    Call { method: Method::POST, uri: uri.into(), body: Some(body), cookie: None, from_page: true, bytes: None }
}

fn delete(uri: &str) -> Call {
    Call { method: Method::DELETE, uri: uri.into(), body: None, cookie: None, from_page: true, bytes: None }
}

fn upload_bytes(uri: &str, data: &[u8]) -> Call {
    Call { method: Method::POST, uri: uri.into(), body: None, cookie: None, from_page: true, bytes: Some(data.to_vec()) }
}

impl Call {
    fn cookie(mut self, cookie: &str) -> Self {
        self.cookie = Some(cookie.to_string());
        self
    }
    fn foreign(mut self) -> Self {
        self.from_page = false;
        self
    }
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    /// `name=value` pairs of the Set-Cookie headers that set a value (not the ones that clear).
    fn cookies(&self) -> String {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter(|c| !c.contains("Max-Age=0"))
            .map(|c| c.split(';').next().unwrap().to_string())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

async fn send(router: &Router, call: Call) -> Reply {
    let mut builder = Request::builder().method(call.method).uri(&call.uri).header(header::HOST, "localhost:8765");
    if call.from_page {
        builder = builder.header(header::ORIGIN, "http://localhost:8765").header("x-arzeno", "1");
    }
    if let Some(cookie) = &call.cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = if let Some(bytes) = &call.bytes {
        builder = builder.header(header::CONTENT_TYPE, "application/octet-stream");
        Body::from(bytes.clone())
    } else {
        match &call.body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
        }
    };
    let response: Response<Body> = router.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
    let (parts, body) = response.into_parts();
    Reply { status: parts.status, headers: parts.headers, body: body.collect().await.unwrap().to_bytes().to_vec() }
}

/// First run to a signed-in cookie jar.
async fn sign_in(h: &Harness) -> String {
    let first = send(&h.router, post("/api/auth/first-run", json!({ "password": h.otp }))).await;
    assert_eq!(first.status, StatusCode::OK, "{:?}", first.json());
    let setup = send(&h.router, post("/api/auth/setup", json!({ "username": "Admin", "password": PASSWORD })).cookie(&first.cookies())).await;
    assert_eq!(setup.status, StatusCode::OK, "{:?}", setup.json());
    assert_eq!(setup.json()["username"], "admin");
    setup.cookies()
}

#[tokio::test]
async fn health_static_files_and_security_headers() {
    let h = harness("static");
    let health = send(&h.router, get("/healthz")).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.json(), json!({ "ok": true }));
    assert_eq!(health.headers["x-frame-options"], "DENY");
    assert!(health.headers["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));

    let index = send(&h.router, get("/")).await;
    assert_eq!(index.status, StatusCode::OK);
    assert!(index.headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    let js = send(&h.router, get("/assets/web.js")).await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/javascript"));

    assert_eq!(send(&h.router, get("/assets/missing.js")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/nothing")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/assets/..%2F..%2Fsecret.txt")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/assets/%2E%2E/%2E%2E/secret.txt")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/assets/..%5C..%5Csecret.txt")).await.status, StatusCode::NOT_FOUND);
    let _ = h.root;
}

#[tokio::test]
async fn anonymous_requests_are_refused() {
    let h = harness("anon");
    for uri in ["/api/projects", "/api/projects/demo/tree", "/api/projects/demo/file?path=src/main.txt"] {
        let r = send(&h.router, get(uri)).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(r.json()["error"], "Sign in.");
    }
    assert_eq!(send(&h.router, post("/api/auth/logout", json!({}))).await.status, StatusCode::UNAUTHORIZED);
    let state = send(&h.router, get("/api/auth/state")).await.json();
    assert_eq!(state["setupRequired"], true);
    assert_eq!(state["authenticated"], false);
}

#[tokio::test]
async fn changes_must_come_from_the_page() {
    let h = harness("origin");
    let body = json!({ "username": "admin", "password": PASSWORD });
    assert_eq!(send(&h.router, post("/api/auth/login", body.clone()).foreign()).await.status, StatusCode::FORBIDDEN);
    // Right origin but without the header a cross-site form cannot send.
    let request = Request::builder().method(Method::POST).uri("/api/auth/login").header(header::HOST, "localhost:8765").header(header::ORIGIN, "http://localhost:8765").header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap();
    assert_eq!(h.router.clone().oneshot(request).await.unwrap().status(), StatusCode::FORBIDDEN);
    // Another port is another origin.
    let request = Request::builder().method(Method::POST).uri("/api/auth/login").header(header::HOST, "localhost:8765").header(header::ORIGIN, "http://localhost:3000").header("x-arzeno", "1").header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap();
    assert_eq!(h.router.clone().oneshot(request).await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn first_run_setup_and_signed_in_api() {
    let h = harness("flow");
    let wrong = send(&h.router, post("/api/auth/first-run", json!({ "password": "NOPE-NOPE" }))).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    // Setup without the one-time password's cookie is refused.
    assert_eq!(send(&h.router, post("/api/auth/setup", json!({ "username": "admin", "password": PASSWORD }))).await.status, StatusCode::UNAUTHORIZED);
    // Login before the account exists.
    assert_eq!(send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": PASSWORD }))).await.status, StatusCode::CONFLICT);

    let jar = sign_in(&h).await;
    assert!(jar.contains("arzeno_at=") && jar.contains("arzeno_rt="), "{jar}");
    let state = send(&h.router, get("/api/auth/state").cookie(&jar)).await.json();
    assert_eq!((state["setupRequired"].clone(), state["authenticated"].clone(), state["username"].clone()), (json!(false), json!(true), json!("admin")));
    // The account exists now: the one-time password is gone.
    assert_eq!(send(&h.router, post("/api/auth/first-run", json!({ "password": h.otp }))).await.status, StatusCode::CONFLICT);

    let projects = send(&h.router, get("/api/projects").cookie(&jar)).await;
    assert_eq!(projects.status, StatusCode::OK);
    assert_eq!(projects.json()["projects"][0]["name"], "demo");

    let tree = send(&h.router, get("/api/projects/demo/tree?dir=src").cookie(&jar)).await;
    assert_eq!(tree.status, StatusCode::OK);
    assert_eq!(tree.json()["entries"][0]["path"], "src/main.txt");
    let file = send(&h.router, get("/api/projects/demo/file?path=src/main.txt").cookie(&jar)).await.json();
    assert_eq!(file["kind"], "text");
    assert_eq!(file["content"], "hello\n");

    assert_eq!(send(&h.router, get("/api/projects/nope/tree").cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/api/projects/..%2F/tree").cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    for path in ["../../secret.txt", "..\\..\\secret.txt", "/etc/passwd", "src/../../../secret.txt"] {
        let r = send(&h.router, get(&format!("/api/projects/demo/file?path={}", path.replace('\\', "%5C"))).cookie(&jar)).await;
        assert!(!r.json().to_string().contains("top secret"), "{path} leaked: {:?}", r.json());
    }
}

#[tokio::test]
async fn login_refresh_and_logout() {
    let h = harness("session");
    let jar = sign_in(&h).await;

    let bad = send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": "wrong wrong wrong" }))).await;
    assert_eq!((bad.status, bad.json()["error"].clone()), (StatusCode::UNAUTHORIZED, json!("Wrong user name or password.")));
    let unknown = send(&h.router, post("/api/auth/login", json!({ "username": "nobody", "password": PASSWORD }))).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);

    let login = send(&h.router, post("/api/auth/login", json!({ "username": " ADMIN ", "password": PASSWORD, "remember": true }))).await;
    assert_eq!(login.status, StatusCode::OK);
    let second = login.cookies();
    assert_eq!(send(&h.router, get("/api/projects").cookie(&second)).await.status, StatusCode::OK);

    // Refresh: only the refresh cookie is needed, and it rotates.
    let refresh_cookie: String = second.split("; ").find(|c| c.starts_with("arzeno_rt=")).unwrap().to_string();
    let refreshed = send(&h.router, post("/api/auth/refresh", json!({})).cookie(&refresh_cookie)).await;
    assert_eq!(refreshed.status, StatusCode::OK);
    assert_ne!(refreshed.cookies(), second);
    // Replaying the replaced refresh token fails and ends that session.
    let replay = send(&h.router, post("/api/auth/refresh", json!({})).cookie(&refresh_cookie)).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&h.router, get("/api/projects").cookie(&refreshed.cookies())).await.status, StatusCode::UNAUTHORIZED);

    // Logout ends only that session.
    let out = send(&h.router, post("/api/auth/logout", json!({})).cookie(&jar)).await;
    assert_eq!(out.status, StatusCode::OK);
    assert_eq!(send(&h.router, get("/api/projects").cookie(&jar)).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn password_change_and_sign_out_everywhere() {
    let h = harness("password");
    let jar = sign_in(&h).await;
    let other = send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": PASSWORD }))).await.cookies();

    let refused = send(&h.router, post("/api/auth/password", json!({ "current": "wrong wrong wrong", "next": "another long password" })).cookie(&jar)).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let changed = send(&h.router, post("/api/auth/password", json!({ "current": PASSWORD, "next": "another long password" })).cookie(&jar)).await;
    assert_eq!(changed.status, StatusCode::OK);
    // Every other session ended; this device got a new one.
    assert_eq!(send(&h.router, get("/api/projects").cookie(&other)).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&h.router, get("/api/projects").cookie(&changed.cookies())).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": PASSWORD }))).await.status, StatusCode::UNAUTHORIZED);

    let everywhere = send(&h.router, post("/api/auth/logout-all", json!({})).cookie(&changed.cookies())).await;
    assert_eq!(everywhere.status, StatusCode::OK);
    assert_eq!(send(&h.router, get("/api/projects").cookie(&changed.cookies())).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_is_throttled_after_repeated_failures() {
    let h = harness("throttle");
    let _ = sign_in(&h).await;
    let mut last = StatusCode::OK;
    for _ in 0..6 {
        last = send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": "wrong wrong wrong" }))).await.status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS, "the account is slowed after five failures");
    let blocked = send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": PASSWORD }))).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn sign_ins_sent_together_are_limited_like_the_ones_sent_in_turn() {
    let h = harness("throttle-burst");
    let _ = sign_in(&h).await;
    let wrong = || send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": "wrong wrong wrong" })));
    let replies = futures::future::join_all((0..40).map(|_| wrong())).await;
    let checked = replies.iter().filter(|r| r.status == StatusCode::UNAUTHORIZED).count();
    assert!((1..=5).contains(&checked), "{checked} passwords were checked");
    assert!(replies.iter().all(|r| matches!(r.status, StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS)));
}

#[tokio::test]
async fn a_file_that_is_not_utf8_is_not_saved_from_the_editor() {
    let h = harness("editor-encoding");
    let jar = sign_in(&h).await;
    let file = h.root.join("projects/demo/old.txt");
    let original = b"a long line of plain text, then bun\xe3\n";
    std::fs::write(&file, original).unwrap();
    let read = send(&h.router, get("/api/projects/demo/file?path=old.txt").cookie(&jar)).await.json();
    let saved = send(&h.router, post("/api/projects/demo/file", json!({ "path": "old.txt", "content": read["content"], "etag": read["etag"] })).cookie(&jar)).await;
    assert_eq!(saved.status, StatusCode::BAD_REQUEST);
    assert!(saved.json()["error"].as_str().unwrap().contains("not UTF-8"));
    assert_eq!(std::fs::read(&file).unwrap(), original);
}

#[tokio::test]
async fn bad_bodies_are_refused() {
    let h = harness("bodies");
    let request = Request::builder().method(Method::POST).uri("/api/auth/login").header(header::HOST, "localhost:8765").header(header::ORIGIN, "http://localhost:8765").header("x-arzeno", "1").header(header::CONTENT_TYPE, "text/plain").body(Body::from("x")).unwrap();
    let _ = sign_in(&h).await;
    assert_eq!(h.router.clone().oneshot(request).await.unwrap().status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let request = Request::builder().method(Method::POST).uri("/api/auth/login").header(header::HOST, "localhost:8765").header(header::ORIGIN, "http://localhost:8765").header("x-arzeno", "1").header(header::CONTENT_TYPE, "application/json").body(Body::from("{nope")).unwrap();
    assert_eq!(h.router.clone().oneshot(request).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn projects_are_created_hidden_trusted_and_trashed() {
    let h = harness("projects");
    let jar = sign_in(&h).await;
    let created = send(&h.router, post("/api/projects", json!({ "name": "fresh" })).cookie(&jar)).await;
    assert_eq!((created.status, created.json()["name"].clone()), (StatusCode::OK, json!("fresh")));
    for bad in ["", "../x", ".hidden", "a b", "fresh"] {
        assert_eq!(send(&h.router, post("/api/projects", json!({ "name": bad })).cookie(&jar)).await.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let refused = send(&h.router, post("/api/projects", json!({ "name": "c", "gitUrl": "http://x/y" })).cookie(&jar)).await;
    assert_eq!(refused.json()["error"], "Only https:// repository addresses can be cloned here.");
    let unknown = send(&h.router, post("/api/projects", json!({ "name": "c", "gitUrl": "https://github.com/o/r", "gitUser": "nobody" })).cookie(&jar)).await;
    assert!(unknown.json()["error"].as_str().unwrap().contains("no saved account nobody"));

    let listed = send(&h.router, get("/api/projects").cookie(&jar)).await.json();
    let fresh = listed["projects"].as_array().unwrap().iter().find(|p| p["name"] == "fresh").unwrap().clone();
    assert_eq!((fresh["trusted"].clone(), fresh["hidden"].clone()), (json!(true), json!(false)));

    assert_eq!(send(&h.router, post("/api/projects/fresh/trust", json!({ "trusted": false })).cookie(&jar)).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, post("/api/projects/fresh/visibility", json!({ "hidden": true })).cookie(&jar)).await.status, StatusCode::OK);
    let listed = send(&h.router, get("/api/projects").cookie(&jar)).await.json();
    let fresh = listed["projects"].as_array().unwrap().iter().find(|p| p["name"] == "fresh").unwrap().clone();
    assert_eq!((fresh["trusted"].clone(), fresh["hidden"].clone()), (json!(false), json!(true)));
    assert_eq!(send(&h.router, post("/api/projects/nope/trust", json!({})).cookie(&jar)).await.status, StatusCode::NOT_FOUND);

    assert_eq!(send(&h.router, delete("/api/projects/fresh").cookie(&jar)).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, get("/api/projects/fresh/tree").cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, delete("/api/projects/fresh").cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
    assert!(std::fs::read_dir(h.root.join("projects/.arzeno-trash")).unwrap().next().is_some(), "moved to the trash, not deleted");
    // The trash is not a project.
    let names: Vec<Value> = send(&h.router, get("/api/projects").cookie(&jar)).await.json()["projects"].as_array().unwrap().iter().map(|p| p["name"].clone()).collect();
    assert_eq!(names, vec![json!("demo")]);
}

#[tokio::test]
async fn editor_saves_files_with_etags_and_changes_the_tree() {
    let h = harness("editor");
    let jar = sign_in(&h).await;
    let read = send(&h.router, get("/api/projects/demo/file?path=src/main.txt").cookie(&jar)).await.json();
    let saved = send(&h.router, post("/api/projects/demo/file", json!({ "path": "src/main.txt", "content": "changed\n", "etag": read["etag"] })).cookie(&jar)).await;
    assert_eq!(saved.status, StatusCode::OK, "{:?}", saved.json());
    // The old etag is now a conflict that carries the version on disk.
    let stale = send(&h.router, post("/api/projects/demo/file", json!({ "path": "src/main.txt", "content": "x", "etag": read["etag"] })).cookie(&jar)).await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
    assert_eq!(stale.json()["content"], "changed\n");
    let escape = send(&h.router, post("/api/projects/demo/file", json!({ "path": "../../secret.txt", "content": "x" })).cookie(&jar)).await;
    assert_eq!(escape.status, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read_to_string(h.root.join("secret.txt")).unwrap(), "top secret");

    let fs_call = |body: Value| post("/api/projects/demo/fs", body).cookie(&jar);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "mkdir", "path": "docs" }))).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "create-file", "path": "docs/a.md" }))).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "create-file", "path": "docs/a.md" }))).await.status, StatusCode::CONFLICT);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "rename", "path": "docs/a.md", "to": "docs/b.md" }))).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "delete", "path": "docs/b.md" }))).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, fs_call(json!({ "op": "explode", "path": "docs" }))).await.status, StatusCode::BAD_REQUEST);
    let tree = send(&h.router, get("/api/projects/demo/tree?dir=docs").cookie(&jar)).await.json();
    assert_eq!(tree["entries"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn uploads_and_raw_downloads() {
    let h = harness("raw");
    let jar = sign_in(&h).await;
    let up = send(&h.router, upload_bytes("/api/projects/demo/upload?dir=src&name=pic.png", &[137, 80, 78, 71]).cookie(&jar)).await;
    assert_eq!((up.status, up.json()["path"].clone(), up.json()["size"].clone()), (StatusCode::OK, json!("src/pic.png"), json!(4)));
    assert_eq!(send(&h.router, upload_bytes("/api/projects/demo/upload?dir=src&name=pic.png", &[1]).cookie(&jar)).await.status, StatusCode::CONFLICT);
    assert_eq!(send(&h.router, upload_bytes("/api/projects/demo/upload?dir=src&name=pic.png&overwrite=1", &[1, 2]).cookie(&jar)).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, upload_bytes("/api/projects/demo/upload?name=..%2Fx", &[1]).cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(send(&h.router, post("/api/projects/demo/upload?name=a", json!({})).cookie(&jar)).await.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let image = send(&h.router, get("/api/projects/demo/raw?path=src/pic.png").cookie(&jar)).await;
    assert_eq!(image.status, StatusCode::OK);
    assert_eq!(image.body, vec![1, 2]);
    assert_eq!(image.headers[header::CONTENT_TYPE], "image/png");
    assert!(image.headers[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("inline"));
    // Anything but an image downloads under a sandbox policy, so a project file never runs as a page of this origin.
    let text = send(&h.router, get("/api/projects/demo/raw?path=src/main.txt").cookie(&jar)).await;
    assert_eq!(text.headers[header::CONTENT_TYPE], "application/octet-stream");
    assert!(text.headers[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("attachment"));
    assert!(text.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap().starts_with("sandbox"));
    assert_eq!(send(&h.router, get("/api/projects/demo/raw?path=src").cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(send(&h.router, get("/api/projects/demo/raw?path=../../secret.txt").cookie(&jar)).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn git_access_tokens_and_the_git_panel() {
    let h = harness("git");
    let jar = sign_in(&h).await;
    assert_eq!(send(&h.router, get("/api/git-credentials").cookie(&jar)).await.json()["credentials"], json!([]));
    let bad = send(&h.router, post("/api/git-credentials", json!({ "host": "bad host", "token": "t" })).cookie(&jar)).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let saved = send(&h.router, post("/api/git-credentials", json!({ "host": "GitHub.com", "username": "ana", "token": "secret-token" })).cookie(&jar)).await.json();
    assert_eq!(saved["credentials"], json!([{ "host": "github.com", "username": "ana" }]));
    assert!(!saved.to_string().contains("secret-token"), "a token is never returned");
    let removed = send(&h.router, delete("/api/git-credentials/github.com?user=ana").cookie(&jar)).await.json();
    assert_eq!(removed["credentials"], json!([]));

    assert_eq!(send(&h.router, get("/api/projects/demo/git/status").cookie(&jar)).await.json()["repo"], false);
    assert_eq!(send(&h.router, post("/api/projects/demo/git/init", json!({})).cookie(&jar)).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, post("/api/projects/demo/git/commit", json!({ "message": "first" })).cookie(&jar)).await.json()["error"], "Set the Git author name and email first.");
    let identity = send(&h.router, post("/api/projects/demo/git/identity", json!({ "name": "Ana", "email": "ana@example.com" })).cookie(&jar)).await.json();
    assert_eq!(identity["identity"]["email"], "ana@example.com");
    let status = send(&h.router, get("/api/projects/demo/git/status").cookie(&jar)).await.json();
    assert_eq!((status["repo"].clone(), status["files"][0]["path"].clone()), (json!(true), json!("src/main.txt")));
    let commit = send(&h.router, post("/api/projects/demo/git/commit", json!({ "message": "first", "paths": ["src/main.txt"] })).cookie(&jar)).await;
    assert_eq!(commit.status, StatusCode::OK, "{:?}", commit.json());
    let committed = send(&h.router, get("/api/projects/demo/git/committed?path=src/main.txt").cookie(&jar)).await.json();
    assert_eq!(committed["content"], "hello\n");
    assert_eq!(send(&h.router, post("/api/projects/demo/git/suggest", json!({})).cookie(&jar)).await.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(send(&h.router, post("/api/projects/demo/git/explode", json!({})).cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, post("/api/projects/demo/git/commit", json!({ "message": "x", "paths": ["../../secret.txt"] })).cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
}

fn incoming_is_empty(h: &Harness) -> bool {
    let folder = h.root.join("data").join("incoming");
    !folder.exists() || std::fs::read_dir(folder).unwrap().next().is_none()
}

#[tokio::test]
async fn a_project_is_created_from_an_uploaded_archive_and_starts_untrusted() {
    let h = harness("import");
    let jar = sign_in(&h).await;
    let zip = super::archive::tests::make_zip(&[("repo-main/", ""), ("repo-main/README.md", "# Imported"), ("repo-main/src/lib.rs", "pub fn f() {}"), ("../evil.txt", "evil"), ("__MACOSX/._x", "junk")]);
    let created = send(&h.router, upload_bytes("/api/projects/import?name=fromzip", &zip).cookie(&jar)).await;
    assert_eq!((created.status, created.json()["name"].clone(), created.json()["files"].clone()), (StatusCode::OK, json!("fromzip"), json!(2)), "{:?}", created.json());
    let listed = send(&h.router, get("/api/projects").cookie(&jar)).await.json();
    let project = listed["projects"].as_array().unwrap().iter().find(|p| p["name"] == "fromzip").unwrap().clone();
    assert_eq!(project["trusted"], false, "something from outside is untrusted at first");
    let tree = send(&h.router, get("/api/projects/fromzip/tree").cookie(&jar)).await.json();
    let names: Vec<&str> = tree["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["src", "README.md"], "the single top folder was lifted to the project root");
    assert_eq!(send(&h.router, get("/api/projects/fromzip/file?path=README.md").cookie(&jar)).await.json()["content"], "# Imported");
    assert!(!h.root.join("evil.txt").exists() && !h.root.join("projects").join("evil.txt").exists(), "nothing escaped the project");
    assert!(incoming_is_empty(&h), "the uploaded copy is removed");

    // A tar.gz works the same way.
    let tar = super::archive::tests::gzip(&super::archive::tests::make_tar(&[("pkg/a.txt", b'0', "alpha")]));
    let from_tar = send(&h.router, upload_bytes("/api/projects/import?name=fromtar", &tar).cookie(&jar)).await;
    assert_eq!(from_tar.status, StatusCode::OK);
    assert_eq!(std::fs::read_to_string(h.root.join("projects/fromtar/a.txt")).unwrap(), "alpha");
}

#[tokio::test]
async fn a_bad_import_leaves_nothing_behind() {
    let h = harness_with("import-bad", |state| state.max_import_bytes = 300);
    let jar = sign_in(&h).await;
    let zip = super::archive::tests::make_zip(&[("a.txt", "hello")]);
    let refuse = |status: StatusCode, reply: &Reply| assert_eq!(reply.status, status, "{:?}", reply.json());
    refuse(StatusCode::BAD_REQUEST, &send(&h.router, upload_bytes("/api/projects/import?name=../x", &zip).cookie(&jar)).await);
    refuse(StatusCode::BAD_REQUEST, &send(&h.router, upload_bytes("/api/projects/import?name=", &zip).cookie(&jar)).await);
    refuse(StatusCode::BAD_REQUEST, &send(&h.router, upload_bytes("/api/projects/import?name=demo", &zip).cookie(&jar)).await);
    assert_eq!(std::fs::read_to_string(h.root.join("projects/demo/src/main.txt")).unwrap(), "hello\n", "an existing project is not touched");
    refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, &send(&h.router, post("/api/projects/import?name=json", json!({})).cookie(&jar)).await);
    refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, &send(&h.router, upload_bytes("/api/projects/import?name=text", b"this is not an archive").cookie(&jar)).await);
    refuse(StatusCode::BAD_REQUEST, &send(&h.router, upload_bytes("/api/projects/import?name=cut", &zip[..zip.len() / 2]).cookie(&jar)).await);
    // Data that does not compress, so the upload really is larger than the limit.
    let mut seed = 0x2545F491u32;
    let noise: String = (0..4000).map(|_| { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; (b'a' + (seed % 26) as u8) as char }).collect();
    let big = super::archive::tests::make_zip(&[("big.bin", &noise)]);
    refuse(StatusCode::PAYLOAD_TOO_LARGE, &send(&h.router, upload_bytes("/api/projects/import?name=big", &big).cookie(&jar)).await);
    for left in ["json", "text", "cut", "big", "x"] {
        assert!(!h.root.join("projects").join(left).exists(), "{left} was removed");
    }
    assert!(incoming_is_empty(&h));
    assert_eq!(send(&h.router, post("/api/projects/import?name=ok", json!({})).foreign()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(send(&h.router, upload_bytes("/api/projects/import?name=anon", &zip)).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_project_or_a_folder_downloads_as_a_zip() {
    let h = harness("download");
    let jar = sign_in(&h).await;
    std::fs::create_dir_all(h.root.join("projects/demo/node_modules/dep")).unwrap();
    std::fs::write(h.root.join("projects/demo/node_modules/dep/i.js"), "x").unwrap();
    let all = send(&h.router, get("/api/projects/demo/archive").cookie(&jar)).await;
    assert_eq!(all.status, StatusCode::OK);
    assert_eq!(all.headers[header::CONTENT_TYPE], "application/zip");
    assert_eq!(all.headers[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''demo.zip");
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(all.body.clone())).unwrap();
    let names: Vec<String> = (0..zip.len()).map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned()).collect();
    assert_eq!(names, ["demo/src/main.txt"], "dependencies are left out");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut zip.by_index(0).unwrap(), &mut text).unwrap();
    assert_eq!(text, "hello\n");
    let everything = send(&h.router, get("/api/projects/demo/archive?all=1").cookie(&jar)).await;
    assert!(String::from_utf8_lossy(&everything.body).contains("demo/node_modules/dep/i.js"));
    let one = send(&h.router, get("/api/projects/demo/archive?path=src").cookie(&jar)).await;
    assert_eq!(one.headers[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''src.zip");
    assert_eq!(zip::ZipArchive::new(std::io::Cursor::new(one.body)).unwrap().by_index(0).unwrap().name().unwrap(), "src/main.txt");
    assert_eq!(send(&h.router, get("/api/projects/demo/archive?path=nope").cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/api/projects/demo/archive?path=../..").cookie(&jar)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(send(&h.router, get("/api/projects/nope/archive").cookie(&jar)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, get("/api/projects/demo/archive")).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_archive_in_the_project_extracts_beside_itself() {
    let h = harness("extract");
    let jar = sign_in(&h).await;
    let zip = super::archive::tests::make_zip(&[("index.html", "<h1>hi</h1>"), ("css/site.css", "body{}"), ("../escape.txt", "evil")]);
    for (dir, name) in [("", "site.zip"), ("pack", "site.zip")] {
        let up = send(&h.router, upload_bytes(&format!("/api/projects/demo/upload?dir={dir}&name={name}"), &zip).cookie(&jar)).await;
        assert_eq!(up.status, StatusCode::OK, "{:?}", up.json());
    }
    let fs_call = |path: &str| post("/api/projects/demo/fs", json!({ "op": "extract", "path": path })).cookie(&jar);
    let first = send(&h.router, fs_call("site.zip")).await;
    assert_eq!((first.status, first.json()["folder"].clone(), first.json()["files"].clone()), (StatusCode::OK, json!("site"), json!(2)), "{:?}", first.json());
    let second = send(&h.router, fs_call("site.zip")).await;
    assert_eq!(second.json()["folder"], "site-2", "a taken name is not overwritten");
    let nested = send(&h.router, fs_call("pack/site.zip")).await;
    assert_eq!(nested.json()["folder"], "pack/site", "the folder is made beside the archive");
    let project = h.root.join("projects/demo");
    assert_eq!(std::fs::read_to_string(project.join("site/css/site.css")).unwrap(), "body{}");
    assert!(project.join("site-2/index.html").exists() && project.join("pack/site/index.html").exists());
    assert!(!project.join("escape.txt").exists() && !project.parent().unwrap().join("escape.txt").exists());
    assert!(project.join("site.zip").exists(), "the archive itself stays");
    // Not an archive, missing, or outside the project.
    let text = send(&h.router, fs_call("src/main.txt")).await;
    assert_eq!(text.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(!project.join("src/main").exists(), "a failed extraction leaves no folder behind");
    assert_eq!(send(&h.router, fs_call("missing.zip")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&h.router, fs_call("../../secret.txt")).await.status, StatusCode::FORBIDDEN);
    assert!(incoming_is_empty(&h));
}

#[tokio::test]
async fn an_editor_signs_in_with_its_local_token_and_frames_the_page() {
    let h = harness_config("embedded", |c| { c.embedded = true; c.local_token = Some("0123456789abcdef0123456789abcdef".into()); }, |_| {});
    // Without the right token nothing is signed in.
    for bad in ["/local-login", "/local-login?token=nope", "/local-login?token=0123456789abcdef0123456789abcdeX"] {
        assert_eq!(send(&h.router, get(bad)).await.status, StatusCode::UNAUTHORIZED, "{bad}");
    }
    let signed = send(&h.router, get("/local-login?token=0123456789abcdef0123456789abcdef&project=demo")).await;
    assert_eq!((signed.status, signed.headers[header::LOCATION].to_str().unwrap()), (StatusCode::FOUND, "/?project=demo"));
    let cookies: Vec<String> = signed.headers.get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_string()).collect();
    assert_eq!(cookies.len(), 2);
    for cookie in &cookies {
        assert!(cookie.contains("SameSite=None") && cookie.contains("; Secure") && cookie.contains("HttpOnly"), "sent cross-site, but never to scripts: {cookie}");
    }
    let jar = cookies.iter().map(|c| c.split(';').next().unwrap()).collect::<Vec<_>>().join("; ");
    // The cookie opens the API, and the page may be framed by an editor's webview only.
    let api = send(&h.router, get("/api/projects").cookie(&jar)).await;
    assert_eq!(api.status, StatusCode::OK);
    let page = send(&h.router, get("/")).await;
    assert!(page.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("frame-ancestors vscode-webview:") && page.headers.get("x-frame-options").is_none());
    // A project name that is not one is dropped, not echoed into the redirect.
    let odd = send(&h.router, get("/local-login?token=0123456789abcdef0123456789abcdef&project=../x")).await;
    assert_eq!(odd.headers[header::LOCATION], "/");
    // Without a token configured the route does not exist; a normal server is never framable.
    let plain = harness("embedded-off");
    assert_eq!(send(&plain.router, get("/local-login?token=anything")).await.status, StatusCode::NOT_FOUND);
    let page = send(&plain.router, get("/")).await;
    assert!(page.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("frame-ancestors 'none'") && page.headers[header::X_FRAME_OPTIONS] == "DENY");
}

#[tokio::test]
async fn a_server_can_show_one_folder_as_its_only_project() {
    let h = harness_config("fixed", |c| {
        let folder = c.projects_root.parent().unwrap().join("My Workspace (v2)");
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/lib.txt"), "in the workspace").unwrap();
        c.fixed_project = Some(folder);
    }, |_| {});
    let jar = sign_in(&h).await;
    let listed = send(&h.router, get("/api/projects").cookie(&jar)).await.json();
    let names: Vec<Value> = listed["projects"].as_array().unwrap().iter().map(|p| p["name"].clone()).collect();
    assert_eq!(names, vec![json!("My-Workspace--v2-")], "only that folder, under a name the rules allow; the other projects are not offered");
    let read = send(&h.router, get("/api/projects/My-Workspace--v2-/file?path=src/lib.txt").cookie(&jar)).await;
    assert_eq!(read.json()["content"], "in the workspace");
    assert_eq!(send(&h.router, get("/api/projects/demo/tree").cookie(&jar)).await.status, StatusCode::NOT_FOUND, "a sibling folder is out of reach");
    assert_eq!(send(&h.router, get("/api/projects/My-Workspace--v2-/file?path=../demo/src/main.txt").cookie(&jar)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(send(&h.router, post("/api/projects", json!({ "name": "another" })).cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(send(&h.router, delete("/api/projects/My-Workspace--v2-").cookie(&jar)).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_projects_page_searches_deletes_and_opens_conversations() {
    let h = harness("history-routes");
    let jar = sign_in(&h).await;
    // Signed in only.
    assert_eq!(send(&h.router, get("/api/search?q=x")).await.status, StatusCode::UNAUTHORIZED);
    let found = send(&h.router, get("/api/search?q=").cookie(&jar)).await;
    assert_eq!(found.status, StatusCode::OK);
    let body = found.json();
    assert_eq!(body["results"], json!([]));
    let demo = body["projects"].as_array().unwrap().iter().find(|p| p["name"] == "demo").expect("the project is listed").clone();
    let id = demo["workspaceId"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 16);
    // Deleting a history: only a well-formed project id is accepted.
    for bad in ["", "../x", "ABCDEF0123456789", "short"] {
        assert_eq!(send(&h.router, post("/api/history/delete", json!({ "workspaceId": bad })).cookie(&jar)).await.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(send(&h.router, post("/api/history/delete", json!({ "workspaceId": id })).cookie(&jar)).await.status, StatusCode::OK);
    // Opening a conversation: the project must exist.
    assert_eq!(send(&h.router, post("/api/projects/demo/conversation", json!({ "conversationId": "c1" })).cookie(&jar)).await.status, StatusCode::OK);
    assert_eq!(send(&h.router, post("/api/projects/nope/conversation", json!({ "conversationId": "c1" })).cookie(&jar)).await.status, StatusCode::NOT_FOUND);
}

// ===== Open sockets =====

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The harness's router on a real port, for the WebSocket.
async fn listen(h: &Harness) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = h.router.clone();
    tokio::spawn(async move { axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });
    address
}

async fn open_page(address: std::net::SocketAddr, jar: &str) -> Socket {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}/ws?project=demo").into_client_request().unwrap();
    request.headers_mut().insert(header::ORIGIN, format!("http://{address}").parse().unwrap());
    request.headers_mut().insert(header::COOKIE, jar.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    // Answered by the socket's own loop: it is running.
    say(&mut socket, json!({ "ch": "hb" })).await;
    until(&mut socket, |v| v["ch"] == "hb").await;
    socket
}

async fn say(socket: &mut Socket, value: Value) {
    use futures::SinkExt;
    socket.send(tokio_tungstenite::tungstenite::Message::Text(value.to_string().into())).await.unwrap();
}

/// Reads until a message matches (`Ok`) or the server closes the socket (`Err` with the code and reason).
async fn read(socket: &mut Socket, wanted: impl Fn(&Value) -> bool) -> Result<Value, (u16, String)> {
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let work = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(text.as_str()).unwrap();
                    if wanted(&value) {
                        return Ok(value);
                    }
                }
                Some(Ok(Message::Close(Some(frame)))) => return Err((u16::from(frame.code), frame.reason.to_string())),
                Some(Ok(_)) => {}
                other => panic!("the socket ended without a close frame: {other:?}"),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), work).await.expect("no answer from the server")
}

async fn until(socket: &mut Socket, wanted: impl Fn(&Value) -> bool) -> Value {
    read(socket, wanted).await.expect("closed")
}

async fn closed(socket: &mut Socket) -> (u16, String) {
    read(socket, |_| false).await.unwrap_err()
}

async fn log_in(h: &Harness) -> String {
    let reply = send(&h.router, post("/api/auth/login", json!({ "username": "admin", "password": PASSWORD }))).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.cookies()
}

#[tokio::test]
async fn signing_out_and_changing_the_password_close_open_sockets() {
    let h = harness("ws-close");
    let first = sign_in(&h).await;
    let second = log_in(&h).await;
    let address = listen(&h).await;
    let (mut one, mut two) = (open_page(address, &first).await, open_page(address, &second).await);

    assert_eq!(send(&h.router, post("/api/auth/logout", json!({})).cookie(&first)).await.status, StatusCode::OK);
    assert_eq!(closed(&mut one).await, (4401, "Signed out".to_string()));
    // The other session's page stays.
    say(&mut two, json!({ "ch": "hb" })).await;
    until(&mut two, |v| v["ch"] == "hb").await;

    let changed = send(&h.router, post("/api/auth/password", json!({ "current": PASSWORD, "next": "another long passphrase here" })).cookie(&second)).await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.json());
    assert_eq!(closed(&mut two).await, (4401, "Password changed".to_string()));

    let mut three = open_page(address, &changed.cookies()).await;
    assert_eq!(send(&h.router, post("/api/auth/logout-all", json!({})).cookie(&changed.cookies())).await.status, StatusCode::OK);
    assert_eq!(closed(&mut three).await, (4401, "Signed out everywhere".to_string()));
}

/// The saved conversations in `state.json`.
fn saved_history(h: &Harness) -> bool {
    std::fs::read_to_string(h.root.join("data").join("state.json")).unwrap_or_default().contains("arzeno.conversations.")
}

#[tokio::test]
async fn a_deleted_history_is_not_saved_again_by_open_pages() {
    let h = harness("ws-history");
    let jar = sign_in(&h).await;
    let address = listen(&h).await;
    let mut page = open_page(address, &jar).await;
    say(&mut page, json!({ "ch": "chat", "msg": { "type": "new-conversation" } })).await;
    until(&mut page, |v| v["msg"]["type"] == "conversation-list").await;
    assert!(saved_history(&h));

    let found = send(&h.router, get("/api/search").cookie(&jar)).await.json();
    let id = found["projects"][0]["workspaceId"].as_str().unwrap().to_string();
    assert_eq!(send(&h.router, post("/api/history/delete", json!({ "workspaceId": id })).cookie(&jar)).await.status, StatusCode::OK);
    let navigate = until(&mut page, |v| v["msg"]["type"] == "navigate").await;
    assert_eq!(navigate, json!({ "ch": "srv", "msg": { "type": "navigate", "project": "demo" } }));

    say(&mut page, json!({ "ch": "chat", "msg": { "type": "new-conversation" } })).await;
    say(&mut page, json!({ "ch": "hb" })).await;
    until(&mut page, |v| v["ch"] == "hb").await;
    assert!(!saved_history(&h));

    // A trashed project sends its pages home.
    let mut page = open_page(address, &jar).await;
    assert_eq!(send(&h.router, delete("/api/projects/demo").cookie(&jar)).await.status, StatusCode::OK);
    let navigate = until(&mut page, |v| v["msg"]["type"] == "navigate").await;
    assert_eq!(navigate, json!({ "ch": "srv", "msg": { "type": "navigate" } }));
}

#[tokio::test]
async fn git_hooks_do_not_see_the_server_settings() {
    std::env::set_var("ARZENO_GIT_ENV_PROBE", "secret");
    let root = std::env::temp_dir().join(format!("arzeno-git-env-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let git = super::git::GitService::new(root.join("home")).with_temp(root.join("tmp"));
    // A shell alias runs with the environment a hook would get.
    let shown = git.run(&root, &["-c", "alias.showenv=!env", "showenv"], std::time::Duration::from_secs(60)).await.unwrap();
    assert_eq!(shown.code, Some(0), "{}", shown.stderr);
    assert!(shown.stdout.contains("GIT_TERMINAL_PROMPT=0"), "{}", shown.stdout);
    assert!(!shown.stdout.contains("ARZENO_"), "{}", shown.stdout);
    let _ = std::fs::remove_dir_all(&root);
}
