//! Port of `mcp/McpBridge.ts`: MCP servers (Model Context Protocol) started as child processes, their tools offered to the model.
//!
//! The protocol is JSON-RPC 2.0, one message per line over the server's stdin and stdout. Only what the agent needs is
//! implemented: `initialize`, `tools/list` (with paging) and `tools/call`, answering the server's `ping`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// One running server.
struct Client {
    name: String,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: Pending,
    next_id: AtomicU64,
    child: tokio::sync::Mutex<Child>,
}

impl Client {
    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut line = message.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await.map_err(|e| format!("the server is not running: {e}"))?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration, cancel: Option<&CancellationToken>) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        if let Err(error) = self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(error);
        }
        let interrupted = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let outcome = tokio::select! {
            answer = rx => answer.map_err(|_| "the server closed the connection".to_string()).and_then(|r| r),
            _ = tokio::time::sleep(timeout) => Err(format!("{method} did not finish within {} s", timeout.as_secs())),
            _ = interrupted => Err("interrupted by the user".to_string()),
        };
        if outcome.is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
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
    let client = Client { name: config["name"].as_str().unwrap_or(command).to_string(), stdin: stdin.clone(), pending: pending.clone(), next_id: AtomicU64::new(1), child: tokio::sync::Mutex::new(child) };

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
            let mut child = client.child.lock().await;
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
