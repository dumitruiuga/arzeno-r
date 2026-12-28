//! The session: the browser window, its tabs, and everything the agent does in them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

use super::cdp::{Cdp, FollowUp};
use super::find_browser;

const MAX_CONSOLE: usize = 300;
const MAX_NETWORK: usize = 400;

#[derive(Debug, Clone)]
pub struct ConsoleEntry {
    pub level: String,
    pub text: String,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NetworkEntry {
    pub id: String,
    pub method: String,
    pub url: String,
    pub kind: String,
    pub status: Option<u64>,
    pub failed: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Tab {
    pub target_id: String,
    pub url: String,
    pub title: String,
    pub session_id: Option<String>,
    pub console: Vec<ConsoleEntry>,
    pub network: Vec<NetworkEntry>,
    pub loading: bool,
    /// Image pixels per CSS pixel of the last screenshot of the visible page: maps coordinates read off it.
    pub shot_scale: Option<f64>,
}

#[derive(Default)]
pub struct State {
    pub tabs: Vec<Tab>,
    pub active: Option<String>,
}

#[derive(Clone)]
pub struct BrowserOptions {
    pub profile_dir: PathBuf,
    pub headless: bool,
    /// The environment the browser starts with (the agent's, not the server's).
    pub env: Vec<(String, String)>,
    pub extra_args: Vec<String>,
    /// Without any use for this long the browser is closed (`None`: never).
    pub idle: Option<Duration>,
}

/// Without any use (no agent action, no input in the live view) the browser is closed, also when a page is still open
/// on the live view: an animated page keeps a headless browser drawing in software, more than a whole CPU core for
/// nobody. ARZENO_BROWSER_IDLE_MINUTES sets the time (0: never); by default only a headless browser is closed, after
/// 10 minutes, never a window the user can see.
pub fn idle_time(set: Option<&str>, headless: bool) -> Option<Duration> {
    let minutes = match set.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => value.parse::<f64>().unwrap_or(0.0),
        None if headless => 10.0,
        None => 0.0,
    };
    (minutes > 0.0).then(|| Duration::try_from_secs_f64(minutes * 60.0).ok()).flatten()
}

impl BrowserOptions {
    pub fn from_environment(env: Vec<(String, String)>) -> Self {
        // The browser is the agent's: its profile lives in the agent's home (the server may be another user).
        let home = env.iter().find(|(k, _)| k == "HOME" || k == "USERPROFILE").map(|(_, v)| v.clone()).or_else(|| std::env::var("HOME").ok()).or_else(|| std::env::var("USERPROFILE").ok()).unwrap_or_default();
        let headless = std::env::var("ARZENO_BROWSER_HEADLESS").map(|v| !v.is_empty() && v != "0").unwrap_or(false);
        Self {
            idle: idle_time(std::env::var("ARZENO_BROWSER_IDLE_MINUTES").ok().as_deref(), headless),
            profile_dir: std::env::var("ARZENO_BROWSER_PROFILE").map(PathBuf::from).unwrap_or_else(|_| Path::new(&home).join(".arzeno").join("browser-profile")),
            headless,
            env,
            extra_args: std::env::var("ARZENO_BROWSER_ARGS").map(|a| a.split_whitespace().map(str::to_string).collect()).unwrap_or_default(),
        }
    }
}

pub struct BrowserSession {
    pub options: BrowserOptions,
    pub state: Arc<Mutex<State>>,
    pub connection: tokio::sync::Mutex<Option<Arc<Cdp>>>,
    pub child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    /// Screencast frames of the live view: (CDP session id, the event's params).
    pub frames: tokio::sync::broadcast::Sender<(String, Value)>,
    /// What the element picker sends back when the user clicks: (CDP session id, the JSON text), or a cancel.
    pub picks: tokio::sync::broadcast::Sender<(String, String)>,
    /// When it was last used: the idle countdown starts here.
    last_used: Mutex<Instant>,
    /// The page that was active when the browser was closed for being idle: reopened when it starts again.
    reopen: Mutex<Option<String>>,
    me: Weak<BrowserSession>,
}

pub fn scripts() -> &'static HashMap<String, String> {
    static SCRIPTS: OnceLock<HashMap<String, String>> = OnceLock::new();
    SCRIPTS.get_or_init(|| serde_json::from_str(include_str!("../browser_scripts.json")).expect("browser_scripts.json is valid"))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Target {
    pub reference: Option<u64>,
    pub selector: Option<String>,
    pub text: Option<String>,
}

impl Target {
    pub fn json(&self) -> String {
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

    pub fn describe(&self) -> String {
        match (self.reference, &self.selector, &self.text) {
            (Some(r), _, _) => format!("ref {r}"),
            (_, Some(s), _) => format!("selector {s}"),
            (_, _, Some(t)) => format!("text \"{t}\""),
            _ => "the element".into(),
        }
    }
}

pub fn script(name: &str, target: Option<&Target>, replacements: &[(&str, String)]) -> String {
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
pub fn effects_on() -> bool {
    std::env::var("ARZENO_BROWSER_NO_FX").map(|v| v.is_empty() || v == "0").unwrap_or(true)
}

/// "Click", "Double-click" or "Right-click", for the caption of the animation.
pub fn click_word(double: bool, button: &str) -> &'static str {
    if double { "Double-click" } else if button == "right" { "Right-click" } else { "Click" }
}

pub fn shorten(text: &str, max: usize) -> String {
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

pub fn key_definition(name: &str) -> Option<(&'static str, &'static str, u32, Option<&'static str>)> {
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

fn push_limited<T>(list: &mut Vec<T>, item: T, max: usize) {
    list.push(item);
    if list.len() > max {
        list.remove(0);
    }
}

/// What the browser reports: tabs coming and going, and each tab's console, network and dialogs.
pub fn on_event(state: &Mutex<State>, method: &str, params: &Value, session: Option<&str>) -> FollowUp {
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

impl BrowserSession {
    pub fn new(options: BrowserOptions) -> Arc<Self> {
        Arc::new_cyclic(|me| Self { last_used: Mutex::new(Instant::now()), reopen: Mutex::new(None), me: me.clone(), options, state: Arc::default(), connection: tokio::sync::Mutex::new(None), child: tokio::sync::Mutex::new(None), frames: tokio::sync::broadcast::channel(8).0, picks: tokio::sync::broadcast::channel(4).0 })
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

    /// Restarts the countdown to closing an idle browser: every use goes through connect(), the user's input calls it.
    pub fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_left(&self, idle: Duration) -> Duration {
        idle.saturating_sub(self.last_used.lock().unwrap_or_else(|e| e.into_inner()).elapsed())
    }

    /// One countdown per connection; it ends with it.
    fn close_when_idle(&self, connection: Arc<Cdp>) {
        let Some(idle) = self.options.idle else { return };
        let me = self.me.clone();
        tokio::spawn(async move {
            while !connection.closed.load(Ordering::SeqCst) {
                let Some(session) = me.upgrade() else { return };
                let left = session.idle_left(idle);
                if left.is_zero() {
                    // Held while closing: a use that comes now waits, then starts a new browser.
                    let mut slot = session.connection.lock().await;
                    if !slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &connection)) {
                        return;
                    }
                    if !session.idle_left(idle).is_zero() {
                        continue;
                    }
                    let url = {
                        let state = session.state.lock().unwrap_or_else(|e| e.into_inner());
                        state.tabs.iter().find(|t| state.active.as_deref() == Some(t.target_id.as_str())).map(|t| t.url.clone())
                    };
                    *session.reopen.lock().unwrap_or_else(|e| e.into_inner()) = url.filter(|u| ["http:", "https:", "file:"].iter().any(|p| u.starts_with(p)));
                    session.shut_down(&mut slot).await;
                    return;
                }
                drop(session);
                tokio::time::sleep(left).await;
            }
        });
    }

    async fn connect(&self) -> Result<Arc<Cdp>, String> {
        self.touch();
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
        // Counted from here: starting the browser can take a while.
        self.touch();
        self.close_when_idle(connection.clone());
        let last = self.state.lock().unwrap_or_else(|e| e.into_inner()).tabs.last().map(|t| t.target_id.clone());
        match last {
            Some(id) => self.activate(&id).await?,
            None => {
                self.create_tab().await?;
            }
        }
        // Closed for being idle: the page the agent was on comes back, so its next step finds it where it left it.
        let reopen = self.reopen.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(url) = reopen {
            let active = self.state.lock().unwrap_or_else(|e| e.into_inner()).active.clone();
            if let Some(id) = active {
                let session = self.session(&connection, &id).await?;
                let _ = connection.send("Page.navigate", json!({ "url": url }), Some(&session), Duration::from_secs(30)).await;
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
        let mut slot = self.connection.lock().await;
        self.shut_down(&mut slot).await;
    }

    async fn shut_down(&self, slot: &mut Option<Arc<Cdp>>) {
        if let Some(connection) = slot.take() {
            let _ = connection.send("Browser.close", json!({}), None, Duration::from_secs(5)).await;
            connection.close().await;
        }
        if let Some(mut child) = self.child.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                if let Some(pid) = child.id() {
                    crate::agent::shell::kill_tree(pid);
                }
                let _ = child.kill().await;
            }
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.tabs.clear();
        state.active = None;
    }
}