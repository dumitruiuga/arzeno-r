//! Port of `agent/ChatController.ts`: the chat of one project. It speaks the page's protocol (`ExtensionMessage` out,
//! `WebviewMessage` in, both plain JSON), keeps the conversations, asks the user for approvals and runs the agent.
//!
//! Messages about a run go to every page open on the project (`subscribe`); the answer to one page's own request goes
//! to that page only (`reply`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::server::updates;
use crate::agent::memory::{MemoryStore, MemoryTarget};
use crate::agent::run::{Agent, AgentOptions, Approval, ApprovalMeta, Host};
use crate::agent::shell::{has_shell_metacharacters, is_read_only_segment, split_segments, without_harmless_redirects, BackgroundShells};
use crate::config::{agent_environment, ServerConfig};
use crate::provider::{complete, estimate_tokens, ChatRequest, ProviderError};
use crate::settings::{active_provider, context_window, normalize, output_token_budget, ProviderConfig, SettingsStore};
use crate::storage::{workspace_id, StateStore};

const EVENTS_KEPT: usize = 300;
const CONVERSATIONS_KEPT: usize = 30;
const NEW_CONVERSATION: &str = "New conversation";
const UPDATE_CHECK: &str = "arzeno.update.check";

/// What every controller of the server shares.
pub struct AppContext {
    pub settings: SettingsStore,
    pub state: StateStore,
    pub config: Arc<ServerConfig>,
    pub shells: BackgroundShells,
    /// Names and folders of the projects, for the project list and the global search.
    pub projects: Box<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync>,
    pub trusted: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Takes a project off the sidebar list (the folder stays).
    pub hide: Box<dyn Fn(&str) + Send + Sync>,
    /// Whether a project was taken off the sidebar list.
    pub hidden: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Deletes the conversations of a project (by id; the folder when the page knows it): an error when it cannot be done.
    pub delete_history: Box<dyn Fn(&str, Option<String>) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>,
    /// A path relative to the projects root, when it stays inside it.
    pub resolve_in_root: Box<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>,
    /// Whether the agent is working in a project (any project of the server, not only this controller's).
    pub working: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Sends every open page the project list again (a project started or stopped working).
    pub refresh_projects: Box<dyn Fn() + Send + Sync>,
    /// Makes a conversation the active one of another project, for the page that opens it next.
    pub open_conversation: Box<dyn Fn(&str, &str) + Send + Sync>,
    /// How the skills catalog is reached (tests replace it).
    pub store_options: crate::agent::skills::StoreOptions,
}

pub type Reply = mpsc::UnboundedSender<Value>;

enum Answer {
    Approval(Approval),
    Question(Option<String>),
    Plan(bool, Option<String>),
}

struct St {
    settings: Value,
    conversations: Vec<Value>,
    active: String,
    mode: String,
    status: String,
    auto_approve: bool,
    skip_all: bool,
    session_allows: HashSet<String>,
    /// Cards the agent waits on, shown again to a page that opens later.
    pending_prompts: Vec<(String, Value, String)>,
}

struct Run {
    cancel: CancellationToken,
    started_at: u64,
    message_index: usize,
}

struct Inner {
    name: String,
    root: PathBuf,
    workspace_id: String,
    ctx: Arc<AppContext>,
    events: broadcast::Sender<Value>,
    st: Mutex<St>,
    prompts: Mutex<HashMap<String, oneshot::Sender<Answer>>>,
    agents: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Agent>>>>,
    /// What each agent's model receives, readable while a run holds the agent.
    lives: Mutex<HashMap<String, Arc<Mutex<crate::agent::run::LiveContext>>>>,
    /// When the context circle was last sent while a reply streamed (at most about once a second).
    last_stream_context: Mutex<std::time::Instant>,
    /// Stops the element pick in progress (the chat's Cancel button).
    pick_cancel: Mutex<Option<CancellationToken>>,
    runs: Mutex<HashMap<String, Run>>,
    /// Set once the project's history was deleted or the project trashed: whoever still holds this writes nothing.
    retired: std::sync::atomic::AtomicBool,
    save_waiting: std::sync::atomic::AtomicBool,
    /// Stops the next-prompt suggestion still being written for a conversation: it holds the agent of that conversation.
    suggestions: Mutex<HashMap<String, CancellationToken>>,
    guidance: Mutex<HashMap<String, Arc<Mutex<Vec<String>>>>>,
    /// The settings the MCP servers were started with, and the servers.
    mcp: tokio::sync::Mutex<(Value, Option<Arc<crate::agent::mcp::McpBridge>>)>,
    /// Project snapshots taken before each turn: conversation -> message index -> checkpoint.
    checkpoints: Mutex<HashMap<String, HashMap<usize, String>>>,
    /// Questions shown in a dialog of the page, waiting for its answer.
    dialogs: Mutex<HashMap<String, (Value, oneshot::Sender<Value>)>>,
}

#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

fn now_ms() -> u64 {
    crate::server::auth::now_ms()
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}-{}", now_ms(), crate::server::auth::random_token(4).replace(['-', '_'], "").to_lowercase())
}

fn last_content(conversation: &Value) -> Value {
    conversation["messages"].as_array().and_then(|m| m.last()).map(|m| m["content"].clone()).unwrap_or(Value::Null)
}

fn new_conversation() -> Value {
    json!({ "id": new_id("conversation"), "title": NEW_CONVERSATION, "messages": [], "updatedAt": now_ms(), "events": [] })
}

/// Thinking is one entry that grows while streaming and is closed (not duplicated) when the final text arrives.
fn apply_thinking(events: &mut Vec<Value>, content: &str, streaming: bool) {
    let open = events.iter().rposition(|e| e["type"] == "message" && e["role"] == "thinking" && e["streaming"] == json!(true));
    let finished = json!({ "type": "message", "role": "thinking", "content": content });
    let growing = json!({ "type": "message", "role": "thinking", "content": content, "streaming": true });
    match (streaming, open) {
        (true, Some(i)) => events[i] = growing,
        (true, None) => events.push(growing),
        (false, Some(i)) => events[i] = finished,
        (false, None) => events.push(finished),
    }
}

fn retain(events: &mut Vec<Value>) {
    if events.len() > EVENTS_KEPT {
        events.drain(..events.len() - EVENTS_KEPT);
    }
}

/// The conversations that are stored: the ones used last, and always those in `in_use` (open, or with a running agent),
/// however old. Their order stays as it is.
fn conversations_to_keep(conversations: &[Value], in_use: &[String]) -> Vec<Value> {
    if conversations.len() <= CONVERSATIONS_KEPT {
        return conversations.to_vec();
    }
    let mut kept: HashSet<String> = in_use.iter().cloned().collect();
    let mut recent: Vec<&Value> = conversations.iter().collect();
    recent.sort_by_key(|c| std::cmp::Reverse(c["updatedAt"].as_u64().unwrap_or(0)));
    for conversation in recent {
        if kept.len() >= CONVERSATIONS_KEPT {
            break;
        }
        kept.insert(text(conversation, "id"));
    }
    conversations.iter().filter(|c| kept.contains(&text(c, "id"))).cloned().collect()
}

fn conversation_list(conversations: &[Value]) -> Vec<Value> {
    conversations.iter().map(|c| json!({ "id": c["id"], "title": c["title"], "updatedAt": c["updatedAt"] })).collect()
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_string()
}

/// The conversations of every project that match a query (the search panel, and the projects page through `/api/search`).
pub fn search_conversations(ctx: &AppContext, active: Option<&str>, query: &str) -> Value {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
    let (mut results, mut summaries) = (Vec::new(), Vec::new());
    for (name, path) in (ctx.projects)() {
        let id = workspace_id(&path);
        let stored: Vec<Value> = ctx.state.get(&format!("arzeno.conversations.{id}")).unwrap_or_default();
        let named = !words.is_empty() && words.iter().all(|w| name.to_lowercase().contains(w));
        let mut count = 0;
        for conversation in &stored {
            if conversation["messages"].as_array().map(Vec::is_empty).unwrap_or(true) {
                continue;
            }
            count += 1;
            if words.is_empty() {
                continue;
            }
            let title = text(conversation, "title");
            let in_title = words.iter().all(|w| title.to_lowercase().contains(w));
            let matching: Vec<&Value> = conversation["messages"].as_array().into_iter().flatten().filter(|m| words.iter().any(|w| text(m, "content").to_lowercase().contains(w))).collect();
            if !in_title && matching.is_empty() {
                continue;
            }
            let snippet = matching.first().map(|m| text(m, "content").chars().take(160).collect::<String>());
            results.push(json!({
                "workspaceId": id, "projectName": name, "projectPath": path.to_string_lossy(), "conversationId": conversation["id"], "title": title,
                "updatedAt": conversation["updatedAt"], "messageCount": conversation["messages"].as_array().map(Vec::len).unwrap_or(0),
                "matchIn": if in_title { "title" } else { "text" }, "matches": matching.len(), "snippet": snippet, "snippetRole": matching.first().map(|m| m["role"].clone())
            }));
        }
        let updated = stored.iter().filter_map(|c| c["updatedAt"].as_u64()).max().unwrap_or(0);
        if count > 0 || named || words.is_empty() {
            summaries.push(json!({ "workspaceId": id, "name": name, "path": path.to_string_lossy(), "conversations": count, "updatedAt": updated, "open": true, "active": active == Some(name.as_str()), "working": (ctx.working)(&name), "exists": path.exists() }));
        }
    }
    results.sort_by(|a, b| b["updatedAt"].as_u64().cmp(&a["updatedAt"].as_u64()));
    results.truncate(50);
    json!({ "type": "conversation-search-results", "query": query, "results": results, "projects": summaries })
}

/// What an element the user picked in the browser becomes in the chat: a description (selector, text, HTML, styles) and a
/// screenshot of it.
fn element_attachments(picked: &Value) -> Vec<Value> {
    let host = reqwest::Url::parse(picked["url"].as_str().unwrap_or("")).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| picked["url"].as_str().unwrap_or("").to_string());
    let tag = picked["tag"].as_str().unwrap_or("element");
    let id = picked["attributes"]["id"].as_str().map(|i| format!("#{i}")).unwrap_or_default();
    let label = format!("<{tag}{id}> · {host}");
    let attributes = picked["attributes"].as_object().map(|a| a.iter().map(|(k, v)| format!("{k}=\"{}\"", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let style = picked["style"].as_object().map(|s| s.iter().map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join("; ")).unwrap_or_default();
    let round = |v: &Value| v.as_f64().unwrap_or(0.0).round() as i64;
    let rect = &picked["rect"];
    let mut lines = vec![
        "Element the user picked in the browser:".to_string(),
        format!("Page: {} — {}", picked["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("(untitled)"), picked["url"].as_str().unwrap_or("")),
        format!("Selector: {}", picked["selector"].as_str().unwrap_or("")),
        format!("Tag: {tag}{}", if attributes.is_empty() { String::new() } else { format!(" ({attributes})") }),
    ];
    if let Some(text) = picked["text"].as_str().filter(|t| !t.is_empty()) {
        lines.push(format!("Text: \"{text}\""));
    }
    lines.push(format!("Box: {}×{} at ({}, {})", round(&rect["width"]), round(&rect["height"]), round(&rect["x"]), round(&rect["y"])));
    lines.push(format!("Computed style: {style}"));
    lines.push("HTML:".into());
    lines.push(picked["html"].as_str().unwrap_or("").to_string());
    lines.push("(The browser tool can act on it with selector=<the selector above>.)".into());
    let mut attachments = vec![json!({ "path": label, "kind": "element", "content": lines.join("\n") })];
    if let Some(shot) = picked["screenshot"].as_str() {
        attachments.push(json!({ "path": format!("#element-{:x}", now_ms()), "kind": "image", "content": shot }));
    }
    attachments
}

/// Removes the saved conversations of a project (its files stay).
pub fn delete_stored_conversations(ctx: &AppContext, workspace_id: &str) {
    for key in ["arzeno.conversations", "arzeno.activeConversation", "arzeno.conversation"] {
        ctx.state.update(&format!("{key}.{workspace_id}"), Value::Null);
    }
}

impl Controller {
    pub fn new(name: String, root: PathBuf, ctx: Arc<AppContext>) -> Self {
        let workspace_id = workspace_id(&root);
        let settings = normalize(ctx.settings.read());
        let mut conversations: Vec<Value> = ctx.state.get(&format!("arzeno.conversations.{workspace_id}")).unwrap_or_default();
        let wanted: Option<String> = ctx.state.get(&format!("arzeno.activeConversation.{workspace_id}"));
        if conversations.is_empty() {
            conversations.push(new_conversation());
        }
        let active = wanted.filter(|id| conversations.iter().any(|c| c["id"] == id.as_str())).unwrap_or_else(|| text(conversations.last().unwrap(), "id"));
        let mode = ctx.state.get::<String>("arzeno.selectedMode").unwrap_or_else(|| "agent".into());
        let (events, _) = broadcast::channel(1024);
        let st = St { auto_approve: settings["autoApproveTools"] == json!(true), settings, conversations, active, mode, status: "idle".into(), skip_all: false, session_allows: HashSet::new(), pending_prompts: Vec::new() };
        Self { inner: Arc::new(Inner { name, root, workspace_id, ctx, events, st: Mutex::new(st), prompts: Mutex::new(HashMap::new()), agents: Mutex::new(HashMap::new()), lives: Mutex::new(HashMap::new()), last_stream_context: Mutex::new(std::time::Instant::now()), pick_cancel: Mutex::new(None), runs: Mutex::new(HashMap::new()), retired: Default::default(), save_waiting: Default::default(), suggestions: Mutex::new(HashMap::new()), guidance: Mutex::new(HashMap::new()), mcp: tokio::sync::Mutex::new((Value::Null, None)), checkpoints: Mutex::new(HashMap::new()), dialogs: Mutex::new(HashMap::new()) }) }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.inner.events.subscribe()
    }

    pub fn is_working(&self) -> bool {
        !self.inner.runs.lock().unwrap().is_empty()
    }

    /// The id of this project's saved conversations (16 hex characters of the folder's hash).
    pub fn workspace_id(&self) -> &str {
        &self.inner.workspace_id
    }

    /// Sends this controller's pages the project list again (what is working changed in some project).
    pub fn refresh_projects(&self) {
        self.inner.emit(self.inner.projects_message());
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// The answer of a page to a dialog it was shown.
    pub fn dialog_answer(&self, id: &str, result: Value) {
        self.inner.dialog_answer(id, result);
    }

    /// Selects a conversation to open the next time the page asks (from the global search).
    pub fn select_conversation(&self, id: &str) -> bool {
        let found = {
            let mut st = self.inner.st.lock().unwrap();
            let exists = st.conversations.iter().any(|c| c["id"] == id);
            if exists {
                st.active = id.to_string();
            }
            exists
        };
        if found {
            self.inner.persist();
            self.inner.emit(self.inner.conversation_message());
            self.inner.emit(self.inner.list_message());
        }
        found
    }

    /// Stops a run when a project goes to the trash or the server shuts down.
    pub fn stop_all(&self) {
        self.inner.retired.store(true, std::sync::atomic::Ordering::SeqCst);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Some(bridge) = inner.mcp.lock().await.1.take() {
                bridge.shutdown().await;
            }
        });
        let runs: Vec<CancellationToken> = self.inner.runs.lock().unwrap().values().map(|r| r.cancel.clone()).collect();
        for token in runs.into_iter().chain(self.inner.suggestions.lock().unwrap().values().cloned()) {
            token.cancel();
        }
        let conversations: Vec<String> = self.inner.st.lock().unwrap().conversations.iter().map(|c| text(c, "id")).collect();
        for conversation in conversations {
            self.inner.ctx.shells.kill_owned(&self.inner.shell_owner(&conversation));
        }
    }

    /// One message from a page.
    pub async fn handle(&self, message: Value, reply: &Reply) {
        let inner = &self.inner;
        let send = |value: Value| {
            let _ = reply.send(value);
        };
        match message["type"].as_str().unwrap_or("") {
            "webview-ready" => {
                inner.initial_state(reply);
                // The header offers a newer version without opening Settings. Tests do not call GitHub.
                if !cfg!(test) {
                    let inner = inner.clone();
                    tokio::spawn(async move { inner.check_update(false).await });
                }
            }
            "mode-change" => {
                let mode = message["mode"].as_str().filter(|m| !m.is_empty()).unwrap_or("agent").to_string();
                inner.st.lock().unwrap().mode = mode.clone();
                inner.ctx.state.update("arzeno.selectedMode", json!(mode));
                inner.emit(inner.context_info());
            }
            "workspace-files-request" => send(json!({ "type": "workspace-files", "entries": inner.workspace_files() })),
            "background-tasks-request" => send(json!({ "type": "background-tasks", "shells": inner.ctx.shells.list() })),
            "background-shell-kill" => {
                let _ = inner.ctx.shells.kill(message["id"].as_str().unwrap_or(""));
                inner.emit(json!({ "type": "background-tasks", "shells": inner.ctx.shells.list() }));
            }
            "user-message" => inner.start_run(&message),
            "draft-change" => {
                inner.set_draft(&text(&message, "content"), message["attachments"].clone());
                inner.persist_soon();
            }
            "agent-guidance" => inner.add_guidance(&message),
            "new-conversation" => inner.new_conversation(),
            "select-conversation" => {
                let id = text(&message, "id");
                let found = inner.st.lock().unwrap().conversations.iter().any(|c| c["id"] == id.as_str());
                if found {
                    inner.st.lock().unwrap().active = id;
                    inner.persist();
                    inner.emit(inner.conversation_message());
                    inner.emit(inner.draft_message());
                    inner.emit(inner.list_message());
                    inner.emit(inner.status_message());
                    inner.emit(inner.work_message());
                    inner.emit(inner.context_info());
                }
            }
            "delete-conversation" => inner.delete_conversation(&text(&message, "id")),
            "stop-agent" => inner.stop_active(),
            "check-update" => {
                let (inner, force) = (inner.clone(), message["force"] == json!(true));
                tokio::spawn(async move { inner.check_update(force).await });
            }
            "install-update" => inner.emit(json!({ "type": "update-info", "info": updates::info(inner.ctx.state.get::<Value>(UPDATE_CHECK).as_ref(), json!({ "installMessage": updates::install_hint() })) })),
            "compress-context" => {
                let inner = inner.clone();
                tokio::spawn(async move { inner.compress().await });
            }
            "approve" => {
                if message["scope"] == "session" {
                    if let Some(key) = message["scopeKey"].as_str().filter(|k| !k.is_empty()) {
                        inner.st.lock().unwrap().session_allows.insert(key.to_string());
                    }
                }
                inner.answer(&text(&message, "id"), Answer::Approval(Approval { approved: true, feedback: None }));
            }
            "reject" => inner.answer(&text(&message, "id"), Answer::Approval(Approval { approved: false, feedback: message["feedback"].as_str().map(str::to_string) })),
            "question-answer" => inner.answer(&text(&message, "id"), Answer::Question(message["answer"].as_str().map(str::trim).filter(|a| !a.is_empty()).map(str::to_string))),
            "plan-decision" => inner.answer(&text(&message, "id"), Answer::Plan(message["approved"] == json!(true), message["feedback"].as_str().map(str::to_string))),
            "skip-all" => {
                let ids: Vec<String> = {
                    let mut st = inner.st.lock().unwrap();
                    st.skip_all = true;
                    st.pending_prompts.iter().filter(|(_, m, _)| m["type"] == "approval-request").map(|(id, _, _)| id.clone()).collect()
                };
                for id in ids {
                    inner.answer(&id, Answer::Approval(Approval { approved: false, feedback: None }));
                }
            }
            "auto-approve-change" => inner.st.lock().unwrap().auto_approve = message["enabled"] == json!(true),
            "settings-change" => inner.apply_settings(message["settings"].clone()),
            "test-provider" => inner.test_provider(message["provider"].clone()).await,
            "list-provider-models" => inner.list_provider_models(message["provider"].clone()).await,
            "undo-file-change" => inner.undo_change(&message["change"]),
            "message-action" => {
                let (role, content) = (text(&message, "role"), text(&message, "content"));
                match message["action"].as_str() {
                    Some("delete") => inner.delete_message(&role, &content),
                    Some("fork") => inner.fork_at(&role, &content),
                    Some("rewind") => {
                        // It waits for the user's answer, which arrives as a message of its own.
                        let inner = inner.clone();
                        tokio::spawn(async move { inner.rewind_to(&role, &content).await });
                    }
                    _ => {}
                }
            }
            "file-change-decision" => inner.decide_change(&message["change"], message["decision"].as_str().unwrap_or("")),
            "conversation-search" => send(inner.search(&text(&message, "query"))),
            "browser-open" => {
                // The user opened it from the chat, so no approval: the agent's own navigation still asks per site.
                let session = inner.browser_session();
                match session.show(Some(&text(&message, "url"))).await {
                    Ok(url) => send(json!({ "type": "browser-open-state", "state": "ok", "message": url })),
                    Err(error) => send(json!({ "type": "browser-open-state", "state": "error", "message": error })),
                }
            }
            "browser-pick-cancel" => {
                if let Some(token) = inner.pick_cancel.lock().unwrap().take() {
                    token.cancel();
                }
            }
            "browser-pick" => {
                send(json!({ "type": "browser-pick-state", "state": "waiting" }));
                let session = inner.browser_session();
                let url = session.active_url().await.unwrap_or_default();
                if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file:")) {
                    send(json!({ "type": "browser-pick-state", "state": "error", "message": "The browser window is open: go to the page you want, then press \"Pick element\" again." }));
                } else {
                    let token = CancellationToken::new();
                    *inner.pick_cancel.lock().unwrap() = Some(token.clone());
                    let picked = session.pick_element(&token, Duration::from_secs(300)).await;
                    inner.pick_cancel.lock().unwrap().take();
                    match picked {
                        Ok(Some(picked)) => {
                            send(json!({ "type": "attachments", "attachments": element_attachments(&picked) }));
                            send(json!({ "type": "browser-pick-state", "state": "done" }));
                        }
                        Ok(None) => send(json!({ "type": "browser-pick-state", "state": "cancelled" })),
                        Err(error) => send(json!({ "type": "browser-pick-state", "state": "error", "message": error })),
                    }
                }
            }
            "attach-file-data" => {
                use base64::Engine;
                let attachments: Vec<Value> = message["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(10)
                    .filter_map(|file| {
                        let bytes = base64::engine::general_purpose::STANDARD.decode(file["data"].as_str()?).ok()?;
                        Some(crate::agent::attachments::read_attachment(file["name"].as_str().unwrap_or("file"), &bytes, &inner.ctx.config.agent_temp))
                    })
                    .collect();
                if !attachments.is_empty() {
                    send(json!({ "type": "attachments", "attachments": attachments }));
                }
            }
            "attach-workspace-path" => {
                if let Some(attachment) = inner.workspace_attachment(&text(&message, "path"), message["kind"] == "folder") {
                    send(json!({ "type": "attachments", "attachments": [attachment] }));
                }
            }
            "pick-files" | "pick-folder" => {
                let folders = message["type"] == "pick-folder";
                let title = if folders { "Attach folder" } else { "Attach files" };
                let picked = inner.dialog(json!({ "kind": "pick-paths", "title": title, "files": !folders, "folders": folders, "many": !folders, "openLabel": title, "start": inner.name })).await;
                let attachments: Vec<Value> = picked.as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|p| (inner.ctx.resolve_in_root)(p)).filter(|p| if folders { p.is_dir() } else { p.is_file() }).take(10).map(|absolute| inner.attachment_for(&absolute)).collect();
                if !attachments.is_empty() {
                    send(json!({ "type": "attachments", "attachments": attachments }));
                }
            }
            "enhance-prompt" => {
                let content = text(&message, "content");
                if !content.trim().is_empty() {
                    match inner.enhance_prompt(content.trim()).await {
                        Ok(enhanced) => send(json!({ "type": "enhanced-prompt", "content": enhanced })),
                        Err(error) => send(json!({ "type": "error", "message": format!("Could not enhance prompt: {error}") })),
                    }
                }
            }
            "project-delete" => {
                let (id, path) = (text(&message, "workspaceId"), text(&message, "projectPath"));
                if let Err(error) = (inner.ctx.delete_history)(&id, if path.is_empty() { None } else { Some(path) }).await {
                    inner.emit(json!({ "type": "error", "message": error }));
                }
                send(inner.search(&text(&message, "query")));
            }
            "context-snapshot-request" => {
                let active = inner.active_id();
                let live = inner.lives.lock().unwrap().get(&active).cloned();
                let content = match (message["agent"].is_string(), live) {
                    (true, _) => "The context of this sub-agent is not kept: only the conversation's own context can be viewed.".to_string(),
                    (false, Some(live)) if !live.lock().unwrap_or_else(|e| e.into_inner()).system.is_empty() => live.lock().unwrap_or_else(|e| e.into_inner()).snapshot(),
                    _ => "Nothing has been sent to the model in this conversation yet: the context shows after the first request.".to_string(),
                };
                let settings = inner.st.lock().unwrap().settings.clone();
                let redactor = active_provider(&settings).and_then(|p| crate::agent::redact::Redactor::for_settings(&settings, &crate::provider::effective_base_url(&p), &inner.root));
                let content = match &redactor {
                    Some(redactor) if message["masked"] == json!(true) => redactor.mask_text(&content),
                    _ => content,
                };
                let mut reply = json!({ "type": "context-snapshot", "content": content, "redacting": redactor.is_some() });
                if let Some(agent) = message["agent"].as_str() {
                    reply["agent"] = json!(agent);
                }
                send(reply);
            }
            "refresh-store" => {
                inner.emit(inner.store_items_message());
                inner.store_status("Local store loaded. Use the agent to search online skills with search_skills.", false);
            }
            kind @ ("install-store-item" | "uninstall-store-item" | "check-store-update" | "update-store-item" | "search-store") => inner.store_action(kind, &message).await,
            "remove-installed" => inner.remove_installed(&text(&message, "path")),
            "get-memory" => inner.emit(inner.memory_message()),
            "remove-memory" => {
                let target = if message["target"] == json!("user") { MemoryTarget::User } else { MemoryTarget::Project };
                if let Err(error) = inner.memory().remove(target, &text(&message, "entry")) {
                    inner.emit(json!({ "type": "error", "message": format!("Could not change memory: {error}") }));
                }
                inner.emit(inner.memory_message());
            }
            // The sidebar: the page asks, the server tells it where to go (as the TypeScript server does).
            "open-folder" => inner.emit(json!({ "__srv": { "type": "new-project" } })),
            "project-switch" => {
                if let Some(name) = inner.project_named_by_path(&text(&message, "path")) {
                    inner.emit(json!({ "__srv": { "type": "navigate", "project": name } }));
                }
            }
            "project-remove" => {
                if let Some(name) = inner.project_named_by_path(&text(&message, "path")) {
                    if name != inner.name {
                        (inner.ctx.hide)(&name);
                        inner.emit(inner.projects_message());
                    }
                }
            }
            "conversation-open" => {
                let id = text(&message, "conversationId");
                let target = inner.project_named_by_path(&text(&message, "projectPath")).unwrap_or_else(|| inner.name.clone());
                if target == inner.name {
                    inner.select_conversation_id(&id);
                } else {
                    (inner.ctx.open_conversation)(&target, &id);
                    inner.emit(json!({ "__srv": { "type": "navigate", "project": target } }));
                }
            }
            // Desktop and VS Code only, or not available in this server yet: the page copes without an answer.
            _ => {}
        }
    }
}

impl Inner {
    fn emit(&self, message: Value) {
        let _ = self.events.send(message);
    }

    fn active_id(&self) -> String {
        self.st.lock().unwrap().active.clone()
    }

    /// A message written while the agent works: the model gets it at its next step, every page open on the project shows
    /// it, and it stays in the conversation. When the run ended meanwhile it starts a new one, so it is not lost.
    fn add_guidance(self: &Arc<Self>, message: &Value) {
        let note = text(message, "content");
        if note.trim().is_empty() {
            return;
        }
        let active = self.active_id();
        if !self.runs.lock().unwrap().contains_key(&active) {
            let mode = self.st.lock().unwrap().mode.clone();
            let mut request = message.clone();
            request["mode"] = json!(mode);
            request["attachments"] = message["references"].clone();
            self.start_run(&request);
            self.emit(self.conversation_message());
            return;
        }
        self.guidance_for(&active).lock().unwrap().push(note.clone());
        // Marked: it is not one of the conversation's messages, so fork and rewind do not count it.
        let mut event = json!({ "type": "message", "role": "user", "content": format!("Suggestion: {note}"), "guidance": true });
        if message["references"].as_array().is_some_and(|r| !r.is_empty()) {
            event["references"] = message["references"].clone();
        }
        self.with_conversation(&active, |c| {
            if let Some(events) = c["events"].as_array_mut() {
                events.push(event.clone());
                retain(events);
            }
        });
        self.persist();
        self.emit(json!({ "type": "guidance-added", "message": event }));
    }

    fn guidance_for(&self, conversation: &str) -> Arc<Mutex<Vec<String>>> {
        self.guidance.lock().unwrap().entry(conversation.to_string()).or_default().clone()
    }

    fn with_conversation<R>(&self, id: &str, change: impl FnOnce(&mut Value) -> R) -> Option<R> {
        let mut st = self.st.lock().unwrap();
        st.conversations.iter_mut().find(|c| c["id"] == id).map(change)
    }

    /// What is typed but not sent, kept in its own conversation.
    fn set_draft(&self, content: &str, attachments: Value) {
        self.with_conversation(&self.active_id(), |c| {
            c["draftContent"] = json!(content);
            c["draftAttachments"] = if attachments.is_array() { attachments } else { json!([]) };
        });
    }

    fn draft_message(&self) -> Value {
        let (content, attachments) = self.with_conversation(&self.active_id(), |c| (text(c, "draftContent"), c["draftAttachments"].clone())).unwrap_or_default();
        json!({ "type": "draft", "content": content, "attachments": if attachments.is_array() { attachments } else { json!([]) } })
    }

    /// Saves once the typing pauses, not on every key.
    fn persist_soon(self: &Arc<Self>) {
        if self.save_waiting.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let inner = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            inner.save_waiting.store(false, std::sync::atomic::Ordering::SeqCst);
            inner.persist();
        });
    }

    fn persist(&self) {
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut in_use: Vec<String> = self.runs.lock().unwrap().keys().cloned().collect();
        let (list, active) = {
            let st = self.st.lock().unwrap();
            in_use.push(st.active.clone());
            (conversations_to_keep(&st.conversations, &in_use), st.active.clone())
        };
        self.ctx.state.update(&format!("arzeno.conversations.{}", self.workspace_id), Value::Array(list));
        self.ctx.state.update(&format!("arzeno.activeConversation.{}", self.workspace_id), json!(active));
    }

    fn conversation_message(&self) -> Value {
        let st = self.st.lock().unwrap();
        let conversation = st.conversations.iter().find(|c| c["id"] == st.active.as_str());
        let mut message = json!({ "type": "conversation", "messages": conversation.map(|c| c["messages"].clone()).unwrap_or(json!([])), "events": conversation.map(|c| c["events"].clone()).unwrap_or(json!([])) });
        // The suggestions come back with the conversation while what they followed is still its last message.
        if let Some(c) = conversation.filter(|c| c["suggestions"]["after"].is_string() && c["suggestions"]["after"] == last_content(c)) {
            message["suggestions"] = c["suggestions"]["items"].clone();
        }
        message
    }

    fn list_message(&self) -> Value {
        let st = self.st.lock().unwrap();
        json!({ "type": "conversation-list", "conversations": conversation_list(&st.conversations), "activeId": st.active })
    }

    fn status_message(&self) -> Value {
        let st = self.st.lock().unwrap();
        let running = self.runs.lock().unwrap().contains_key(&st.active);
        json!({ "type": "agent-status", "status": if running && st.status == "idle" { "thinking".to_string() } else if running { st.status.clone() } else { "idle".to_string() } })
    }

    fn work_message(&self) -> Value {
        let active = self.active_id();
        let runs = self.runs.lock().unwrap();
        let run = runs.get(&active);
        json!({ "type": "conversation-work", "conversationId": active, "messageIndex": run.map(|r| r.message_index as i64).unwrap_or(-1), "active": run.is_some(), "startedAt": run.map(|r| r.started_at) })
    }

    fn context_info(&self) -> Value {
        // What the model receives, as the agent publishes it: readable while a run holds the agent, and with the tool
        // results in it (the bulk of a long session), which the visible messages do not have.
        let live = {
            let st = self.st.lock().unwrap();
            self.lives.lock().unwrap().get(&st.active).cloned().map(|l| (l, context_window(&st.settings)))
        };
        if let Some((live, window)) = live {
            let live = live.lock().unwrap_or_else(|e| e.into_inner());
            if !live.system.is_empty() {
                let (messages, results, fixed) = live.tokens();
                return json!({ "type": "context-info", "usedTokens": messages + results + fixed, "maxTokens": window, "reservedTokens": output_token_budget(window), "messagesTokens": messages, "toolTokens": results, "systemTokens": fixed });
            }
        }
        let (settings, messages, mode, history) = {
            let st = self.st.lock().unwrap();
            let messages = st.conversations.iter().find(|c| c["id"] == st.active.as_str()).map(|c| c["messages"].to_string()).unwrap_or_default();
            // The agent's own history is what the model actually receives (compaction rewrites it); the visible
            // messages are only a fallback for a conversation whose agent was not built yet.
            let history = self.agents.lock().unwrap().get(&st.active).and_then(|a| a.try_lock().ok()).map(|a| a.history().iter().map(|m| m.to_string()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
            (st.settings.clone(), messages, st.mode.clone(), history)
        };
        let tools = crate::agent::tools_for_mode(&mode, true);
        let window = context_window(&settings);
        let (messages_tokens, tool_tokens, system_tokens) = if history.is_empty() {
            (estimate_tokens(&messages), estimate_tokens(&Value::Array(tools).to_string()), 2500)
        } else {
            (estimate_tokens(&history), estimate_tokens(&Value::Array(tools).to_string()), 2500)
        };
        json!({ "type": "context-info", "usedTokens": messages_tokens + tool_tokens + system_tokens, "maxTokens": window, "reservedTokens": output_token_budget(window), "messagesTokens": messages_tokens, "toolTokens": tool_tokens, "systemTokens": system_tokens })
    }

    /// The reply (or reasoning) being generated: the context viewer shows it, and the circle grows with it (about once
    /// a second, not with every token).
    fn stream_context(&self, conversation: &str, reply: Option<&str>, reasoning: Option<&str>) {
        if let Some(live) = self.lives.lock().unwrap().get(conversation) {
            let mut live = live.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(reply) = reply {
                live.reply = reply.to_string();
            }
            if let Some(reasoning) = reasoning {
                live.reasoning = reasoning.to_string();
            }
        }
        let due = {
            let mut last = self.last_stream_context.lock().unwrap();
            let due = last.elapsed() >= Duration::from_millis(1000);
            if due {
                *last = std::time::Instant::now();
            }
            due
        };
        if due && self.active_id() == conversation {
            self.emit(self.context_info());
        }
    }

    /// The attachment for a file or folder: the page shows its path, the model gets its text (or a folder listing).
    fn attachment_for(&self, absolute: &Path) -> Value {
        let display = absolute.strip_prefix(self.root.canonicalize().unwrap_or_else(|_| self.root.clone())).or_else(|_| absolute.strip_prefix(&self.root)).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| absolute.to_string_lossy().into_owned());
        if absolute.is_dir() {
            let mut entries = Vec::new();
            fn walk(dir: &Path, base: &Path, depth: usize, entries: &mut Vec<String>) {
                if depth > 3 || entries.len() >= 200 {
                    return;
                }
                let Ok(read) = std::fs::read_dir(dir) else { return };
                let mut children: Vec<_> = read.filter_map(|e| e.ok()).collect();
                children.sort_by_key(|e| e.file_name());
                for entry in children {
                    if entries.len() >= 200 {
                        return;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if ["node_modules", ".git", "out", ".arzeno"].contains(&name.as_str()) {
                        continue;
                    }
                    let path = entry.path();
                    let relative = path.strip_prefix(base).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or(name);
                    entries.push(if path.is_dir() { format!("{relative}/") } else { relative });
                    if path.is_dir() {
                        walk(&path, base, depth + 1, entries);
                    }
                }
            }
            walk(absolute, absolute, 0, &mut entries);
            return json!({ "path": display, "kind": "folder", "content": entries.join("\n") });
        }
        crate::agent::attachments::read_attachment_file(absolute, &display, &self.ctx.config.agent_temp)
    }

    /// A file or folder of this project (from an @ mention or the workspace search), refusing paths that leave it.
    fn workspace_attachment(&self, relative: &str, folder: bool) -> Option<Value> {
        let root = self.root.canonicalize().ok()?;
        let absolute = self.root.join(relative.trim_start_matches(['/', '\\'])).canonicalize().ok()?;
        (absolute.starts_with(&root) && absolute != root && if folder { absolute.is_dir() } else { absolute.is_file() }).then(|| self.attachment_for(&absolute))
    }

    /// "Enhance prompt": the active model rewrites what the user typed to be clearer for a coding agent.
    async fn enhance_prompt(&self, prompt: &str) -> Result<String, String> {
        let settings = self.st.lock().unwrap().settings.clone();
        crate::agent::run::ask_model(&settings, &self.root, "Rewrite the user prompt to be clearer, more specific, and easier for a coding agent to execute. Preserve the original intent, constraints, language, and requested output. Add useful acceptance criteria only when implied by the request. Return only the rewritten prompt, with no preamble, explanation, quotes, or markdown fences.", prompt, 0.3).await
    }

    /// The agent's browser (one window for the whole server).
    fn browser_session(&self) -> Arc<crate::agent::browser::BrowserSession> {
        crate::agent::browser::shared(agent_environment(&self.ctx.config.agent_home, &self.ctx.config.agent_temp))
    }

    fn project_named_by_path(&self, path: &str) -> Option<String> {
        let wanted = Path::new(path);
        (self.ctx.projects)().into_iter().find(|(_, folder)| folder == wanted || folder.to_string_lossy() == path).map(|(name, _)| name)
    }

    /// Makes an existing conversation the active one and sends the page what it shows for it.
    fn select_conversation_id(&self, id: &str) -> bool {
        let found = self.st.lock().unwrap().conversations.iter().any(|c| c["id"] == id);
        if found {
            self.st.lock().unwrap().active = id.to_string();
            self.persist();
            self.emit(self.conversation_message());
            self.emit(self.draft_message());
            self.emit(self.list_message());
            self.emit(self.status_message());
            self.emit(self.work_message());
            self.emit(self.context_info());
        }
        found
    }

    fn projects_message(&self) -> Value {
        let working = !self.runs.lock().unwrap().is_empty();
        let projects: Vec<Value> = (self.ctx.projects)().into_iter().filter(|(name, _)| *name == self.name || !(self.ctx.hidden)(name)).map(|(name, path)| json!({ "name": name, "path": path.to_string_lossy(), "active": name == self.name, "working": if name == self.name { working } else { (self.ctx.working)(&name) } })).collect();
        json!({ "type": "projects", "projects": projects })
    }

    fn workspace_files(&self) -> Vec<Value> {
        let skipped = ["node_modules", ".git", "dist", "out", "build", ".next", "target", "__pycache__", ".venv", "bin", "obj"];
        walkdir::WalkDir::new(&self.root)
            .max_depth(6)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !(e.file_type().is_dir() && skipped.contains(&e.file_name().to_string_lossy().as_ref())))
            .flatten()
            .filter(|e| e.depth() > 0)
            .take(2000)
            .map(|e| json!({ "path": e.path().strip_prefix(&self.root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default(), "kind": if e.file_type().is_dir() { "folder" } else { "file" } }))
            .collect()
    }

    fn initial_state(&self, reply: &Reply) {
        let send = |value: Value| {
            let _ = reply.send(value);
        };
        send(json!({ "type": "ready" }));
        send(json!({ "type": "host-info", "kind": "web", "workspace": self.root.to_string_lossy() }));
        send(self.projects_message());
        let (mode, settings, pending) = {
            let st = self.st.lock().unwrap();
            (st.mode.clone(), st.settings.clone(), st.pending_prompts.iter().map(|(_, m, _)| m.clone()).collect::<Vec<_>>())
        };
        send(json!({ "type": "selected-mode", "mode": mode }));
        send(json!({ "type": "settings", "settings": settings }));
        send(self.conversation_message());
        send(self.work_message());
        send(self.status_message());
        send(self.draft_message());
        send(self.context_info());
        // The agent is still waiting for these answers: a page that opens later gets the cards again.
        for card in pending {
            send(card);
        }
        send(self.agents_message());
        send(self.installed_items_message());
        send(self.store_items_message());
        send(json!({ "type": "store-status", "message": "Local store loaded. Use the agent to search online skills with search_skills." }));
        send(self.list_message());
        let pending: Vec<Value> = self.dialogs.lock().unwrap().iter().map(|(id, (dialog, _))| json!({ "__srv": { "type": "host-dialog", "id": id, "project": self.name, "dialog": dialog } })).collect();
        for dialog in pending {
            send(dialog);
        }
    }

    // ===== Conversations =====

    fn new_conversation(&self) {
        {
            let mut st = self.st.lock().unwrap();
            // An empty conversation is reused instead of piling up.
            let empty = st.conversations.iter().find(|c| c["messages"].as_array().map(Vec::is_empty).unwrap_or(true) && c["title"] == NEW_CONVERSATION).map(|c| text(c, "id"));
            match empty {
                Some(id) => st.active = id,
                None => {
                    let fresh = new_conversation();
                    st.active = text(&fresh, "id");
                    st.conversations.push(fresh);
                }
            }
        }
        self.persist();
        for message in [self.conversation_message(), self.draft_message(), self.list_message(), self.status_message(), self.work_message(), self.context_info()] {
            self.emit(message);
        }
    }

    fn delete_conversation(&self, id: &str) {
        if self.runs.lock().unwrap().contains_key(id) {
            if let Some(run) = self.runs.lock().unwrap().get(id) {
                run.cancel.cancel();
            }
        }
        {
            let mut st = self.st.lock().unwrap();
            st.conversations.retain(|c| c["id"] != id);
            if st.conversations.is_empty() {
                st.conversations.push(new_conversation());
            }
            if st.active == id {
                st.active = text(st.conversations.last().unwrap(), "id");
            }
        }
        self.cancel_suggestion(id);
        self.ctx.shells.kill_owned(&self.shell_owner(id));
        self.agents.lock().unwrap().remove(id);
        self.persist();
        for message in [self.conversation_message(), self.draft_message(), self.list_message(), self.status_message(), self.work_message(), self.context_info()] {
            self.emit(message);
        }
    }

    fn push_message(&self, conversation: &str, message: Value) {
        self.with_conversation(conversation, |c| {
            let mut events = c["events"].as_array().cloned().unwrap_or_default();
            // A streamed reply is replaced by its final text.
            if message["role"] == "agent" {
                if let Some(i) = events.iter().rposition(|e| e["type"] == "message" && e["role"] == "agent" && e["streaming"] == json!(true)) {
                    events.remove(i);
                }
            }
            let mut event = message.clone();
            event["type"] = json!("message");
            events.push(event);
            retain(&mut events);
            c["events"] = Value::Array(events);
            if let Some(messages) = c["messages"].as_array_mut() {
                messages.push(message.clone());
            }
            if c["title"] == NEW_CONVERSATION && message["role"] == "user" {
                let title: String = text(&message, "content").chars().take(42).collect();
                if !title.trim().is_empty() {
                    c["title"] = json!(title);
                }
            }
            c["updatedAt"] = json!(now_ms());
        });
    }

    fn push_event(&self, conversation: &str, event: Value) {
        self.with_conversation(conversation, |c| {
            let mut events = c["events"].as_array().cloned().unwrap_or_default();
            events.push(event);
            retain(&mut events);
            c["events"] = Value::Array(events);
            c["updatedAt"] = json!(now_ms());
        });
    }

    // ===== Running the agent =====

    fn agent_for(self: &Arc<Self>, conversation: &str) -> Arc<tokio::sync::Mutex<Agent>> {
        if let Some(agent) = self.agents.lock().unwrap().get(conversation) {
            return agent.clone();
        }
        let (settings, messages) = {
            let st = self.st.lock().unwrap();
            let messages = st.conversations.iter().find(|c| c["id"] == conversation).and_then(|c| c["messages"].as_array().cloned()).unwrap_or_default();
            (st.settings.clone(), messages)
        };
        let config = &self.ctx.config;
        let options = AgentOptions {
            env: agent_environment(&config.agent_home, &config.agent_temp),
            shell_owner: self.shell_owner(conversation),
            host_name: "the Arzeno web app".into(),
            reserved_ports: vec![config.port],
            trusted: (self.ctx.trusted)(&self.name),
            home: Some(config.agent_home.clone()),
            memory_home: Some(config.server_home.clone()),
            retry_base: Duration::from_secs(2),
            subagent: None,
            web: Default::default(),
            store: self.ctx.store_options.clone(),
            browser_reserved: vec![config.port],
        };
        let mut agent = Agent::new(self.root.clone(), settings, options, self.ctx.shells.clone());
        // The run just started has its prompt in the conversation already: the agent adds it itself.
        let pending = messages.last().is_some_and(|m| m["role"] == "user");
        agent.restore(&messages[..messages.len() - usize::from(pending)]);
        agent.guidance = self.guidance_for(conversation);
        // Weak: the agent is kept by this controller, so a strong link would keep both alive for good.
        let (inner, current) = (Arc::downgrade(self), conversation.to_string());
        agent.set_past_conversations(Arc::new(move || {
            inner.upgrade().map(|inner| inner.st.lock().unwrap().conversations.iter().filter(|c| c["id"] != current.as_str()).cloned().collect()).unwrap_or_default()
        }));
        self.lives.lock().unwrap().insert(conversation.to_string(), agent.live.clone());
        let agent = Arc::new(tokio::sync::Mutex::new(agent));
        self.agents.lock().unwrap().insert(conversation.to_string(), agent.clone());
        agent
    }

    fn start_run(self: &Arc<Self>, message: &Value) {
        let conversation = self.active_id();
        if self.runs.lock().unwrap().contains_key(&conversation) {
            self.emit(json!({ "type": "error", "message": "Agent is already running." }));
            return;
        }
        let content = text(message, "content");
        let attachments = message["attachments"].as_array().cloned().unwrap_or_default();
        let mode = message["mode"].as_str().filter(|m| !m.is_empty()).unwrap_or("agent").to_string();
        {
            let mut st = self.st.lock().unwrap();
            st.skip_all = false;
            st.mode = mode.clone();
            st.status = "thinking".into();
        }
        self.set_draft("", json!([]));
        let mut user = json!({ "role": "user", "content": content });
        if !attachments.is_empty() {
            user["references"] = Value::Array(attachments.clone());
        }
        let index = self.with_conversation(&conversation, |c| c["messages"].as_array().map(Vec::len).unwrap_or(0)).unwrap_or(0);
        self.push_message(&conversation, user);
        // A new request does not wait behind a suggestion still being written.
        self.cancel_suggestion(&conversation);
        let cancel = CancellationToken::new();
        self.runs.lock().unwrap().insert(conversation.clone(), Run { cancel: cancel.clone(), started_at: now_ms(), message_index: index });
        self.persist();
        self.emit(self.work_message());
        self.emit(json!({ "type": "agent-status", "status": "thinking" }));
        (self.ctx.refresh_projects)();
        self.emit(self.list_message());
        self.emit(self.context_info());

        let agent = self.agent_for(&conversation);
        let me = self.clone();
        let specialist = crate::agent::specialists::mode_instructions(&mode, &self.root, (self.ctx.trusted)(&self.name), Some(&self.ctx.config.agent_home));
        tokio::spawn(async move {
            let host = RunHost { inner: me.clone(), conversation: conversation.clone() };
            let settings = me.st.lock().unwrap().settings.clone();
            if let Some(snapshots) = me.snapshots() {
                if let Some(id) = snapshots.checkpoint(&format!("before message {index}")).await {
                    me.checkpoints.lock().unwrap().entry(conversation.clone()).or_default().insert(index, id);
                }
            }
            let bridge = me.ensure_mcp().await;
            {
                let mut agent = agent.lock().await;
                agent.update_settings(settings);
                agent.set_mcp(bridge);
                agent.run(&content, &mode, &attachments, &specialist, &host, &cancel).await;
            }
            // Whatever way the run ended, it is over: the page must not keep showing work.
            // Registered before the run is removed, so the next request always finds it.
            let suggestion = CancellationToken::new();
            me.suggestions.lock().unwrap().insert(conversation.clone(), suggestion.clone());
            me.runs.lock().unwrap().remove(&conversation);
            me.finish_run(&conversation);
            let next = agent.lock().await.next_prompt_request();
            let Some(next) = next else { return };
            let suggestions = next.ask(&suggestion).await;
            if !suggestions.is_empty() && !suggestion.is_cancelled() && me.active_id() == conversation {
                if let Some(record) = me.st.lock().unwrap().conversations.iter_mut().find(|c| c["id"] == conversation.as_str()) {
                    record["suggestions"] = json!({ "after": last_content(record), "items": suggestions });
                }
                me.persist();
                me.emit(json!({ "type": "prompt-suggestion", "suggestions": suggestions }));
            }
        });
    }

    /// Who the background commands of a conversation belong to: Stop ends those and leaves the others running.
    fn shell_owner(&self, conversation: &str) -> String {
        format!("{}/{conversation}", self.workspace_id)
    }

    fn cancel_suggestion(&self, conversation: &str) {
        if let Some(token) = self.suggestions.lock().unwrap().remove(conversation) {
            token.cancel();
        }
    }

    fn finish_run(&self, conversation: &str) {
        self.persist();
        let cleared: Vec<String> = {
            let mut st = self.st.lock().unwrap();
            let ids: Vec<String> = st.pending_prompts.iter().filter(|(_, _, owner)| owner == conversation).map(|(id, _, _)| id.clone()).collect();
            st.pending_prompts.retain(|(_, _, owner)| owner != conversation);
            if st.active == conversation {
                st.status = "idle".into();
            }
            ids
        };
        for id in cleared {
            self.prompts.lock().unwrap().remove(&id);
        }
        if self.active_id() == conversation {
            self.emit(json!({ "type": "agent-status", "status": if self.st.lock().unwrap().status == "error" { "error" } else { "idle" } }));
        }
        self.emit(json!({ "type": "conversation-work", "conversationId": conversation, "messageIndex": -1, "active": false }));
        self.emit(self.context_info());
        self.emit(json!({ "type": "background-tasks", "shells": self.ctx.shells.list() }));
        (self.ctx.refresh_projects)();
        self.emit(self.projects_message());
    }

    fn stop_active(&self) {
        let active = self.active_id();
        if let Some(run) = self.runs.lock().unwrap().get(&active) {
            run.cancel.cancel();
        }
        self.cancel_suggestion(&active);
        // Whoever the agent waits for will not answer now.
        let waiting: Vec<(String, Value, String)> = {
            let mut st = self.st.lock().unwrap();
            let (mine, others) = std::mem::take(&mut st.pending_prompts).into_iter().partition(|(_, _, owner)| *owner == active);
            st.pending_prompts = others;
            mine
        };
        for (id, card, _) in waiting {
            let answer = match card["type"].as_str() {
                Some("question-request") => Answer::Question(None),
                Some("plan-request") => Answer::Plan(false, None),
                _ => Answer::Approval(Approval::default()),
            };
            if let Some(tx) = self.prompts.lock().unwrap().remove(&id) {
                let _ = tx.send(answer);
            }
        }
        self.ctx.shells.kill_owned(&self.shell_owner(&active));
        self.emit(json!({ "type": "prompts-cancelled" }));
        self.emit(json!({ "type": "background-tasks", "shells": self.ctx.shells.list() }));
    }

    fn answer(&self, id: &str, answer: Answer) {
        self.st.lock().unwrap().pending_prompts.retain(|(p, _, _)| p != id);
        if let Some(tx) = self.prompts.lock().unwrap().remove(id) {
            let _ = tx.send(answer);
        }
    }

    /// The About section's update check. A check from the last 12 hours is reused unless forced.
    async fn check_update(&self, force: bool) {
        let send = |checked: Option<&Value>, extra: Value| self.emit(json!({ "type": "update-info", "info": updates::info(checked, extra) }));
        let cached = self.ctx.state.get::<Value>(UPDATE_CHECK);
        if !force && cached.as_ref().and_then(|c| c["checkedAt"].as_u64()).is_some_and(|at| now_ms().saturating_sub(at) < updates::CHECK_INTERVAL_MS) {
            return send(cached.as_ref(), json!({}));
        }
        send(cached.as_ref(), json!({ "checking": true }));
        match updates::fetch().await {
            Ok(releases) => {
                let checked = updates::result(&releases, updates::CURRENT, now_ms());
                self.ctx.state.update(UPDATE_CHECK, checked.clone());
                send(Some(&checked), json!({}));
            }
            Err(error) => send(cached.as_ref(), json!({ "error": format!("Could not check for updates ({error}). The releases are on {}.", updates::RELEASES_PAGE) })),
        }
    }

    async fn compress(self: &Arc<Self>) {
        let active = self.active_id();
        if self.runs.lock().unwrap().contains_key(&active) {
            return;
        }
        let agent = self.agent_for(&active);
        // Busy with an earlier summary: pressing the button again changes nothing.
        let Ok(mut agent) = agent.try_lock() else { return };
        self.cancel_suggestion(&active);
        // Kept with the suggestions: a new request or Stop ends the summary the same way, and nothing changes.
        let cancel = CancellationToken::new();
        self.suggestions.lock().unwrap().insert(active.clone(), cancel.clone());
        self.emit(json!({ "type": "agent-status", "status": "thinking" }));
        self.emit(json!({ "type": "agent-message", "role": "thinking", "content": "Summarizing the conversation (this can take a while on slow models)..." }));
        let done = agent.summarize_history(&cancel, &mut |text, streaming| self.emit(json!({ "type": "agent-message", "role": "thinking", "content": text, "streaming": streaming }))).await;
        drop(agent);
        let outcome = match &done {
            Ok(Some(_)) => {
                "Context compressed into a summary.".to_string()
            }
            Ok(None) => "Context is already compact.".to_string(),
            Err(error) => format!("The context was left unchanged: {error}"),
        };
        self.emit(json!({ "type": "tool-log", "tool": "context", "content": outcome }));
        self.emit(json!({ "type": "agent-status", "status": "idle" }));
        self.emit(self.context_info());
    }

    // ===== Settings and providers =====

    fn apply_settings(&self, settings: Value) {
        if !settings.is_object() {
            return;
        }
        let settings = normalize(settings);
        if let Err(error) = self.ctx.settings.write(&settings) {
            self.emit(json!({ "type": "error", "message": format!("Could not save settings: {error}") }));
            return;
        }
        let fresh = normalize(self.ctx.settings.read());
        {
            let mut st = self.st.lock().unwrap();
            st.auto_approve = fresh["autoApproveTools"] == json!(true);
            st.settings = fresh.clone();
        }
        self.emit(json!({ "type": "settings", "settings": fresh }));
        self.emit(self.context_info());
    }

    fn provider_of(provider: &Value) -> ProviderConfig {
        let one = json!({ "providers": [provider], "activeProviderId": provider["id"] });
        active_provider(&one).unwrap_or(ProviderConfig { id: String::new(), name: String::new(), kind: String::new(), base_url: String::new(), model: String::new(), api_key: String::new() })
    }

    async fn test_provider(&self, provider: Value) {
        let config = Self::provider_of(&provider);
        let status = |state: &str, message: String| self.emit(json!({ "type": "provider-status", "providerId": config.id, "state": state, "message": message }));
        status("loading", "Connecting...".into());
        let request = ChatRequest { messages: vec![json!({ "role": "user", "content": "Reply with the single word: ok" })], max_tokens: Some(16), ..Default::default() };
        let result = complete(&reqwest::Client::new(), &config, &request, true, Duration::from_secs(30), &CancellationToken::new(), &mut |_| {}).await;
        match result {
            Ok(done) => status("ok", format!("Connected to {}{}", config.model, if done.content.trim().is_empty() { String::new() } else { format!(": {}", done.content.trim().chars().take(60).collect::<String>()) })),
            Err(ProviderError::Cancelled) => status("error", "Stopped.".into()),
            Err(error) => status("error", error.to_string()),
        }
    }

    async fn list_provider_models(&self, provider: Value) {
        let config = Self::provider_of(&provider);
        let config = ProviderConfig { base_url: crate::provider::effective_base_url(&config), ..config };
        let answer = |models: Vec<Value>, error: Option<String>| self.emit(json!({ "type": "provider-models", "providerId": config.id, "models": models, "error": error }));
        let anthropic = config.kind == "Anthropic";
        let url = if anthropic { crate::provider::anthropic_url(&config.base_url, "models") } else { format!("{}/models", config.base_url.trim().trim_end_matches('/')) };
        let mut request = reqwest::Client::new().get(url).timeout(Duration::from_secs(20));
        if anthropic {
            request = request.header("anthropic-version", "2023-06-01").header("x-api-key", &config.api_key);
        } else if !config.api_key.is_empty() {
            request = request.bearer_auth(&config.api_key);
        }
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => return answer(Vec::new(), Some(format!("Could not reach {}: {e}", config.base_url))),
        };
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return answer(Vec::new(), Some(body["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| format!("The server answered {status}."))));
        }
        let listing = body["data"].as_array().or_else(|| body["models"].as_array()).cloned().unwrap_or_default();
        let probe_url = (!anthropic).then_some(config.base_url.as_str());
        let mut models = crate::agent::model_window::with_context_lengths(&listing, probe_url, &config.api_key).await;
        if anthropic {
            models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        }
        answer(models, None);
    }

    // ===== Changes made by the agent =====

    /// Puts a file back as the agent's change found it; never outside the project.
    fn restore_change(&self, change: &Value) -> Result<(), String> {
        let path = text(change, "filePath");
        {
            let target = self.root.join(path.replace('\\', "/"));
            let allowed = crate::server::file_service::FileService::default().resolve(&self.root, &path).map_err(|e| e.message)?;
            if allowed != target && allowed.canonicalize().ok() != target.canonicalize().ok() {
                return Err("That path is outside the project.".into());
            }
            if change["created"] == json!(true) {
                if allowed.exists() {
                    std::fs::remove_file(&allowed).map_err(|e| e.to_string())?;
                }
            } else {
                if let Some(parent) = allowed.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                std::fs::write(&allowed, text(change, "oldContent")).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }

    fn undo_change(&self, change: &Value) {
        let path = text(change, "filePath");
        match self.restore_change(change) {
            Ok(()) => self.decide_change(change, "undone"),
            Err(error) => self.emit(json!({ "type": "error", "message": format!("Could not undo the change to {path}: {error}") })),
        }
    }

    fn decide_change(&self, change: &Value, decision: &str) {
        if !matches!(decision, "kept" | "skipped" | "undone") {
            return;
        }
        let active = self.active_id();
        self.with_conversation(&active, |c| {
            if let Some(events) = c["events"].as_array_mut() {
                // Every open change of the file, as the page does: else the earlier ones come back after a reload.
                for event in events.iter_mut().filter(|e| e["type"] == "file-change" && e["change"]["filePath"] == change["filePath"] && e["decision"].is_null()) {
                    event["decision"] = json!(decision);
                }
            }
        });
        self.persist();
    }

    // ===== Search =====

    fn search(&self, query: &str) -> Value {
        search_conversations(&self.ctx, Some(&self.name), query)
    }

    // ===== Actions on one message =====

    /// A question to the user in a dialog of the page (the srv channel's `host-dialog`); true when they confirmed.
    async fn confirm(&self, message: &str, detail: &str, action: &str) -> bool {
        self.dialog(json!({ "kind": "confirm", "message": message, "detail": detail, "action": action })).await == json!(true)
    }

    /// A dialog of the page (the in-page overlays of the web host): shown to every page open on the project until one answers.
    async fn dialog(&self, dialog: Value) -> Value {
        let id = new_id("dialog");
        let (tx, rx) = oneshot::channel();
        self.dialogs.lock().unwrap().insert(id.clone(), (dialog.clone(), tx));
        self.emit(json!({ "__srv": { "type": "host-dialog", "id": id, "project": self.name, "dialog": dialog } }));
        let answer = rx.await.unwrap_or(Value::Null);
        self.dialogs.lock().unwrap().remove(&id);
        self.emit(json!({ "__srv": { "type": "host-dialog-closed", "id": id } }));
        answer
    }

    fn dialog_answer(&self, id: &str, result: Value) {
        if let Some((_, tx)) = self.dialogs.lock().unwrap().remove(id) {
            let _ = tx.send(result);
        }
    }

    fn after_edit(&self, conversation: &str) {
        self.cancel_suggestion(conversation);
        self.agents.lock().unwrap().remove(conversation);
        self.persist();
        for message in [self.conversation_message(), self.draft_message(), self.list_message(), self.status_message(), self.work_message(), self.context_info()] {
            self.emit(message);
        }
    }

    /// The first message of the open conversation with this role and text.
    fn find_message(&self, role: &str, content: &str) -> Option<(String, usize)> {
        let st = self.st.lock().unwrap();
        let conversation = st.conversations.iter().find(|c| c["id"] == st.active.as_str())?;
        let index = conversation["messages"].as_array()?.iter().position(|m| m["role"] == role && m["content"].as_str().map(str::trim) == Some(content.trim()))?;
        Some((st.active.clone(), index))
    }

    fn delete_message(&self, role: &str, content: &str) {
        let Some((id, index)) = self.find_message(role, content) else { return };
        self.with_conversation(&id, |c| {
            if let Some(messages) = c["messages"].as_array_mut() {
                messages.remove(index);
            }
            // As in the TypeScript chat: every entry with that role and text goes from the timeline.
            if let Some(events) = c["events"].as_array_mut() {
                events.retain(|e| !(e["type"] == "message" && e["role"] == role && e["content"].as_str().map(str::trim) == Some(content.trim())));
            }
        });
        self.after_edit(&id);
    }

    /// A copy of the conversation up to and including the message, opened in place of this one (a run in the old one goes on).
    fn fork_at(&self, role: &str, content: &str) {
        let Some((id, index)) = self.find_message(role, content) else { return };
        let fork = {
            let mut st = self.st.lock().unwrap();
            let Some(source) = st.conversations.iter().find(|c| c["id"] == id.as_str()).cloned() else { return };
            let mut seen = 0;
            let events: Vec<Value> = source["events"].as_array().into_iter().flatten().filter(|e| {
                if e["type"] == "message" && e["role"] != "thinking" && e["guidance"] != true {
                    seen += 1;
                }
                seen <= index + 1
            }).cloned().collect();
            let mut fork = new_conversation();
            fork["title"] = json!(format!("Fork of {}", source["title"].as_str().unwrap_or("conversation")));
            fork["messages"] = Value::Array(source["messages"].as_array().map(|m| m[..=index].to_vec()).unwrap_or_default());
            fork["events"] = Value::Array(events);
            st.active = text(&fork, "id");
            st.conversations.push(fork.clone());
            fork
        };
        self.after_edit(&text(&fork, "id"));
    }

    /// Goes back to the moment before message `index`: the messages from it on are removed and the files the agent changed
    /// after that point are put back (the diffs it recorded are applied in reverse, and the checkpoint covers what commands did).
    async fn rewind_to(&self, role: &str, content: &str) {
        let Some((id, index)) = self.find_message(role, content) else { return };
        if !self.runs.lock().unwrap().is_empty() {
            self.emit(json!({ "type": "agent-message", "role": "agent", "content": "Stop the agent before rewinding the conversation." }));
            return;
        }
        let (events, total) = self.with_conversation(&id, |c| (c["events"].as_array().cloned().unwrap_or_default(), c["messages"].as_array().map(Vec::len).unwrap_or(0))).unwrap_or_default();
        let mut seen = 0;
        let mut cut = events.len();
        for (position, event) in events.iter().enumerate() {
            if event["type"] == "message" && event["role"] != "thinking" && event["guidance"] != true {
                if seen == index {
                    cut = position;
                    break;
                }
                seen += 1;
            }
        }
        let changes: Vec<Value> = events[cut..].iter().filter(|e| e["type"] == "file-change" && e["decision"] != "undone").map(|e| e["change"].clone()).collect();
        let mut files: Vec<String> = Vec::new();
        for change in &changes {
            let path = text(change, "filePath");
            if !files.contains(&path) {
                files.push(path);
            }
        }
        let removed = total - index;
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut detail = format!("{removed} message{} will be removed{}.", plural(removed), if files.is_empty() { String::new() } else { format!(" and {} file{} changed since then will be restored: {}", files.len(), plural(files.len()), files.iter().take(8).cloned().collect::<Vec<_>>().join(", ")) });
        let checkpoint = self.checkpoints.lock().unwrap().get(&id).and_then(|m| m.get(&index)).cloned();
        let snapshots = self.snapshots();
        let shell = match (&checkpoint, &snapshots) {
            (Some(cp), Some(s)) => s.changed_since(cp).await.map(|c| c.restore.len() + c.remove.len()).unwrap_or(0),
            _ => 0,
        };
        if shell > 0 {
            detail = format!("{detail} In total {shell} file{} in the project differ from before this message (including changes made by commands) and will be put back.", plural(shell));
        }
        if !self.confirm("Rewind the conversation to before this message?", &detail, "Rewind").await {
            return;
        }
        for change in changes.iter().rev() {
            if let Err(error) = self.restore_change(change) {
                self.emit(json!({ "type": "error", "message": format!("Could not restore {}: {error}", text(change, "filePath")) }));
            }
        }
        if let (Some(cp), Some(s), true) = (&checkpoint, &snapshots, shell > 0) {
            s.restore(cp).await;
        }
        self.with_conversation(&id, |c| {
            if let Some(messages) = c["messages"].as_array_mut() {
                messages.truncate(index);
            }
            if let Some(events) = c["events"].as_array_mut() {
                events.truncate(cut);
            }
        });
        self.checkpoints.lock().unwrap().entry(id.clone()).and_modify(|m| m.retain(|i, _| *i < index));
        self.after_edit(&id);
    }

    fn snapshots(&self) -> Option<crate::agent::snapshots::TurnSnapshots> {
        (self.st.lock().unwrap().settings["turnSnapshots"] != json!(false)).then(|| crate::agent::snapshots::TurnSnapshots::new(&self.root, &self.ctx.config.agent_home.join(".arzeno").join("snapshots")))
    }

    // ===== Skills and MCP =====

    fn agent_store(&self) -> crate::agent::skills::AgentStore {
        crate::agent::skills::AgentStore::new(self.ctx.config.agent_home.clone(), self.ctx.store_options.clone())
    }

    fn store_items_message(&self) -> Value {
        json!({ "type": "store-items", "items": self.agent_store().list().iter().map(|i| i.to_json()).collect::<Vec<_>>() })
    }

    fn agents_message(&self) -> Value {
        let agents: Vec<Value> = crate::agent::specialists::list_agents(&self.root, (self.ctx.trusted)(&self.name), Some(&self.ctx.config.agent_home)).into_iter().map(|mut a| { a.as_object_mut().map(|m| m.retain(|k, _| k != "path")); a }).collect();
        json!({ "type": "custom-agents", "agents": agents })
    }

    fn installed_items_message(&self) -> Value {
        let items: Vec<Value> = crate::agent::skills::list_installed(&self.ctx.config.agent_home, Some(&self.root)).iter().map(|e| e.to_json()).collect();
        json!({ "type": "installed-items", "items": items })
    }

    fn store_status(&self, message: impl Into<String>, error: bool) {
        self.emit(json!({ "type": "store-status", "message": message.into(), "error": error }));
    }

    async fn store_action(&self, kind: &str, message: &Value) {
        let id = text(message, "id");
        match kind {
            "install-store-item" => {
                self.store_status("Installing store item...", false);
                match self.agent_store().install(&id).await {
                    Ok(item) => {
                        self.store_status(format!("{} installed in ~/.arzeno/{}.", item.name, if item.kind == "skill" { "skills" } else { "agents" }), false);
                        self.emit(self.store_items_message());
                        self.emit(self.installed_items_message());
                        self.emit(self.agents_message());
                    }
                    Err(error) => self.store_status(format!("Could not install store item: {error}"), true),
                }
            }
            "uninstall-store-item" => match self.agent_store().uninstall(&id).await {
                Ok(removed) => {
                    self.store_status(if removed { "Store item uninstalled." } else { "Store item was not installed." }, false);
                    self.emit(self.store_items_message());
                    self.emit(self.installed_items_message());
                        self.emit(self.agents_message());
                }
                Err(error) => self.store_status(format!("Could not uninstall store item: {error}"), true),
            },
            "check-store-update" => {
                self.store_status("Checking the online skill version...", false);
                match self.agent_store().check_for_update(&id).await {
                    Ok((installed, newer)) => {
                        self.emit(json!({ "type": "store-update-status", "id": id, "installed": installed, "updateAvailable": newer }));
                        self.store_status(if !installed { "Skill is not installed locally." } else if newer { "A newer online version is available." } else { "The installed skill is up to date." }, false);
                    }
                    Err(error) => self.store_status(format!("Could not check for updates: {error}"), true),
                }
            }
            "update-store-item" => {
                self.store_status("Checking before update...", false);
                match self.agent_store().update(&id).await {
                    Ok(None) => {
                        self.store_status("The installed skill is already up to date.", false);
                        self.emit(json!({ "type": "store-update-status", "id": id, "installed": true, "updateAvailable": false }));
                    }
                    Ok(Some(item)) => {
                        self.store_status(format!("{} updated in ~/.arzeno/skills.", item.name), false);
                        self.emit(json!({ "type": "store-update-status", "id": id, "installed": true, "updateAvailable": false }));
                    }
                    Err(error) => self.store_status(format!("Could not update skill: {error}"), true),
                }
            }
            _ => {
                let query = text(message, "query");
                self.store_status(format!("Searching online skills for \"{}\"...", query.trim()), false);
                match self.agent_store().search(&query).await {
                    Ok(items) => {
                        self.emit(json!({ "type": "store-items", "items": items.iter().map(|i| i.to_json()).collect::<Vec<_>>() }));
                        self.store_status(if items.is_empty() { "No online skills matched that search.".to_string() } else { format!("{} online skill(s) found.", items.len()) }, false);
                    }
                    Err(error) => self.store_status(error, true),
                }
            }
        }
    }

    fn memory(&self) -> MemoryStore {
        MemoryStore::new(&self.root, &self.ctx.config.server_home)
    }

    fn memory_message(&self) -> Value {
        let memory = self.memory();
        json!({
            "type": "memory-state", "user": memory.entries(MemoryTarget::User), "project": memory.entries(MemoryTarget::Project),
            "limits": { "user": MemoryTarget::User.limit(), "project": MemoryTarget::Project.limit() }
        })
    }

    fn remove_installed(&self, path: &str) {
        let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match crate::agent::skills::remove_installed(Path::new(path), &self.ctx.config.agent_home, Some(&self.root)) {
            Ok(()) => self.store_status(format!("Removed {name}."), false),
            Err(error) => self.store_status(format!("Could not remove: {error}"), true),
        }
        self.emit(self.installed_items_message());
                        self.emit(self.agents_message());
    }

    /// The MCP servers of the settings, started when a run needs them and started again when the settings changed.
    async fn ensure_mcp(&self) -> Option<Arc<crate::agent::mcp::McpBridge>> {
        let wanted: Vec<Value> = self.st.lock().unwrap().settings["mcpServers"].as_array().into_iter().flatten().filter(|s| s["enabled"] != json!(false)).cloned().collect();
        let mut current = self.mcp.lock().await;
        if wanted.is_empty() {
            if let Some(old) = current.1.take() {
                old.shutdown().await;
            }
            current.0 = Value::Null;
            return None;
        }
        let key = Value::Array(wanted.clone());
        if let (true, Some(bridge)) = (current.0 == key, &current.1) {
            return Some(bridge.clone());
        }
        if let Some(old) = current.1.take() {
            old.shutdown().await;
        }
        let config = &self.ctx.config;
        let env = agent_environment(&config.agent_home, &config.agent_temp);
        let bridge = Arc::new(crate::agent::mcp::McpBridge::start(&wanted, &env, &self.root, &crate::agent::builtin_tool_names()).await);
        for failure in &bridge.failures {
            self.emit(json!({ "type": "tool-log", "tool": "mcp", "content": format!("\u{26a0} MCP server not available: {failure}") }));
        }
        *current = (key, Some(bridge.clone()));
        Some(bridge)
    }

    // ===== Approvals =====

    fn rule_for(&self, tool: &str, parameters: &Value) -> Option<String> {
        let rules = self.st.lock().unwrap().settings["permissionRules"].as_array().cloned().unwrap_or_default();
        decide_by_rules(&rules, tool, parameters)
    }

    async fn decide_approval(&self, conversation: &str, tool: &str, parameters: &Value, meta: &ApprovalMeta) -> Approval {
        let yes = Approval { approved: true, feedback: None };
        let no = Approval::default();
        let rule = self.rule_for(tool, parameters);
        if rule.as_deref() == Some("deny") {
            return no;
        }
        if meta.read_only {
            return yes;
        }
        // Nothing is changed, or asked about, for a conversation that is not in view.
        if self.active_id() != conversation {
            return no;
        }
        // Deleting files always asks, even with auto-approve on.
        let always_ask = tool == "delete_file" || tool == "install_skill";
        let (auto, skip_all, allowed) = {
            let st = self.st.lock().unwrap();
            (st.auto_approve, st.skip_all, meta.scope.as_ref().map(|(key, _)| st.session_allows.contains(key)).unwrap_or(false))
        };
        // A destructive command asks every time: no rule, session grant or auto-approve answers for the user.
        if meta.risk.is_some() {
            if skip_all {
                return no;
            }
        } else if !always_ask {
            if auto || rule.as_deref() == Some("allow") || allowed {
                return yes;
            }
            if skip_all {
                return no;
            }
        }
        let id = new_id("tool-approval");
        let card = json!({
            "type": "approval-request", "id": id,
            "fileName": meta.preview.as_ref().and_then(|p| p["filePath"].as_str()).unwrap_or(tool),
            "oldContent": meta.preview.as_ref().and_then(|p| p["oldContent"].as_str()).unwrap_or(""),
            "newContent": meta.preview.as_ref().and_then(|p| p["newContent"].as_str()).unwrap_or(""),
            "hasPreview": meta.preview.is_some(),
            "created": meta.preview.as_ref().map(|p| p["created"] == json!(true)).unwrap_or(false),
            "toolName": tool,
            "parameters": if tool == "run_terminal" { json!({ "command": parameters["command"], "description": parameters["description"], "cwd": parameters["cwd"] }) } else { Value::Null },
            "scopeKey": meta.scope.as_ref().map(|s| s.0.clone()), "scopeLabel": meta.scope.as_ref().map(|s| s.1.clone()),
            "risk": meta.risk.as_ref().map(|r| json!({ "critical": r.critical, "reason": r.reason })),
            "description": if meta.description.is_empty() { "No parameters".to_string() } else { meta.description.clone() }
        });
        match self.ask(conversation, &id, card).await {
            Answer::Approval(approval) => approval,
            _ => no,
        }
    }

    /// Shows a card and waits for the page's answer.
    async fn ask(&self, conversation: &str, id: &str, card: Value) -> Answer {
        let (tx, rx) = oneshot::channel();
        self.prompts.lock().unwrap().insert(id.to_string(), tx);
        self.st.lock().unwrap().pending_prompts.push((id.to_string(), card.clone(), conversation.to_string()));
        self.emit(card);
        rx.await.unwrap_or(Answer::Approval(Approval::default()))
    }
}

/// Rules the user set in Settings: `{ tool, matcher?, decision }`; a `deny` wins over everything.
///
/// One command line can hold several commands (`npm test && rm -rf x`): an `allow` rule covers it only when it covers
/// every one of them, while a `deny` or `ask` rule applies as soon as one matches.
fn decide_by_rules(rules: &[Value], tool: &str, parameters: &Value) -> Option<String> {
    let subject = ["command", "file_path", "filePath", "filename", "path", "url", "cwd"].iter().find_map(|key| parameters[*key].as_str()).unwrap_or("");
    let command = parameters["command"].as_str();
    let mut found: Option<String> = None;
    for rule in rules {
        let tool_ok = rule["tool"].as_str().map(|t| t == "*" || t.eq_ignore_ascii_case(tool)).unwrap_or(false);
        let matcher_ok = match rule["matcher"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) if command.is_some() && rule["decision"] == "allow" => allows_command(m, subject),
            Some(m) => matches_rule(m, subject) || (rule["decision"] == "deny" && matches_anywhere(m, subject)) || (command.is_some() && command_parts(subject).any(|part| matches_rule(m, part))),
            None => true,
        };
        if !(tool_ok && matcher_ok) {
            continue;
        }
        match rule["decision"].as_str() {
            Some("deny") => return Some("deny".into()),
            Some(d) if found.is_none() || d == "ask" => found = Some(d.to_string()),
            _ => {}
        }
    }
    let Some(command) = command.filter(|c| found.is_none() && !has_shell_metacharacters(c.trim())) else { return found };
    // Several commands, each allowed by a rule of its own (or only reading): the line is allowed.
    let segments = split_segments(&without_harmless_redirects(command));
    if segments.len() < 2 {
        return None;
    }
    let allowed: Vec<bool> = segments.iter().map(|s| decide_by_rules(rules, tool, &json!({ "command": s })).as_deref() == Some("allow")).collect();
    let covered = segments.iter().zip(&allowed).all(|(segment, allowed)| *allowed || is_read_only_segment(segment));
    (covered && allowed.contains(&true)).then(|| "allow".to_string())
}

/// The commands of a line, cut at everything that can start another one.
fn command_parts(command: &str) -> impl Iterator<Item = &str> {
    command.split(|c| ";&|<>`(){}\r\n".contains(c)).map(str::trim)
}

/// Whether an allow rule covers the whole command line, not only its beginning: `*` stays within one command.
fn allows_command(pattern: &str, command: &str) -> bool {
    if pattern.chars().all(|c| c == '*') {
        return !command.is_empty();
    }
    let line = without_harmless_redirects(command);
    let line = line.trim();
    if pattern.len() > 1 && pattern.starts_with('/') && pattern.ends_with('/') {
        return !has_shell_metacharacters(line) && split_segments(line).len() == 1 && matches_rule(pattern, line);
    }
    // Operators written in the rule itself still match: `cd app && npm test*` allows just that.
    let expression = format!("(?i)^{}$", pattern.split('*').map(regex::escape).collect::<Vec<_>>().join(r"[^;&|<>`(){}\r\n]*"));
    regex::Regex::new(&expression).is_ok_and(|r| r.is_match(command.trim()) || r.is_match(line))
}

/// A matcher is a glob over the whole subject (`npm test*`, `src/**`), or a regular expression written `/.../`.
fn matches_rule(pattern: &str, subject: &str) -> bool {
    if subject.is_empty() {
        return false;
    }
    let expression = match pattern.strip_prefix('/').and_then(|p| p.strip_suffix('/')) {
        Some(inner) => inner.to_string(),
        None => format!("(?i)^{}$", pattern.split('*').map(regex::escape).collect::<Vec<_>>().join(".*")),
    };
    regex::Regex::new(&expression).is_ok_and(|r| r.is_match(subject))
}

/// How deny rules were read before matchers were anchored: found anywhere, as an expression or as plain text.
/// Kept for deny only, so a rule such as `secret` or `rm\s+-rf` does not silently stop blocking.
fn matches_anywhere(pattern: &str, subject: &str) -> bool {
    regex::Regex::new(pattern).map_or_else(|_| subject.contains(pattern), |r| r.is_match(subject))
}

/// The agent's window to the page while one request runs.
struct RunHost {
    inner: Arc<Inner>,
    conversation: String,
}

impl RunHost {
    fn visible(&self) -> bool {
        self.inner.active_id() == self.conversation
    }
}

#[async_trait]
impl Host for RunHost {
    fn context(&self) {
        if self.visible() {
            self.inner.emit(self.inner.context_info());
        }
    }

    fn agent_message(&self, content: &str, streaming: bool, metrics: Option<&Value>) {
        if streaming {
            self.inner.stream_context(&self.conversation, Some(content), None);
        }
        if self.visible() {
            self.inner.emit(json!({ "type": "agent-message", "role": "agent", "content": content, "streaming": streaming, "metrics": metrics }));
        }
        if streaming {
            self.inner.with_conversation(&self.conversation, |c| {
                let mut events = c["events"].as_array().cloned().unwrap_or_default();
                let live = json!({ "type": "message", "role": "agent", "content": content, "streaming": true });
                match events.iter().rposition(|e| e["type"] == "message" && e["role"] == "agent" && e["streaming"] == json!(true)) {
                    Some(i) => events[i] = live,
                    None => events.push(live),
                }
                c["events"] = Value::Array(events);
            });
        } else {
            let mut message = json!({ "role": "agent", "content": content });
            if let Some(m) = metrics {
                message["metrics"] = m.clone();
            }
            self.inner.push_message(&self.conversation, message);
            self.inner.persist();
            if self.visible() {
                self.inner.emit(self.inner.context_info());
                self.inner.emit(self.inner.list_message());
            }
        }
    }

    fn thinking(&self, content: &str, streaming: bool) {
        if streaming {
            self.inner.stream_context(&self.conversation, None, Some(content));
        }
        if self.visible() {
            self.inner.emit(json!({ "type": "agent-message", "role": "thinking", "content": content, "streaming": streaming }));
        }
        self.inner.with_conversation(&self.conversation, |c| {
            let mut events = c["events"].as_array().cloned().unwrap_or_default();
            apply_thinking(&mut events, content, streaming);
            retain(&mut events);
            c["events"] = Value::Array(events);
        });
        if !streaming {
            self.inner.persist();
        }
    }

    fn goal(&self, goal: Option<&str>) {
        if self.visible() {
            self.inner.emit(json!({ "type": "goal", "goal": goal }));
        }
    }

    fn tool_progress(&self, progress: Option<Value>) {
        if self.visible() {
            self.inner.emit(match progress {
                Some(p) => json!({ "type": "tool-progress", "progress": p }),
                None => json!({ "type": "tool-progress" }),
            });
        }
    }

    fn tool_log(&self, tool: &str, content: &str, file_path: Option<&str>) {
        // The "Executing..." placeholder is not shown: the result replaces it.
        if content.trim() == "Executing..." {
            return;
        }
        let shown = match file_path {
            Some(path) => format!("FILE_PATH: {path}\n{content}"),
            None => content.to_string(),
        };
        self.inner.push_event(&self.conversation, json!({ "type": "tool", "tool": tool, "content": shown }));
        if self.visible() {
            self.inner.emit(json!({ "type": "tool-log", "tool": tool, "content": shown }));
            self.inner.emit(self.inner.context_info());
        }
    }

    fn file_change(&self, change: &Value) {
        self.inner.push_event(&self.conversation, json!({ "type": "file-change", "change": change }));
        if self.visible() {
            self.inner.emit(json!({ "type": "file-change", "change": change }));
        }
    }

    fn status(&self, status: &str) {
        if self.visible() {
            self.inner.st.lock().unwrap().status = status.to_string();
            self.inner.emit(json!({ "type": "agent-status", "status": status }));
        }
    }

    fn error(&self, message: &str) {
        if self.visible() {
            self.inner.emit(json!({ "type": "error", "message": message }));
        } else {
            self.inner.push_message(&self.conversation, json!({ "role": "agent", "content": format!("⚠ {message}") }));
        }
    }

    fn metrics(&self, metrics: &Value) {
        if self.visible() {
            self.inner.emit(json!({ "type": "generation-metrics", "metrics": metrics }));
        }
    }

    fn context_dirty(&self) {
        if self.visible() {
            self.inner.emit(self.inner.context_info());
        }
    }

    fn mode_changed(&self, mode: &str) {
        if self.visible() {
            self.inner.st.lock().unwrap().mode = mode.to_string();
            self.inner.ctx.state.update("arzeno.selectedMode", json!(mode));
            self.inner.emit(json!({ "type": "selected-mode", "mode": mode }));
        }
    }

    async fn approve(&self, tool: &str, parameters: &Value, meta: &ApprovalMeta) -> Approval {
        self.inner.decide_approval(&self.conversation, tool, parameters, meta).await
    }

    async fn ask_user(&self, question: &str, options: &[Value], multi_select: bool) -> Option<String> {
        if !self.visible() {
            return None;
        }
        let id = new_id("question");
        let card = json!({ "type": "question-request", "id": id, "question": question, "options": options, "multiSelect": multi_select });
        match self.inner.ask(&self.conversation, &id, card).await {
            Answer::Question(answer) => answer,
            _ => None,
        }
    }

    async fn plan_approval(&self, plan: &str) -> (bool, Option<String>) {
        if !self.visible() {
            return (false, None);
        }
        let id = new_id("plan");
        match self.inner.ask(&self.conversation, &id, json!({ "type": "plan-request", "id": id, "plan": plan })).await {
            Answer::Plan(approved, feedback) => (approved, feedback),
            _ => (false, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::run::tests::{fake_server, smart_server, text_reply, tool_reply};
    use crate::secrets::Secrets;

    struct Rig {
        controller: Controller,
        events: broadcast::Receiver<Value>,
        root: PathBuf,
        ctx: Arc<AppContext>,
    }

    fn rig(name: &str, base: &str) -> Rig {
        rig_with(name, base, Default::default())
    }

    fn rig_with(name: &str, base: &str, store: crate::agent::skills::StoreOptions) -> Rig {
        let dir = std::env::temp_dir().join(format!("arzeno-ctl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("projects").join("demo");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = crate::config::test_config(name);
        config.data_dir = dir.join("data");
        config.agent_home = dir.join("home");
        config.agent_temp = dir.join("tmp");
        let state = StateStore::open(&config.data_dir);
        let secrets = Secrets::open(&config.data_dir, None).unwrap();
        let settings = SettingsStore::new(state.clone(), secrets);
        let mut stored = crate::settings::default_settings();
        stored["providers"] = json!([{ "id": "fake", "name": "Fake", "type": "OpenAICompatible", "baseUrl": base, "model": "m", "apiKey": "key-1" }]);
        stored["activeProviderId"] = json!("fake");
        settings.write(&stored).unwrap();
        let projects_root = dir.join("projects");
        let ctx = Arc::new(AppContext {
            settings,
            state,
            config: Arc::new(config),
            shells: BackgroundShells::default(),
            projects: Box::new(move || vec![("demo".to_string(), projects_root.join("demo")), ("other".to_string(), projects_root.join("other"))]),
            trusted: Box::new(|_| true),
            hide: Box::new(|_| {}),
            hidden: Box::new(|_| false),
            delete_history: Box::new(|_, _| Box::pin(async { Ok(()) })),
            resolve_in_root: Box::new(|_| None),
            working: Box::new(|name| name == "other"),
            refresh_projects: Box::new(|| {}),
            open_conversation: Box::new(|_, _| {}),
            store_options: store,
        });
        let controller = Controller::new("demo".into(), root.clone(), ctx.clone());
        let events = controller.subscribe();
        Rig { controller, events, root, ctx }
    }

    async fn drain(rx: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut out = Vec::new();
        while let Ok(v) = rx.try_recv() {
            out.push(v);
        }
        out
    }

    /// Reads broadcast events until `until` matches (or fails after a few seconds).
    async fn wait_for(events: &mut broadcast::Receiver<Value>, collected: &mut Vec<Value>, until: impl Fn(&Value) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let next = tokio::time::timeout(left, events.recv()).await.expect("timed out waiting for the controller");
            let event = next.expect("channel open");
            let done = until(&event);
            collected.push(event);
            if done {
                return;
            }
        }
    }

    fn types(events: &[Value]) -> Vec<String> {
        events.iter().map(|e| e["type"].as_str().unwrap_or("").to_string()).collect()
    }

    fn is_idle(e: &Value) -> bool {
        e["type"] == "agent-status" && e["status"] == "idle"
    }

    #[tokio::test]
    async fn a_page_that_opens_gets_the_whole_state() {
        let r = rig("initial", "http://127.0.0.1:9/v1");
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx).await;
        let got = drain(&mut rx).await;
        let kinds = types(&got);
        for needed in ["ready", "host-info", "projects", "selected-mode", "settings", "conversation", "conversation-work", "agent-status", "draft", "context-info", "conversation-list"] {
            assert!(kinds.contains(&needed.to_string()), "missing {needed}: {kinds:?}");
        }
        let info = got.iter().find(|m| m["type"] == "host-info").unwrap();
        assert_eq!(info["kind"], "web");
        let settings = got.iter().find(|m| m["type"] == "settings").unwrap();
        assert_eq!(settings["settings"]["providers"][0]["baseUrl"], "http://127.0.0.1:9/v1");
        assert_eq!(got.iter().find(|m| m["type"] == "projects").unwrap()["projects"][0]["active"], true);
        let list = got.iter().find(|m| m["type"] == "conversation-list").unwrap();
        assert_eq!(list["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(list["conversations"][0]["title"], "New conversation");
    }

    #[test]
    fn an_allow_rule_covers_only_the_commands_it_names() {
        let decide = |rules: Value, command: &str| super::decide_by_rules(rules.as_array().unwrap(), "run_terminal", &json!({ "command": command }));
        let rule = |matcher: &str, decision: &str| json!({ "tool": "run_terminal", "matcher": matcher, "decision": decision });
        for matcher in ["npm test*", "/^npm test/"] {
            for tail in ["&& rm -rf x", "; rm -rf x", "| sh", "|| rm x", "& rm x", "\nrm x", "$(rm x)", "`rm x`", "> src/a.ts", "-- (rm x)"] {
                assert_eq!(decide(json!([rule(matcher, "allow")]), &format!("npm test {tail}")), None, "{matcher}: {tail}");
            }
            for command in ["npm test", "npm test -- --run", "npm test 2>&1", "npm test > /dev/null", "npm test | tail -5", "npm test && git status"] {
                assert_eq!(decide(json!([rule(matcher, "allow")]), command).as_deref(), Some("allow"), "{matcher}: {command}");
            }
        }
        let several = json!([rule("npm test*", "allow"), rule("npm run build", "allow"), rule("cd app && make*", "allow")]);
        assert_eq!(decide(several.clone(), "npm test && npm run build").as_deref(), Some("allow"));
        assert_eq!(decide(several.clone(), "cd app && make all").as_deref(), Some("allow"));
        assert_eq!(decide(several, "cd app && make all && rm x"), None);
        assert_eq!(decide(json!([rule("*", "allow")]), "a && b > c").as_deref(), Some("allow"));
        for command in ["rm x", "ls && rm x", "echo $(rm x)"] {
            assert_eq!(decide(json!([rule("*", "allow"), rule("rm x", "deny")]), command).as_deref(), Some("deny"), "{command}");
            assert_eq!(decide(json!([rule("*", "allow"), rule("rm x", "ask")]), command).as_deref(), Some("ask"), "{command}");
        }
    }

    #[tokio::test]
    async fn a_docker_removal_asks_even_with_auto_approve_and_an_allow_rule() {
        let (base, _) = fake_server(vec![tool_reply(vec![("c1", "run_terminal", json!({ "command": "docker rm -f arzeno-test-no-such-container" }))]), text_reply("done")]).await;
        let mut r = rig("docker", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.inner.st.lock().unwrap().settings["permissionRules"] = json!([{ "tool": "run_terminal", "decision": "allow" }]);
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "go" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "approval-request").await;
        let card = got.last().unwrap();
        assert!(card["description"].as_str().unwrap().contains("Removes Docker"));
        assert_eq!((card["risk"]["critical"].clone(), card["scopeKey"].clone()), (json!(false), Value::Null));
    }

    #[test]
    fn a_permission_matcher_is_an_anchored_glob_or_a_slashed_expression() {
        assert!(super::matches_rule("npm test", "npm test"));
        assert!(!super::matches_rule("npm test", "x; npm test"));
        assert!(super::matches_rule("npm test*", "npm test -- a"));
        assert!(super::matches_rule("src/**", "src/a/b.rs"));
        assert!(!super::matches_rule("src/**", "lib/src/a.rs"));
        assert!(super::matches_rule("/rm\\s+-rf/", "sudo rm -rf x"));
        assert!(!super::matches_rule("*", ""));
    }

    #[tokio::test]
    async fn a_finished_run_is_followed_by_next_prompt_suggestions() {
        let (base, _) = smart_server(|body| {
            let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or("").to_string();
            let reply = if last.contains("Predict what the user will type next") { text_reply("run the tests") } else { text_reply("Done.") };
            (reply.0, reply.1, 0)
        })
        .await;
        let mut r = rig("suggestions", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "hello", "mode": "agent" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "prompt-suggestion").await;
        assert_eq!(got.last().unwrap()["suggestions"], json!(["run the tests"]));
        // A reloaded page gets them again, with the conversation.
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx2).await;
        let again = drain(&mut rx2).await;
        assert_eq!(again.iter().find(|m| m["type"] == "conversation").unwrap()["suggestions"], json!(["run the tests"]));
    }

    #[tokio::test]
    async fn a_message_runs_the_agent_and_the_conversation_is_saved() {
        let (base, _) = fake_server(vec![text_reply("Hi from the model")]).await;
        let mut r = rig("chat", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "hello there", "mode": "agent", "attachments": [] }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let kinds = types(&got);
        assert!(kinds.contains(&"agent-status".to_string()) && kinds.contains(&"generation-metrics".to_string()), "{kinds:?}");
        let reply = got.iter().find(|m| m["type"] == "agent-message" && m["streaming"] == false).unwrap();
        assert_eq!((reply["role"].clone(), reply["content"].clone()), (json!("agent"), json!("Hi from the model")));
        assert!(got.iter().any(|m| m["type"] == "conversation-work" && m["active"] == true), "the page is told work started");
        // Saved in the TypeScript layout: title from the first message, messages and events.
        let wid = workspace_id(&r.root);
        let stored: Vec<Value> = r.ctx.state.get(&format!("arzeno.conversations.{wid}")).unwrap();
        assert_eq!(stored[0]["title"], "hello there");
        assert_eq!(stored[0]["messages"], json!([{ "role": "user", "content": "hello there" }, { "role": "agent", "content": "Hi from the model", "metrics": stored[0]["messages"][1]["metrics"] }]));
        assert_eq!(stored[0]["events"][0]["role"], "user");
        // A page that opens later sees the conversation.
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx2).await;
        let again = drain(&mut rx2).await;
        assert_eq!(again.iter().find(|m| m["type"] == "conversation").unwrap()["messages"].as_array().unwrap().len(), 2);
        // And after a restart.
        let reopened = Controller::new("demo".into(), r.root.clone(), r.ctx.clone());
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        reopened.handle(json!({ "type": "webview-ready" }), &tx3).await;
        assert_eq!(drain(&mut rx3).await.iter().find(|m| m["type"] == "conversation").unwrap()["messages"][0]["content"], "hello there");
    }

    #[tokio::test]
    async fn an_edit_waits_for_the_user_and_session_scope_stops_the_asking() {
        let (base, _) = fake_server(vec![
            tool_reply(vec![("c1", "write_file", json!({ "file_path": "a.txt", "content": "one" }))]),
            tool_reply(vec![("c2", "write_file", json!({ "file_path": "b.txt", "content": "two" }))]),
            text_reply("Both written."),
        ])
        .await;
        let mut r = rig("approve", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "write files", "mode": "agent" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "approval-request").await;
        let card = got.last().unwrap().clone();
        assert_eq!((card["toolName"].clone(), card["fileName"].clone(), card["hasPreview"].clone(), card["created"].clone()), (json!("write_file"), json!("a.txt"), json!(true), json!(true)));
        assert_eq!(card["newContent"], "one");
        assert_eq!(card["scopeKey"], "edits");
        assert!(!r.root.join("a.txt").exists(), "nothing is written before the user says yes");
        // A page that opens now sees the same card again.
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx2).await;
        assert!(drain(&mut rx2).await.iter().any(|m| m["type"] == "approval-request" && m["id"] == card["id"]));
        r.controller.handle(json!({ "type": "approve", "id": card["id"], "scope": "session", "scopeKey": "edits" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert_eq!(std::fs::read_to_string(r.root.join("a.txt")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(r.root.join("b.txt")).unwrap(), "two", "the second edit was covered by the session grant");
        assert_eq!(got.iter().filter(|m| m["type"] == "approval-request").count(), 1);
        assert_eq!(got.iter().filter(|m| m["type"] == "file-change").count(), 2);
        assert!(got.iter().any(|m| m["type"] == "tool-log" && m["content"].as_str().unwrap_or("").starts_with("FILE_PATH: a.txt\n")));
    }

    #[tokio::test]
    async fn a_decision_covers_every_change_of_the_file() {
        let (base, _) = fake_server(vec![
            tool_reply(vec![("c1", "write_file", json!({ "file_path": "a.txt", "content": "one" }))]),
            tool_reply(vec![("c2", "write_file", json!({ "file_path": "a.txt", "content": "two" }))]),
            text_reply("Done."),
        ])
        .await;
        let mut r = rig("decide-all", &base);
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "write it twice", "mode": "agent" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let change = got.iter().rev().find(|m| m["type"] == "file-change").unwrap()["change"].clone();
        r.controller.handle(json!({ "type": "file-change-decision", "change": change, "decision": "kept" }), &tx).await;
        drain(&mut rx).await;
        r.controller.handle(json!({ "type": "webview-ready" }), &tx).await;
        let page = drain(&mut rx).await.into_iter().find(|m| m["type"] == "conversation").unwrap();
        let decisions: Vec<&Value> = page["events"].as_array().unwrap().iter().filter(|e| e["type"] == "file-change").map(|e| &e["decision"]).collect();
        assert_eq!(decisions, [&json!("kept"), &json!("kept")]);
    }

    #[tokio::test]
    async fn rejecting_with_feedback_and_stopping_leave_the_files_alone() {
        let (base, seen) = fake_server(vec![tool_reply(vec![("c1", "write_file", json!({ "file_path": "a.txt", "content": "x" }))]), text_reply("ok")]).await;
        let mut r = rig("reject", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "go" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "approval-request").await;
        r.controller.handle(json!({ "type": "reject", "id": got.last().unwrap()["id"], "feedback": "not like that" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(!r.root.join("a.txt").exists());
        assert!(seen.lock().unwrap()[1]["messages"].to_string().contains("not like that"));

        // Stop while a card is open: the agent is released and the card goes away.
        let (base, _) = fake_server(vec![tool_reply(vec![("c1", "write_file", json!({ "file_path": "b.txt", "content": "x" }))]), text_reply("never reached")]).await;
        let mut r2 = rig("stop", &base);
        r2.controller.handle(json!({ "type": "user-message", "content": "go" }), &tx).await;
        let mut got2 = Vec::new();
        wait_for(&mut r2.events, &mut got2, |e| e["type"] == "approval-request").await;
        r2.controller.handle(json!({ "type": "stop-agent" }), &tx).await;
        wait_for(&mut r2.events, &mut got2, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(got2.iter().any(|m| m["type"] == "prompts-cancelled"));
        assert!(!r2.root.join("b.txt").exists());
        assert!(!r2.controller.is_working());
    }

    #[tokio::test]
    async fn the_page_learns_the_goal_the_agent_works_toward() {
        let (base, _) = fake_server(vec![tool_reply(vec![("g1", "goal", json!({ "action": "set", "objective": "tests pass" }))]), tool_reply(vec![("g2", "goal", json!({ "action": "complete", "reason": "ran them: all pass" }))]), text_reply("done")]).await;
        let mut r = rig("goal", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = crate::settings::default_settings();
        settings["providers"] = json!([{ "id": "fake", "name": "Fake", "type": "OpenAICompatible", "baseUrl": base, "model": "m", "apiKey": "" }]);
        settings["activeProviderId"] = json!("fake");
        settings["deferRareTools"] = json!(false);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "go" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let goals: Vec<Value> = got.iter().filter(|m| m["type"] == "goal").map(|m| m["goal"].clone()).collect();
        assert!(goals.contains(&json!("tests pass")), "{goals:?}");
        assert_eq!(goals.last(), Some(&Value::Null));
    }

    #[tokio::test]
    async fn auto_approve_and_permission_rules() {
        let (base, _) = fake_server(vec![
            tool_reply(vec![("c1", "write_file", json!({ "file_path": "a.txt", "content": "1" })), ("c2", "write_file", json!({ "file_path": "secret.txt", "content": "2" }))]),
            text_reply("done"),
        ])
        .await;
        let mut r = rig("rules", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = crate::settings::default_settings();
        settings["providers"] = json!([{ "id": "fake", "name": "Fake", "type": "OpenAICompatible", "baseUrl": base, "model": "m", "apiKey": "" }]);
        settings["activeProviderId"] = json!("fake");
        settings["permissionRules"] = json!([{ "tool": "write_file", "matcher": "secret", "decision": "deny" }]);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "go" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert_eq!(std::fs::read_to_string(r.root.join("a.txt")).unwrap(), "1");
        assert!(!r.root.join("secret.txt").exists(), "a deny rule wins over auto-approve");
        assert!(!got.iter().any(|m| m["type"] == "approval-request"), "nobody was asked");
    }

    #[tokio::test]
    async fn conversations_can_be_created_switched_and_deleted() {
        let (base, _) = fake_server(vec![text_reply("one"), text_reply("two")]).await;
        let mut r = rig("convs", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut got = Vec::new();
        r.controller.handle(json!({ "type": "user-message", "content": "first chat" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        r.controller.handle(json!({ "type": "new-conversation" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-list" && e["conversations"].as_array().unwrap().len() == 2).await;
        let empty = got.iter().rev().find(|m| m["type"] == "conversation").unwrap();
        assert_eq!(empty["messages"], json!([]));
        // Asking for a new one while this one is empty reuses it.
        r.controller.handle(json!({ "type": "new-conversation" }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "second chat" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false && e["conversationId"] != json!("")).await;
        let list = r.controller.inner.list_message();
        assert_eq!(list["conversations"].as_array().unwrap().len(), 2);
        let first_id = list["conversations"][0]["id"].clone();
        assert_eq!(list["conversations"][1]["title"], "second chat");
        r.controller.handle(json!({ "type": "select-conversation", "id": first_id }), &tx).await;
        let shown = r.controller.inner.conversation_message();
        assert_eq!(shown["messages"][0]["content"], "first chat");
        r.controller.handle(json!({ "type": "delete-conversation", "id": first_id }), &tx).await;
        let list = r.controller.inner.list_message();
        assert_eq!(list["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(list["activeId"], list["conversations"][0]["id"]);
        // Deleting the last one leaves a fresh empty conversation, never none.
        let last = list["activeId"].clone();
        r.controller.handle(json!({ "type": "delete-conversation", "id": last }), &tx).await;
        assert_eq!(r.controller.inner.list_message()["conversations"][0]["title"], "New conversation");
    }

    #[tokio::test]
    async fn settings_are_saved_without_leaking_the_key_and_reach_the_page() {
        let r = rig("settings", "http://127.0.0.1:9/v1");
        let mut events = r.controller.subscribe();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = r.controller.inner.st.lock().unwrap().settings.clone();
        settings["providers"][0]["model"] = json!("bigger-model");
        settings["providers"][0]["apiKey"] = json!("sk-new-secret");
        settings["maxIterations"] = json!(99999);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut events, &mut got, |e| e["type"] == "settings").await;
        let sent = got.last().unwrap();
        assert_eq!((sent["settings"]["providers"][0]["model"].clone(), sent["settings"]["maxIterations"].clone()), (json!("bigger-model"), json!(160)));
        let on_disk = std::fs::read_to_string(r.ctx.config.data_dir.join("state.json")).unwrap();
        assert!(!on_disk.contains("sk-new-secret") && on_disk.contains("bigger-model"));
        assert_eq!(r.ctx.settings.read()["providers"][0]["apiKey"], "sk-new-secret");
    }

    #[tokio::test]
    async fn providers_can_be_tested_and_their_models_listed() {
        use axum::{routing::get, Json, Router};
        let (base, _) = fake_server(vec![text_reply("ok")]).await;
        let models = Router::new().route("/v1/models", get(|| async { Json(json!({ "data": [{ "id": "llama", "meta": { "n_ctx_train": 8192 } }, { "id": "other" }] })) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let models_base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, models).await.unwrap() });
        let mut r = rig("providers", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "test-provider", "provider": { "id": "p", "type": "OpenAICompatible", "baseUrl": base, "model": "m" } }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "provider-status" && e["state"] != "loading").await;
        assert_eq!((got.last().unwrap()["state"].clone(), got.last().unwrap()["providerId"].clone()), (json!("ok"), json!("p")));
        r.controller.handle(json!({ "type": "list-provider-models", "provider": { "id": "p", "baseUrl": models_base } }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "provider-models").await;
        let listed = got.last().unwrap();
        assert_eq!(listed["models"], json!([{ "id": "llama", "contextLength": 8192 }, { "id": "other", "contextLength": null }]));
        r.controller.handle(json!({ "type": "test-provider", "provider": { "id": "bad", "type": "OpenAICompatible", "baseUrl": "http://127.0.0.1:9/v1", "model": "m" } }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "provider-status" && e["providerId"] == "bad" && e["state"] != "loading").await;
        assert_eq!(got.last().unwrap()["state"], "error");
    }

    #[tokio::test]
    async fn a_draft_stays_in_its_own_conversation_and_is_saved() {
        let mut r = rig("drafts", "http://127.0.0.1:9/v1");
        let (tx, _rx) = mpsc::unbounded_channel();
        let first = r.controller.inner.active_id();
        r.controller.inner.with_conversation(&first, |c| c["title"] = json!("First"));
        r.controller.handle(json!({ "type": "draft-change", "content": "half a thought", "attachments": [] }), &tx).await;
        r.controller.handle(json!({ "type": "new-conversation" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "draft").await;
        assert_eq!(got.last().unwrap()["content"], "");
        r.controller.handle(json!({ "type": "select-conversation", "id": first }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "draft").await;
        assert_eq!(got.last().unwrap()["content"], "half a thought");
        let again = Controller::new("drafts".into(), r.root.clone(), r.ctx.clone());
        assert_eq!(again.inner.draft_message()["content"], "half a thought");
    }

    #[test]
    fn an_old_conversation_that_is_used_again_stays_stored() {
        let mut all: Vec<Value> = (0..35).map(|n| json!({ "id": format!("c{n}"), "updatedAt": 1000 + n })).collect();
        all[0]["updatedAt"] = json!(9000);
        let kept: Vec<String> = conversations_to_keep(&all, &["c1".into()]).iter().map(|c| text(c, "id")).collect();
        assert_eq!(kept.len(), CONVERSATIONS_KEPT);
        assert_eq!(&kept[..3], ["c0", "c1", "c7"], "used last, in use, then the newest, in their own order");
        assert_eq!(kept.last().unwrap(), "c34");
    }

    #[tokio::test]
    async fn undoing_a_change_restores_the_file_and_stays_inside_the_project() {
        let r = rig("undo", "http://127.0.0.1:9/v1");
        let (tx, _rx) = mpsc::unbounded_channel();
        std::fs::write(r.root.join("a.txt"), "new").unwrap();
        r.controller.handle(json!({ "type": "undo-file-change", "change": { "filePath": "a.txt", "oldContent": "old", "newContent": "new", "created": false } }), &tx).await;
        assert_eq!(std::fs::read_to_string(r.root.join("a.txt")).unwrap(), "old");
        std::fs::write(r.root.join("made.txt"), "x").unwrap();
        r.controller.handle(json!({ "type": "undo-file-change", "change": { "filePath": "made.txt", "oldContent": "", "newContent": "x", "created": true } }), &tx).await;
        assert!(!r.root.join("made.txt").exists());
        let outside = r.root.parent().unwrap().join("escape.txt");
        let mut events = r.controller.subscribe();
        r.controller.handle(json!({ "type": "undo-file-change", "change": { "filePath": "../escape.txt", "oldContent": "pwned", "created": false } }), &tx).await;
        assert!(!outside.exists(), "a change outside the project is never written");
        let mut got = Vec::new();
        wait_for(&mut events, &mut got, |e| e["type"] == "error").await;
        assert!(got.last().unwrap()["message"].as_str().unwrap().contains("outside the project"));
    }

    #[tokio::test]
    async fn search_finds_conversations_by_title_and_text_across_projects() {
        let (base, _) = fake_server(vec![text_reply("The database is Postgres.")]).await;
        let mut r = rig("search", &base);
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "which database do we use" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        r.controller.handle(json!({ "type": "conversation-search", "query": "postgres" }), &tx).await;
        let found = drain(&mut rx).await.into_iter().find(|m| m["type"] == "conversation-search-results").unwrap();
        assert_eq!(found["results"].as_array().unwrap().len(), 1);
        assert_eq!((found["results"][0]["matchIn"].clone(), found["results"][0]["projectName"].clone()), (json!("text"), json!("demo")));
        assert!(found["results"][0]["snippet"].as_str().unwrap().contains("Postgres"));
        r.controller.handle(json!({ "type": "conversation-search", "query": "nothing like this" }), &tx).await;
        assert!(drain(&mut rx).await.into_iter().find(|m| m["type"] == "conversation-search-results").unwrap()["results"].as_array().unwrap().is_empty());
        assert_eq!(found["projects"][0]["conversations"], 1);
    }

    #[tokio::test]
    async fn guidance_given_during_a_run_reaches_the_model() {
        let (base, seen) = fake_server(vec![tool_reply(vec![("c1", "run_terminal", json!({ "command": if cfg!(windows) { "Start-Sleep -Milliseconds 800" } else { "sleep 1" } }))]), text_reply("noted")]).await;
        let mut r = rig("guidance", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "run something slow" }), &tx).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.controller.handle(json!({ "type": "agent-guidance", "content": "use the fast path" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(seen.lock().unwrap()[1]["messages"].to_string().contains("use the fast path"));
        // Every page is told, and a page opened later still shows it.
        assert!(got.iter().any(|m| m["type"] == "guidance-added" && m["message"]["content"] == "Suggestion: use the fast path"), "{got:?}");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx2).await;
        let page = drain(&mut rx2).await.into_iter().find(|m| m["type"] == "conversation").unwrap();
        assert!(page["events"].as_array().unwrap().iter().any(|e| e["guidance"] == true), "{page}");
    }

    #[test]
    fn thinking_grows_then_closes_without_duplicates() {
        let mut events = vec![json!({ "type": "tool", "tool": "x", "content": "y" })];
        apply_thinking(&mut events, "hm", true);
        apply_thinking(&mut events, "hmm, let me", true);
        assert_eq!(events.len(), 2);
        apply_thinking(&mut events, "hmm, let me see", false);
        assert_eq!((events.len(), events[1]["streaming"].clone(), events[1]["content"].clone()), (2, Value::Null, json!("hmm, let me see")));
        apply_thinking(&mut events, "another thought", false);
        assert_eq!(events.len(), 3);
    }

    #[tokio::test]
    async fn claude_models_are_listed_with_the_anthropic_headers_and_sorted() {
        use axum::{http::HeaderMap, routing::get, Json, Router};
        let app = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some("k") || headers.get("anthropic-version").is_none() {
                    return Json(json!({ "error": { "message": "invalid x-api-key" } }));
                }
                Json(json!({ "data": [{ "id": "claude-b" }, { "id": "claude-a", "max_input_tokens": 200000 }] }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut r = rig("claude-models", "http://127.0.0.1:9/v1");
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "list-provider-models", "provider": { "id": "c", "type": "Anthropic", "baseUrl": base, "apiKey": "k" } }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "provider-models").await;
        assert_eq!(got.last().unwrap()["models"], json!([{ "id": "claude-a", "contextLength": 200000 }, { "id": "claude-b", "contextLength": null }]));
    }

    // ===== Skills and MCP =====

    #[tokio::test]
    async fn the_skills_store_lists_installs_removes_and_searches() {
        let d = crate::agent::mcp::tests::dir("ctl-store");
        std::fs::create_dir_all(&d).unwrap();
        let cli = crate::agent::skills::tests::fake_cli(&d);
        let store = crate::agent::skills::StoreOptions { cli: cli.clone(), raw_base: crate::agent::skills::tests::raw_site().await };
        let mut r = rig_with("store", "http://127.0.0.1:9/v1", store);
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx).await;
        let first = drain(&mut rx).await;
        let items = first.iter().find(|m| m["type"] == "store-items").unwrap();
        assert_eq!(items["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect::<Vec<_>>(), ["skill.frontend-design", "skill.code-review", "agent.implementer"]);
        assert!(items["items"].as_array().unwrap().iter().all(|i| i["installed"] == false));
        assert_eq!(first.iter().find(|m| m["type"] == "installed-items").unwrap()["items"], json!([]));
        assert!(first.iter().any(|m| m["type"] == "store-status"));

        let mut got = Vec::new();
        r.controller.handle(json!({ "type": "install-store-item", "id": "skill.code-review" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "installed-items").await;
        let statuses: Vec<&str> = got.iter().filter(|m| m["type"] == "store-status").map(|m| m["message"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["Installing store item...", "Code Review installed in ~/.arzeno/skills."]);
        let installed = got.last().unwrap()["items"].clone();
        assert_eq!((installed[0]["kind"].clone(), installed[0]["name"].clone(), installed[0]["scope"].clone()), (json!("skill"), json!("code-review"), json!("user")));
        assert!(got.iter().find(|m| m["type"] == "store-items").unwrap()["items"][1]["installed"] == true);

        // Removal works on what is installed, and on nothing else.
        let path = installed[0]["path"].as_str().unwrap().to_string();
        let precious = r.root.join("src");
        std::fs::create_dir_all(&precious).unwrap();
        r.controller.handle(json!({ "type": "remove-installed", "path": precious.to_string_lossy() }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "installed-items").await;
        let refusal = got.iter().rev().find(|m| m["type"] == "store-status").unwrap();
        assert!(refusal["error"] == true && refusal["message"].as_str().unwrap().contains("Not an installed skill or agent") && precious.exists());
        r.controller.handle(json!({ "type": "remove-installed", "path": path }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "installed-items" && e["items"] == json!([])).await;
        assert!(got.iter().any(|m| m["type"] == "store-status" && m["message"] == "Removed code-review."));
        r.controller.handle(json!({ "type": "uninstall-store-item", "id": "skill.code-review" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "store-items").await;
        assert!(got.iter().any(|m| m["message"] == "Store item was not installed."));

        if cli.is_some() {
            r.controller.handle(json!({ "type": "search-store", "query": "pdf" }), &tx).await;
            wait_for(&mut r.events, &mut got, |e| e["type"] == "store-status" && e["message"].as_str().unwrap_or("").contains("online skill(s) found")).await;
            let found = got.iter().rev().find(|m| m["type"] == "store-items").unwrap();
            assert_eq!((found["items"][0]["id"].clone(), found["items"][0]["source"].clone()), (json!("skills.sh:owner/repo/pdf-tools"), json!("skills.sh")));
            r.controller.handle(json!({ "type": "install-store-item", "id": "skills.sh:owner/repo/pdf-tools" }), &tx).await;
            wait_for(&mut r.events, &mut got, |e| e["type"] == "installed-items" && e["items"].as_array().map(|i| !i.is_empty()).unwrap_or(false)).await;
            r.controller.handle(json!({ "type": "check-store-update", "id": "skills.sh:owner/repo/pdf-tools" }), &tx).await;
            wait_for(&mut r.events, &mut got, |e| e["type"] == "store-update-status").await;
            assert_eq!((got.last().unwrap()["installed"].clone(), got.last().unwrap()["updateAvailable"].clone()), (json!(true), json!(true)));
            r.controller.handle(json!({ "type": "search-store", "query": "x" }), &tx).await;
            wait_for(&mut r.events, &mut got, |e| e["type"] == "store-status" && e["error"] == true).await;
            assert!(got.last().unwrap()["message"].as_str().unwrap().contains("at least 2 characters"));
        }
    }

    #[tokio::test]
    async fn mcp_servers_from_the_settings_are_started_for_a_run_and_restarted_when_they_change() {
        let d = crate::agent::mcp::tests::dir("ctl-mcp");
        let Some(server) = crate::agent::mcp::tests::fake_server(&d, "ctlserver", 3) else { return };
        let (base, seen) = crate::agent::run::tests::smart_server(|body| {
            let results = body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").count();
            let asked_to_echo = body["messages"].to_string().contains("use echo");
            let reply = if asked_to_echo && results == 0 { tool_reply(vec![("m1", "echo", json!({ "text": "hi" }))]) } else { text_reply("ok") };
            (reply.0, reply.1, 0)
        })
        .await;
        let mut r = rig("mcp", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = r.controller.inner.st.lock().unwrap().settings.clone();
        settings["mcpServers"] = json!([server]);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings.clone() }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "use echo" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "approval-request").await;
        let card = got.last().unwrap().clone();
        assert_eq!((card["toolName"].clone(), card["scopeKey"].clone(), card["description"].clone()), (json!("echo"), json!("tool:echo"), json!("text: hi")));
        r.controller.handle(json!({ "type": "approve", "id": card["id"] }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(got.iter().any(|m| m["type"] == "tool-log" && m["content"] == "echo: hi\nfrom-settings"), "the server's answer reaches the page");
        let first = seen.lock().unwrap()[0].clone();
        assert!(first["tools"].to_string().contains("\"echo\""), "the model was offered the server's tools");

        // The same settings keep the same server; turning it off removes its tools.
        let before = r.controller.inner.mcp.lock().await.1.clone().unwrap();
        r.controller.handle(json!({ "type": "user-message", "content": "plain question" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(Arc::ptr_eq(&before, r.controller.inner.mcp.lock().await.1.as_ref().unwrap()), "an unchanged server is not restarted");
        settings["mcpServers"][0]["enabled"] = json!(false);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "another question" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let last = seen.lock().unwrap().last().unwrap().clone();
        assert!(!last["tools"].to_string().contains("\"echo\""), "a disabled server offers nothing");
        assert!(r.controller.inner.mcp.lock().await.1.is_none());
    }

    #[tokio::test]
    async fn a_server_that_cannot_start_is_reported_in_the_chat_and_the_run_goes_on() {
        let (base, _) = fake_server(vec![text_reply("still working")]).await;
        let mut r = rig("mcp-broken", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = r.controller.inner.st.lock().unwrap().settings.clone();
        settings["mcpServers"] = json!([{ "id": "x", "name": "Broken", "command": "definitely-not-a-program-xyz", "enabled": true }]);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "hello" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(got.iter().any(|m| m["type"] == "tool-log" && m["tool"] == "mcp" && m["content"].as_str().unwrap().contains("MCP server not available: Broken: ")), "{got:?}");
        assert!(got.iter().any(|m| m["type"] == "agent-message" && m["content"] == "still working"));
    }

    #[tokio::test]
    async fn installing_a_skill_asks_even_when_everything_else_is_allowed() {
        let d = crate::agent::mcp::tests::dir("ctl-install");
        std::fs::create_dir_all(&d).unwrap();
        let Some(cli) = crate::agent::skills::tests::fake_cli(&d) else { return };
        let store = crate::agent::skills::StoreOptions { cli: Some(cli), raw_base: crate::agent::skills::tests::raw_site().await };
        let (base, _) = fake_server(vec![tool_reply(vec![("i1", "install_skill", json!({ "skill_id": "skills.sh:owner/repo/pdf-tools" }))]), text_reply("done")]).await;
        let mut r = rig_with("install", &base, store);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut settings = r.controller.inner.st.lock().unwrap().settings.clone();
        settings["deferRareTools"] = json!(false);
        settings["autoApproveTools"] = json!(true);
        r.controller.handle(json!({ "type": "settings-change", "settings": settings }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "install it" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "approval-request").await;
        let card = got.last().unwrap().clone();
        assert_eq!(card["toolName"], "install_skill");
        assert_eq!(card["description"], "Skill: pdf-tools\nDescription: Works with PDFs (online copy)\nID: skills.sh:owner/repo/pdf-tools");
        assert!(card["scopeKey"].is_null(), "no \"don't ask again\" for this");
        assert!(!r.ctx.config.agent_home.join(".arzeno/skills/pdf-tools").exists(), "nothing is installed before the answer");
        r.controller.handle(json!({ "type": "reject", "id": card["id"] }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        assert!(!r.ctx.config.agent_home.join(".arzeno/skills/pdf-tools").exists());
    }

    // ===== Actions on one message =====

    /// Two finished turns: the first writes a.txt, the second a command creates shell.txt and a.txt is rewritten.
    async fn two_turns(name: &str) -> (Rig, mpsc::UnboundedSender<Value>) {
        let (base, _) = fake_server(vec![
            tool_reply(vec![("w1", "write_file", json!({ "file_path": "a.txt", "content": "v1" }))]),
            text_reply("wrote v1"),
            tool_reply(vec![("t1", "run_terminal", json!({ "command": "echo hi > shell.txt" })), ("w2", "write_file", json!({ "file_path": "a.txt", "content": "v2" }))]),
            text_reply("wrote v2"),
        ])
        .await;
        let mut r = rig(name, &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        let mut got = Vec::new();
        for prompt in ["first", "second"] {
            r.controller.handle(json!({ "type": "user-message", "content": prompt }), &tx).await;
            wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        }
        (r, tx)
    }

    fn roles(r: &Rig) -> Vec<String> {
        r.controller.inner.conversation_message()["messages"].as_array().unwrap().iter().map(|m| format!("{}:{}", m["role"].as_str().unwrap(), m["content"].as_str().unwrap())).collect()
    }

    #[tokio::test]
    async fn a_message_can_be_deleted_from_the_conversation() {
        let (mut r, tx) = two_turns("delete").await;
        assert_eq!(roles(&r), ["user:first", "agent:wrote v1", "user:second", "agent:wrote v2"]);
        r.controller.handle(json!({ "type": "message-action", "action": "delete", "role": "agent", "content": "wrote v1" }), &tx).await;
        assert_eq!(roles(&r), ["user:first", "user:second", "agent:wrote v2"]);
        let events = r.controller.inner.conversation_message()["events"].clone();
        assert!(!events.to_string().contains("wrote v1") && events.to_string().contains("wrote v2"), "it leaves the timeline too");
        // A message that is not there changes nothing, and a new agent no longer remembers the deleted reply.
        r.controller.handle(json!({ "type": "message-action", "action": "delete", "role": "agent", "content": "never said" }), &tx).await;
        assert_eq!(roles(&r).len(), 3);
        let stored: Vec<Value> = r.ctx.state.get(&format!("arzeno.conversations.{}", workspace_id(&r.root))).unwrap();
        assert_eq!(stored[0]["messages"].as_array().unwrap().len(), 3, "saved");
        assert!(r.controller.inner.agents.lock().unwrap().is_empty());
        // The page sends the text without the whitespace a model left at its end.
        r.controller.handle(json!({ "type": "message-action", "action": "delete", "role": "agent", "content": "  wrote v2\n" }), &tx).await;
        assert_eq!(roles(&r), ["user:first", "user:second"]);
        let _ = &mut r.events;
    }

    #[tokio::test]
    async fn a_conversation_is_forked_at_a_message() {
        let (r, tx) = two_turns("fork").await;
        let original = r.controller.inner.active_id();
        r.controller.handle(json!({ "type": "message-action", "action": "fork", "role": "agent", "content": "wrote v1" }), &tx).await;
        let list = r.controller.inner.list_message();
        assert_eq!(list["conversations"].as_array().unwrap().len(), 2);
        assert_ne!(list["activeId"], json!(original), "the fork is open");
        assert_eq!(list["conversations"][1]["title"], "Fork of first");
        assert_eq!(roles(&r), ["user:first", "agent:wrote v1"]);
        let events = r.controller.inner.conversation_message()["events"].clone();
        assert!(events.to_string().contains("a.txt") && !events.to_string().contains("wrote v2"), "its timeline stops at the message too: {events}");
        // The original is untouched and can be opened again.
        r.controller.handle(json!({ "type": "select-conversation", "id": original }), &tx).await;
        assert_eq!(roles(&r).len(), 4);
        // Writing in the fork continues from the forked point.
        r.controller.handle(json!({ "type": "select-conversation", "id": list["activeId"] }), &tx).await;
        assert_eq!(roles(&r).len(), 2);
    }

    #[tokio::test]
    async fn rewinding_removes_the_messages_and_puts_back_what_the_agent_and_its_commands_changed() {
        let (mut r, tx) = two_turns("rewind").await;
        let project = r.root.clone();
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "v2");
        assert!(project.join("shell.txt").exists());
        let mut got = Vec::new();

        // Say no: nothing changes.
        r.controller.handle(json!({ "type": "message-action", "action": "rewind", "role": "user", "content": "second" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "host-dialog").await;
        let dialog = got.last().unwrap()["__srv"].clone();
        assert_eq!((dialog["dialog"]["kind"].clone(), dialog["dialog"]["message"].clone(), dialog["dialog"]["action"].clone(), dialog["project"].clone()), (json!("confirm"), json!("Rewind the conversation to before this message?"), json!("Rewind"), json!("demo")));
        assert_eq!(dialog["dialog"]["detail"], "2 messages will be removed and 1 file changed since then will be restored: a.txt. In total 2 files in the project differ from before this message (including changes made by commands) and will be put back.");
        // A page that opens now sees the open question.
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx2).await;
        assert!(drain(&mut rx2).await.iter().any(|m| m["__srv"]["id"] == dialog["id"]));
        r.controller.dialog_answer(dialog["id"].as_str().unwrap(), json!(false));
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "host-dialog-closed").await;
        assert_eq!(roles(&r).len(), 4);
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "v2");

        // Say yes: the second turn is undone, the first stays.
        r.controller.handle(json!({ "type": "message-action", "action": "rewind", "role": "user", "content": "second" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "host-dialog").await;
        r.controller.dialog_answer(got.last().unwrap()["__srv"]["id"].as_str().unwrap(), json!(true));
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation").await;
        assert_eq!(roles(&r), ["user:first", "agent:wrote v1"]);
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "v1", "the edit is undone");
        assert!(!project.join("shell.txt").exists(), "and so is the file a command made");
        let events = r.controller.inner.conversation_message()["events"].to_string();
        assert!(!events.contains("wrote v2") && events.contains("wrote v1"));
        // Rewinding to the very first message empties the conversation and removes the file the agent made.
        r.controller.handle(json!({ "type": "message-action", "action": "rewind", "role": "user", "content": "first" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "host-dialog").await;
        r.controller.dialog_answer(got.last().unwrap()["__srv"]["id"].as_str().unwrap(), json!(true));
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation" && e["messages"] == json!([])).await;
        assert!(!project.join("a.txt").exists());
        assert!(r.controller.inner.checkpoints.lock().unwrap().values().all(|m| m.is_empty()));
    }

    #[tokio::test]
    async fn nothing_is_rewound_while_the_agent_works() {
        let (base, _) = fake_server(vec![tool_reply(vec![("t1", "run_terminal", json!({ "command": if cfg!(windows) { "Start-Sleep -Seconds 5" } else { "sleep 5" } }))]), text_reply("late")]).await;
        let mut r = rig("rewind-busy", &base);
        let (tx, _rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "auto-approve-change", "enabled": true }), &tx).await;
        r.controller.handle(json!({ "type": "user-message", "content": "slow" }), &tx).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        r.controller.handle(json!({ "type": "message-action", "action": "rewind", "role": "user", "content": "slow" }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "agent-message" && e["content"] == "Stop the agent before rewinding the conversation.").await;
        assert!(!got.iter().any(|m| m["__srv"]["type"] == "host-dialog"));
        r.controller.handle(json!({ "type": "stop-agent" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
    }

    // ===== Specialists =====

    #[tokio::test]
    async fn custom_agents_are_offered_and_their_instructions_steer_the_run() {
        let (base, seen) = fake_server(vec![text_reply("done"), text_reply("done again"), text_reply("lite done")]).await;
        let mut r = rig("specialists", &base);
        let agents_dir = r.ctx.config.agent_home.join(".arzeno").join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(agents_dir.join("docs.agent.md"), "---\nname: Docs writer\ndescription: Writes docs\n---\n\nAlways write in haiku.").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx).await;
        let list = drain(&mut rx).await.into_iter().find(|m| m["type"] == "custom-agents").unwrap();
        let ids: Vec<&str> = list["agents"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["builtin:lite", "builtin:explore", "builtin:review", "builtin:implement", "builtin:test", "builtin:webtest", "custom:arzeno:docs.agent.md"]);
        assert_eq!(list["agents"][6]["name"], "Docs writer");

        let mut got = Vec::new();
        r.controller.handle(json!({ "type": "user-message", "content": "write", "mode": "custom:arzeno:docs.agent.md" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let first = seen.lock().unwrap()[0].clone();
        let system = first["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("# Active specialist instructions\nSelected specialist file: ") && system.contains("\nAlways write in haiku."), "the file's text is in the prompt");
        assert!(first["tools"].as_array().unwrap().len() > 10, "a custom agent has the full tool set");

        // A built-in specialist.
        r.controller.handle(json!({ "type": "user-message", "content": "review", "mode": "builtin:review" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let second = seen.lock().unwrap()[1].clone();
        assert!(second["messages"][0]["content"].as_str().unwrap().contains("You are the Code Review specialist."));
        assert!(!second["tools"].to_string().contains("write_file"), "a reviewer cannot edit");

        // Lite: a short prompt and a handful of tools.
        r.controller.handle(json!({ "type": "user-message", "content": "lite", "mode": "builtin:lite" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        let lite = seen.lock().unwrap()[2].clone();
        let names: Vec<&str> = lite["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["run_terminal", "shell_output", "kill_shell", "web_fetch", "browser"]);
        let prompt = lite["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.starts_with("You are a coding agent working in ") && !prompt.contains("# Tone and style") && prompt.len() < 1500, "{prompt}");
    }

    #[tokio::test]
    async fn the_sidebar_switches_projects_opens_the_new_project_dialog_and_ignores_unknown_paths() {
        let mut r = rig("sidebar", "http://127.0.0.1:9/v1");
        let (tx, _rx) = mpsc::unbounded_channel();
        let path = (r.ctx.projects)()[0].1.to_string_lossy().into_owned();
        r.controller.handle(json!({ "type": "project-switch", "path": path }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "navigate").await;
        assert_eq!(got.last().unwrap()["__srv"]["project"], "demo");
        r.controller.handle(json!({ "type": "open-folder" }), &tx).await;
        wait_for(&mut r.events, &mut got, |e| e["__srv"]["type"] == "new-project").await;
        // A path that is not a project of this server goes nowhere; removing the open project is refused.
        r.controller.handle(json!({ "type": "project-switch", "path": "/nowhere/else" }), &tx).await;
        r.controller.handle(json!({ "type": "project-remove", "path": path }), &tx).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut extra = Vec::new();
        while let Ok(e) = r.events.try_recv() {
            extra.push(e);
        }
        assert!(!extra.iter().any(|e| e["__srv"]["type"] == "navigate"), "{extra:?}");
    }

    #[tokio::test]
    async fn the_project_list_says_which_other_project_works() {
        let r = rig("working-dot", "http://127.0.0.1:9/v1");
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "webview-ready" }), &tx).await;
        let got = drain(&mut rx).await;
        let projects = got.iter().find(|m| m["type"] == "projects").unwrap()["projects"].clone();
        assert_eq!(projects[0]["name"], "demo");
        assert_eq!(projects[0]["working"], false);
        let other = projects.as_array().unwrap().iter().find(|p| p["name"] == "other").expect("the other project is listed");
        assert_eq!(other["working"], true, "{projects}");
    }

    #[tokio::test]
    async fn the_context_counts_the_tool_results_and_the_viewer_shows_what_the_model_received() {
        let (base, _) = fake_server(vec![tool_reply(vec![("c1", "read_file", json!({ "file_path": "notes.txt" }))]), text_reply("Read it.")]).await;
        let mut r = rig("context-live", &base);
        std::fs::write(r.root.join("notes.txt"), "a line of the notes file\n".repeat(2000)).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "user-message", "content": "read the notes", "mode": "agent", "attachments": [] }), &tx).await;
        let mut got = Vec::new();
        wait_for(&mut r.events, &mut got, |e| e["type"] == "conversation-work" && e["active"] == false).await;
        // The circle grew with the file the agent read, while the visible messages are only two short lines.
        let infos: Vec<&Value> = got.iter().filter(|m| m["type"] == "context-info").collect();
        let last = infos.last().expect("the page got context updates during the run");
        assert!(last["toolTokens"].as_u64().unwrap() > 3000, "the tool result is in the context: {last}");
        assert!(infos.len() >= 3, "it was refreshed during the run, not only at the end: {}", infos.len());
        let used: Vec<u64> = infos.iter().map(|m| m["usedTokens"].as_u64().unwrap()).collect();
        assert!(used.windows(2).any(|w| w[1] > w[0]), "{used:?}");
        // The viewer gets the real context: system prompt, tools and every message in order.
        r.controller.handle(json!({ "type": "context-snapshot-request", "masked": false }), &tx).await;
        let replies = drain(&mut rx).await;
        let snapshot = replies.iter().find(|m| m["type"] == "context-snapshot").expect("a snapshot answers the request")["content"].as_str().unwrap().to_string();
        assert!(snapshot.contains("===== SYSTEM PROMPT") && snapshot.contains("===== TOOLS (") && snapshot.contains("USER") && snapshot.contains("a line of the notes file"), "{}", &snapshot[..300.min(snapshot.len())]);
    }

    #[tokio::test]
    async fn files_from_the_device_and_the_project_become_attachments_and_nothing_outside_the_project_does() {
        use base64::Engine;
        let r = rig("attach", "http://127.0.0.1:9/v1");
        std::fs::create_dir_all(r.root.join("src")).unwrap();
        std::fs::write(r.root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(r.root.parent().unwrap().join("secret.txt"), "outside").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        r.controller.handle(json!({ "type": "attach-file-data", "files": [{ "name": "notes.txt", "data": b64(b"din telefon") }, { "name": "poza.jpg", "data": b64(&[1, 2, 3]) }] }), &tx).await;
        let got = drain(&mut rx).await;
        let attachments = got.iter().find(|m| m["type"] == "attachments").unwrap()["attachments"].as_array().unwrap().clone();
        assert_eq!((attachments[0]["path"].as_str(), attachments[0]["kind"].as_str(), attachments[0]["content"].as_str()), (Some("notes.txt"), Some("file"), Some("din telefon")));
        assert_eq!(attachments[1]["kind"], "image");
        // A file and a folder of the project.
        r.controller.handle(json!({ "type": "attach-workspace-path", "path": "src/main.rs", "kind": "file" }), &tx).await;
        r.controller.handle(json!({ "type": "attach-workspace-path", "path": "src", "kind": "folder" }), &tx).await;
        // Paths that leave the project are refused.
        r.controller.handle(json!({ "type": "attach-workspace-path", "path": "../secret.txt", "kind": "file" }), &tx).await;
        r.controller.handle(json!({ "type": "attach-workspace-path", "path": "/etc/passwd", "kind": "file" }), &tx).await;
        let got = drain(&mut rx).await;
        let sent: Vec<&Value> = got.iter().filter(|m| m["type"] == "attachments").collect();
        assert_eq!(sent.len(), 2, "{got:?}");
        assert_eq!((sent[0]["attachments"][0]["path"].as_str(), sent[0]["attachments"][0]["content"].as_str()), (Some("src/main.rs"), Some("fn main() {}")));
        assert_eq!((sent[1]["attachments"][0]["kind"].as_str(), sent[1]["attachments"][0]["content"].as_str()), (Some("folder"), Some("main.rs")));
    }

    #[tokio::test]
    async fn enhance_prompt_returns_the_rewritten_prompt_or_says_why_it_could_not() {
        let (base, seen) = crate::agent::run::tests::smart_server(|_| {
            let (status, text) = text_reply("Fix the login bug: the form must accept e-mail addresses with a plus sign.");
            (status, text, 0)
        })
        .await;
        let r = rig("enhance", &base);
        let (tx, mut rx) = mpsc::unbounded_channel();
        r.controller.handle(json!({ "type": "enhance-prompt", "content": "repara login" }), &tx).await;
        let got = drain(&mut rx).await;
        assert_eq!(got.iter().find(|m| m["type"] == "enhanced-prompt").unwrap()["content"], "Fix the login bug: the form must accept e-mail addresses with a plus sign.");
        let request = seen.lock().unwrap()[0].clone();
        assert_eq!(request["messages"][1]["content"], "repara login");
        // A model that cannot be reached: the page is told.
        let broken = rig("enhance-broken", "http://127.0.0.1:9/v1");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        broken.controller.handle(json!({ "type": "enhance-prompt", "content": "repara login" }), &tx2).await;
        let got = drain(&mut rx2).await;
        assert!(got.iter().any(|m| m["type"] == "error" && m["message"].as_str().unwrap().starts_with("Could not enhance prompt: ")), "{got:?}");
    }
}
