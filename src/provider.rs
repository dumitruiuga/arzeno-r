//! Port of `providers/OpenAICompatibleProvider.ts`: one chat request to an OpenAI-compatible server (Ollama, llama.cpp,
//! vLLM, LM Studio, OpenAI, OpenRouter), streamed or not, with tool calls.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures::StreamExt;
use regex::Regex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::settings::ProviderConfig;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub parameters: Value,
    /// The arguments the model wrote were not valid JSON (for example cut off at the output limit).
    pub invalid_arguments: bool,
    pub raw_arguments: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Completion {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub stop_reason: String,
    pub metrics: Option<Value>,
    /// Set when Arzeno stopped the reply because a write_file part ran past the part size: the lines written by then.
    pub part_cut_at_lines: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub messages: Vec<Value>,
    pub tools: Vec<Value>,
    pub temperature: Option<f64>,
    /// Sent only to servers known to take it (see `takes_repeat_penalty`).
    pub repeat_penalty: Option<f64>,
    pub max_tokens: Option<u64>,
    /// `auto`, `off`, `low`, `medium`, `high` or `xhigh`.
    pub reasoning: Option<String>,
}

/// What the model has written so far, for the live view.
#[derive(Debug, Clone)]
pub enum Delta {
    Content(String),
    Reasoning(String),
    /// A tool call being written: its name, the target file once known, and roughly how many tokens so far.
    /// `arguments` is the raw text so far of a write_file (empty for other tools), for the part-size guard.
    ToolProgress { name: String, target: Option<String>, tokens: u64, arguments: String },
}

#[derive(Debug)]
pub enum ProviderError {
    Cancelled,
    Http { status: u16, message: String },
    Other(String),
}

impl ProviderError {
    /// Worth another try: rate limits, server errors and dropped connections.
    pub fn retryable(&self) -> bool {
        match self {
            ProviderError::Http { status, .. } => *status == 429 || *status >= 500,
            ProviderError::Other(_) => true,
            ProviderError::Cancelled => false,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Cancelled => write!(f, "Stopped."),
            ProviderError::Http { status, message } => write!(f, "{message} (HTTP {status})"),
            ProviderError::Other(message) => write!(f, "{message}"),
        }
    }
}

pub fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

/// The address a provider is reached at: the one set, else the standard one of its kind.
pub fn effective_base_url(config: &ProviderConfig) -> String {
    let set = config.base_url.trim();
    if !set.is_empty() {
        return set.to_string();
    }
    match config.kind.as_str() {
        "OpenAI" => "https://api.openai.com/v1",
        "Anthropic" => "https://api.anthropic.com/v1",
        // Google's OpenAI-compatible endpoint: the same protocol, tools and streaming as the other OpenAI-style servers.
        "GoogleGemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
        "OpenRouter" => "https://openrouter.ai/api/v1",
        _ => "http://localhost:11434/v1",
    }
    .to_string()
}

fn endpoint(base_url: &str) -> String {
    format!("{}/chat/completions", base_url.trim().trim_end_matches('/'))
}

pub fn request_body(config: &ProviderConfig, request: &ChatRequest, stream: bool) -> Value {
    let mut body = json!({ "model": config.model, "messages": request.messages, "stream": stream });
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request.tools.iter().map(|t| json!({ "type": "function", "function": { "name": t["name"], "description": t["description"], "parameters": t["parameters"] } })).collect(),
        );
    }
    if let Some(t) = request.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(m) = request.max_tokens {
        body["max_tokens"] = json!(m);
    }
    match request.reasoning.as_deref() {
        // Only servers that apply a chat template take this; OpenAI and Gemini would reject the unknown field.
        Some("off") if config.kind == "OpenAICompatible" => body["chat_template_kwargs"] = json!({ "enable_thinking": false }),
        Some("off") => {}
        Some(level @ ("low" | "medium" | "high" | "xhigh")) => {
            if config.kind == "OpenRouter" {
                body["reasoning"] = json!({ "effort": level });
            } else {
                body["reasoning_effort"] = json!(level);
            }
        }
        _ => {}
    }
    body
}

fn parse_arguments(raw: &str) -> (Value, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (json!({}), false);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value @ Value::Object(_)) => (value, false),
        _ => (json!({}), true),
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

fn progress(call: &PartialCall) -> Delta {
    let arguments = if call.name == "write_file" { call.arguments.clone() } else { String::new() };
    Delta::ToolProgress { name: call.name.clone(), target: target_so_far(&call.arguments), tokens: estimate_tokens(&call.arguments), arguments }
}

fn text_call(name: &str, parameters: Value) -> ToolCall {
    let name = if name == "list_files" { "list_directory" } else { name };
    ToolCall { id: format!("call_{}", crate::server::auth::random_token(6)), name: name.to_string(), parameters, invalid_arguments: false, raw_arguments: None }
}

/// `{"name": …, "arguments": …}`, also with both inside a "function" object.
fn json_text_call(body: &str) -> Option<ToolCall> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let name = parsed["name"].as_str().or_else(|| parsed["function"]["name"].as_str()).filter(|n| !n.is_empty())?;
    let arguments = if parsed["arguments"].is_null() { &parsed["function"]["arguments"] } else { &parsed["arguments"] };
    let parameters = match arguments {
        Value::String(raw) => parse_arguments(raw).0,
        object @ Value::Object(_) => object.clone(),
        _ => json!({}),
    };
    Some(text_call(name, parameters))
}

/// The `<parameter=x>…</parameter>` list of a `<function=…>` call. File text keeps its indentation and stays text,
/// also when it happens to be valid JSON; other values are read as JSON when they are.
fn text_parameters(body: &str) -> Value {
    static PARAMETER: OnceLock<Regex> = OnceLock::new();
    let pattern = PARAMETER.get_or_init(|| Regex::new(r"(?is)<parameter=([^>]+)>(.*?)</parameter>").unwrap());
    let mut parameters = serde_json::Map::new();
    for found in pattern.captures_iter(body) {
        let name = found[1].trim().to_string();
        let raw = &found[2];
        let value = if matches!(name.as_str(), "content" | "old_string" | "new_string") {
            let raw = raw.strip_prefix("\r\n").or_else(|| raw.strip_prefix('\n')).unwrap_or(raw);
            Value::String(raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(raw).to_string())
        } else {
            serde_json::from_str(raw.trim()).unwrap_or_else(|_| Value::String(raw.trim().to_string()))
        };
        parameters.insert(name, value);
    }
    Value::Object(parameters)
}

/// Tool calls a model wrote as text instead of calling the tool (`<tool_call>{…}</tool_call>`, `<function=name>…`,
/// DeepSeek's DSML form): the text without them, and the calls. Malformed ones stay visible in the text.
pub fn extract_text_tool_calls(content: &str) -> (String, Vec<ToolCall>) {
    static DSML: OnceLock<Regex> = OnceLock::new();
    static FUNCTION: OnceLock<Regex> = OnceLock::new();
    static JSON: OnceLock<Regex> = OnceLock::new();
    if !content.contains('<') {
        return (content.to_string(), Vec::new());
    }
    let dsml = DSML.get_or_init(|| Regex::new(r"(?is)<｜DSML｜tool_call>\s*<function_call>\s*(.*?)\s*</function_call>\s*</｜DSML｜tool_call>").unwrap());
    let function = FUNCTION.get_or_init(|| Regex::new(r"(?is)(?:<tool_call>\s*)?<function=([^>]+)>(.*?)</function>(?:\s*</tool_call>)?").unwrap());
    let json_block = JSON.get_or_init(|| Regex::new(r"(?is)<tool_call>\s*(.*?)\s*</tool_call>").unwrap());
    let mut calls = Vec::new();
    let text = dsml.replace_all(content, |found: &regex::Captures| {
        calls.extend(json_text_call(&found[1]));
        String::new()
    });
    let text = function.replace_all(&text, |found: &regex::Captures| {
        calls.push(text_call(found[1].trim(), text_parameters(&found[2])));
        String::new()
    });
    let text = json_block.replace_all(&text, |found: &regex::Captures| match json_text_call(&found[1]) {
        Some(call) => {
            calls.push(call);
            String::new()
        }
        None => found[0].to_string(),
    });
    (text.trim().to_string(), calls)
}

/// Collects the chunks of a streamed reply.
#[derive(Default)]
pub struct Accumulator {
    content: String,
    reasoning: String,
    calls: BTreeMap<u64, PartialCall>,
    finish: Option<String>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

/// `"file_path":"src/a.rs"` from arguments that may still be unfinished.
fn target_so_far(arguments: &str) -> Option<String> {
    let at = arguments.find("\"file_path\"").or_else(|| arguments.find("\"path\""))?;
    let rest = &arguments[at..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
    None
}

impl Accumulator {
    pub fn feed(&mut self, chunk: &Value, on_delta: &mut dyn FnMut(Delta)) {
        if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
            self.prompt_tokens = usage["prompt_tokens"].as_u64().or(self.prompt_tokens);
            self.completion_tokens = usage["completion_tokens"].as_u64().or(self.completion_tokens);
        }
        let Some(choice) = chunk["choices"].get(0) else { return };
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_string());
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.content.push_str(text);
            on_delta(Delta::Content(self.content.clone()));
        }
        let thinking = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()).filter(|t| !t.is_empty());
        if let Some(text) = thinking {
            self.reasoning.push_str(text);
            on_delta(Delta::Reasoning(self.reasoning.clone()));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for call in calls {
                let index = call["index"].as_u64().unwrap_or(0);
                let entry = self.calls.entry(index).or_default();
                if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) {
                    entry.id = id.to_string();
                }
                if let Some(name) = call["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = call["function"]["arguments"].as_str() {
                    entry.arguments.push_str(arguments);
                }
                on_delta(progress(entry));
            }
        }
    }

    /// The reply of an OpenAI-compatible server: also reads the tool calls a model wrote as text.
    pub fn finish(self, started: Instant) -> Completion {
        let mut done = self.collect(started);
        let (content, written) = extract_text_tool_calls(&done.content);
        if !written.is_empty() {
            if done.tool_calls.is_empty() && done.stop_reason == "stop" {
                done.stop_reason = "tool_calls".into();
            }
            done.content = content;
            done.tool_calls.extend(written);
        }
        done
    }

    fn collect(self, started: Instant) -> Completion {
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .filter(|(_, c)| !c.name.is_empty())
            .map(|(index, c)| {
                let (parameters, invalid) = parse_arguments(&c.arguments);
                ToolCall { id: if c.id.is_empty() { format!("call_{index}_{}", crate::server::auth::random_token(4)) } else { c.id }, name: c.name, parameters, invalid_arguments: invalid, raw_arguments: invalid.then_some(c.arguments) }
            })
            .collect();
        let duration_ms = started.elapsed().as_millis() as u64;
        let completion = self.completion_tokens.unwrap_or_else(|| estimate_tokens(&self.content) + estimate_tokens(&self.reasoning));
        let metrics = json!({
            "tokens": completion, "durationMs": duration_ms,
            "tokensPerSecond": if duration_ms > 0 { (completion as f64 / (duration_ms as f64 / 1000.0) * 10.0).round() / 10.0 } else { 0.0 },
            "promptTokens": self.prompt_tokens, "completionTokens": completion,
            "totalTokens": self.prompt_tokens.map(|p| p + completion),
            "promptTokensEstimated": self.prompt_tokens.is_none()
        });
        let stop_reason = match (self.finish.as_deref(), tool_calls.is_empty()) {
            (Some(reason), _) => reason.to_string(),
            (None, false) => "tool_calls".to_string(),
            (None, true) => "stop".to_string(),
        };
        Completion { content: self.content, reasoning: self.reasoning, tool_calls, stop_reason, metrics: Some(metrics), part_cut_at_lines: None }
    }
}

fn error_message(status: u16, body: &str) -> String {
    let from_json = serde_json::from_str::<Value>(body).ok().and_then(|v| v["error"]["message"].as_str().or_else(|| v["error"].as_str()).or_else(|| v["message"].as_str()).map(str::to_string));
    from_json.unwrap_or_else(|| {
        let short: String = body.trim().chars().take(300).collect();
        if short.is_empty() { format!("The server answered {status}.") } else { short }
    })
}

// ===== Anthropic =====

const ANTHROPIC_VERSION: &str = "2023-06-01";

pub fn anthropic_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    // The address is the host (https://api.anthropic.com); one that already ends in /v1 is accepted too.
    if base.ends_with("/v1") { format!("{base}/{path}") } else { format!("{base}/v1/{path}") }
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Marks the end of a message for prompt caching. Anthropic accepts at most four marks per request.
fn mark_cacheable(blocks: &mut [Value]) {
    if let Some(last) = blocks.last_mut() {
        if matches!(last["type"].as_str(), Some("text" | "tool_result")) {
            last["cache_control"] = json!({ "type": "ephemeral" });
        }
    }
}

/// The app's chat messages as Anthropic's messages API: the system prompt apart, tool calls as `tool_use` blocks and
/// their results as `tool_result` blocks of a user turn, neighbours of one role merged.
pub fn anthropic_body(config: &ProviderConfig, request: &ChatRequest, stream: bool) -> Value {
    let system: Vec<String> = request.messages.iter().filter(|m| m["role"] == "system").map(|m| content_text(&m["content"])).collect();
    let mut messages: Vec<(String, Vec<Value>)> = Vec::new();
    let mut push = |role: &str, blocks: Vec<Value>| match messages.last_mut() {
        Some((last, existing)) if last == role => existing.extend(blocks),
        _ => messages.push((role.to_string(), blocks)),
    };
    for message in &request.messages {
        match message["role"].as_str().unwrap_or("") {
            "system" => {}
            "tool" => push("user", vec![json!({ "type": "tool_result", "tool_use_id": message["tool_call_id"].as_str().unwrap_or(""), "content": content_text(&message["content"]) })]),
            "assistant" if message["tool_calls"].as_array().map(|c| !c.is_empty()).unwrap_or(false) => {
                let mut blocks = Vec::new();
                let text = message["content"].as_str().unwrap_or("");
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let raw = call["function"]["arguments"].as_str().unwrap_or("");
                    let input = if raw.trim().is_empty() { json!({}) } else { serde_json::from_str::<Value>(raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({ "__raw": raw })) };
                    blocks.push(json!({ "type": "tool_use", "id": call["id"], "name": call["function"]["name"], "input": input }));
                }
                push("assistant", blocks);
            }
            role => {
                let mut blocks = Vec::new();
                match &message["content"] {
                    Value::String(text) => blocks.push(json!({ "type": "text", "text": text })),
                    Value::Array(parts) => {
                        for part in parts {
                            match part["type"].as_str() {
                                Some("text") => blocks.push(json!({ "type": "text", "text": part["text"].as_str().unwrap_or("") })),
                                Some("image_url") => {
                                    let url = part["image_url"]["url"].as_str().unwrap_or("");
                                    let data = url.strip_prefix("data:").and_then(|rest| rest.split_once(";base64,")).filter(|(kind, _)| kind.starts_with("image/"));
                                    blocks.push(match data {
                                        Some((kind, data)) => json!({ "type": "image", "source": { "type": "base64", "media_type": kind, "data": data } }),
                                        None => json!({ "type": "text", "text": format!("(image URL not supported: {})", url.chars().take(80).collect::<String>()) }),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                push(if role == "assistant" { "assistant" } else { "user" }, blocks);
            }
        }
    }
    // Prompt caching: the system prompt and the end of the last two messages (the prefix that keeps growing).
    let count = messages.len();
    for (index, (_, blocks)) in messages.iter_mut().enumerate() {
        if index + 2 >= count {
            mark_cacheable(blocks);
        }
    }
    let mut body = json!({
        "model": config.model,
        "max_tokens": request.max_tokens.unwrap_or(4000),
        "messages": messages.into_iter().map(|(role, content)| json!({ "role": role, "content": content })).collect::<Vec<_>>(),
        "stream": stream,
    });
    if !system.is_empty() {
        body["system"] = json!([{ "type": "text", "text": system.join("\n\n"), "cache_control": { "type": "ephemeral" } }]);
    }
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(request.tools.iter().map(|t| json!({ "name": t["name"], "description": t["description"], "input_schema": t["parameters"] })).collect());
    }
    if let Some(t) = request.temperature {
        body["temperature"] = json!(t.clamp(0.0, 1.0));
    }
    body
}

fn anthropic_stop_reason(reason: &str) -> String {
    match reason {
        "end_turn" | "stop_sequence" => "stop".into(),
        "tool_use" => "tool_calls".into(),
        "max_tokens" => "length".into(),
        other => other.to_string(),
    }
}

/// Collects the events of a streamed Anthropic reply (`content_block_start`, `content_block_delta`, `message_delta`...).
#[derive(Default)]
pub struct AnthropicAccumulator {
    content: String,
    reasoning: String,
    calls: BTreeMap<u64, PartialCall>,
    finish: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl AnthropicAccumulator {
    fn usage(&mut self, usage: &Value) {
        let sum: u64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|k| usage[*k].as_u64()).sum();
        if usage["input_tokens"].is_u64() {
            self.input_tokens = Some(sum);
        }
        if let Some(out) = usage["output_tokens"].as_u64() {
            self.output_tokens = Some(out);
        }
    }

    pub fn feed(&mut self, event: &Value, on_delta: &mut dyn FnMut(Delta)) {
        match event["type"].as_str().unwrap_or("") {
            "message_start" => self.usage(&event["message"]["usage"]),
            "content_block_start" => {
                let block = &event["content_block"];
                if block["type"] == "tool_use" {
                    let entry = self.calls.entry(event["index"].as_u64().unwrap_or(0)).or_default();
                    entry.id = block["id"].as_str().unwrap_or("").to_string();
                    entry.name = block["name"].as_str().unwrap_or("").to_string();
                    on_delta(Delta::ToolProgress { name: entry.name.clone(), target: None, tokens: 0, arguments: String::new() });
                } else if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                    self.content.push_str(text);
                    on_delta(Delta::Content(self.content.clone()));
                }
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                match delta["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta["text"].as_str().filter(|t| !t.is_empty()) {
                            self.content.push_str(text);
                            on_delta(Delta::Content(self.content.clone()));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta["thinking"].as_str().filter(|t| !t.is_empty()) {
                            self.reasoning.push_str(text);
                            on_delta(Delta::Reasoning(self.reasoning.clone()));
                        }
                    }
                    "input_json_delta" => {
                        let entry = self.calls.entry(event["index"].as_u64().unwrap_or(0)).or_default();
                        entry.arguments.push_str(delta["partial_json"].as_str().unwrap_or(""));
                        on_delta(progress(entry));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.finish = Some(anthropic_stop_reason(reason));
                }
                self.usage(&event["usage"]);
            }
            _ => {}
        }
    }

    pub fn finish(self, started: Instant) -> Completion {
        let mut inner = Accumulator { content: self.content, reasoning: self.reasoning, calls: self.calls, finish: self.finish, prompt_tokens: self.input_tokens, completion_tokens: self.output_tokens };
        // An Anthropic reply that asked for tools says so in stop_reason; keep the OpenAI rule for a missing one.
        if inner.finish.is_none() && !inner.calls.is_empty() {
            inner.finish = Some("tool_calls".into());
        }
        inner.collect(started)
    }
}

/// A whole (not streamed) Anthropic reply, through the same accumulator.
fn anthropic_whole(body: &Value, on_delta: &mut dyn FnMut(Delta), started: Instant) -> Completion {
    let mut acc = AnthropicAccumulator::default();
    acc.feed(&json!({ "type": "message_start", "message": { "usage": body["usage"] } }), on_delta);
    for (index, block) in body["content"].as_array().into_iter().flatten().enumerate() {
        match block["type"].as_str().unwrap_or("") {
            "text" => acc.feed(&json!({ "type": "content_block_delta", "index": index, "delta": { "type": "text_delta", "text": block["text"] } }), on_delta),
            "thinking" => acc.feed(&json!({ "type": "content_block_delta", "index": index, "delta": { "type": "thinking_delta", "thinking": block["thinking"] } }), on_delta),
            "tool_use" => {
                acc.feed(&json!({ "type": "content_block_start", "index": index, "content_block": { "type": "tool_use", "id": block["id"], "name": block["name"] } }), on_delta);
                acc.feed(&json!({ "type": "content_block_delta", "index": index, "delta": { "type": "input_json_delta", "partial_json": block["input"].to_string() } }), on_delta);
            }
            _ => {}
        }
    }
    acc.feed(&json!({ "type": "message_delta", "delta": { "stop_reason": body["stop_reason"] }, "usage": { "output_tokens": body["usage"]["output_tokens"] } }), on_delta);
    acc.finish(started)
}

enum Collector {
    OpenAi(Accumulator),
    Anthropic(AnthropicAccumulator),
}

impl Collector {
    fn feed(&mut self, chunk: &Value, on_delta: &mut dyn FnMut(Delta)) {
        match self {
            Collector::OpenAi(a) => a.feed(chunk, on_delta),
            Collector::Anthropic(a) => a.feed(chunk, on_delta),
        }
    }
    fn finish(self, started: Instant) -> Completion {
        match self {
            Collector::OpenAi(a) => a.finish(started),
            Collector::Anthropic(a) => a.finish(started),
        }
    }
}

/// Whether the server takes `repeat_penalty`: Ollama (by its address) and llama.cpp (it answers /props). Others are not
/// sent it, as strict ones refuse unknown fields. What a server answered is remembered.
async fn takes_repeat_penalty(client: &reqwest::Client, config: &ProviderConfig) -> bool {
    static KNOWN: OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> = OnceLock::new();
    if config.kind != "OpenAICompatible" {
        return false;
    }
    if config.base_url.to_lowercase().contains("ollama") {
        return true;
    }
    let trimmed = config.base_url.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string();
    let known = KNOWN.get_or_init(Default::default);
    if let Some(answer) = known.lock().unwrap_or_else(|e| e.into_inner()).get(&root) {
        return *answer;
    }
    let probe = client.get(format!("{root}/props")).timeout(Duration::from_secs(4));
    let probe = if config.api_key.is_empty() { probe } else { probe.bearer_auth(&config.api_key) };
    // Unreachable: asked again next time.
    let Ok(response) = probe.send().await else { return false };
    let body = if response.status().is_success() { response.json::<Value>().await.unwrap_or_default() } else { Value::Null };
    let llama = body.get("default_generation_settings").is_some() || body.get("total_slots").is_some() || body["role"] == "router";
    known.lock().unwrap_or_else(|e| e.into_inner()).insert(root, llama);
    llama
}

/// One request. `idle` is how long the server may stay silent between two chunks.
pub async fn complete(
    client: &reqwest::Client,
    config: &ProviderConfig,
    request: &ChatRequest,
    stream: bool,
    idle: Duration,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, ProviderError> {
    // Each kind of provider has its standard address when none is set.
    let resolved = ProviderConfig { base_url: effective_base_url(config), ..config.clone() };
    let config = &resolved;
    if config.model.trim().is_empty() {
        return Err(ProviderError::Other("The provider has no model. Open Settings and choose one.".into()));
    }
    let anthropic = config.kind == "Anthropic";
    let started = Instant::now();
    let mut builder = if anthropic {
        client.post(anthropic_url(&config.base_url, "messages")).header("anthropic-version", ANTHROPIC_VERSION).header("x-api-key", &config.api_key).json(&anthropic_body(config, request, stream))
    } else {
        let mut body = request_body(config, request, stream);
        if let Some(penalty) = request.repeat_penalty {
            if takes_repeat_penalty(client, config).await {
                body["repeat_penalty"] = json!(penalty);
            }
        }
        let builder = client.post(endpoint(&config.base_url)).json(&body);
        if config.api_key.is_empty() { builder } else { builder.bearer_auth(&config.api_key) }
    };
    builder = builder.header("accept", if stream { "text/event-stream" } else { "application/json" });
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        sent = tokio::time::timeout(idle, builder.send()) => match sent {
            Err(_) => return Err(ProviderError::Other(format!("The server did not answer within {} s.", idle.as_secs()))),
            Ok(Err(error)) => return Err(ProviderError::Other(format!("Could not reach {}: {error}", config.base_url))),
            Ok(Ok(response)) => response,
        }
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let body = response.text().await.unwrap_or_default();
        return Err(ProviderError::Http { status, message: error_message(status, &body) });
    }
    if !stream {
        let body: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            read = response.json::<Value>() => read.map_err(|e| ProviderError::Other(format!("The server's answer was not JSON: {e}")))?,
        };
        if anthropic {
            return Ok(anthropic_whole(&body, on_delta, started));
        }
        let mut accumulator = Accumulator::default();
        let message = &body["choices"][0]["message"];
        let chunk = json!({
            "choices": [{ "delta": { "content": message["content"], "reasoning_content": message["reasoning_content"], "tool_calls": message["tool_calls"].as_array().map(|calls| calls.iter().enumerate().map(|(i, c)| json!({ "index": i, "id": c["id"], "function": c["function"] })).collect::<Vec<_>>()) }, "finish_reason": body["choices"][0]["finish_reason"] }],
            "usage": body["usage"]
        });
        accumulator.feed(&chunk, on_delta);
        return Ok(accumulator.finish(started));
    }
    let mut collector = if anthropic { Collector::Anthropic(AnthropicAccumulator::default()) } else { Collector::OpenAi(Accumulator::default()) };
    let mut bytes = response.bytes_stream();
    // Bytes until a whole line is there: a chunk may end in the middle of a letter.
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            next = tokio::time::timeout(idle, bytes.next()) => next,
        };
        let chunk = match next {
            Err(_) => return Err(ProviderError::Other(format!("The server stopped answering for {} s.", idle.as_secs()))),
            Ok(None) => break,
            Ok(Some(Err(error))) => return Err(ProviderError::Other(format!("The connection broke: {error}"))),
            Ok(Some(Ok(chunk))) => chunk,
        };
        buffer.extend_from_slice(&chunk);
        while let Some(newline) = buffer.iter().position(|b| *b == b'\n') {
            let bytes: Vec<u8> = buffer.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                return Ok(collector.finish(started));
            }
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                if let Some(message) = value["error"]["message"].as_str() {
                    return Err(ProviderError::Other(message.to_string()));
                }
                collector.feed(&value, on_delta);
                if anthropic && value["type"] == "message_stop" {
                    return Ok(collector.finish(started));
                }
            }
        }
    }
    Ok(collector.finish(started))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(chunks: &[Value]) -> (Completion, Vec<String>) {
        let mut seen = Vec::new();
        let mut accumulator = Accumulator::default();
        for chunk in chunks {
            accumulator.feed(chunk, &mut |d| seen.push(format!("{d:?}")));
        }
        (accumulator.finish(Instant::now()), seen)
    }

    #[test]
    fn text_and_reasoning_accumulate_with_usage() {
        let (done, seen) = feed_all(&[
            json!({ "choices": [{ "delta": { "reasoning_content": "hm" } }] }),
            json!({ "choices": [{ "delta": { "content": "Hel" } }] }),
            json!({ "choices": [{ "delta": { "content": "lo" }, "finish_reason": "stop" }] }),
            json!({ "choices": [], "usage": { "prompt_tokens": 12, "completion_tokens": 3 } }),
        ]);
        assert_eq!((done.content.as_str(), done.reasoning.as_str(), done.stop_reason.as_str()), ("Hello", "hm", "stop"));
        assert_eq!(done.metrics.as_ref().unwrap()["promptTokens"], 12);
        assert_eq!(done.metrics.as_ref().unwrap()["totalTokens"], 15);
        assert_eq!(done.metrics.as_ref().unwrap()["promptTokensEstimated"], false);
        assert!(seen.iter().any(|s| s.contains("Content(\"Hel\")")) && seen.iter().any(|s| s.contains("Content(\"Hello\")")), "content is reported as the whole text so far");
    }

    #[test]
    fn tool_calls_are_assembled_by_index_and_progress_names_the_file() {
        let (done, seen) = feed_all(&[
            json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": "write_file", "arguments": "{\"file_path\":\"src/" } }] } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "a.rs\",\"content\":\"x\"}" } }, { "index": 1, "id": "c2", "function": { "name": "read_file", "arguments": "{\"file_path\":\"b\"}" } }] } }] }),
            json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }),
        ]);
        assert_eq!(done.tool_calls.len(), 2);
        assert_eq!((done.tool_calls[0].id.as_str(), done.tool_calls[0].name.as_str()), ("c1", "write_file"));
        assert_eq!(done.tool_calls[0].parameters, json!({ "file_path": "src/a.rs", "content": "x" }));
        assert_eq!(done.tool_calls[1].parameters["file_path"], "b");
        assert_eq!(done.stop_reason, "tool_calls");
        assert!(seen.iter().any(|s| s.contains("target: Some(\"src/a.rs\")")));
    }

    #[test]
    fn arguments_cut_off_at_the_output_limit_are_flagged_not_lost() {
        let (done, _) = feed_all(&[json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "c", "function": { "name": "write_file", "arguments": "{\"file_path\":\"a\",\"content\":\"abc" } }] }, "finish_reason": "length" }] })]);
        assert!(done.tool_calls[0].invalid_arguments);
        assert_eq!(done.tool_calls[0].raw_arguments.as_deref(), Some("{\"file_path\":\"a\",\"content\":\"abc"));
        assert_eq!(done.stop_reason, "length");
        let (empty, _) = feed_all(&[json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "c", "function": { "name": "todo", "arguments": "" } }] } }] })]);
        assert_eq!((empty.tool_calls[0].invalid_arguments, empty.tool_calls[0].parameters.clone()), (false, json!({})));
    }

    #[test]
    fn tool_calls_written_as_text_are_read() {
        let (done, _) = feed_all(&[json!({ "choices": [{ "delta": { "content": "On it.\n<tool_call>\n<function=write_file>\n<parameter=file_path>a.json</parameter>\n<parameter=content>\n  {\"a\": 1}\n</parameter>\n</function>\n</tool_call>\n<tool_call>{\"name\": \"list_files\", \"arguments\": {\"path\": \".\"}}</tool_call>" }, "finish_reason": "stop" }] })]);
        assert_eq!((done.content.as_str(), done.stop_reason.as_str()), ("On it.", "tool_calls"));
        assert_eq!(done.tool_calls[0].parameters, json!({ "file_path": "a.json", "content": "  {\"a\": 1}" }), "file text stays text, with its indentation");
        assert_eq!((done.tool_calls[1].name.as_str(), done.tool_calls[1].parameters.clone()), ("list_directory", json!({ "path": "." })));
        let (text, calls) = extract_text_tool_calls("<function=read_file><parameter=file_path>a</parameter><parameter=limit>20</parameter></function>");
        assert_eq!((text.as_str(), calls[0].parameters.clone()), ("", json!({ "file_path": "a", "limit": 20 })));
        let (text, calls) = extract_text_tool_calls("<｜DSML｜tool_call><function_call>{\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*\\\"}\"}</function_call></｜DSML｜tool_call>");
        assert_eq!((text.as_str(), calls[0].name.as_str(), calls[0].parameters.clone()), ("", "glob", json!({ "pattern": "*" })));
        let broken = "<tool_call>not json</tool_call> stays";
        assert_eq!(extract_text_tool_calls(broken), (broken.to_string(), Vec::new()));
    }

    #[test]
    fn request_body_has_tools_and_the_reasoning_the_server_understands() {
        let config = ProviderConfig { id: "p".into(), name: "P".into(), kind: "OpenAICompatible".into(), base_url: "http://x/v1/".into(), model: "m".into(), api_key: String::new() };
        let request = ChatRequest { messages: vec![json!({ "role": "user", "content": "hi" })], tools: vec![json!({ "name": "read_file", "description": "d", "parameters": { "type": "object" }, "deferred": false })], temperature: Some(0.2), max_tokens: Some(100), reasoning: Some("off".into()), repeat_penalty: None };
        let body = request_body(&config, &request, true);
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        assert!(body["tools"][0]["function"].get("deferred").is_none());
        assert_eq!((body["stream"].clone(), body["stream_options"]["include_usage"].clone()), (json!(true), json!(true)));
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert!(request_body(&config, &request, false).get("stream_options").is_none());
        let high = ChatRequest { reasoning: Some("high".into()), ..request.clone() };
        assert_eq!(request_body(&config, &high, true)["reasoning_effort"], "high");
        let router = ProviderConfig { kind: "OpenRouter".into(), ..config };
        assert_eq!(request_body(&router, &high, true)["reasoning"]["effort"], "high");
        assert_eq!(endpoint("http://x/v1/"), "http://x/v1/chat/completions");
    }

    #[test]
    fn server_errors_say_what_the_server_said() {
        assert_eq!(error_message(401, r#"{"error":{"message":"Bad key"}}"#), "Bad key");
        assert_eq!(error_message(500, "plain failure"), "plain failure");
        assert_eq!(error_message(502, ""), "The server answered 502.");
        assert!(ProviderError::Http { status: 429, message: String::new() }.retryable());
        assert!(!ProviderError::Http { status: 400, message: String::new() }.retryable());
    }

    fn anthropic_config(base: &str) -> ProviderConfig {
        ProviderConfig { id: "a".into(), name: "Claude".into(), kind: "Anthropic".into(), base_url: base.into(), model: "claude-test".into(), api_key: "sk-ant-key".into() }
    }

    #[test]
    fn messages_become_anthropic_blocks() {
        let request = ChatRequest {
            messages: vec![
                json!({ "role": "system", "content": "You are Arzeno." }),
                json!({ "role": "user", "content": "read a.txt and b.txt" }),
                json!({ "role": "assistant", "content": "Reading.", "tool_calls": [
                    { "id": "t1", "type": "function", "function": { "name": "read_file", "arguments": "{\"file_path\":\"a.txt\"}" } },
                    { "id": "t2", "type": "function", "function": { "name": "read_file", "arguments": "{\"file_path\":\"b" } }
                ] }),
                json!({ "role": "tool", "tool_call_id": "t1", "content": "contents of a" }),
                json!({ "role": "tool", "tool_call_id": "t2", "content": "Error: cut" }),
                json!({ "role": "user", "content": [{ "type": "text", "text": "and look" }, { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }, { "type": "image_url", "image_url": { "url": "https://x/y.png" } }] }),
            ],
            tools: vec![json!({ "name": "read_file", "description": "d", "parameters": { "type": "object" } })],
            repeat_penalty: None,
            temperature: Some(1.7),
            max_tokens: Some(1234),
            reasoning: None,
        };
        let body = anthropic_body(&anthropic_config("https://api.anthropic.com"), &request, true);
        assert_eq!((body["model"].clone(), body["max_tokens"].clone(), body["stream"].clone(), body["temperature"].clone()), (json!("claude-test"), json!(1234), json!(true), json!(1.0)));
        assert_eq!(body["system"][0]["text"], "You are Arzeno.");
        assert_eq!(body["tools"][0], json!({ "name": "read_file", "description": "d", "input_schema": { "type": "object" } }));
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user"], "results and the next user turn share one user message");
        let assistant = messages[1]["content"].as_array().unwrap();
        assert_eq!((assistant[0]["type"].clone(), assistant[1]["input"].clone(), assistant[2]["input"].clone()), (json!("text"), json!({ "file_path": "a.txt" }), json!({ "__raw": "{\"file_path\":\"b" })));
        let last = messages[2]["content"].as_array().unwrap();
        let kinds: Vec<&str> = last.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["tool_result", "tool_result", "text", "image", "text"]);
        assert_eq!((last[0]["tool_use_id"].clone(), last[3]["source"]["media_type"].clone()), (json!("t1"), json!("image/png")));
        assert!(last[4]["text"].as_str().unwrap().starts_with("(image URL not supported"));
        // Never more than four cache marks, however long the conversation.
        let marks = body.to_string().matches("cache_control").count();
        assert!(marks <= 4 && marks >= 2, "{marks}");
        let long: Vec<Value> = (0..30).map(|i| json!({ "role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{i}") })).collect();
        let many = anthropic_body(&anthropic_config("x"), &ChatRequest { messages: long, ..Default::default() }, false);
        assert!(many.to_string().matches("cache_control").count() <= 4);
        assert!(many.get("system").is_none() && many.get("tools").is_none() && many["max_tokens"] == 4000);
        assert_eq!(anthropic_url("https://api.anthropic.com/", "messages"), "https://api.anthropic.com/v1/messages");
        assert_eq!(anthropic_url("https://proxy/v1", "messages"), "https://proxy/v1/messages");
    }

    fn feed_anthropic(events: &[Value]) -> (Completion, Vec<String>) {
        let mut seen = Vec::new();
        let mut acc = AnthropicAccumulator::default();
        for event in events {
            acc.feed(event, &mut |d| seen.push(format!("{d:?}")));
        }
        (acc.finish(Instant::now()), seen)
    }

    #[test]
    fn a_streamed_anthropic_reply_with_a_tool_call_is_assembled() {
        let (done, seen) = feed_anthropic(&[
            json!({ "type": "message_start", "message": { "usage": { "input_tokens": 25, "cache_read_input_tokens": 100, "output_tokens": 1 } } }),
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "I will " } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "write it." } }),
            json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {} } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "{\"file_path\":\"src/a.rs\"," } }),
            json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "\"content\":\"x\"}" } }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 42 } }),
            json!({ "type": "message_stop" }),
        ]);
        assert_eq!((done.content.as_str(), done.stop_reason.as_str()), ("I will write it.", "tool_calls"));
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!((done.tool_calls[0].id.as_str(), done.tool_calls[0].name.as_str()), ("toolu_1", "write_file"));
        assert_eq!(done.tool_calls[0].parameters, json!({ "file_path": "src/a.rs", "content": "x" }));
        let metrics = done.metrics.unwrap();
        assert_eq!((metrics["promptTokens"].clone(), metrics["completionTokens"].clone(), metrics["totalTokens"].clone()), (json!(125), json!(42), json!(167)), "cached prompt tokens count");
        assert!(seen.iter().any(|s| s.contains("target: Some(\"src/a.rs\")")));
        // max_tokens and end_turn map to the stop reasons the agent knows.
        assert_eq!(feed_anthropic(&[json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" } })]).0.stop_reason, "length");
        assert_eq!(feed_anthropic(&[json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" } })]).0.stop_reason, "stop");
        // A tool call with no arguments at all.
        let (empty, _) = feed_anthropic(&[json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "tool_use", "id": "t", "name": "list_directory" } })]);
        assert_eq!((empty.tool_calls[0].parameters.clone(), empty.stop_reason.as_str()), (json!({}), "tool_calls"));
    }

    mod live {
        use super::*;
        use axum::{extract::State, http::HeaderMap, response::IntoResponse, routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Seen {
            requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
        }

        fn events(items: Vec<Value>) -> String {
            items.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
        }

        async fn messages(State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
            let stream = body["stream"] == true;
            let key = headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            seen.requests.lock().unwrap().push((headers, body));
            if key != "sk-ant-key" {
                return (axum::http::StatusCode::UNAUTHORIZED, [("content-type", "application/json")], json!({ "type": "error", "error": { "type": "authentication_error", "message": "invalid x-api-key" } }).to_string());
            }
            if stream {
                let body = events(vec![
                    json!({ "type": "message_start", "message": { "usage": { "input_tokens": 7, "output_tokens": 1 } } }),
                    json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
                    json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Hello from Claude" } }),
                    json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 5 } }),
                    json!({ "type": "message_stop" }),
                ]);
                return (axum::http::StatusCode::OK, [("content-type", "text/event-stream")], body);
            }
            let whole = json!({ "content": [{ "type": "text", "text": "Whole reply" }, { "type": "tool_use", "id": "tu", "name": "read_file", "input": { "file_path": "a" } }], "stop_reason": "tool_use", "usage": { "input_tokens": 9, "output_tokens": 3 } });
            (axum::http::StatusCode::OK, [("content-type", "application/json")], whole.to_string())
        }

        async fn server() -> (String, Seen) {
            let seen = Seen { requests: Arc::new(Mutex::new(Vec::new())) };
            let app = Router::new().route("/v1/messages", post(messages)).with_state(seen.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (base, seen)
        }

        fn request() -> ChatRequest {
            ChatRequest { messages: vec![json!({ "role": "system", "content": "sys" }), json!({ "role": "user", "content": "hi" })], max_tokens: Some(100), ..Default::default() }
        }

        #[tokio::test]
        async fn claude_answers_streamed_with_the_right_headers() {
            let (base, seen) = server().await;
            let mut deltas = Vec::new();
            let done = complete(&reqwest::Client::new(), &anthropic_config(&base), &request(), true, Duration::from_secs(10), &CancellationToken::new(), &mut |d| deltas.push(format!("{d:?}"))).await.unwrap();
            assert_eq!((done.content.as_str(), done.stop_reason.as_str()), ("Hello from Claude", "stop"));
            assert_eq!(done.metrics.as_ref().unwrap()["promptTokens"], 7);
            assert!(deltas.iter().any(|d| d.contains("Hello from Claude")));
            let requests = seen.requests.lock().unwrap();
            let (headers, body) = &requests[0];
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(headers["x-api-key"], "sk-ant-key");
            assert!(headers.get("authorization").is_none(), "Anthropic does not take a bearer token");
            assert_eq!((body["stream"].clone(), body["system"][0]["text"].clone()), (json!(true), json!("sys")));
        }

        #[tokio::test]
        async fn claude_answers_whole_with_a_tool_call() {
            let (base, _) = server().await;
            let done = complete(&reqwest::Client::new(), &anthropic_config(&base), &request(), false, Duration::from_secs(10), &CancellationToken::new(), &mut |_| {}).await.unwrap();
            assert_eq!((done.content.as_str(), done.stop_reason.as_str()), ("Whole reply", "tool_calls"));
            assert_eq!((done.tool_calls[0].name.as_str(), done.tool_calls[0].parameters.clone()), ("read_file", json!({ "file_path": "a" })));
            assert_eq!(done.metrics.unwrap()["totalTokens"], 12);
        }

        #[tokio::test]
        async fn a_wrong_key_is_reported_and_not_retried_as_transient() {
            let (base, _) = server().await;
            let wrong = ProviderConfig { api_key: "nope".into(), ..anthropic_config(&base) };
            let error = complete(&reqwest::Client::new(), &wrong, &request(), true, Duration::from_secs(10), &CancellationToken::new(), &mut |_| {}).await.unwrap_err();
            assert_eq!(error.to_string(), "invalid x-api-key (HTTP 401)");
            assert!(!error.retryable());
        }
    }

    #[test]
    fn every_kind_of_provider_has_its_standard_address() {
        let config = |kind: &str, base: &str| ProviderConfig { id: "p".into(), name: "P".into(), kind: kind.into(), base_url: base.into(), model: "m".into(), api_key: String::new() };
        assert_eq!(effective_base_url(&config("GoogleGemini", "")), "https://generativelanguage.googleapis.com/v1beta/openai");
        assert_eq!(effective_base_url(&config("OpenAI", "  ")), "https://api.openai.com/v1");
        assert_eq!(effective_base_url(&config("Anthropic", "")), "https://api.anthropic.com/v1");
        assert_eq!(effective_base_url(&config("OpenRouter", "")), "https://openrouter.ai/api/v1");
        assert_eq!(effective_base_url(&config("OpenAICompatible", "")), "http://localhost:11434/v1");
        assert_eq!(effective_base_url(&config("GoogleGemini", "http://proxy/v1beta/openai")), "http://proxy/v1beta/openai", "one that is set wins");
        assert_eq!(anthropic_url("https://api.anthropic.com/v1", "messages"), "https://api.anthropic.com/v1/messages");
    }

    #[tokio::test]
    async fn only_llama_cpp_and_ollama_are_sent_the_repeat_penalty() {
        use axum::{routing::{get, post}, Json, Router};
        for llama in [true, false] {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
            let kept = seen.clone();
            let mut app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| async move {
                *kept.lock().unwrap() = body;
                Json(json!({ "choices": [{ "message": { "content": "ok" }, "finish_reason": "stop" }] }))
            }));
            if llama {
                app = app.route("/props", get(|| async { Json(json!({ "total_slots": 1 })) }));
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/v1", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let config = ProviderConfig { id: "p".into(), name: "P".into(), kind: "OpenAICompatible".into(), base_url: base, model: "m".into(), api_key: String::new() };
            let request = ChatRequest { messages: vec![json!({ "role": "user", "content": "hi" })], repeat_penalty: Some(1.1), ..Default::default() };
            complete(&reqwest::Client::new(), &config, &request, false, Duration::from_secs(10), &CancellationToken::new(), &mut |_| {}).await.unwrap();
            assert_eq!(seen.lock().unwrap().get("repeat_penalty").cloned(), llama.then(|| json!(1.1)));
        }
    }

    #[test]
    fn servers_that_do_not_know_chat_templates_are_not_sent_one() {
        let request = ChatRequest { messages: vec![json!({ "role": "user", "content": "hi" })], reasoning: Some("off".into()), ..Default::default() };
        let config = |kind: &str| ProviderConfig { id: "p".into(), name: "P".into(), kind: kind.into(), base_url: "x".into(), model: "m".into(), api_key: String::new() };
        assert_eq!(request_body(&config("OpenAICompatible"), &request, true)["chat_template_kwargs"]["enable_thinking"], false);
        for kind in ["OpenAI", "GoogleGemini"] {
            let body = request_body(&config(kind), &request, true);
            assert!(body.get("chat_template_kwargs").is_none() && body.get("reasoning_effort").is_none(), "{kind}: {body}");
        }
        let high = ChatRequest { reasoning: Some("high".into()), ..request };
        assert_eq!(request_body(&config("GoogleGemini"), &high, true)["reasoning_effort"], "high");
    }

    mod gemini {
        use super::*;
        use axum::{extract::State, http::HeaderMap, response::IntoResponse, routing::post, Json, Router};
        use std::sync::{Arc, Mutex};

        type Seen = Arc<Mutex<Vec<(String, Value)>>>;

        async fn answer(State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
            seen.lock().unwrap().push((headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string(), body));
            let chunks = [json!({ "choices": [{ "delta": { "content": "Hello from Gemini" } }] }), json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }], "usage": { "prompt_tokens": 5, "completion_tokens": 3 } })];
            ([("content-type", "text/event-stream")], chunks.iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n")
        }

        #[tokio::test]
        async fn gemini_is_reached_through_its_openai_compatible_endpoint_with_the_key_as_a_bearer_token() {
            let seen: Seen = Arc::default();
            let app = Router::new().route("/v1beta/openai/chat/completions", post(answer)).with_state(seen.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/v1beta/openai", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let config = ProviderConfig { id: "g".into(), name: "Gemini".into(), kind: "GoogleGemini".into(), base_url: base, model: "gemini-test".into(), api_key: "AIza-key".into() };
            let request = ChatRequest { messages: vec![json!({ "role": "user", "content": "hi" })], tools: vec![json!({ "name": "read_file", "description": "d", "parameters": { "type": "object" } })], reasoning: Some("off".into()), ..Default::default() };
            let done = complete(&reqwest::Client::new(), &config, &request, true, Duration::from_secs(10), &CancellationToken::new(), &mut |_| {}).await.unwrap();
            assert_eq!((done.content.as_str(), done.stop_reason.as_str(), done.metrics.unwrap()["totalTokens"].clone()), ("Hello from Gemini", "stop", json!(8)));
            let (auth, body) = seen.lock().unwrap()[0].clone();
            assert_eq!(auth, "Bearer AIza-key");
            assert_eq!((body["model"].clone(), body["tools"][0]["function"]["name"].clone(), body["stream"].clone()), (json!("gemini-test"), json!("read_file"), json!(true)));
            assert!(body.get("chat_template_kwargs").is_none());
        }
    }
}
