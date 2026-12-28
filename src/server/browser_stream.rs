//! Port of `server/BrowserStream.ts`: the agent's browser, live in the page's Browser tab.
//!
//! While at least one page watches, the active browser tab is streamed with CDP `Page.startScreencast` (JPEG frames,
//! each acknowledged so Chromium never runs ahead), and the user's mouse, keyboard and navigation go back to that tab.
//! The agent keeps using the same browser, so the user sees its clicks and typing, and can take over (sign in, ...).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::browser::{BrowserSession, Cdp};

/// At most about 12 frames a second: the acknowledgement that lets Chromium send the next frame waits this long.
const FRAME_INTERVAL: Duration = Duration::from_millis(80);
const CDP_TIMEOUT: Duration = Duration::from_secs(10);

struct Streaming {
    cdp: Arc<Cdp>,
    session: String,
    target: String,
}

#[derive(Default)]
struct Inner {
    watchers: HashMap<u64, mpsc::Sender<Value>>,
    streaming: Option<Streaming>,
    /// The newest frame, for a page that starts watching while nothing moves (no new frame would come).
    last_frame: Option<Value>,
    last_error: Option<String>,
    last_ack: Option<Instant>,
    phone: bool,
    pumping: bool,
}

pub struct BrowserStream {
    session: Arc<BrowserSession>,
    inner: Mutex<Inner>,
    /// Held while the browser is being started or the stream moved to another tab.
    starting: tokio::sync::Mutex<()>,
}

fn clamp(value: &Value, min: f64, max: f64) -> f64 {
    value.as_f64().filter(|n| n.is_finite()).map(|n| n.round().clamp(min, max)).unwrap_or(0.0)
}

impl BrowserStream {
    pub fn new(session: Arc<BrowserSession>) -> Arc<Self> {
        Arc::new(Self { session, inner: Mutex::new(Inner::default()), starting: tokio::sync::Mutex::new(()) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn watching(&self) -> usize {
        self.lock().watchers.len()
    }

    fn state_message(&self) -> Value {
        let (open, tabs) = self.session.view_state();
        let starting = self.starting.try_lock().is_err();
        let error = self.lock().last_error.clone();
        json!({ "type": "browser-state", "open": open, "starting": starting, "error": error, "tabs": tabs })
    }

    fn broadcast(&self, message: Value) {
        for sender in self.lock().watchers.values() {
            // A page that cannot keep up skips frames instead of piling them up.
            let _ = sender.try_send(message.clone());
        }
    }

    /// A page starts or stops watching.
    pub async fn watch(self: &Arc<Self>, id: u64, sender: mpsc::Sender<Value>, on: bool) {
        if !on {
            self.unwatch(id).await;
            return;
        }
        let (start_pump, frame) = {
            let mut inner = self.lock();
            inner.watchers.insert(id, sender.clone());
            let start = !inner.pumping;
            inner.pumping = true;
            (start, inner.last_frame.clone())
        };
        let _ = sender.try_send(self.state_message());
        if let Some(frame) = frame {
            let _ = sender.try_send(frame);
        }
        if start_pump {
            let me = self.clone();
            tokio::spawn(async move { me.pump().await });
        }
        self.ensure_streaming().await;
    }

    pub async fn unwatch(self: &Arc<Self>, id: u64) {
        let last = {
            let mut inner = self.lock();
            inner.watchers.remove(&id);
            inner.watchers.is_empty()
        };
        if last {
            self.stop_screencast().await;
        }
    }

    /// Frames from Chromium and a look at the tabs every few hundred milliseconds, for as long as someone watches.
    async fn pump(self: Arc<Self>) {
        let mut frames = self.session.subscribe_frames();
        let mut tick = tokio::time::interval(Duration::from_millis(400));
        let mut last_sent = Value::Null;
        loop {
            tokio::select! {
                frame = frames.recv() => match frame {
                    Ok((session, params)) => self.frame(&session, &params),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => {
                        self.lock().pumping = false;
                        return;
                    }
                },
                _ = tick.tick() => {
                    {
                        let mut inner = self.lock();
                        if inner.watchers.is_empty() {
                            inner.pumping = false;
                            return;
                        }
                    }
                    self.follow(&mut last_sent).await;
                }
            }
        }
    }

    /// The agent or the user switched, opened or closed a tab: tell the pages, and stream the new active one.
    async fn follow(self: &Arc<Self>, last_sent: &mut Value) {
        let state = self.state_message();
        if state != *last_sent {
            *last_sent = state.clone();
            self.broadcast(state.clone());
        }
        let (open, tabs) = self.session.view_state();
        if !open {
            let had = self.lock().streaming.is_some();
            if had {
                self.stop_screencast().await;
            }
            return;
        }
        let active = tabs.iter().find(|t| t["active"] == json!(true)).and_then(|t| t["id"].as_str().map(str::to_string));
        let current = self.lock().streaming.as_ref().map(|s| s.target.clone());
        if active.is_some() && active != current {
            self.ensure_streaming().await;
        }
    }

    fn frame(&self, session: &str, params: &Value) {
        let (cdp, ack_after) = {
            let mut inner = self.lock();
            let Some(streaming) = inner.streaming.as_ref().filter(|s| s.session == session) else { return };
            let cdp = streaming.cdp.clone();
            // Chromium sends the next frame only after this acknowledgement: spacing them out caps the frame rate.
            let now = Instant::now();
            let next = inner.last_ack.map(|t| t + FRAME_INTERVAL).filter(|t| *t > now).unwrap_or(now);
            inner.last_ack = Some(next);
            (cdp, next.saturating_duration_since(now))
        };
        let (session, ack_id) = (session.to_string(), params["sessionId"].clone());
        tokio::spawn(async move {
            tokio::time::sleep(ack_after).await;
            let _ = cdp.send("Page.screencastFrameAck", json!({ "sessionId": ack_id }), Some(&session), CDP_TIMEOUT).await;
        });
        let metadata = &params["metadata"];
        let message = json!({
            "type": "browser-frame",
            "data": params["data"].as_str().unwrap_or(""),
            "width": metadata["deviceWidth"].as_f64().unwrap_or(0.0) as i64,
            "height": metadata["deviceHeight"].as_f64().unwrap_or(0.0) as i64,
        });
        self.lock().last_frame = Some(message.clone());
        self.broadcast(message);
    }

    /// Starts the browser if needed and streams its active tab.
    async fn ensure_streaming(self: &Arc<Self>) {
        let guard = self.starting.lock().await;
        let outcome: Result<(), String> = async {
            let (cdp, target, session) = self.session.live_target().await?;
            let same = self.lock().streaming.as_ref().map(|s| s.session == session).unwrap_or(false);
            if same && !cdp.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            self.stop_screencast().await;
            if self.lock().watchers.is_empty() {
                return Ok(());
            }
            let phone = {
                let mut inner = self.lock();
                inner.streaming = Some(Streaming { cdp: cdp.clone(), session: session.clone(), target });
                inner.phone
            };
            if phone {
                apply_viewport(&cdp, &session, true).await;
            }
            cdp.send("Page.startScreencast", json!({ "format": "jpeg", "quality": 65, "maxWidth": 1600, "maxHeight": 1200, "everyNthFrame": 1 }), Some(&session), CDP_TIMEOUT).await?;
            Ok(())
        }
        .await;
        self.lock().last_error = outcome.err();
        drop(guard);
        self.broadcast(self.state_message());
    }

    async fn stop_screencast(&self) {
        let current = {
            let mut inner = self.lock();
            inner.last_frame = None;
            inner.streaming.take()
        };
        if let Some(current) = current {
            let _ = current.cdp.send("Page.stopScreencast", json!({}), Some(&current.session), CDP_TIMEOUT).await;
        }
    }

    /// Phone mode shows (and lets the agent test) pages at a 390x844 touch screen; desktop restores the window size.
    pub async fn set_viewport(&self, phone: bool) {
        let target = {
            let mut inner = self.lock();
            inner.phone = phone;
            inner.streaming.as_ref().map(|s| (s.cdp.clone(), s.session.clone()))
        };
        if let Some((cdp, session)) = target {
            apply_viewport(&cdp, &session, phone).await;
        }
    }

    // ===== The user's input =====

    pub async fn input(self: &Arc<Self>, event: &Value) {
        let live = self.lock().streaming.as_ref().map(|s| (s.cdp.clone(), s.session.clone()));
        let Some((cdp, session)) = live.filter(|(cdp, _)| !cdp.closed.load(std::sync::atomic::Ordering::SeqCst)) else {
            // Closed for being idle while the page stayed open: a click brings it back.
            if event["kind"] == "mouse" && event["type"] == "mousePressed" && self.watching() > 0 {
                self.ensure_streaming().await;
            }
            return;
        };
        self.session.touch();
        let send = |method: &'static str, params: Value| {
            let (cdp, session) = (cdp.clone(), session.clone());
            async move {
                let _ = cdp.send(method, params, Some(&session), CDP_TIMEOUT).await;
            }
        };
        let modifiers = clamp(&event["modifiers"], 0.0, 15.0);
        match event["kind"].as_str() {
            Some("mouse") => {
                let kind = event["type"].as_str().unwrap_or("");
                if !matches!(kind, "mousePressed" | "mouseReleased" | "mouseMoved" | "mouseWheel") {
                    return;
                }
                let button = event["button"].as_str().filter(|b| matches!(*b, "none" | "left" | "middle" | "right")).unwrap_or("none");
                let pressed = kind == "mousePressed" || (kind == "mouseMoved" && button != "none");
                send(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": kind,
                        "x": clamp(&event["x"], -10.0, 20000.0),
                        "y": clamp(&event["y"], -10.0, 20000.0),
                        "button": button,
                        "buttons": if pressed { 1 } else { 0 },
                        "clickCount": clamp(&event["clickCount"], 0.0, 3.0),
                        "deltaX": clamp(&event["deltaX"], -10000.0, 10000.0),
                        "deltaY": clamp(&event["deltaY"], -10000.0, 10000.0),
                        "modifiers": modifiers,
                    }),
                )
                .await;
            }
            Some("key") => {
                let kind = event["type"].as_str().unwrap_or("");
                if kind != "keyDown" && kind != "keyUp" {
                    return;
                }
                let key: String = event["key"].as_str().unwrap_or("").chars().take(32).collect();
                let code: String = event["code"].as_str().unwrap_or("").chars().take(32).collect();
                let key_code = clamp(&event["keyCode"], 0.0, 255.0);
                // Enter needs its text on keyDown to submit forms and add new lines.
                let text = (kind == "keyDown" && key == "Enter").then_some("\r");
                let mut params = json!({
                    "type": if kind == "keyDown" { if text.is_some() { "keyDown" } else { "rawKeyDown" } } else { "keyUp" },
                    "key": key, "code": code, "windowsVirtualKeyCode": key_code, "nativeVirtualKeyCode": key_code, "modifiers": modifiers,
                });
                if let Some(text) = text {
                    params["text"] = json!(text);
                    params["unmodifiedText"] = json!(text);
                }
                send("Input.dispatchKeyEvent", params).await;
            }
            Some("text") => {
                let text: String = event["text"].as_str().unwrap_or("").chars().take(10_000).collect();
                if !text.is_empty() {
                    send("Input.insertText", json!({ "text": text })).await;
                }
            }
            _ => {}
        }
    }

    pub async fn navigate(self: &Arc<Self>, action: &str, url: Option<&str>) {
        let outcome = match (action, url) {
            ("go", Some(url)) if !url.trim().is_empty() => self.session.go_to(url.trim(), false).await,
            ("new-tab", url) => self.session.go_to(url.filter(|u| !u.trim().is_empty()).unwrap_or("about:blank"), true).await,
            ("back" | "forward" | "reload", _) => self.session.history(action).await.map(|_| ()),
            _ => Ok(()),
        };
        self.lock().last_error = outcome.err();
        self.ensure_streaming().await;
    }

    pub async fn focus_tab(self: &Arc<Self>, id: &str) {
        let outcome = self.session.focus_tab(id).await;
        self.lock().last_error = outcome.err();
        self.ensure_streaming().await;
    }
}

async fn apply_viewport(cdp: &Cdp, session: &str, phone: bool) {
    let send = |method: &'static str, params: Value| async move {
        let _ = cdp.send(method, params, Some(session), CDP_TIMEOUT).await;
    };
    if phone {
        send("Emulation.setDeviceMetricsOverride", json!({ "width": 390, "height": 844, "deviceScaleFactor": 2, "mobile": true })).await;
        send("Emulation.setTouchEmulationEnabled", json!({ "enabled": true, "maxTouchPoints": 5 })).await;
    } else {
        send("Emulation.clearDeviceMetricsOverride", json!({})).await;
        send("Emulation.setTouchEmulationEnabled", json!({ "enabled": false })).await;
    }
}
