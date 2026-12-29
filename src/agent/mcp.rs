//! Port of `mcp/McpBridge.ts`: MCP servers (Model Context Protocol) started as child processes, their tools offered to the model.
//!
//! The protocol is JSON-RPC 2.0, one message per line over the server's stdin and stdout, or over HTTP (Streamable
//! HTTP: each message is a POST, answered with JSON or an event stream). Only what the agent needs is implemented: `initialize`, `tools/list` (with paging) and `tools/call`, answering the server's `ping`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// A server with more tools than this is deferred unless its exposure says otherwise.
pub const MCP_AUTO_DEFER_ABOVE: usize = 8;
const PROTOCOL_VERSION: &str = "2024-11-05";
const START_TIMEOUT: Duration = Duration::from_secs(30);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// One server reached over HTTP.
struct Http {
    client: reqwest::Client,
    url: String,
    /// Given by the server at `initialize`, and sent back with every later request.
    session: Mutex<Option<String>>,
}

impl Http {
    fn new(config: &Value) -> Result<Self, String> {
        let url = config["url"].as_str().unwrap_or("").trim().to_string();
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err("the address must start with https:// or http://".into());
        }
        let mut headers = reqwest::header::HeaderMap::new();
        for (key, value) in config["headers"].as_object().into_iter().flatten() {
            let name = reqwest::header::HeaderName::from_bytes(key.as_bytes()).map_err(|_| format!("{key} is not a valid header name"))?;
            let value = reqwest::header::HeaderValue::from_str(value.as_str().unwrap_or("")).map_err(|_| format!("the value of the header {key} is not valid"))?;
            headers.insert(name, value);
        }
        // No redirects: the headers hold secrets meant for this address only.
        let client = reqwest::Client::builder().default_headers(headers).redirect(reqwest::redirect::Policy::none()).connect_timeout(START_TIMEOUT).build().map_err(|e| e.to_string())?;
        Ok(Self { client, url, session: Mutex::new(None) })
    }

    fn session(&self) -> Option<String> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Posts one message; `expect` is the id whose answer is wanted (none for a notification).
    async fn post(&self, message: &Value, expect: Option<u64>) -> Result<Value, String> {
        let mut request = self.client.post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .json(message);
        if let Some(session) = self.session() {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = request.send().await.map_err(|e| format!("could not reach the server: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let body: String = response.text().await.unwrap_or_default().chars().take(300).collect();
            return Err(format!("HTTP {}: {body}", status.as_u16()));
        }
        if let Some(session) = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.to_string());
        }
        let Some(id) = expect else { return Ok(Value::Null) };
        let streamed = response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
        if !streamed {
            let message: Value = response.json().await.map_err(|e| format!("the server's answer is not JSON: {e}"))?;
            return answer(&message);
        }
        // Server-sent events: the data lines of an event make one message; the stream may carry others before ours.
        let mut chunks = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut data = String::new();
        while let Some(chunk) = chunks.next().await {
            buffer.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
            if buffer.len() + data.len() > 20_000_000 {
                return Err("the server's answer is too large".into());
            }
            while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(part) = line.strip_prefix("data:") {
                    data.push_str(part.strip_prefix(' ').unwrap_or(part));
                    data.push('\n');
                } else if line.is_empty() {
                    if let Ok(message) = serde_json::from_str::<Value>(data.trim()) {
                        if message["id"].as_u64() == Some(id) && message.get("method").is_none() {
                            return answer(&message);
                        }
                    }
                    data.clear();
                }
            }
        }
        Err("the server closed the connection".into())
    }
}

/// The result of a JSON-RPC answer, or its error message.
fn answer(message: &Value) -> Result<Value, String> {
    match message.get("error") {
        Some(error) => Err(error["message"].as_str().unwrap_or("the server answered with an error").to_string()),
        None => Ok(message["result"].clone()),
    }
}

/// One server.
struct Client {
    name: String,
    transport: Transport,
    next_id: AtomicU64,
}

enum Transport {
    Process(Process),
    Http(Http),
}

/// A server running as a child process.
struct Process {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: Pending,
    child: tokio::sync::Mutex<Child>,
}

impl Process {
    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await.map_err(|e| format!("the server is not running: {e}"))?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

}

impl Client {
    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        match &self.transport {
            Transport::Process(process) => process.send(&message).await,
            Transport::Http(http) => http.post(&message, None).await.map(|_| ()),
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration, cancel: Option<&CancellationToken>) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let exchange = async {
            match &self.transport {
                Transport::Http(http) => http.post(&message, Some(id)).await,
                Transport::Process(process) => {
                    let (tx, rx) = oneshot::channel();
                    process.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
                    process.send(&message).await?;
                    rx.await.map_err(|_| "the server closed the connection".to_string()).and_then(|r| r)
                }
            }
        };
        let interrupted = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let outcome = tokio::select! {
            answer = exchange => answer,
            _ = tokio::time::sleep(timeout) => Err(format!("{method} did not finish within {} s", timeout.as_secs())),
            _ = interrupted => Err("interrupted by the user".to_string()),
        };
        if outcome.is_err() {
            if let Transport::Process(process) = &self.transport {
                process.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            }
            // Tell the server it may stop working on it.
            let _ = self.notify("notifications/cancelled", json!({ "requestId": id, "reason": "the agent stopped waiting" })).await;
        }
        outcome
    }
}

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub server: usize,
    pub deferred: bool,
}

/// The servers of one project and the tools they offer.
pub struct McpBridge {
    clients: Vec<Client>,
    tools: Vec<McpTool>,
    /// Why a server did not start, for the page to show.
    pub failures: Vec<String>,
}

fn shell_quote(argument: &str) -> String {
    if !argument.is_empty() && argument.chars().all(|c| c.is_ascii_alphanumeric() || "._:+#/@%=-\\".contains(c)) { argument.to_string() } else { format!("\"{}\"", argument.replace('"', "\"\"")) }
}

async fn start_server(config: &Value, env: &[(String, String)], cwd: &Path) -> Result<(Client, Vec<(String, String, Value)>, bool), String> {
    let client = if config["url"].as_str().is_some_and(|u| !u.trim().is_empty()) {
        let name = config["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("server").to_string();
        Client { name, transport: Transport::Http(Http::new(config)?), next_id: AtomicU64::new(1) }
    } else {
        start_process(config, env, cwd)?
    };
    list_tools(client, config).await
}

fn start_process(config: &Value, env: &[(String, String)], cwd: &Path) -> Result<Client, String> {
    let command = config["command"].as_str().filter(|c| !c.trim().is_empty()).ok_or("the server has no command")?;
    let args: Vec<String> = config["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_string)).collect();
    // Servers run like the agent's shell commands: its environment plus what the server's settings add.
    let mut variables: Vec<(String, String)> = env.to_vec();
    for (key, value) in config["env"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            variables.retain(|(k, _)| k != key);
            variables.push((key.clone(), value.to_string()));
        }
    }
    let mut cmd = if cfg!(windows) {
        // Programs such as npx are .cmd files there: the shell finds them.
        let line = std::iter::once(command.to_string()).chain(args.iter().cloned()).map(|a| shell_quote(&a)).collect::<Vec<_>>().join(" ");
        let mut c = Command::new(std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into()));
        c.args(["/d", "/s", "/c", &line]);
        c
    } else {
        let mut c = Command::new(command);
        c.args(&args);
        c
    };
    cmd.current_dir(cwd).env_clear().envs(variables).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    crate::identity::apply_tokio(&mut cmd);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("could not start {command}: {e}"))?;
    let stdin = Arc::new(tokio::sync::Mutex::new(child.stdin.take().ok_or("no stdin")?));
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let pending: Pending = Arc::default();
    let process = Process { stdin: stdin.clone(), pending: pending.clone(), child: tokio::sync::Mutex::new(child) };
    let client = Client { name: config["name"].as_str().unwrap_or(command).to_string(), transport: Transport::Process(process), next_id: AtomicU64::new(1) };

    // What the server says: answers to our requests, and requests of its own (ping), which are answered here.
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // Anything that is not a JSON message (a banner, a log line on stdout) is ignored.
            let Ok(message) = serde_json::from_str::<Value>(line.trim()) else { continue };
            if message.get("method").is_some() && message.get("id").is_some() {
                let reply = if message["method"] == "ping" {
                    json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} })
                } else {
                    json!({ "jsonrpc": "2.0", "id": message["id"], "error": { "code": -32601, "message": "Method not supported by this client" } })
                };
                let mut out = stdin.lock().await;
                let _ = out.write_all(format!("{reply}\n").as_bytes()).await;
                let _ = out.flush().await;
            } else if let Some(id) = message["id"].as_u64() {
                let outcome = match message.get("error") {
                    Some(error) => Err(error["message"].as_str().unwrap_or("the server answered with an error").to_string()),
                    None => Ok(message["result"].clone()),
                };
                if let Some(waiting) = pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                    let _ = waiting.send(outcome);
                }
            }
        }
        // The server ended: nobody waits for it any more.
        for (_, waiting) in pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            let _ = waiting.send(Err("the server closed the connection".into()));
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!("mcp stderr: {line}");
        }
    });

    Ok(client)
}

async fn list_tools(client: Client, config: &Value) -> Result<(Client, Vec<(String, String, Value)>, bool), String> {
    let tools = tokio::time::timeout(START_TIMEOUT, async {
        client.request("initialize", json!({ "protocolVersion": PROTOCOL_VERSION, "capabilities": {}, "clientInfo": { "name": client.name, "version": "1.0.0" } }), START_TIMEOUT, None).await?;
        client.notify("notifications/initialized", json!({})).await?;
        let mut tools: Vec<(String, String, Value)> = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c })).unwrap_or_else(|| json!({}));
            let page = client.request("tools/list", params, START_TIMEOUT, None).await?;
            for tool in page["tools"].as_array().into_iter().flatten() {
                let Some(name) = tool["name"].as_str() else { continue };
                let description = tool["description"].as_str().filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| format!("MCP tool from {}", client.name));
                let schema = if tool["inputSchema"].is_object() { tool["inputSchema"].clone() } else { json!({ "type": "object", "properties": {} }) };
                tools.push((name.to_string(), description, schema));
            }
            match page["nextCursor"].as_str().filter(|c| !c.is_empty()) {
                Some(next) if tools.len() < 1000 => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok::<_, String>(tools)
    })
    .await
    .map_err(|_| format!("{} did not start within {} s", client.name, START_TIMEOUT.as_secs()))??;
    let exposure = config["exposure"].as_str().unwrap_or("auto");
    let deferred = exposure == "deferred" || (exposure != "direct" && tools.len() > MCP_AUTO_DEFER_ABOVE);
    Ok((client, tools, deferred))
}

impl McpBridge {
    pub fn empty() -> Self {
        Self { clients: Vec::new(), tools: Vec::new(), failures: Vec::new() }
    }

    /// Starts every enabled server. One that fails does not stop the others; its reason goes into `failures`.
    pub async fn start(servers: &[Value], env: &[(String, String)], cwd: &Path, builtin_names: &[String]) -> Self {
        let mut bridge = Self::empty();
        for config in servers.iter().filter(|s| s["enabled"] != json!(false)) {
            let label = config["name"].as_str().or_else(|| config["id"].as_str()).unwrap_or("server").to_string();
            match start_server(config, env, cwd).await {
                Ok((client, tools, deferred)) => {
                    let index = bridge.clients.len();
                    for (name, description, parameters) in tools {
                        if builtin_names.contains(&name) {
                            bridge.failures.push(format!("{label}: the tool {name} has the name of a built-in tool and was left out."));
                        } else if bridge.tools.iter().any(|t| t.name == name) {
                            bridge.failures.push(format!("{label}: the tool {name} is already offered by another server and was left out."));
                        } else {
                            bridge.tools.push(McpTool { name, description, parameters, server: index, deferred });
                        }
                    }
                    bridge.clients.push(client);
                }
                Err(error) => bridge.failures.push(format!("{label}: {error}")),
            }
        }
        bridge
    }

    /// The tools as the model is offered them; `deferred` ones are listed only after tool_search finds them.
    pub fn tools(&self) -> Vec<Value> {
        self.tools.iter().map(|t| json!({ "name": t.name, "description": t.description, "parameters": t.parameters, "deferred": t.deferred })).collect()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }

    /// (success, text of the result).
    pub async fn call(&self, name: &str, arguments: &Value, timeout: Duration, cancel: &CancellationToken) -> (bool, String) {
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else { return (false, format!("Unknown MCP tool: {name}")) };
        let client = &self.clients[tool.server];
        match client.request("tools/call", json!({ "name": name, "arguments": arguments }), timeout, Some(cancel)).await {
            Err(error) => (false, format!("MCP tool call failed: {error}")),
            Ok(result) => {
                let items: Vec<Value> = match &result["content"] {
                    Value::Array(items) => items.clone(),
                    Value::Null => Vec::new(),
                    other => vec![other.clone()],
                };
                let text = items.iter().map(|item| if item["type"] == "text" { item["text"].as_str().unwrap_or("").to_string() } else { item.to_string() }).collect::<Vec<_>>().join("\n");
                (result["isError"] != json!(true), if text.is_empty() { "No content returned".into() } else { text })
            }
        }
    }

    /// Stops every server.
    pub async fn shutdown(&self) {
        for client in &self.clients {
            let process = match &client.transport {
                Transport::Process(process) => process,
                Transport::Http(http) => {
                    if let Some(session) = http.session() {
                        let _ = http.client.delete(&http.url).header("Mcp-Session-Id", session).timeout(Duration::from_secs(5)).send().await;
                    }
                    continue;
                }
            };
            let mut child = process.child.lock().await;
            // Through the shell (Windows) the server is a grandchild: the whole tree goes.
            if let Some(pid) = child.id() {
                super::shell::kill_tree(pid);
            }
            let _ = child.kill().await;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A Streamable HTTP server: JSON for the handshake, an event stream for tool calls, a session id to send back.
    #[tokio::test]
    async fn a_remote_server_is_reached_over_http_with_its_headers() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        let handler = |headers: HeaderMap, body: String| async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer k") {
                return (StatusCode::UNAUTHORIZED, "Missing key").into_response();
            }
            let message: Value = serde_json::from_str(&body).unwrap();
            let id = message["id"].clone();
            let reply = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
            match message["method"].as_str().unwrap_or("") {
                "initialize" => ([("content-type", "application/json"), ("mcp-session-id", "s1")], reply(json!({}))).into_response(),
                _ if headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) != Some("s1") => StatusCode::BAD_REQUEST.into_response(),
                "tools/list" => ([("content-type", "application/json")], reply(json!({ "tools": [{ "name": "echo" }] }))).into_response(),
                "tools/call" => {
                    let note = r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#;
                    let events = format!("event: message\r\ndata: {note}\r\n\r\nevent: message\r\ndata: {}\r\n\r\n", reply(json!({ "content": [{ "type": "text", "text": "over http" }] })));
                    ([("content-type", "text/event-stream")], events).into_response()
                }
                _ => StatusCode::ACCEPTED.into_response(),
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, axum::Router::new().route("/mcp", axum::routing::post(handler))).await.unwrap() });

        let dir = std::env::temp_dir();
        let good = json!({ "id": "r", "name": "Remote", "url": url, "headers": { "Authorization": "Bearer k" }, "enabled": true });
        let bridge = McpBridge::start(&[good], &[], &dir, &[]).await;
        assert_eq!(bridge.failures, Vec::<String>::new());
        let (ok, text) = bridge.call("echo", &json!({}), Duration::from_secs(10), &CancellationToken::new()).await;
        assert_eq!((ok, text.as_str()), (true, "over http"));
        bridge.shutdown().await;

        let refused = json!({ "id": "n", "name": "NoKey", "url": url, "enabled": true });
        let bridge = McpBridge::start(&[refused], &[], &dir, &[]).await;
        assert!(bridge.failures[0].starts_with("NoKey: HTTP 401: Missing key"), "{:?}", bridge.failures);
    }

    /// A small MCP server written in Node (the tests are skipped where Node is missing).
    pub(crate) fn fake_server(dir: &Path, name: &str, tools: usize) -> Option<Value> {
        if std::process::Command::new("node").arg("-v").output().is_err() {
            return None;
        }
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join(format!("{name}.js"));
        std::fs::write(&script, r#"
const readline = require('readline');
const count = Number(process.argv[2] || 2);
const tools = [
  { name: 'echo', description: 'Echoes the text back', inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } },
  { name: 'fail', description: 'Always fails', inputSchema: { type: 'object', properties: {} } },
  { name: 'slow', description: 'Takes a long time', inputSchema: { type: 'object', properties: {} } },
  { name: 'image', description: 'Returns an image block', inputSchema: { type: 'object', properties: {} } },
  { name: 'read_file', description: 'Collides with a built-in tool', inputSchema: { type: 'object', properties: {} } },
];
if (count < tools.length) tools.length = count;
for (let i = tools.length; i < count; i++) tools.push({ name: 'extra_' + i, description: 'Extra tool ' + i, inputSchema: { type: 'object', properties: {} } });
const send = (m) => process.stdout.write(JSON.stringify(m) + '\n');
console.log('banner line that is not JSON');
let pinged = false;
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  const m = JSON.parse(line);
  if (m.method === 'initialize') {
    send({ jsonrpc: '2.0', method: 'notifications/message', params: { level: 'info', data: 'hello' } });
    return send({ jsonrpc: '2.0', id: m.id, result: { protocolVersion: m.params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'fake', version: '1' } } });
  }
  if (m.method === 'tools/list') {
    const start = Number((m.params && m.params.cursor) || 0);
    const page = tools.slice(start, start + 3);
    return send({ jsonrpc: '2.0', id: m.id, result: { tools: page, nextCursor: start + 3 < tools.length ? String(start + 3) : undefined } });
  }
  if (m.method === 'tools/call') {
    const { name, arguments: args } = m.params;
    if (name === 'echo') return send({ jsonrpc: '2.0', id: m.id, result: { content: [{ type: 'text', text: 'echo: ' + args.text }, { type: 'text', text: process.env.FAKE_MARK || 'no mark' }] } });
    if (name === 'fail') return send({ jsonrpc: '2.0', id: m.id, result: { isError: true, content: [{ type: 'text', text: 'it failed' }] } });
    if (name === 'image') return send({ jsonrpc: '2.0', id: m.id, result: { content: [{ type: 'image', data: 'AAAA', mimeType: 'image/png' }] } });
    if (name === 'slow') return;
    return send({ jsonrpc: '2.0', id: m.id, error: { code: -32602, message: 'unknown tool ' + name } });
  }
  if (m.method === 'ping') return send({ jsonrpc: '2.0', id: m.id, result: {} });
});
"#).unwrap();
        Some(json!({ "id": name, "name": name, "command": "node", "args": [script.to_string_lossy(), tools.to_string()], "enabled": true, "env": { "FAKE_MARK": "from-settings" } }))
    }

    pub(crate) fn env() -> Vec<(String, String)> {
        std::env::vars().collect()
    }

    pub(crate) fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("arzeno-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[tokio::test]
    async fn a_server_is_started_its_tools_paged_in_and_called() {
        let d = dir("basic");
        let Some(server) = fake_server(&d, "fake", 5) else { return };
        let builtin = vec!["read_file".to_string()];
        let bridge = McpBridge::start(&[server], &env(), &d, &builtin).await;
        let names: Vec<String> = bridge.tools().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["echo", "fail", "slow", "image"], "five tools came in two pages, and the one named like a built-in tool was left out");
        assert_eq!(bridge.failures, ["fake: the tool read_file has the name of a built-in tool and was left out."]);
        assert_eq!(bridge.tools()[0]["parameters"]["required"], json!(["text"]));
        assert!(bridge.tools().iter().all(|t| t["deferred"] == false), "a small server is listed directly");
        let cancel = CancellationToken::new();
        let (ok, text) = bridge.call("echo", &json!({ "text": "hi" }), Duration::from_secs(10), &cancel).await;
        assert_eq!((ok, text.as_str()), (true, "echo: hi\nfrom-settings"), "the server's own environment reaches it");
        assert_eq!(bridge.call("fail", &json!({}), Duration::from_secs(10), &cancel).await, (false, "it failed".to_string()));
        let (ok, image) = bridge.call("image", &json!({}), Duration::from_secs(10), &cancel).await;
        assert!(ok && image.contains("\"type\":\"image\""), "{image}");
        let (ok, unknown) = bridge.call("nope", &json!({}), Duration::from_secs(10), &cancel).await;
        assert_eq!((ok, unknown.as_str()), (false, "Unknown MCP tool: nope"));
        bridge.shutdown().await;
        let (ok, after) = bridge.call("echo", &json!({ "text": "x" }), Duration::from_secs(5), &cancel).await;
        assert!(!ok && after.starts_with("MCP tool call failed"), "{after}");
    }

    #[tokio::test]
    async fn a_big_server_is_deferred_unless_its_settings_say_otherwise() {
        let d = dir("exposure");
        let Some(big) = fake_server(&d, "big", 12) else { return };
        let bridge = McpBridge::start(&[big.clone()], &env(), &d, &[]).await;
        assert_eq!(bridge.tools().len(), 12);
        assert!(bridge.tools().iter().all(|t| t["deferred"] == true), "more than eight tools are hidden until tool_search finds them");
        let mut direct = big.clone();
        direct["exposure"] = json!("direct");
        assert!(McpBridge::start(&[direct], &env(), &d, &[]).await.tools().iter().all(|t| t["deferred"] == false));
        let Some(small) = fake_server(&d, "small", 2) else { return };
        let mut deferred = small;
        deferred["exposure"] = json!("deferred");
        assert!(McpBridge::start(&[deferred], &env(), &d, &[]).await.tools().iter().all(|t| t["deferred"] == true));
    }

    #[tokio::test]
    async fn servers_that_fail_are_reported_and_the_others_still_start() {
        let d = dir("failing");
        let Some(good) = fake_server(&d, "good", 2) else { return };
        let missing = json!({ "id": "m", "name": "Missing", "command": "definitely-not-a-program-xyz", "enabled": true });
        let silent = json!({ "id": "s", "name": "Silent", "command": "node", "args": ["-e", "setTimeout(()=>{}, 60000)"], "enabled": true });
        let off = json!({ "id": "o", "name": "Off", "command": "node", "args": ["-e", "1"], "enabled": false });
        let crashing = json!({ "id": "c", "name": "Crashing", "command": "node", "args": ["-e", "process.exit(1)"], "enabled": true });
        let bridge = McpBridge::start(&[missing, crashing, off, good.clone()], &env(), &d, &[]).await;
        assert_eq!(bridge.tools().len(), 2, "the good server works");
        assert_eq!(bridge.failures.len(), 2);
        assert!(bridge.failures[0].starts_with("Missing: could not start") || bridge.failures[0].contains("Missing:"), "{:?}", bridge.failures);
        assert!(bridge.failures[1].starts_with("Crashing: "), "{:?}", bridge.failures);
        let _ = silent;
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_call_that_never_answers_ends_at_its_timeout_or_when_stopped() {
        let d = dir("slow");
        let Some(server) = fake_server(&d, "slowpoke", 3) else { return };
        let bridge = McpBridge::start(&[server], &env(), &d, &[]).await;
        let started = std::time::Instant::now();
        let (ok, text) = bridge.call("slow", &json!({}), Duration::from_millis(500), &CancellationToken::new()).await;
        assert!(!ok && text.contains("did not finish within"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stopper.cancel();
        });
        let (ok, text) = bridge.call("slow", &json!({}), Duration::from_secs(60), &cancel).await;
        assert!(!ok && text.contains("interrupted by the user"), "{text}");
        // The server is still usable after an abandoned call.
        let (ok, text) = bridge.call("echo", &json!({ "text": "again" }), Duration::from_secs(10), &CancellationToken::new()).await;
        assert!(ok && text.starts_with("echo: again"));
        bridge.shutdown().await;
    }
}
