//! Port of `agent/browser/*`: the agent's browser. A Chromium-based browser (Chrome, Edge, Brave, Chromium) in its own
//! window with tabs and its own profile, driven through the DevTools protocol. One session serves the whole process; it
//! starts on first use and reconnects when the window was closed.
//!
//! Left out against the TypeScript version: the animated cursor and frame shown to someone watching, "pick an element"
//! and the live view (they belong to the web page's browser tab, which is not ported yet).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

const MAX_CONSOLE: usize = 300;
const MAX_NETWORK: usize = 400;

// ===== Finding a browser =====

pub fn find_browser() -> Option<(String, PathBuf)> {
    if let Ok(path) = std::env::var("ARZENO_BROWSER") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Some((path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "browser".into()), path));
        }
    }
    let env = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let mut candidates: Vec<(&str, PathBuf)> = Vec::new();
    if cfg!(windows) {
        for root in [env("ProgramFiles"), env("ProgramFiles(x86)"), env("LOCALAPPDATA")].into_iter().flatten() {
            candidates.push(("Chrome", root.join("Google/Chrome/Application/chrome.exe")));
            candidates.push(("Edge", root.join("Microsoft/Edge/Application/msedge.exe")));
            candidates.push(("Brave", root.join("BraveSoftware/Brave-Browser/Application/brave.exe")));
            candidates.push(("Chromium", root.join("Chromium/Application/chrome.exe")));
        }
    } else if cfg!(target_os = "macos") {
        for root in ["/Applications".to_string(), format!("{}/Applications", std::env::var("HOME").unwrap_or_default())] {
            for (name, app, binary) in [("Chrome", "Google Chrome", "Google Chrome"), ("Edge", "Microsoft Edge", "Microsoft Edge"), ("Brave", "Brave Browser", "Brave Browser"), ("Chromium", "Chromium", "Chromium")] {
                candidates.push((name, PathBuf::from(format!("{root}/{app}.app/Contents/MacOS/{binary}"))));
            }
        }
    } else {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        dirs.extend(["/usr/bin", "/snap/bin", "/usr/local/bin"].iter().map(PathBuf::from));
        for (name, binary) in [("Chrome", "google-chrome"), ("Chrome", "google-chrome-stable"), ("Chromium", "chromium"), ("Chromium", "chromium-browser"), ("Edge", "microsoft-edge"), ("Edge", "microsoft-edge-stable"), ("Brave", "brave-browser")] {
            for dir in &dirs {
                candidates.push((name, dir.join(binary)));
            }
        }
    }
    candidates.into_iter().find(|(_, path)| path.exists()).map(|(name, path)| (name.to_string(), path))
}

// ===== DevTools protocol client =====

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;
type Sink = futures::stream::SplitSink<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, Message>;

/// A reply the event handler wants sent (a dialog to accept), without waiting for its answer.
pub type FollowUp = Option<(String, Value, Option<String>)>;

pub struct Cdp {
    sink: tokio::sync::Mutex<Sink>,
    pending: Pending,
    next: AtomicU64,
    pub closed: Arc<AtomicBool>,
}

impl Cdp {
    async fn connect(url: &str, on_event: impl Fn(&str, &Value, Option<&str>) -> FollowUp + Send + Sync + 'static, on_close: impl Fn() + Send + Sync + 'static) -> Result<Arc<Cdp>, String> {
        // A screenshot is several megabytes of base64.
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(256 << 20)).max_frame_size(Some(256 << 20));
        let (socket, _) = tokio::time::timeout(Duration::from_secs(8), tokio_tungstenite::connect_async_with_config(url, Some(config), false))
            .await
            .map_err(|_| "Timed out connecting to the browser.".to_string())?
            .map_err(|e| format!("Could not connect to the browser: {e}"))?;
        let (sink, mut stream) = socket.split();
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let cdp = Arc::new(Cdp { sink: tokio::sync::Mutex::new(sink), pending: pending.clone(), next: AtomicU64::new(1), closed: closed.clone() });
        let weak = Arc::downgrade(&cdp);
        tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                let Message::Text(text) = message else { continue };
                let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                if let Some(id) = value["id"].as_u64() {
                    let outcome = match value.get("error") {
                        Some(error) => Err(error["message"].as_str().unwrap_or("failed").to_string()),
                        None => Ok(value["result"].clone()),
                    };
                    if let Some(waiting) = pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                        let _ = waiting.send(outcome);
                    }
                } else if let Some(method) = value["method"].as_str() {
                    if let Some((command, params, session)) = on_event(method, &value["params"], value["sessionId"].as_str()) {
                        if let Some(cdp) = weak.upgrade() {
                            tokio::spawn(async move {
                                let _ = cdp.send(&command, params, session.as_deref(), Duration::from_secs(10)).await;
                            });
                        }
                    }
                }
            }
            closed.store(true, Ordering::SeqCst);
            for (_, waiting) in pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
                let _ = waiting.send(Err("The browser was closed.".into()));
            }
            on_close();
        });
        Ok(cdp)
    }

    pub async fn send(&self, method: &str, params: Value, session: Option<&str>, timeout: Duration) -> Result<Value, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("The browser connection is closed.".into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        if let Err(error) = self.sink.lock().await.send(Message::Text(message.to_string().into())).await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(format!("The browser connection broke: {error}"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result.map_err(|e| format!("{method}: {e}")),
            Ok(Err(_)) => Err("The browser was closed.".into()),
            Err(_) => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(format!("{method} timed out after {}s.", timeout.as_secs()))
            }
        }
    }

    async fn close(&self) {
        let _ = self.sink.lock().await.close().await;
    }
}

// ===== The session =====

#[derive(Debug, Clone)]
struct ConsoleEntry {
    level: String,
    text: String,
    source: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct NetworkEntry {
    id: String,
    method: String,
    url: String,
    kind: String,
    status: Option<u64>,
    failed: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Tab {
    target_id: String,
    url: String,
    title: String,
    session_id: Option<String>,
    console: Vec<ConsoleEntry>,
    network: Vec<NetworkEntry>,
    loading: bool,
    /// Image pixels per CSS pixel of the last screenshot of the visible page: maps coordinates read off it.
    shot_scale: Option<f64>,
}

#[derive(Default)]
struct State {
    tabs: Vec<Tab>,
    active: Option<String>,
}

#[derive(Clone)]
pub struct BrowserOptions {
    pub profile_dir: PathBuf,
    pub headless: bool,
    /// The environment the browser starts with (the agent's, not the server's).
    pub env: Vec<(String, String)>,
    pub extra_args: Vec<String>,
}

impl BrowserOptions {
    pub fn from_environment(env: Vec<(String, String)>) -> Self {
        // The browser is the agent's: its profile lives in the agent's home (the server may be another user).
        let home = env.iter().find(|(k, _)| k == "HOME" || k == "USERPROFILE").map(|(_, v)| v.clone()).or_else(|| std::env::var("HOME").ok()).or_else(|| std::env::var("USERPROFILE").ok()).unwrap_or_default();
        Self {
            profile_dir: std::env::var("ARZENO_BROWSER_PROFILE").map(PathBuf::from).unwrap_or_else(|_| Path::new(&home).join(".arzeno").join("browser-profile")),
            headless: std::env::var("ARZENO_BROWSER_HEADLESS").map(|v| !v.is_empty() && v != "0").unwrap_or(false),
            env,
            extra_args: std::env::var("ARZENO_BROWSER_ARGS").map(|a| a.split_whitespace().map(str::to_string).collect()).unwrap_or_default(),
        }
    }
}

pub struct BrowserSession {
    options: BrowserOptions,
    state: Arc<Mutex<State>>,
    connection: tokio::sync::Mutex<Option<Arc<Cdp>>>,
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    /// Screencast frames of the live view: (CDP session id, the event's params).
    frames: tokio::sync::broadcast::Sender<(String, Value)>,
    /// What the element picker sends back when the user clicks: (CDP session id, the JSON text), or a cancel.
    picks: tokio::sync::broadcast::Sender<(String, String)>,
}

fn scripts() -> &'static HashMap<String, String> {
    static SCRIPTS: OnceLock<HashMap<String, String>> = OnceLock::new();
    SCRIPTS.get_or_init(|| serde_json::from_str(include_str!("browser_scripts.json")).expect("browser_scripts.json is valid"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Target {
    pub reference: Option<u64>,
    pub selector: Option<String>,
    pub text: Option<String>,
}

impl Target {
    fn json(&self) -> String {
        let mut value = serde_json::Map::new();
        if let Some(r) = self.reference {
            value.insert("ref".into(), json!(r));
        }
        if let Some(s) = &self.selector {
            value.insert("selector".into(), json!(s));
        }
        if let Some(t) = &self.text {
            value.insert("text".into(), json!(t));
        }
        Value::Object(value).to_string()
    }

    fn describe(&self) -> String {
        match (self.reference, &self.selector, &self.text) {
            (Some(r), _, _) => format!("ref {r}"),
            (_, Some(s), _) => format!("selector {s}"),
            (_, _, Some(t)) => format!("text \"{t}\""),
            _ => "the element".into(),
        }
    }
}

fn script(name: &str, target: Option<&Target>, replacements: &[(&str, String)]) -> String {
    let mut text = scripts()[name].clone();
    if let Some(target) = target {
        text = text.replace("{\"selector\":\"__TARGET__\"}", &target.json());
    }
    for (from, to) in replacements {
        text = text.replace(from, to);
    }
    text
}

/// The glowing frame and the animations can be turned off with ARZENO_BROWSER_NO_FX=1.
fn effects_on() -> bool {
    std::env::var("ARZENO_BROWSER_NO_FX").map(|v| v.is_empty() || v == "0").unwrap_or(true)
}

/// "Click", "Double-click" or "Right-click", for the caption of the animation.
fn click_word(double: bool, button: &str) -> &'static str {
    if double { "Double-click" } else if button == "right" { "Right-click" } else { "Click" }
}

fn shorten(text: &str, max: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() > max { format!("{}…", clean.chars().take(max - 1).collect::<String>()) } else { clean }
}

pub fn normalize_url(url: &str) -> String {
    let trimmed = url.trim();
    let lower = trimmed.to_lowercase();
    if ["http:", "https:", "file:", "about:", "data:", "chrome:", "edge:"].iter().any(|p| lower.starts_with(p)) {
        return trimmed.to_string();
    }
    let local = ["localhost", "127.0.0.1", "[::1]"].iter().any(|h| lower.strip_prefix(h).map(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with(':')).unwrap_or(false));
    if local { format!("http://{trimmed}") } else { format!("https://{trimmed}") }
}

fn key_definition(name: &str) -> Option<(&'static str, &'static str, u32, Option<&'static str>)> {
    Some(match name.to_lowercase().as_str() {
        "enter" => ("Enter", "Enter", 13, Some("\r")),
        "tab" => ("Tab", "Tab", 9, None),
        "escape" | "esc" => ("Escape", "Escape", 27, None),
        "backspace" => ("Backspace", "Backspace", 8, None),
        "delete" => ("Delete", "Delete", 46, None),
        "arrowup" => ("ArrowUp", "ArrowUp", 38, None),
        "arrowdown" => ("ArrowDown", "ArrowDown", 40, None),
        "arrowleft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "arrowright" => ("ArrowRight", "ArrowRight", 39, None),
        "pageup" => ("PageUp", "PageUp", 33, None),
        "pagedown" => ("PageDown", "PageDown", 34, None),
        "home" => ("Home", "Home", 36, None),
        "end" => ("End", "End", 35, None),
        "space" => (" ", "Space", 32, Some(" ")),
        _ => return None,
    })
}

type Located = Value;

impl BrowserSession {
    pub fn new(options: BrowserOptions) -> Arc<Self> {
        Arc::new(Self { options, state: Arc::default(), connection: tokio::sync::Mutex::new(None), child: tokio::sync::Mutex::new(None), frames: tokio::sync::broadcast::channel(8).0, picks: tokio::sync::broadcast::channel(4).0 })
    }

    /// Host of the active tab, for approval scopes ("clicks on example.com").
    pub fn active_host(&self) -> String {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active.as_ref().and_then(|id| state.tabs.iter().find(|t| &t.target_id == id)).and_then(|t| reqwest::Url::parse(&t.url).ok()).and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
    }

    // ----- Picking an element in the page -----

    /// URL of the tab the agent and the picker use (starts the browser when it is not running).
    pub async fn active_url(&self) -> Result<String, String> {
        let (_, target, _) = self.active().await?;
        Ok(self.with_tab(&target, |t| t.url.clone()).unwrap_or_default())
    }

    /// Opens the browser (starting it when needed), optionally on an address, and brings it to the front.
    pub async fn show(&self, url: Option<&str>) -> Result<String, String> {
        if let Some(url) = url.map(str::trim).filter(|u| !u.is_empty()) {
            self.navigate(&normalize_url(url)).await?;
        }
        let (connection, target, session) = self.active().await?;
        let _ = connection.send("Page.bringToFront", json!({}), Some(&session), Duration::from_secs(10)).await;
        Ok(self.with_tab(&target, |t| t.url.clone()).unwrap_or_default())
    }

    /// The user points at an element in the browser: the description of it (selector, text, HTML, styles, a screenshot),
    /// or None when they press Escape, cancel, or wait too long.
    pub async fn pick_element(&self, cancel: &tokio_util::sync::CancellationToken, timeout: Duration) -> Result<Option<Value>, String> {
        let (connection, active_target, session) = self.active().await?;
        let _ = connection.send("Page.bringToFront", json!({}), Some(&session), Duration::from_secs(10)).await;
        // Every open tab gets the picker, so the user can pick in whichever tab they are looking at.
        let targets: Vec<(String, String)> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.tabs.iter().filter(|t| t.target_id == active_target || !regex::Regex::new(r"(?i)^(chrome|edge|about|devtools):").unwrap().is_match(&t.url)).map(|t| (t.target_id.clone(), t.url.clone())).collect()
        };
        let mut sessions = Vec::new();
        for (target, _) in &targets {
            if let Ok(tab_session) = self.session(&connection, target).await {
                sessions.push(tab_session);
            }
        }
        let mut picks = self.picks.subscribe();
        for tab_session in &sessions {
            let _ = connection.send("Runtime.evaluate", json!({ "expression": scripts()["picker"] }), Some(tab_session), Duration::from_secs(10)).await;
        }
        let outcome = tokio::select! {
            picked = picks.recv() => picked.ok(),
            _ = cancel.cancelled() => None,
            _ = tokio::time::sleep(timeout) => None,
        };
        for tab_session in &sessions {
            let _ = connection.send("Runtime.evaluate", json!({ "expression": scripts()["stop_picker"] }), Some(tab_session), Duration::from_secs(10)).await;
        }
        let Some((from_session, payload)) = outcome else { return Ok(None) };
        let mut picked: Value = serde_json::from_str(&payload).map_err(|e| e.to_string())?;
        if picked["cancelled"] == json!(true) {
            return Ok(None);
        }
        // The tab the user clicked in becomes the active one.
        let clicked = self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.iter().find(|t| t.session_id.as_deref() == Some(from_session.as_str())).map(|t| t.target_id.clone());
        if let Some(target) = clicked {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).active = Some(target);
        }
        if let Some(selector) = picked["selector"].as_str().map(str::to_string) {
            // The element may have gone; the description is still useful.
            if let Ok((data_url, _)) = self.screenshot(false, Some(&Target { selector: Some(selector), ..Default::default() }), false, None).await {
                picked["screenshot"] = json!(data_url);
            }
        }
        Ok(Some(picked))
    }

    // ----- The live view (the page's Browser tab) -----

    pub fn subscribe_frames(&self) -> tokio::sync::broadcast::Receiver<(String, Value)> {
        self.frames.subscribe()
    }

    /// Whether a browser is running, and its tabs: `{ id, title, url, active }`. Starts nothing.
    pub fn view_state(&self) -> (bool, Vec<Value>) {
        let open = self.connection.try_lock().map(|c| c.as_ref().map(|c| !c.closed.load(Ordering::SeqCst)).unwrap_or(false)).unwrap_or(true);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let tabs = state.tabs.iter().map(|t| json!({ "id": t.target_id, "title": t.title, "url": t.url, "active": state.active.as_deref() == Some(t.target_id.as_str()) })).collect();
        (open, tabs)
    }

    /// The active tab: connection, target id and CDP session id (starts the browser when it is not running).
    pub async fn live_target(&self) -> Result<(Arc<Cdp>, String, String), String> {
        self.active().await
    }

    /// Makes a tab of the browser the active one.
    pub async fn focus_tab(&self, target_id: &str) -> Result<(), String> {
        if self.with_tab(target_id, |_| ()).is_none() {
            return Err("That tab no longer exists.".into());
        }
        self.activate(target_id).await
    }

    /// Opens an address (a typed one is completed like in the agent's `open`), in the active tab or a new one.
    pub async fn go_to(&self, url: &str, new_tab: bool) -> Result<(), String> {
        self.open(url, new_tab).await.map(|_| ())
    }

    // ----- Connecting -----

    async fn endpoint_from_port_file(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.options.profile_dir.join("DevToolsActivePort")).ok()?;
        let mut lines = text.lines();
        let (port, path) = (lines.next()?.trim().to_string(), lines.next()?.trim().to_string());
        // The file outlives the browser: make sure something is listening before using it.
        reqwest::Client::new().get(format!("http://127.0.0.1:{port}/json/version")).timeout(Duration::from_millis(1500)).send().await.ok()?.error_for_status().ok()?;
        Some(format!("ws://127.0.0.1:{port}{path}"))
    }

    async fn connect(&self) -> Result<Arc<Cdp>, String> {
        let mut slot = self.connection.lock().await;
        if let Some(existing) = slot.as_ref().filter(|c| !c.closed.load(Ordering::SeqCst)) {
            return Ok(existing.clone());
        }
        std::fs::create_dir_all(&self.options.profile_dir).map_err(|e| format!("Could not create the browser profile: {e}"))?;
        // The server may be root while the browser runs as the agent's user: the profile must be the browser's to write.
        crate::identity::claim_tree(&self.options.profile_dir);
        // A window from an earlier run may still be open: its DevToolsActivePort file still points at it.
        let mut url = self.endpoint_from_port_file().await;
        if url.is_none() {
            let (name, executable) = find_browser().ok_or("No Chrome, Edge, Brave or Chromium was found. Install one, or set ARZENO_BROWSER to the browser executable.")?;
            let _ = std::fs::remove_file(self.options.profile_dir.join("DevToolsActivePort"));
            let mut command = tokio::process::Command::new(&executable);
            command.args(["--remote-debugging-port=0", &format!("--user-data-dir={}", self.options.profile_dir.display()), "--no-first-run", "--no-default-browser-check", "--disable-features=Translate", "--window-size=1280,900"]);
            if self.options.headless {
                command.arg("--headless=new");
            }
            command.args(&self.options.extra_args).args(["--new-window", "about:blank"]);
            command.env_clear().envs(self.options.env.iter().cloned()).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            crate::identity::apply_tokio(&mut command);
            let child = command.spawn().map_err(|e| format!("Could not start {name}: {e}"))?;
            *self.child.lock().await = Some(child);
            let deadline = Instant::now() + Duration::from_secs(20);
            while url.is_none() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                url = self.endpoint_from_port_file().await;
            }
            if url.is_none() {
                return Err(format!("{name} started but did not open its DevTools port."));
            }
        }
        let (state, state_for_close) = (self.state.clone(), self.state.clone());
        let frames = self.frames.clone();
        let picks = self.picks.clone();
        let connection = Cdp::connect(
            &url.unwrap(),
            move |method, params, session| {
                if method == "Runtime.bindingCalled" && params["name"] == "__arzenoPick" {
                    let _ = picks.send((session.unwrap_or_default().to_string(), params["payload"].as_str().unwrap_or("").to_string()));
                    return None;
                }
                if method == "Page.screencastFrame" {
                    let _ = frames.send((session.unwrap_or_default().to_string(), params.clone()));
                    return None;
                }
                on_event(&state, method, params, session)
            },
            move || {
                let mut state = state_for_close.lock().unwrap_or_else(|e| e.into_inner());
                state.tabs.clear();
                state.active = None;
            },
        )
        .await?;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.tabs.clear();
            state.active = None;
        }
        connection.send("Target.setDiscoverTargets", json!({ "discover": true }), None, Duration::from_secs(30)).await?;
        let targets = connection.send("Target.getTargets", json!({}), None, Duration::from_secs(30)).await?;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for info in targets["targetInfos"].as_array().into_iter().flatten().filter(|i| i["type"] == "page") {
                let id = info["targetId"].as_str().unwrap_or("").to_string();
                if !state.tabs.iter().any(|t| t.target_id == id) {
                    state.tabs.push(Tab { target_id: id, url: info["url"].as_str().unwrap_or("").into(), title: info["title"].as_str().unwrap_or("").into(), ..Default::default() });
                }
            }
        }
        *slot = Some(connection.clone());
        drop(slot);
        let last = self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.last().map(|t| t.target_id.clone());
        match last {
            Some(id) => self.activate(&id).await?,
            None => {
                self.create_tab().await?;
            }
        }
        Ok(connection)
    }

    /// Attaches to a tab once (console, network and page events start being recorded from then on).
    async fn session(&self, connection: &Cdp, target_id: &str) -> Result<String, String> {
        let existing = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let tab = state.tabs.iter().find(|t| t.target_id == target_id).ok_or("That tab no longer exists.")?;
            tab.session_id.clone()
        };
        if let Some(session) = existing {
            return Ok(session);
        }
        let attached = connection.send("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None, Duration::from_secs(30)).await?;
        let session = attached["sessionId"].as_str().ok_or("The browser did not attach to the tab.")?.to_string();
        if let Some(tab) = self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.iter_mut().find(|t| t.target_id == target_id) {
            tab.session_id = Some(session.clone());
        }
        for method in ["Page.enable", "Runtime.enable", "Network.enable", "Log.enable"] {
            let _ = connection.send(method, json!({}), Some(&session), Duration::from_secs(30)).await;
        }
        let _ = connection.send("Runtime.addBinding", json!({ "name": "__arzenoPick" }), Some(&session), Duration::from_secs(30)).await;
        if effects_on() {
            // The "Arzeno controls this tab" frame: on the current page now, and on every page this tab loads later.
            let _ = connection.send("Page.addScriptToEvaluateOnNewDocument", json!({ "source": scripts()["frame_boot"] }), Some(&session), Duration::from_secs(30)).await;
            let _ = connection.send("Runtime.evaluate", json!({ "expression": scripts()["frame"] }), Some(&session), Duration::from_secs(30)).await;
        }
        Ok(session)
    }

    async fn active(&self) -> Result<(Arc<Cdp>, String, String), String> {
        let connection = self.connect().await?;
        let current = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active.clone().filter(|id| state.tabs.iter().any(|t| &t.target_id == id)).or_else(|| state.tabs.last().map(|t| t.target_id.clone()))
        };
        let target = match current {
            Some(id) => id,
            None => self.create_tab().await?,
        };
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active = Some(target.clone());
        let session = self.session(&connection, &target).await?;
        Ok((connection, target, session))
    }

    async fn activate(&self, target_id: &str) -> Result<(), String> {
        let connection = self.connection.lock().await.clone().ok_or("The browser is not connected.")?;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active = Some(target_id.to_string());
        let _ = connection.send("Target.activateTarget", json!({ "targetId": target_id }), None, Duration::from_secs(30)).await;
        self.session(&connection, target_id).await.map(|_| ())
    }

    async fn new_tab(&self, url: &str) -> Result<String, String> {
        let id = self.create_tab().await?;
        if url != "about:blank" && !url.is_empty() {
            self.navigate(url).await?;
        }
        Ok(id)
    }

    /// A blank tab, made active.
    async fn create_tab(&self) -> Result<String, String> {
        let connection = self.connection.lock().await.clone().ok_or("The browser is not connected.")?;
        let created = connection.send("Target.createTarget", json!({ "url": "about:blank" }), None, Duration::from_secs(30)).await?;
        let id = created["targetId"].as_str().ok_or("The browser did not create a tab.")?.to_string();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.tabs.iter().any(|t| t.target_id == id) {
                state.tabs.push(Tab { target_id: id.clone(), url: "about:blank".into(), ..Default::default() });
            }
        }
        self.activate(&id).await?;
        Ok(id)
    }

    fn with_tab<R>(&self, target_id: &str, f: impl FnOnce(&mut Tab) -> R) -> Option<R> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.iter_mut().find(|t| t.target_id == target_id).map(f)
    }

    // ----- What the user watching sees -----

    /// Animates an action in the page (cursor, click pulse, frame, caption), then gives the cursor a moment to arrive
    /// before the real input event. Never fails the action.
    async fn fx(&self, effect: Value, settle_ms: u64) {
        if !effects_on() {
            return;
        }
        let source = scripts()["fx"].replace("__EFFECT__", &effect.to_string());
        let _ = self.evaluate(&source, false, false).await;
        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }
    }

    // ----- Page access -----

    async fn evaluate(&self, expression: &str, await_promise: bool, repl: bool) -> Result<Value, String> {
        let (connection, _, session) = self.active().await?;
        let mut params = json!({ "expression": expression, "returnByValue": true, "awaitPromise": await_promise, "userGesture": true });
        if repl {
            params["replMode"] = json!(true);
        }
        let response = connection.send("Runtime.evaluate", params, Some(&session), Duration::from_secs(60)).await?;
        if let Some(details) = response.get("exceptionDetails") {
            return Err(details["exception"]["description"].as_str().or_else(|| details["text"].as_str()).unwrap_or("The script threw an error.").to_string());
        }
        Ok(response["result"]["value"].clone())
    }

    /// Runs an action and waits for the page load it causes (if any), at most `timeout`.
    async fn wait_for_load<F: std::future::Future<Output = Result<Value, String>>>(&self, action: F, timeout: Duration) -> Result<Value, String> {
        let (_, target, _) = self.active().await?;
        self.with_tab(&target, |t| t.loading = false);
        let result = action.await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let deadline = Instant::now() + timeout;
        while self.with_tab(&target, |t| t.loading).unwrap_or(false) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok(result)
    }

    async fn navigate(&self, url: &str) -> Result<(), String> {
        let (connection, target, session) = self.active().await?;
        self.with_tab(&target, |t| {
            t.console.clear();
            t.network.clear();
        });
        let result = self.wait_for_load(connection.send("Page.navigate", json!({ "url": url }), Some(&session), Duration::from_secs(30)), Duration::from_secs(20)).await?;
        match result["errorText"].as_str() {
            Some(error) => Err(format!("Could not open {url}: {error}")),
            None => Ok(()),
        }
    }

    async fn locate(&self, target: &Target) -> Result<Located, String> {
        let point = self.evaluate(&script("locate", Some(target), &[]), false, false).await?;
        if point["found"] != json!(true) {
            return Err(format!("No element matches {}. Take a snapshot to see the current elements and their refs.", target.describe()));
        }
        if point["width"].as_f64() == Some(0.0) && point["height"].as_f64() == Some(0.0) {
            return Err(format!("The element {} is not visible.", target.describe()));
        }
        Ok(point)
    }

    async fn page_summary(&self) -> Result<String, String> {
        let (_, target, _) = self.active().await?;
        let (errors, failed) = self
            .with_tab(&target, |t| (t.console.iter().filter(|c| c.level == "error" || c.level == "exception").count(), t.network.iter().filter(|n| n.failed.is_some() || n.status.unwrap_or(0) >= 400).count()))
            .unwrap_or((0, 0));
        let notes: Vec<String> = [(errors, "console error(s)"), (failed, "failed request(s)")].iter().filter(|(n, _)| *n > 0).map(|(n, label)| format!("{n} {label}")).collect();
        let outline = self.snapshot(6000).await.unwrap_or_else(|e| format!("(Could not read the page: {e})"));
        Ok(format!("{}{outline}", if notes.is_empty() { String::new() } else { format!("Note: {} — see action console / network.\n", notes.join(", ")) }))
    }

    // ----- Actions -----

    pub async fn list_tabs(&self) -> Result<String, String> {
        self.connect().await?;
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.tabs.is_empty() {
            return Ok("(no tabs)".into());
        }
        Ok(state.tabs.iter().enumerate().map(|(i, t)| format!("{} [{}] {} — {}", if state.active.as_ref() == Some(&t.target_id) { "*" } else { " " }, i + 1, if t.title.is_empty() { "(untitled)" } else { &t.title }, t.url)).collect::<Vec<_>>().join("\n"))
    }

    pub async fn open(&self, url: &str, new_tab: bool) -> Result<String, String> {
        let target = normalize_url(url);
        self.connect().await?;
        if new_tab {
            self.new_tab(&target).await?;
        } else {
            self.navigate(&target).await?;
        }
        self.fx(json!({ "kind": "info", "label": format!("Arzeno opened {}", target.trim_start_matches("https://").trim_start_matches("http://")) }), 0).await;
        self.page_summary().await
    }

    pub async fn switch_tab(&self, index: usize) -> Result<String, String> {
        self.connect().await?;
        let id = self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.get(index.wrapping_sub(1)).map(|t| t.target_id.clone());
        let Some(id) = id else { return Err(format!("There is no tab {index}. Tabs:\n{}", self.list_tabs().await?)) };
        self.activate(&id).await?;
        let (connection, _, session) = self.active().await?;
        let _ = connection.send("Page.bringToFront", json!({}), Some(&session), Duration::from_secs(10)).await;
        self.page_summary().await
    }

    pub async fn close_tab(&self, index: Option<usize>) -> Result<String, String> {
        let connection = self.connect().await?;
        let id = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match index {
                Some(i) => state.tabs.get(i.wrapping_sub(1)).map(|t| t.target_id.clone()),
                None => state.active.clone(),
            }
        };
        let Some(id) = id else { return Err(format!("There is no tab {}.", index.unwrap_or(0))) };
        connection.send("Target.closeTarget", json!({ "targetId": id }), None, Duration::from_secs(30)).await?;
        let last = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.tabs.retain(|t| t.target_id != id);
            if state.active.as_ref() == Some(&id) {
                state.active = None;
            }
            state.tabs.last().map(|t| t.target_id.clone())
        };
        if let Some(last) = last.filter(|_| self.state.lock().unwrap_or_else(|e| e.into_inner()).active.is_none()) {
            self.activate(&last).await?;
        }
        Ok(format!("Closed the tab. Tabs now:\n{}", self.list_tabs().await?))
    }

    pub async fn history(&self, direction: &str) -> Result<String, String> {
        let (connection, _, session) = self.active().await?;
        if direction == "reload" {
            self.wait_for_load(connection.send("Page.reload", json!({}), Some(&session), Duration::from_secs(30)), Duration::from_secs(20)).await?;
        } else {
            let history = connection.send("Page.getNavigationHistory", json!({}), Some(&session), Duration::from_secs(30)).await?;
            let index = history["currentIndex"].as_i64().unwrap_or(0) + if direction == "back" { -1 } else { 1 };
            let Some(entry) = usize::try_from(index).ok().and_then(|i| history["entries"].get(i)) else { return Ok(format!("There is no page to go {direction} to.")) };
            self.wait_for_load(connection.send("Page.navigateToHistoryEntry", json!({ "entryId": entry["id"] }), Some(&session), Duration::from_secs(30)), Duration::from_secs(20)).await?;
        }
        self.page_summary().await
    }

    pub async fn snapshot(&self, max_chars: usize) -> Result<String, String> {
        let page = self.evaluate(&script("snapshot", None, &[("__MAX__", max_chars.to_string())]), false, false).await?;
        let (y, height, viewport) = (page["scroll"]["y"].as_i64().unwrap_or(0), page["scroll"]["height"].as_i64().unwrap_or(0), page["scroll"]["viewport"].as_i64().unwrap_or(0));
        let below = height - y - viewport;
        let title = page["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("(untitled)");
        let text = page["text"].as_str().filter(|t| !t.is_empty()).unwrap_or("(no visible text)");
        Ok(format!(
            "Page: {title}\nURL: {}\nScroll: {y}px of {height}px{}\n\n{text}{}\n\nElements marked [N] can be used with click/type/select by ref=N.",
            page["url"].as_str().unwrap_or(""),
            if below > 50 { format!(" ({below}px more below)") } else { String::new() },
            if page["truncated"] == json!(true) { "\n[The outline was cut off; scroll or use evaluate for the rest.]" } else { "" }
        ))
    }

    async fn mouse(&self, kind: &str, x: f64, y: f64, extra: Value) -> Result<Value, String> {
        let (connection, _, session) = self.active().await?;
        let mut params = json!({ "type": kind, "x": x, "y": y });
        if let (Some(base), Some(more)) = (params.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        connection.send("Input.dispatchMouseEvent", params, Some(&session), Duration::from_secs(30)).await
    }

    async fn click_point(&self, x: f64, y: f64, double: bool, button: &str) -> Result<(), String> {
        let (x_ref, y_ref, button) = (x, y, button.to_string());
        let this = self;
        self.wait_for_load(
            async move {
                this.mouse("mouseMoved", x_ref, y_ref, json!({})).await?;
                for count in if double { vec![1, 2] } else { vec![1] } {
                    this.mouse("mousePressed", x_ref, y_ref, json!({ "button": button, "clickCount": count })).await?;
                    this.mouse("mouseReleased", x_ref, y_ref, json!({ "button": button, "clickCount": count })).await?;
                }
                Ok(Value::Null)
            },
            Duration::from_secs(10),
        )
        .await
        .map(|_| ())
    }

    pub async fn click(&self, target: &Target, double: bool, button: &str) -> Result<String, String> {
        let point = self.locate(target).await?;
        let (x, y) = (point["x"].as_f64().unwrap_or(0.0), point["y"].as_f64().unwrap_or(0.0));
        let tag = point["tag"].as_str().unwrap_or("element");
        let label = point["label"].as_str().filter(|l| !l.is_empty()).map(|l| format!(" \"{l}\"")).unwrap_or_default();
        let caption = format!("{} {tag}{}", click_word(double, button), if label.is_empty() { String::new() } else { format!(" {}", shorten(label.trim(), 48)) });
        self.fx(json!({ "kind": "click", "x": x, "y": y, "label": caption }), 320).await;
        self.click_point(x, y, double, button).await?;
        Ok(format!("Clicked {tag}{label}.\n\n{}", self.page_summary().await?))
    }

    async fn to_css(&self, x: f64, y: f64) -> Result<(f64, f64), String> {
        let (_, target, _) = self.active().await?;
        let scale = self.with_tab(&target, |t| t.shot_scale).flatten().unwrap_or(1.0);
        Ok((x / scale, y / scale))
    }

    pub async fn click_at(&self, x: f64, y: f64, double: bool, button: &str) -> Result<String, String> {
        let (cx, cy) = self.to_css(x, y).await?;
        let hit = self
            .evaluate(&format!("(() => {{ const el = document.elementFromPoint({cx}, {cy}); if (!el) return 'nothing'; const label = (el.getAttribute('aria-label') || el.innerText || el.value || '').replace(/\\s+/g, ' ').trim().slice(0, 60); return el.tagName.toLowerCase() + (label ? ' \"' + label + '\"' : ''); }})()"), false, false)
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "an element".into());
        self.fx(json!({ "kind": "click", "x": cx, "y": cy, "label": format!("{} {}", click_word(double, button), shorten(&hit, 48)) }), 320).await;
        self.click_point(cx, cy, double, button).await?;
        Ok(format!("Clicked {hit} at ({}, {}).\n\n{}", x.round(), y.round(), self.page_summary().await?))
    }

    pub async fn hover(&self, target: Option<&Target>, x: f64, y: f64) -> Result<String, String> {
        let (px, py) = match target {
            Some(t) => {
                let p = self.locate(t).await?;
                (p["x"].as_f64().unwrap_or(0.0), p["y"].as_f64().unwrap_or(0.0))
            }
            None => self.to_css(x, y).await?,
        };
        self.fx(json!({ "kind": "move", "x": px, "y": py, "label": "Hover" }), 300).await;
        self.mouse("mouseMoved", px, py, json!({})).await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok(format!("Hovering {}. Take a snapshot or screenshot to see what appeared.", target.map(Target::describe).unwrap_or_else(|| format!("({x}, {y})"))))
    }

    pub async fn drag(&self, from: (f64, f64), to: (f64, f64)) -> Result<String, String> {
        let (sx, sy) = self.to_css(from.0, from.1).await?;
        let (ex, ey) = self.to_css(to.0, to.1).await?;
        self.fx(json!({ "kind": "move", "x": sx, "y": sy, "label": "Drag" }), 300).await;
        self.mouse("mouseMoved", sx, sy, json!({})).await?;
        self.mouse("mousePressed", sx, sy, json!({ "button": "left", "clickCount": 1 })).await?;
        for step in 1..=8 {
            let f = step as f64 / 8.0;
            self.mouse("mouseMoved", sx + (ex - sx) * f, sy + (ey - sy) * f, json!({ "button": "left", "buttons": 1 })).await?;
        }
        self.fx(json!({ "kind": "move", "x": ex, "y": ey, "label": "" }), 0).await;
        self.mouse("mouseReleased", ex, ey, json!({ "button": "left", "clickCount": 1 })).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(format!("Dragged from ({}, {}) to ({}, {}).", from.0, from.1, to.0, to.1))
    }

    pub async fn scroll_at(&self, x: f64, y: f64, direction: &str, amount: f64) -> Result<String, String> {
        let (px, py) = self.to_css(x, y).await?;
        let (dx, dy) = match direction {
            "left" => (-amount, 0.0),
            "right" => (amount, 0.0),
            "up" => (0.0, -amount),
            _ => (0.0, amount),
        };
        self.fx(json!({ "kind": "scroll", "x": px, "y": py, "label": format!("Scroll {direction}") }), 200).await;
        self.mouse("mouseWheel", px, py, json!({ "deltaX": dx, "deltaY": dy })).await?;
        tokio::time::sleep(Duration::from_millis(350)).await;
        Ok(format!("Scrolled {direction} at ({x}, {y})."))
    }

    async fn press_key(&self, combo: &str) -> Result<(), String> {
        let (connection, _, session) = self.active().await?;
        let mut parts: Vec<&str> = combo.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        let key = parts.pop().unwrap_or(combo);
        let modifiers = parts.iter().fold(0u32, |total, part| {
            total | match part.to_lowercase().as_str() {
                "alt" | "option" => 1,
                "ctrl" | "control" => 2,
                "meta" | "cmd" | "command" | "win" => 4,
                "shift" => 8,
                _ => 0,
            }
        });
        let single = key.chars().count() == 1;
        let (name, code, key_code, text) = match key_definition(key) {
            Some((n, c, k, t)) => (n.to_string(), c.to_string(), k, t.map(str::to_string)),
            None => {
                let upper = key.to_uppercase();
                (key.to_string(), if single { if key.chars().all(|c| c.is_ascii_digit()) { format!("Digit{key}") } else { format!("Key{upper}") } } else { key.to_string() }, if single { upper.chars().next().map(|c| c as u32).unwrap_or(0) } else { 0 }, single.then(|| key.to_string()))
            }
        };
        let base = json!({ "key": name, "code": code, "windowsVirtualKeyCode": key_code, "nativeVirtualKeyCode": key_code, "modifiers": modifiers });
        // With Ctrl/Alt/Meta held the key is a shortcut, not text to insert.
        let text = if modifiers & 7 != 0 { None } else if modifiers & 8 != 0 { text.map(|t| t.to_uppercase()) } else { text };
        let mut down = base.clone();
        down["type"] = json!(if text.is_some() { "keyDown" } else { "rawKeyDown" });
        if let Some(text) = &text {
            down["text"] = json!(text);
        }
        connection.send("Input.dispatchKeyEvent", down, Some(&session), Duration::from_secs(30)).await?;
        let mut up = base;
        up["type"] = json!("keyUp");
        connection.send("Input.dispatchKeyEvent", up, Some(&session), Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn press(&self, key: &str) -> Result<String, String> {
        self.fx(json!({ "kind": "key", "label": format!("Press {key}") }), 0).await;
        self.wait_for_load(async { self.press_key(key).await.map(|_| Value::Null) }, Duration::from_secs(5)).await?;
        Ok(format!("Pressed {key}."))
    }

    pub async fn type_text(&self, target: Option<&Target>, text: &str, clear: bool, submit: bool) -> Result<String, String> {
        let typed = format!("Type \"{}\"{}", shorten(text, 40), if submit { " ⏎" } else { "" });
        if let Some(target) = target {
            let point = self.locate(target).await?;
            self.fx(json!({ "kind": "type", "x": point["x"], "y": point["y"], "rect": point, "label": typed }), 260).await;
            let focused = self.evaluate(&script("focus", Some(target), &[("__CLEAR__", clear.to_string())]), false, false).await?;
            if focused["found"] != json!(true) {
                return Err(format!("No element matches {}. Take a snapshot to see the current elements.", target.describe()));
            }
        }
        if target.is_none() {
            self.fx(json!({ "kind": "type", "label": typed }), 0).await;
        }
        let (connection, _, session) = self.active().await?;
        connection.send("Input.insertText", json!({ "text": text }), Some(&session), Duration::from_secs(30)).await?;
        if submit {
            self.wait_for_load(async { self.press_key("Enter").await.map(|_| Value::Null) }, Duration::from_secs(10)).await?;
        }
        Ok(format!("Typed {} character(s){}.{}", text.chars().count(), if submit { " and pressed Enter" } else { "" }, if submit { format!("\n\n{}", self.page_summary().await?) } else { String::new() }))
    }

    pub async fn find(&self, query: &str) -> Result<String, String> {
        // Numbers the elements first, so the matches have refs.
        let _ = self.evaluate(&script("snapshot", None, &[("__MAX__", "200000".into())]), false, false).await;
        let matches = self.evaluate(&script("find", None, &[("\"__QUERY__\"", json!(query).to_string())]), false, false).await?;
        let lines: Vec<&str> = matches.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        Ok(if lines.is_empty() {
            format!("No interactive element matches \"{query}\". Take a snapshot to see the page, or scroll: only the loaded page is searched.")
        } else {
            format!("Elements matching \"{query}\":\n{}\n\nUse ref=N with click/type/select/hover.", lines.join("\n"))
        })
    }

    pub async fn page_text(&self, max_chars: usize) -> Result<String, String> {
        let page = self.evaluate("(() => { const root = document.querySelector('main, article, [role=main]') || document.body; return { title: document.title, url: location.href, text: root ? root.innerText : '' }; })()", false, false).await?;
        let collapsed = regex::Regex::new(r"\n{3,}").unwrap().replace_all(page["text"].as_str().unwrap_or(""), "\n\n").trim().to_string();
        let body = if collapsed.chars().count() > max_chars { format!("{}\n[Text truncated]", collapsed.chars().take(max_chars).collect::<String>()) } else if collapsed.is_empty() { "(no text)".into() } else { collapsed };
        Ok(format!("Page: {}\nURL: {}\n\n{body}", page["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("(untitled)"), page["url"].as_str().unwrap_or("")))
    }

    pub async fn set_viewport(&self, preset: Option<&str>, width: Option<u32>, height: Option<u32>) -> Result<String, String> {
        let (connection, _, session) = self.active().await?;
        let preset = preset.map(str::to_lowercase);
        let send = |method: &'static str, params: Value| {
            let (connection, session) = (connection.clone(), session.clone());
            async move { connection.send(method, params, Some(&session), Duration::from_secs(30)).await }
        };
        if preset.as_deref() == Some("desktop") || (preset.is_none() && width.is_none()) {
            send("Emulation.clearDeviceMetricsOverride", json!({})).await?;
            let _ = send("Emulation.setTouchEmulationEnabled", json!({ "enabled": false })).await;
            if let Ok(version) = connection.send("Browser.getVersion", json!({}), None, Duration::from_secs(30)).await {
                let agent = version["userAgent"].as_str().unwrap_or("").replace("HeadlessChrome", "Chrome");
                let _ = send("Emulation.setUserAgentOverride", json!({ "userAgent": agent })).await;
            }
            self.history("reload").await?;
            return Ok("Viewport back to the window size (desktop).".into());
        }
        let (w, h, scale, mobile) = match preset.as_deref() {
            Some("mobile") => (390, 844, 3, true),
            Some("tablet") => (820, 1180, 2, true),
            _ => (width.unwrap_or(1280), height.unwrap_or(800), 1, false),
        };
        send("Emulation.setDeviceMetricsOverride", json!({ "width": w, "height": h, "deviceScaleFactor": scale, "mobile": mobile })).await?;
        let _ = send("Emulation.setTouchEmulationEnabled", json!({ "enabled": mobile, "maxTouchPoints": if mobile { 5 } else { 0 } })).await;
        if mobile {
            let _ = send("Emulation.setUserAgentOverride", json!({ "userAgent": "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36" })).await;
        }
        // Pages read the size and user agent while loading: reload so layout code runs for the new device.
        self.history("reload").await?;
        Ok(format!("Viewport set to {w}×{h}{}.", if mobile { format!(" ({}, touch)", preset.unwrap_or_default()) } else { String::new() }))
    }

    pub async fn select(&self, target: &Target, option: &str) -> Result<String, String> {
        if let Ok(point) = self.locate(target).await {
            self.fx(json!({ "kind": "type", "x": point["x"], "y": point["y"], "rect": point, "label": format!("Select \"{}\"", shorten(option, 40)) }), 260).await;
        }
        let result = self.evaluate(&script("select", Some(target), &[("\"__OPTION__\"", json!(option).to_string())]), false, false).await?;
        if result["found"] != json!(true) {
            return Err(format!("No element matches {}.", target.describe()));
        }
        if let Some(error) = result["error"].as_str() {
            return Err(error.to_string());
        }
        Ok(format!("Selected \"{}\".", result["chosen"].as_str().unwrap_or("")))
    }

    pub async fn scroll(&self, direction: &str, amount: Option<f64>, target: Option<&Target>) -> Result<String, String> {
        if let Some(target) = target {
            self.locate(target).await?;
            return Ok(format!("Scrolled {} into view.", target.describe()));
        }
        let distance = amount.filter(|a| *a > 0.0).unwrap_or(0.0);
        self.fx(json!({ "kind": "scroll", "label": format!("Scroll {direction}") }), 0).await;
        let position = self
            .evaluate(&format!("(() => {{ window.scrollBy(0, {}({distance} || innerHeight * 0.85)); return {{ y: Math.round(scrollY), height: document.documentElement.scrollHeight, viewport: innerHeight }}; }})()", if direction == "up" { "-" } else { "" }), false, false)
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(format!("Scrolled {direction}; now at {}px of {}px.", position["y"], position["height"]))
    }

    pub async fn wait_for(&self, text: Option<&str>, selector: Option<&str>, ms: Option<u64>) -> Result<String, String> {
        if text.is_none() && selector.is_none() {
            let wait = ms.unwrap_or(1000).clamp(100, 30_000);
            tokio::time::sleep(Duration::from_millis(wait)).await;
            return Ok(format!("Waited {} ms.", ms.unwrap_or(1000)));
        }
        let deadline = Instant::now() + Duration::from_millis(ms.unwrap_or(10_000).min(60_000));
        let (check, what) = match selector {
            Some(s) => (format!("Boolean(document.querySelector({}))", json!(s)), format!("selector {s}")),
            None => (format!("document.body ? document.body.innerText.toLowerCase().includes({}) : false", json!(text.unwrap_or("").to_lowercase())), format!("text \"{}\"", text.unwrap_or(""))),
        };
        while Instant::now() < deadline {
            if self.evaluate(&check, false, false).await.map(|v| v == json!(true)).unwrap_or(false) {
                return Ok(format!("Found {what}."));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!("Gave up waiting for {what}."))
    }

    pub async fn run_script(&self, expression: &str) -> Result<String, String> {
        // As in the DevTools console (REPL mode): a const declared by an earlier script can be declared again, and
        // top-level await works.
        let value = self.evaluate(expression, true, true).await?;
        let text = match &value {
            Value::Null => "undefined".to_string(),
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_default(),
        };
        Ok(if text.chars().count() > 20_000 { format!("{}\n[Result truncated]", text.chars().take(20_000).collect::<String>()) } else { text })
    }

    /// A screenshot of the visible page (optionally with the [N] refs drawn on the elements), the whole page, one element,
    /// or a zoomed region of the last screenshot: (data URL, description).
    pub async fn screenshot(&self, full_page: bool, target: Option<&Target>, marks: bool, region: Option<[f64; 4]>) -> Result<(String, String), String> {
        let _ = self.evaluate(&scripts()["hide_frame"], false, false).await;
        let outcome = self.capture(full_page, target, marks, region).await;
        if effects_on() {
            let _ = self.evaluate(&scripts()["frame"], false, false).await;
        }
        outcome
    }

    async fn capture(&self, full_page: bool, target: Option<&Target>, marks: bool, region: Option<[f64; 4]>) -> Result<(String, String), String> {
        // The model sees the page as it is, without the animations shown to the user.
        let _ = self.evaluate(&scripts()["clear_fx"], false, false).await;
        let (connection, tab_id, session) = self.active().await?;
        let title = self.with_tab(&tab_id, |t| if t.title.is_empty() { t.url.clone() } else { t.title.clone() }).unwrap_or_default();
        let capture = |params: Value| {
            let (connection, session) = (connection.clone(), session.clone());
            async move { connection.send("Page.captureScreenshot", params, Some(&session), Duration::from_secs(45)).await }
        };
        let data_of = |v: &Value| v["data"].as_str().unwrap_or("").to_string();
        if let Some([x0, y0, x1, y1]) = region {
            let (sx, sy) = self.to_css(x0.min(x1), y0.min(y1)).await?;
            let (ex, ey) = self.to_css(x0.max(x1), y0.max(y1)).await?;
            let metrics = connection.send("Page.getLayoutMetrics", json!({}), Some(&session), Duration::from_secs(30)).await?;
            let clip = json!({ "x": sx + metrics["cssVisualViewport"]["pageX"].as_f64().unwrap_or(0.0), "y": sy + metrics["cssVisualViewport"]["pageY"].as_f64().unwrap_or(0.0), "width": (ex - sx).max(1.0), "height": (ey - sy).max(1.0), "scale": 2 });
            let shot = capture(json!({ "format": "jpeg", "quality": 80, "clip": clip, "captureBeyondViewport": true })).await?;
            return Ok((format!("data:image/jpeg;base64,{}", data_of(&shot)), format!("Zoomed screenshot of region ({x0}, {y0})-({x1}, {y1}) — coordinates still refer to the previous full screenshot")));
        }
        if target.is_none() && !full_page {
            let legend: Vec<String> = if marks { self.evaluate(&script("marks", None, &[]), false, false).await.ok().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default() } else { Vec::new() };
            let shot = capture(json!({ "format": "jpeg", "quality": 72 })).await;
            if marks {
                let _ = self.evaluate(&script("unmark", None, &[]), false, false).await;
            }
            let data = data_of(&shot?);
            let size = jpeg_size(&base64::engine::general_purpose::STANDARD.decode(&data).unwrap_or_default());
            let css_width = self.evaluate("innerWidth", false, false).await.ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
            let scale = match size {
                Some((w, _)) if css_width > 0.0 => w as f64 / css_width,
                _ => 1.0,
            };
            self.with_tab(&tab_id, |t| t.shot_scale = Some(scale));
            let note = format!("{}click_at/hover/drag/scroll coordinates use this image's pixels", size.map(|(w, h)| format!("{w}×{h} px; ")).unwrap_or_default());
            let legend_text = if legend.is_empty() { String::new() } else { format!("\nMarked elements (use ref=N):\n{}", legend.join("\n")) };
            return Ok((format!("data:image/jpeg;base64,{data}"), format!("Screenshot of the visible page — {title} ({note}){legend_text}")));
        }
        let metrics = connection.send("Page.getLayoutMetrics", json!({}), Some(&session), Duration::from_secs(30)).await?;
        let clip = if let Some(target) = target {
            let p = self.locate(target).await?;
            let (scroll_x, scroll_y) = (metrics["cssVisualViewport"]["pageX"].as_f64().unwrap_or(0.0), metrics["cssVisualViewport"]["pageY"].as_f64().unwrap_or(0.0));
            json!({ "x": (p["left"].as_f64().unwrap_or(0.0) + scroll_x - 8.0).max(0.0), "y": (p["top"].as_f64().unwrap_or(0.0) + scroll_y - 8.0).max(0.0), "width": (p["width"].as_f64().unwrap_or(1.0) + 16.0).max(1.0), "height": (p["height"].as_f64().unwrap_or(1.0) + 16.0).max(1.0), "scale": 1 })
        } else {
            let size = if metrics["cssContentSize"].is_object() { &metrics["cssContentSize"] } else { &metrics["contentSize"] };
            json!({ "x": 0, "y": 0, "width": size["width"].as_f64().unwrap_or(1280.0).min(2000.0), "height": size["height"].as_f64().unwrap_or(800.0).min(8000.0), "scale": 1 })
        };
        let shot = capture(json!({ "format": "jpeg", "quality": 72, "clip": clip, "captureBeyondViewport": true })).await?;
        let what = target.map(Target::describe).unwrap_or_else(|| "the whole page".into());
        Ok((format!("data:image/jpeg;base64,{}", data_of(&shot)), format!("Screenshot of {what} — {title}")))
    }

    pub async fn console_log(&self, level: Option<&str>, pattern: Option<&str>) -> Result<String, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tab) = state.active.as_ref().and_then(|id| state.tabs.iter().find(|t| &t.target_id == id)) else { return Ok("No tab is open.".into()) };
        let levels: Option<&[&str]> = match level {
            Some("error") => Some(&["error", "exception", "dialog"]),
            Some("warn") => Some(&["error", "exception", "warn", "dialog"]),
            _ => None,
        };
        let needle = pattern.map(str::to_lowercase);
        let entries: Vec<&ConsoleEntry> = tab.console.iter().filter(|e| levels.map(|l| l.contains(&e.level.as_str())).unwrap_or(true)).filter(|e| needle.as_ref().map(|n| e.text.to_lowercase().contains(n)).unwrap_or(true)).collect();
        if entries.is_empty() {
            return Ok(format!("No console messages{} since the page was opened (only messages after the agent attached are recorded; reload to capture start-up errors).", level.filter(|_| levels.is_some()).map(|l| format!(" at level {l}")).unwrap_or_default()));
        }
        let skip = entries.len().saturating_sub(80);
        Ok(entries[skip..].iter().map(|e| format!("[{}] {}{}", e.level, e.text, e.source.as_ref().map(|s| format!("  ({s})")).unwrap_or_default())).collect::<Vec<_>>().join("\n"))
    }

    pub async fn network_log(&self, failed_only: bool, filter: Option<&str>) -> Result<String, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tab) = state.active.as_ref().and_then(|id| state.tabs.iter().find(|t| &t.target_id == id)) else { return Ok("No tab is open.".into()) };
        let needle = filter.map(str::to_lowercase);
        let entries: Vec<&NetworkEntry> = tab.network.iter().filter(|e| !failed_only || e.failed.is_some() || e.status.unwrap_or(0) >= 400).filter(|e| needle.as_ref().map(|n| e.url.to_lowercase().contains(n)).unwrap_or(true)).collect();
        if entries.is_empty() {
            return Ok(if failed_only { "No failed requests.".into() } else { "No requests recorded (reload the page to capture them).".into() });
        }
        let skip = entries.len().saturating_sub(60);
        let lines: Vec<String> = entries[skip..]
            .iter()
            .map(|e| format!("{}  {} {} {} {}{}", e.id, e.method, e.status.map(|s| s.to_string()).unwrap_or_else(|| if e.failed.is_some() { "ERR".into() } else { "...".into() }), e.kind, if e.url.chars().count() > 200 { format!("{}…", e.url.chars().take(200).collect::<String>()) } else { e.url.clone() }, e.failed.as_ref().map(|f| format!("  [{f}]")).unwrap_or_default()))
            .collect();
        Ok(format!("{}\n\n(Use action response_body with request_id to read a response.)", lines.join("\n")))
    }

    pub async fn response_body(&self, request_id: &str) -> Result<String, String> {
        let (connection, _, session) = self.active().await?;
        let response = connection.send("Network.getResponseBody", json!({ "requestId": request_id }), Some(&session), Duration::from_secs(30)).await?;
        let body = response["body"].as_str().unwrap_or("");
        if response["base64Encoded"] == json!(true) {
            return Ok(format!("(binary response, {} KB)", body.len() * 3 / 4 / 1024));
        }
        Ok(if body.chars().count() > 30_000 { format!("{}\n[Response truncated]", body.chars().take(30_000).collect::<String>()) } else { body.to_string() })
    }

    /// Closes the window the session started (a browser it only connected to is left running).
    pub async fn close(&self) {
        if let Some(connection) = self.connection.lock().await.take() {
            let _ = connection.send("Browser.close", json!({}), None, Duration::from_secs(5)).await;
            connection.close().await;
        }
        if let Some(mut child) = self.child.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                if let Some(pid) = child.id() {
                    super::shell::kill_tree(pid);
                }
                let _ = child.kill().await;
            }
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.tabs.clear();
        state.active = None;
    }
}

fn push_limited<T>(list: &mut Vec<T>, item: T, max: usize) {
    list.push(item);
    if list.len() > max {
        list.remove(0);
    }
}

/// What the browser reports: tabs coming and going, and each tab's console, network and dialogs.
fn on_event(state: &Mutex<State>, method: &str, params: &Value, session: Option<&str>) -> FollowUp {
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    match method {
        "Target.targetCreated" | "Target.targetInfoChanged" => {
            let info = &params["targetInfo"];
            if info["type"] != "page" {
                return None;
            }
            let id = info["targetId"].as_str().unwrap_or("").to_string();
            let (url, title) = (info["url"].as_str().unwrap_or("").to_string(), info["title"].as_str().unwrap_or("").to_string());
            match state.tabs.iter_mut().find(|t| t.target_id == id) {
                Some(tab) => {
                    tab.url = url;
                    tab.title = title;
                }
                None => state.tabs.push(Tab { target_id: id, url, title, ..Default::default() }),
            }
            return None;
        }
        "Target.targetDestroyed" => {
            let id = params["targetId"].as_str().unwrap_or("");
            state.tabs.retain(|t| t.target_id != id);
            if state.active.as_deref() == Some(id) {
                state.active = state.tabs.last().map(|t| t.target_id.clone());
            }
            return None;
        }
        _ => {}
    }
    let Some(session) = session else { return None };
    let Some(tab) = state.tabs.iter_mut().find(|t| t.session_id.as_deref() == Some(session)) else { return None };
    let arg_text = |a: &Value| match &a["value"] {
        Value::Null => a["description"].as_str().or_else(|| a["type"].as_str()).unwrap_or("").to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match method {
        "Runtime.consoleAPICalled" => {
            let text = params["args"].as_array().into_iter().flatten().map(arg_text).collect::<Vec<_>>().join(" ");
            let frame = &params["stackTrace"]["callFrames"][0];
            let source = frame["url"].as_str().map(|u| format!("{u}:{}", frame["lineNumber"].as_i64().unwrap_or(0) + 1));
            let level = if params["type"] == "warning" { "warn".to_string() } else { params["type"].as_str().unwrap_or("log").to_string() };
            push_limited(&mut tab.console, ConsoleEntry { level, text, source }, MAX_CONSOLE);
        }
        "Runtime.exceptionThrown" => {
            let d = &params["exceptionDetails"];
            let text = d["exception"]["description"].as_str().or_else(|| d["text"].as_str()).unwrap_or("Uncaught exception").to_string();
            let source = d["url"].as_str().map(|u| format!("{u}:{}", d["lineNumber"].as_i64().unwrap_or(0) + 1));
            push_limited(&mut tab.console, ConsoleEntry { level: "exception".into(), text, source }, MAX_CONSOLE);
        }
        "Log.entryAdded" => {
            let e = &params["entry"];
            let level = if e["level"] == "warning" { "warn".to_string() } else { e["level"].as_str().unwrap_or("log").to_string() };
            push_limited(&mut tab.console, ConsoleEntry { level, text: e["text"].as_str().unwrap_or("").to_string(), source: e["url"].as_str().map(str::to_string) }, MAX_CONSOLE);
        }
        "Network.requestWillBeSent" => {
            let entry = NetworkEntry { id: params["requestId"].as_str().unwrap_or("").into(), method: params["request"]["method"].as_str().unwrap_or("").into(), url: params["request"]["url"].as_str().unwrap_or("").into(), kind: params["type"].as_str().unwrap_or("").into(), ..Default::default() };
            push_limited(&mut tab.network, entry, MAX_NETWORK);
        }
        "Network.responseReceived" => {
            if let Some(entry) = tab.network.iter_mut().find(|n| Some(n.id.as_str()) == params["requestId"].as_str()) {
                entry.status = params["response"]["status"].as_u64();
                if let Some(kind) = params["type"].as_str() {
                    entry.kind = kind.to_string();
                }
            }
        }
        "Network.loadingFailed" => {
            if let Some(entry) = tab.network.iter_mut().find(|n| Some(n.id.as_str()) == params["requestId"].as_str()) {
                entry.failed = Some(if params["canceled"] == json!(true) { "canceled".to_string() } else if let Some(r) = params["blockedReason"].as_str() { format!("blocked ({r})") } else { params["errorText"].as_str().unwrap_or("failed").to_string() });
            }
        }
        "Page.javascriptDialogOpening" => {
            // An alert/confirm/prompt would freeze the page (and every following action): accept it and record it.
            push_limited(&mut tab.console, ConsoleEntry { level: "dialog".into(), text: format!("{}: {}", params["type"].as_str().unwrap_or(""), params["message"].as_str().unwrap_or("")), source: params["url"].as_str().map(str::to_string) }, MAX_CONSOLE);
            return Some(("Page.handleJavaScriptDialog".into(), json!({ "accept": true, "promptText": params["defaultPrompt"].as_str().unwrap_or("") }), Some(session.to_string())));
        }
        "Page.frameStartedLoading" => tab.loading = true,
        "Page.loadEventFired" => tab.loading = false,
        _ => {}
    }
    None
}

/// Width and height of a JPEG, from its start-of-frame segment.
pub fn jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut offset = 2;
    while offset + 9 < data.len() {
        if data[offset] != 0xff {
            return None;
        }
        let marker = data[offset + 1];
        let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            return Some((u16::from_be_bytes([data[offset + 7], data[offset + 8]]) as u32, u16::from_be_bytes([data[offset + 5], data[offset + 6]]) as u32));
        }
        offset += 2 + length;
    }
    None
}

// ===== The browser tool =====

pub const READ_ACTIONS: &[&str] = &["tabs", "snapshot", "text", "find", "screenshot", "zoom", "console", "network", "response_body", "wait", "scroll", "scroll_at", "hover"];
pub const NAVIGATION_ACTIONS: &[&str] = &["open", "switch_tab", "close_tab", "back", "forward", "reload", "viewport"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Read,
    Navigate,
    Interact,
}

/// What a browser call may do: a batch needs the approval of its strongest step.
pub fn action_kind(parameters: &Value) -> Kind {
    let action = parameters["action"].as_str().unwrap_or("");
    if action == "batch" {
        return parameters["steps"].as_array().into_iter().flatten().map(action_kind).max().unwrap_or(Kind::Read);
    }
    if READ_ACTIONS.contains(&action) {
        Kind::Read
    } else if NAVIGATION_ACTIONS.contains(&action) {
        Kind::Navigate
    } else {
        Kind::Interact
    }
}

/// The site a call is about, for approval scopes: the URL being opened, else the active tab.
pub fn action_host(parameters: &Value, active_host: &str) -> String {
    let open = if parameters["action"] == "batch" { parameters["steps"].as_array().into_iter().flatten().find(|s| s["action"] == "open" && s["url"].is_string()) } else if parameters["action"] == "open" { Some(parameters) } else { None };
    match open.and_then(|o| o["url"].as_str()) {
        Some(url) => reqwest::Url::parse(&normalize_url(url)).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default(),
        None => active_host.to_string(),
    }
}

pub fn describe_call(parameters: &Value, active_host: &str) -> String {
    if parameters["action"] == "batch" {
        let steps = parameters["steps"].as_array().cloned().unwrap_or_default();
        let lines: Vec<String> = steps.iter().enumerate().map(|(i, s)| format!("{}. {}", i + 1, describe_call(s, active_host).trim_start_matches("Browser: "))).collect();
        return format!("Browser: {} steps\n{}", steps.len(), lines.join("\n"));
    }
    let text = |k: &str| parameters[k].as_str().unwrap_or("").to_string();
    let target = if parameters["ref"].is_number() { format!(" [{}]", parameters["ref"]) } else if !text("selector").is_empty() { format!(" {}", text("selector")) } else if !text("text").is_empty() && text("action") == "click" { format!(" \"{}\"", text("text")) } else { String::new() };
    let host = if active_host.is_empty() { "the page".to_string() } else { active_host.to_string() };
    match text("action").as_str() {
        "open" => format!("Browser: open {}{}", text("url"), if parameters["new_tab"] == json!(true) { " in a new tab" } else { "" }),
        "click" => format!("Browser: click{target} on {host}"),
        "click_at" => format!("Browser: click at ({}, {}) on {host}", parameters["x"], parameters["y"]),
        "drag" => format!("Browser: drag ({}, {}) → ({}, {}) on {host}", parameters["x"], parameters["y"], parameters["to_x"], parameters["to_y"]),
        "type" => format!("Browser: type \"{}\"{target}{} on {host}", text("text").chars().take(120).collect::<String>(), if parameters["submit"] == json!(true) { " and press Enter" } else { "" }),
        "press" => format!("Browser: press {}", text("key")),
        "select" => format!("Browser: select \"{}\"{target}", text("option")),
        "viewport" => format!("Browser: viewport {}", if text("preset").is_empty() { format!("{}×{}", parameters["width"], parameters["height"]) } else { text("preset") }),
        "evaluate" => format!("Browser: run JavaScript on {host}\n{}", text("script").chars().take(600).collect::<String>()),
        other => format!("Browser: {other}{target}"),
    }
}

/// The reserved port a URL points at on this machine, if any: the app's own server, which a model sometimes opens by mistake.
pub fn reserved_port_of(url: &str, reserved: &[u16]) -> Option<u16> {
    if reserved.is_empty() {
        return None;
    }
    let lower = url.trim().to_lowercase();
    let full = if lower.contains("://") { url.trim().to_string() } else { format!("http://{}", url.trim()) };
    let parsed = reqwest::Url::parse(&full).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") || !matches!(parsed.host_str()?.to_lowercase().as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]" | "::1") {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    reserved.contains(&port).then_some(port)
}

pub struct BrowserResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
    /// (data URL, caption) for models that accept images.
    pub images: Vec<(String, String)>,
}

fn ok(output: String) -> BrowserResult {
    BrowserResult { success: true, output, error: None, images: Vec::new() }
}

fn fail(error: String) -> BrowserResult {
    BrowserResult { success: false, output: String::new(), error: Some(error), images: Vec::new() }
}

fn element_target(p: &Value, allow_text: bool) -> Option<Target> {
    if let Some(r) = p["ref"].as_u64().filter(|r| *r > 0) {
        return Some(Target { reference: Some(r), ..Default::default() });
    }
    if let Some(s) = p["selector"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(Target { selector: Some(s.to_string()), ..Default::default() });
    }
    if allow_text {
        if let Some(t) = p["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
            return Some(Target { text: Some(t.to_string()), ..Default::default() });
        }
    }
    None
}

fn number(p: &Value, key: &str) -> Option<f64> {
    p[key].as_f64().or_else(|| p[key].as_str().and_then(|s| s.parse().ok()))
}

fn has_point(p: &Value) -> bool {
    number(p, "x").is_some() && number(p, "y").is_some()
}

/// Runs one action (or a batch of up to 25 steps, stopping at the first failure).
pub async fn run_action(session: &Arc<BrowserSession>, parameters: &Value, reserved_ports: &[u16]) -> BrowserResult {
    if parameters["action"] == "batch" {
        let steps = parameters["steps"].as_array().cloned().unwrap_or_default();
        if steps.is_empty() {
            return fail("batch needs steps: [{action, ...}, ...].".into());
        }
        if steps.iter().any(|s| s["action"] == "batch") {
            return fail("A batch cannot contain another batch.".into());
        }
        let (mut parts, mut images) = (Vec::new(), Vec::new());
        for (index, step) in steps.iter().take(25).enumerate() {
            let result = Box::pin(run_action(session, step, reserved_ports)).await;
            images.extend(result.images);
            if !result.success {
                parts.push(format!("{}. {}: FAILED — {}", index + 1, step["action"].as_str().unwrap_or(""), result.error.clone().unwrap_or_default()));
                let keep = images.len().saturating_sub(2);
                return BrowserResult { success: false, output: String::new(), error: Some(format!("Batch stopped at step {} of {}.\n\n{}", index + 1, steps.len(), parts.join("\n\n"))), images: images.split_off(keep) };
            }
            // Intermediate page outlines are long; keep each step short and the last one complete.
            let text = if index == steps.len() - 1 { result.output } else { result.output.lines().take(3).collect::<Vec<_>>().join("\n") };
            parts.push(format!("{}. {}: {text}", index + 1, step["action"].as_str().unwrap_or("")));
        }
        let keep = images.len().saturating_sub(2);
        return BrowserResult { success: true, output: parts.join("\n\n"), error: None, images: images.split_off(keep) };
    }
    if parameters["action"] == "open" {
        if let Some(port) = parameters["url"].as_str().and_then(|u| reserved_port_of(u, reserved_ports)) {
            return fail(format!("Not opened: port {port} on this machine is the Arzeno server you run in, not a server you started, so it would show Arzeno's own sign-in page. Instead, serve the page on another port (for example `python -m http.server 8080` or `npx serve -l 8080`) and open that."));
        }
    }
    let mut result = run_one(session, parameters).await;
    if result.success && parameters["screenshot"] == json!(true) && !matches!(parameters["action"].as_str(), Some("screenshot" | "zoom")) {
        if let Ok((url, description)) = session.screenshot(false, None, false, None).await {
            result.images.push((url, format!("{description}:")));
        }
    }
    result
}

async fn run_one(session: &Arc<BrowserSession>, p: &Value) -> BrowserResult {
    let action = p["action"].as_str().unwrap_or("").to_string();
    let reply = |result: Result<String, String>| match result {
        Ok(text) => ok(text),
        Err(error) => fail(format!("browser {action}: {error}")),
    };
    let bad = |message: &str| fail(message.to_string());
    let direction = || p["direction"].as_str().filter(|d| ["up", "down", "left", "right"].contains(d)).unwrap_or("down").to_string();
    let button = || if p["right"] == json!(true) { "right" } else { "left" };
    match action.as_str() {
        "open" => match p["url"].as_str().filter(|u| !u.is_empty()) {
            Some(url) => reply(session.open(url, p["new_tab"] == json!(true)).await),
            None => bad("open needs a url."),
        },
        "tabs" => reply(session.list_tabs().await),
        "switch_tab" => reply(session.switch_tab(number(p, "tab").unwrap_or(0.0) as usize).await),
        "close_tab" => reply(session.close_tab(number(p, "tab").filter(|t| *t > 0.0).map(|t| t as usize)).await),
        "back" | "forward" | "reload" => reply(session.history(&action).await),
        "viewport" => reply(session.set_viewport(p["preset"].as_str(), number(p, "width").map(|w| w as u32), number(p, "height").map(|h| h as u32)).await),
        "snapshot" => reply(session.snapshot(14_000).await),
        "text" => reply(session.page_text(20_000).await),
        "find" => match p["query"].as_str().or_else(|| p["text"].as_str()).filter(|q| !q.is_empty()) {
            Some(query) => reply(session.find(query).await),
            None => bad("find needs a query."),
        },
        "screenshot" | "zoom" => {
            let region = p["region"].as_array().filter(|r| r.len() == 4).map(|r| [r[0].as_f64().unwrap_or(0.0), r[1].as_f64().unwrap_or(0.0), r[2].as_f64().unwrap_or(0.0), r[3].as_f64().unwrap_or(0.0)]);
            if action == "zoom" && region.is_none() {
                return bad("zoom needs region: [x0, y0, x1, y1].");
            }
            match session.screenshot(p["full_page"] == json!(true), element_target(p, false).as_ref(), p["marks"] == json!(true), if action == "zoom" { region } else { None }).await {
                Ok((url, description)) => BrowserResult { success: true, output: format!("{description}\nThe image is attached below when the model accepts images; otherwise use snapshot to read the page."), error: None, images: vec![(url, format!("{}:", description.lines().next().unwrap_or("")))] },
                Err(error) => fail(format!("browser {action}: {error}")),
            }
        }
        "click" => match element_target(p, true) {
            Some(target) => reply(session.click(&target, p["double"] == json!(true), button()).await),
            None if has_point(p) => reply(session.click_at(number(p, "x").unwrap(), number(p, "y").unwrap(), p["double"] == json!(true), button()).await),
            None => bad("click needs ref, selector or text (or x,y with click_at)."),
        },
        "click_at" => match (number(p, "x"), number(p, "y")) {
            (Some(x), Some(y)) => reply(session.click_at(x, y, p["double"] == json!(true), button()).await),
            _ => bad("click_at needs x and y from the last screenshot."),
        },
        "hover" => {
            let target = element_target(p, true);
            if target.is_none() && !has_point(p) {
                return bad("hover needs ref, selector, text, or x and y.");
            }
            reply(session.hover(target.as_ref(), number(p, "x").unwrap_or(0.0), number(p, "y").unwrap_or(0.0)).await)
        }
        "drag" => match (number(p, "x"), number(p, "y"), number(p, "to_x"), number(p, "to_y")) {
            (Some(x), Some(y), Some(tx), Some(ty)) => reply(session.drag((x, y), (tx, ty)).await),
            _ => bad("drag needs x, y, to_x and to_y from the last screenshot."),
        },
        "type" => match p["text"].as_str() {
            Some(text) => reply(session.type_text(element_target(p, false).as_ref(), text, p["clear"] == json!(true), p["submit"] == json!(true)).await),
            None => bad("type needs text."),
        },
        "press" => match p["key"].as_str().filter(|k| !k.is_empty()) {
            Some(key) => reply(session.press(key).await),
            None => bad("press needs key."),
        },
        "select" => match (element_target(p, false), p["option"].as_str().filter(|o| !o.is_empty())) {
            (Some(target), Some(option)) => reply(session.select(&target, option).await),
            _ => bad("select needs ref or selector, and option."),
        },
        "scroll" => reply(session.scroll(if p["direction"] == "up" { "up" } else { "down" }, number(p, "amount"), element_target(p, false).as_ref()).await),
        "scroll_at" => match (number(p, "x"), number(p, "y")) {
            (Some(x), Some(y)) => reply(session.scroll_at(x, y, &direction(), number(p, "amount").unwrap_or(400.0)).await),
            _ => bad("scroll_at needs x and y."),
        },
        "wait" => reply(session.wait_for(p["text"].as_str(), p["selector"].as_str(), number(p, "ms").map(|m| m as u64)).await),
        "console" => reply(session.console_log(p["level"].as_str(), p["pattern"].as_str()).await),
        "network" => reply(session.network_log(p["failed_only"] == json!(true), p["filter"].as_str()).await),
        "response_body" => match p["request_id"].as_str().filter(|r| !r.is_empty()) {
            Some(id) => reply(session.response_body(id).await),
            None => bad("response_body needs request_id from the network action."),
        },
        "evaluate" => match p["script"].as_str().filter(|s| !s.is_empty()) {
            Some(script) => reply(session.run_script(script).await),
            None => bad("evaluate needs script."),
        },
        other => fail(format!("Unknown browser action \"{other}\".")),
    }
}

static SESSION: OnceLock<Arc<BrowserSession>> = OnceLock::new();

/// The browser of this process: one window for every conversation, started on first use.
pub fn shared(env: Vec<(String, String)>) -> Arc<BrowserSession> {
    SESSION.get_or_init(|| BrowserSession::new(BrowserOptions::from_environment(env))).clone()
}

/// The host of the active tab when the browser has been started (nothing is started to find out).
pub fn active_host_now() -> String {
    SESSION.get().map(|s| s.active_host()).unwrap_or_default()
}

#[allow(dead_code)]
fn unused(_: &str) -> String {
    shorten("", 1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn addresses_are_completed_like_a_user_would_type_them() {
        assert_eq!(normalize_url("example.com/a"), "https://example.com/a");
        assert_eq!(normalize_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_url("127.0.0.1/x"), "http://127.0.0.1/x");
        assert_eq!(normalize_url("[::1]:80"), "http://[::1]:80");
        assert_eq!(normalize_url("localhost.evil.com"), "https://localhost.evil.com", "only the host itself counts as local");
        for kept in ["http://a", "HTTPS://a", "file:///x", "about:blank", "data:text/html,hi", "chrome://version"] {
            assert_eq!(normalize_url(kept), kept);
        }
    }

    #[test]
    fn a_call_needs_the_approval_of_its_strongest_step() {
        let kind = |v: Value| action_kind(&v);
        assert_eq!(kind(json!({ "action": "snapshot" })), Kind::Read);
        assert_eq!(kind(json!({ "action": "open", "url": "x" })), Kind::Navigate);
        assert_eq!(kind(json!({ "action": "click", "ref": 1 })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "evaluate", "script": "1" })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "batch", "steps": [{ "action": "snapshot" }, { "action": "open" }] })), Kind::Navigate);
        assert_eq!(kind(json!({ "action": "batch", "steps": [{ "action": "open" }, { "action": "type", "text": "a" }, { "action": "tabs" }] })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "batch", "steps": [] })), Kind::Read);
        assert_eq!(action_host(&json!({ "action": "open", "url": "docs.rs/axum" }), "other"), "docs.rs");
        assert_eq!(action_host(&json!({ "action": "batch", "steps": [{ "action": "click" }, { "action": "open", "url": "localhost:3000" }] }), "other"), "localhost");
        assert_eq!(action_host(&json!({ "action": "click" }), "shop.test"), "shop.test");
        assert_eq!(describe_call(&json!({ "action": "click", "ref": 7 }), "shop.test"), "Browser: click [7] on shop.test");
        assert_eq!(describe_call(&json!({ "action": "batch", "steps": [{ "action": "open", "url": "a.test" }, { "action": "type", "text": "hi", "ref": 2, "submit": true }] }), "a.test"), "Browser: 2 steps\n1. open a.test\n2. type \"hi\" [2] and press Enter on a.test");
        assert_eq!(describe_call(&json!({ "action": "snapshot" }), ""), "Browser: snapshot");
    }

    #[test]
    fn the_apps_own_port_is_not_a_page_to_open() {
        let ports = [8765u16];
        for own in ["http://localhost:8765/", "127.0.0.1:8765", "http://0.0.0.0:8765/x", "http://[::1]:8765"] {
            assert_eq!(reserved_port_of(own, &ports), Some(8765), "{own}");
        }
        for other in ["http://localhost:3000", "https://example.com:8765", "http://localhost", "file:///x", "not a url at all"] {
            assert_eq!(reserved_port_of(other, &ports), None, "{other}");
        }
        assert_eq!(reserved_port_of("http://localhost:8765", &[]), None);
    }

    #[test]
    fn the_page_scripts_get_their_target_and_values() {
        let located = script("locate", Some(&Target { reference: Some(5), ..Default::default() }), &[]);
        assert!(located.contains("({\"ref\":5})") && !located.contains("__TARGET__"));
        let by_text = Target { text: Some("Sign \"in\"".into()), ..Default::default() };
        assert!(script("focus", Some(&by_text), &[("__CLEAR__", "true".into())]).contains("{\"text\":\"Sign \\\"in\\\"\"}") && script("focus", Some(&by_text), &[("__CLEAR__", "true".into())]).contains("if (true)"));
        assert!(script("snapshot", None, &[("__MAX__", "6000".into())]).contains("const MAX = 6000;"));
        assert!(script("find", None, &[("\"__QUERY__\"", json!("log\"in").to_string())]).contains("\"log\\\"in\".toLowerCase()"));
        assert_eq!(Target { reference: Some(2), ..Default::default() }.describe(), "ref 2");
        assert_eq!(shorten("  a   b  ", 10), "a b");
    }

    #[test]
    fn jpeg_sizes_are_read_from_the_header() {
        let mut data = vec![0xff, 0xd8, 0xff, 0xc0, 0, 17, 8, 0x01, 0x2c, 0x00, 0xc8];
        data.extend(std::iter::repeat(0).take(20));
        assert_eq!(jpeg_size(&data), Some((200, 300)));
        assert_eq!(jpeg_size(&[0, 1, 2]), None);
    }

    // ----- A real browser -----

    /// A page that exercises what the tool does: a form, a button, console output, a failing request and navigation.
    pub(crate) async fn test_site() -> String {
        use axum::{routing::get, Router};
        let app = Router::new()
            .route("/", get(|| async { axum::response::Html(r#"<!doctype html><html><head><title>Test shop</title></head><body>
                <h1>Test shop</h1>
                <label>Search <input id="q" name="q" placeholder="find a product"></label>
                <button id="go" onclick="document.getElementById('out').textContent='searched: ' + document.getElementById('q').value; console.log('search clicked'); fetch('/missing');">Search</button>
                <select id="size"><option value="s">Small</option><option value="l">Large</option></select>
                <p id="out">nothing yet</p>
                <a href="/second">Go to the second page</a>
                <script>console.error('boot problem'); window.addEventListener('keydown', e => { if (e.key === 'F2') document.getElementById('out').textContent = 'F2 pressed'; });</script>
                </body></html>"#) }))
            .route("/second", get(|| async { axum::response::Html("<!doctype html><title>Second</title><h2>Second page</h2><p>Hello from the second page.</p>") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    pub(crate) fn headless_session(name: &str) -> Option<Arc<BrowserSession>> {
        find_browser()?;
        let profile = std::env::temp_dir().join(format!("arzeno-browser-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        let mut env: Vec<(String, String)> = std::env::vars().collect();
        env.push(("ARZENO_TEST".into(), "1".into()));
        Some(BrowserSession::new(BrowserOptions { profile_dir: profile, headless: true, env, extra_args: vec!["--disable-gpu".into(), "--no-sandbox".into()] }))
    }

    #[tokio::test]
    async fn a_real_browser_opens_reads_clicks_types_and_reports_what_went_wrong() {
        let Some(browser) = headless_session("real") else { return };
        let site = test_site().await;
        let run = |p: Value| {
            let browser = browser.clone();
            async move { run_action(&browser, &p, &[]).await }
        };
        let opened = run(json!({ "action": "open", "url": &site })).await;
        assert!(opened.success, "{:?}", opened.error);
        assert!(opened.output.contains("Page: Test shop") && opened.output.contains("# Test shop") && opened.output.contains("input \"find a product\"") && opened.output.contains("button \"Search\"") && opened.output.contains("link \"Go to the second page\""), "{}", opened.output);
        assert!(opened.output.contains("Note: ") && opened.output.contains("console error(s)"), "the boot error is noticed: {}", opened.output);
        let refs: Vec<(String, String)> = opened.output.lines().filter_map(|l| l.strip_prefix('[')).filter_map(|l| l.split_once("] ")).map(|(n, rest)| (n.to_string(), rest.to_string())).collect();
        let ref_of = |needle: &str| refs.iter().find(|(_, r)| r.contains(needle)).map(|(n, _)| n.parse::<u64>().unwrap()).unwrap_or_else(|| panic!("no ref for {needle} in {refs:?}"));

        // Type into the field by ref, choose an option, click the button.
        let typed = run(json!({ "action": "type", "ref": ref_of("input"), "text": "red shoes" })).await;
        assert!(typed.success, "{:?}", typed.error);
        let chosen = run(json!({ "action": "select", "selector": "#size", "option": "Large" })).await;
        assert_eq!(chosen.output, "Selected \"Large\".");
        let clicked = run(json!({ "action": "click", "ref": ref_of("button \"Search\"") })).await;
        assert!(clicked.success && clicked.output.contains("searched: red shoes"), "{:?} {}", clicked.error, clicked.output);
        // What happened in the page.
        let console = run(json!({ "action": "console" })).await;
        assert!(console.output.contains("[error] boot problem") && console.output.contains("[log] search clicked"), "{}", console.output);
        let errors = run(json!({ "action": "console", "level": "error" })).await;
        assert!(errors.output.contains("boot problem") && !errors.output.contains("search clicked"));
        let failed = run(json!({ "action": "network", "failed_only": true })).await;
        assert!(failed.output.contains("GET 404") && failed.output.contains("/missing"), "{}", failed.output);
        let value = run(json!({ "action": "evaluate", "script": "({ answer: 6 * 7, title: document.title, typed: document.getElementById('q').value, size: document.getElementById('size').value })" })).await;
        assert_eq!(serde_json::from_str::<Value>(&value.output).unwrap(), json!({ "answer": 42, "title": "Test shop", "typed": "red shoes", "size": "l" }));
        assert_eq!(run(json!({ "action": "evaluate", "script": "const once = 1; once" })).await.output, "1");
        assert_eq!(run(json!({ "action": "evaluate", "script": "const once = 2; once" })).await.output, "2", "a const can be declared again, as in the DevTools console");
        let thrown = run(json!({ "action": "evaluate", "script": "nope.nothing" })).await;
        assert!(!thrown.success && thrown.error.unwrap().contains("nope is not defined"));
        // Keys, text search, finding elements.
        assert!(run(json!({ "action": "press", "key": "F2" })).await.success);
        assert_eq!(run(json!({ "action": "evaluate", "script": "document.getElementById('out').textContent" })).await.output, "F2 pressed");
        assert!(run(json!({ "action": "wait", "text": "f2 pressed", "ms": 2000 })).await.output.starts_with("Found text"));
        assert!(!run(json!({ "action": "wait", "selector": "#never", "ms": 400 })).await.success);
        let found = run(json!({ "action": "find", "query": "find product" })).await;
        assert!(found.output.starts_with("Elements matching \"find product\":") && found.output.contains("\"find a product\""), "{}", found.output);
        // Navigation: a link, tabs, back.
        let link = run(json!({ "action": "click", "text": "Go to the second page" })).await;
        assert!(link.success && link.output.contains("Page: Second"), "{:?} {}", link.error, link.output);
        assert!(run(json!({ "action": "text" })).await.output.contains("Hello from the second page."));
        let back = run(json!({ "action": "back" })).await;
        assert!(back.output.contains("Page: Test shop"), "{}", back.output);
        assert!(run(json!({ "action": "forward" })).await.output.contains("Page: Second"), "forward returns to the page we left");
        assert_eq!(run(json!({ "action": "forward" })).await.output, "There is no page to go forward to.");
        assert!(run(json!({ "action": "back" })).await.output.contains("Page: Test shop"));
        let second_tab = run(json!({ "action": "open", "url": format!("{site}/second"), "new_tab": true })).await;
        assert!(second_tab.output.contains("Page: Second"));
        let tabs = run(json!({ "action": "tabs" })).await;
        assert!(tabs.output.contains("[1] Test shop") && tabs.output.contains("*") && tabs.output.contains("/second"), "{}", tabs.output);
        assert!(run(json!({ "action": "switch_tab", "tab": 1 })).await.output.contains("Page: Test shop"));
        assert!(run(json!({ "action": "switch_tab", "tab": 9 })).await.error.unwrap().contains("There is no tab 9"));
        assert!(run(json!({ "action": "close_tab", "tab": 2 })).await.output.starts_with("Closed the tab."));
        // Pictures and coordinates.
        let shot = run(json!({ "action": "screenshot", "marks": true })).await;
        assert!(shot.success && shot.images.len() == 1 && shot.images[0].0.starts_with("data:image/jpeg;base64,"), "{:?}", shot.error);
        assert!(shot.output.contains("Marked elements (use ref=N):") && shot.output.contains("click_at/hover/drag/scroll coordinates"), "{}", shot.output);
        let image = base64::engine::general_purpose::STANDARD.decode(shot.images[0].0.trim_start_matches("data:image/jpeg;base64,")).unwrap();
        assert!(jpeg_size(&image).map(|(w, h)| w > 100 && h > 100).unwrap_or(false));
        let page = run(json!({ "action": "screenshot", "full_page": true })).await;
        assert!(page.output.starts_with("Screenshot of the whole page"));
        let zoom = run(json!({ "action": "zoom", "region": [0, 0, 200, 100] })).await;
        assert!(zoom.success && zoom.output.starts_with("Zoomed screenshot"), "{:?}", zoom.error);
        let at = run(json!({ "action": "click_at", "x": 20, "y": 20 })).await;
        assert!(at.success, "{:?}", at.error);
        // Responsive testing.
        let mobile = run(json!({ "action": "viewport", "preset": "mobile" })).await;
        assert!(mobile.success && mobile.output.starts_with("Viewport set to 390×844"), "{:?}", mobile.error);
        assert_eq!(run(json!({ "action": "evaluate", "script": "screen.width" })).await.output, "390");
        assert!(run(json!({ "action": "viewport", "preset": "desktop" })).await.output.contains("desktop"));
        // A batch runs in order and stops at the first failure.
        let batch = run(json!({ "action": "batch", "steps": [{ "action": "open", "url": &site }, { "action": "type", "selector": "#q", "text": "batch" }, { "action": "click", "selector": "#go" }] })).await;
        assert!(batch.success && batch.output.contains("1. open:") && batch.output.contains("3. click:") && batch.output.contains("searched: batch"), "{:?} {}", batch.error, batch.output);
        let stopped = run(json!({ "action": "batch", "steps": [{ "action": "click", "selector": "#nope" }, { "action": "tabs" }] })).await;
        assert!(!stopped.success && stopped.error.as_ref().unwrap().starts_with("Batch stopped at step 1 of 2.") && !stopped.error.as_ref().unwrap().contains("2. tabs"), "{:?}", stopped.error);
        // Mistakes are explained.
        assert!(run(json!({ "action": "click", "selector": "#nope" })).await.error.unwrap().contains("No element matches selector #nope"));
        assert!(run(json!({ "action": "click" })).await.error.unwrap().contains("click needs ref, selector or text"));
        assert!(run(json!({ "action": "type", "ref": 1 })).await.error.unwrap().contains("type needs text"));
        assert!(run(json!({ "action": "dance" })).await.error.unwrap().contains("Unknown browser action"));
        // A port nothing listens on (picked, not assumed: a developer machine may well run something on 8765).
        let free = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
        let url = format!("http://localhost:{free}/");
        let unreachable = run(json!({ "action": "open", "url": url })).await;
        assert!(unreachable.error.unwrap().contains(&format!("Could not open {url}")), "without a reserved port it is just a page that fails to load");
        let reserved = run_action(&browser, &json!({ "action": "open", "url": url }), &[free]).await;
        assert!(reserved.error.unwrap().starts_with(&format!("Not opened: port {free} on this machine is the Arzeno server")));
        browser.close().await;
    }

    #[tokio::test]
    async fn dialogs_do_not_freeze_the_page() {
        let Some(browser) = headless_session("dialog") else { return };
        let page = "data:text/html,<button id=b onclick=\"alert('careful'); document.title = 'after alert'\">go</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let click = run_action(&browser, &json!({ "action": "click", "selector": "#b" }), &[]).await;
        assert!(click.success, "{:?}", click.error);
        assert_eq!(run_action(&browser, &json!({ "action": "evaluate", "script": "document.title" }), &[]).await.output, "after alert", "the alert was accepted and the script went on");
        assert!(run_action(&browser, &json!({ "action": "console" }), &[]).await.output.contains("[dialog] alert: careful"));
        browser.close().await;
    }

    #[tokio::test]
    async fn the_page_shows_that_the_agent_controls_it_and_what_it_does() {
        let Some(browser) = headless_session("fx") else { return };
        let page = "data:text/html,<input id=i><button id=b>go</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let probe = |expression: &'static str| {
            let browser = browser.clone();
            async move { run_action(&browser, &json!({ "action": "evaluate", "script": expression }), &[]).await.output }
        };
        // The frame and its badge are on the page the agent opened.
        assert_eq!(probe("document.getElementById('__arzeno_frame') ? document.getElementById('__arzeno_frame').innerText : 'none'").await, "Arzeno controls this tab");
        // A click moves the Arzeno cursor there and captions the action.
        assert!(run_action(&browser, &json!({ "action": "click", "selector": "#b" }), &[]).await.success);
        assert_eq!(probe("document.getElementById('__arzeno_cursor') ? 'cursor' : 'none'").await, "cursor");
        assert!(probe("document.getElementById('__arzeno_fx').innerText").await.contains("Click button \"go\""));
        assert!(run_action(&browser, &json!({ "action": "type", "selector": "#i", "text": "hola" }), &[]).await.success);
        assert!(probe("document.getElementById('__arzeno_fx').innerText").await.contains("Type \"hola\""));
        // A screenshot is taken without them (the model sees the page as it is) and they are back right after.
        let shot = run_action(&browser, &json!({ "action": "screenshot" }), &[]).await;
        assert!(shot.success, "{:?}", shot.error);
        assert_eq!(probe("document.getElementById('__arzeno_frame').style.visibility").await, "visible");
        browser.close().await;
    }

    #[tokio::test]
    async fn the_user_can_point_at_an_element_and_it_is_described_with_a_screenshot() {
        let Some(browser) = headless_session("pick") else { return };
        let page = "data:text/html,<h1>Titlu</h1><button id=buy class=primary data-x=1>Cumpara acum</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let waiting = { let b = browser.clone(); tokio::spawn(async move { b.pick_element(&tokio_util::sync::CancellationToken::new(), Duration::from_secs(30)).await }) };
        tokio::time::sleep(Duration::from_millis(900)).await;
        // The user clicks on the button in the live view: the click reaches the page's picker.
        let click = run_action(&browser, &json!({ "action": "click", "selector": "#buy" }), &[]).await;
        assert!(click.success, "{:?}", click.error);
        let picked = waiting.await.unwrap().unwrap().expect("an element was picked");
        assert_eq!((picked["tag"].as_str(), picked["selector"].as_str(), picked["text"].as_str()), (Some("button"), Some("#buy"), Some("Cumpara acum")), "{picked}");
        assert_eq!(picked["attributes"]["data-x"], "1");
        assert!(picked["screenshot"].as_str().unwrap_or("").starts_with("data:image/"), "an image of the element");
        // Cancel: nothing is picked and the picker is gone.
        let token = tokio_util::sync::CancellationToken::new();
        let cancelled = { let (b, t) = (browser.clone(), token.clone()); tokio::spawn(async move { b.pick_element(&t, Duration::from_secs(30)).await }) };
        tokio::time::sleep(Duration::from_millis(600)).await;
        token.cancel();
        assert!(cancelled.await.unwrap().unwrap().is_none());
        assert_eq!(run_action(&browser, &json!({ "action": "evaluate", "script": "String(window.__arzenoPickerActive)" }), &[]).await.output, "false");
        browser.close().await;
    }
}
