//! The DevTools protocol client: one WebSocket to the browser, commands out, events and replies back.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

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
    pub async fn connect(url: &str, on_event: impl Fn(&str, &Value, Option<&str>) -> FollowUp + Send + Sync + 'static, on_close: impl Fn() + Send + Sync + 'static) -> Result<Arc<Cdp>, String> {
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

    pub async fn close(&self) {
        let _ = self.sink.lock().await.close().await;
    }
}