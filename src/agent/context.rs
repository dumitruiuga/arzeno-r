//! What the model receives, kept where the controller can read it while a run holds the agent, and the helpers that
//! build the user message from the prompt and its attachments.

use std::time::Instant;

use serde_json::{json, Value};

use crate::provider::estimate_tokens;

/// What the model receives, kept where the controller can read it while a run holds the agent: the context circle and
/// the context viewer (as `getContextStats` and `getContextSnapshot` of the TypeScript agent).
#[derive(Default)]
pub struct LiveContext {
    pub system: String,
    pub tool_names: Vec<String>,
    pub tool_tokens: u64,
    pub history: Vec<Value>,
    /// The reply (and reasoning) being generated right now.
    pub reply: String,
    pub reasoning: String,
    pub generating_since: Option<Instant>,
    /// Real tokens per estimated token, measured on the last request the server reported usage for.
    pub scale: Option<f64>,
}

impl LiveContext {
    /// Tokens by kind: (messages, tool results, system prompt and tool definitions), in real tokens.
    pub fn tokens(&self) -> (u64, u64, u64) {
        let (mut messages, mut results) = (0u64, 0u64);
        for message in &self.history {
            if message["role"] == "tool" { results += message_tokens(message) } else { messages += message_tokens(message) }
        }
        messages += estimate_tokens(&self.reply) + estimate_tokens(&self.reasoning);
        let fixed = estimate_tokens(&self.system) + self.tool_tokens;
        let scale = self.scale.unwrap_or(1.0);
        let scaled = |n: u64| (n as f64 * scale).round() as u64;
        (scaled(messages), scaled(results), scaled(fixed))
    }

    /// Everything the model receives, in order, plus the reply being generated right now.
    pub fn snapshot(&self) -> String {
        let (_, _, fixed) = self.tokens();
        let mut parts = vec![
            format!("===== SYSTEM PROMPT (~{} tokens) =====\n{}", estimate_tokens(&self.system), self.system),
            format!("===== TOOLS ({} definitions, ~{} tokens) =====\n{}", self.tool_names.len(), self.tool_tokens, self.tool_names.join(", ")),
        ];
        let _ = fixed;
        for (index, message) in self.history.iter().enumerate() {
            let content = match &message["content"] {
                Value::String(text) => text.clone(),
                Value::Array(items) => items.iter().map(|p| p["text"].as_str().unwrap_or("[image]").to_string()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            };
            let calls = message["tool_calls"].as_array().filter(|c| !c.is_empty()).map(|calls| format!("\nTool calls: {}", calls.iter().map(|c| format!("{} {}", c["function"]["name"].as_str().unwrap_or(""), c["function"]["arguments"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n"))).unwrap_or_default();
            let name = message["name"].as_str().map(|n| format!(" ({n})")).unwrap_or_default();
            parts.push(format!("===== {}. {}{name} =====\n{content}{calls}", index + 1, message["role"].as_str().unwrap_or("").to_uppercase()));
        }
        if let Some(since) = self.generating_since {
            let body = [if self.reasoning.is_empty() { String::new() } else { format!("[reasoning]\n{}", self.reasoning) }, if self.reply.is_empty() && self.reasoning.is_empty() { "Waiting for the model to start answering...".to_string() } else { self.reply.clone() }].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
            parts.push(format!("===== ASSISTANT (generating, {}s) =====\n{body}", since.elapsed().as_secs()));
        }
        parts.join("\n\n")
    }
}

/// What one image costs, roughly: its base64 text says nothing about that.
const IMAGE_TOKENS: u64 = 1000;
/// Screenshots and attached images kept in a request: older ones rarely matter once the page changed.
const MAX_IMAGES_IN_CONTEXT: usize = 3;

pub fn message_tokens(message: &Value) -> u64 {
    match message["content"].as_array() {
        Some(parts) if parts.iter().any(|p| p["type"] == "image_url") => {
            let mut text = message.clone();
            text["content"] = Value::Array(parts.iter().filter(|p| p["type"] != "image_url").cloned().collect());
            estimate_tokens(&text.to_string()) + IMAGE_TOKENS * parts.iter().filter(|p| p["type"] == "image_url").count() as u64
        }
        _ => estimate_tokens(&message.to_string()),
    }
}

/// The images as they are sent: a model without image input gets a note instead of each one (servers reject the whole
/// request otherwise), and a model with it gets only the most recent ones.
pub fn prepare_images(messages: &mut [Value], vision: bool) {
    let mut kept = 0;
    for message in messages.iter_mut().rev() {
        let Some(parts) = message["content"].as_array_mut() else { continue };
        if !parts.iter().any(|p| p["type"] == "image_url") {
            continue;
        }
        for part in parts.iter_mut().rev().filter(|p| p["type"] == "image_url") {
            if !vision {
                *part = json!({ "type": "text", "text": "[An image was attached here, but the current model does not accept images. Ask the user to describe it if it matters.]" });
            } else if kept >= MAX_IMAGES_IN_CONTEXT {
                *part = json!({ "type": "text", "text": "[An earlier image was removed to save context.]" });
            } else {
                kept += 1;
            }
        }
        if !parts.iter().any(|p| p["type"] == "image_url") {
            let text = parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n");
            message["content"] = Value::String(text);
        }
    }
}

/// The text the user typed with what they attached: pasted text and picked page elements travel as content, files and
/// folders as paths the agent reads itself.
pub fn build_user_content(prompt: &str, attachments: &[Value]) -> Value {
    let mut out = prompt.to_string();
    let mut images: Vec<Value> = Vec::new();
    for attachment in attachments {
        let path = attachment["path"].as_str().unwrap_or("");
        match (attachment["kind"].as_str().unwrap_or("file"), attachment["content"].as_str().filter(|c| !c.is_empty())) {
            ("pasted-text" | "element", Some(content)) => out.push_str(&format!("\n\n<attachment kind=\"{}\" name=\"{path}\">\n{content}\n</attachment>", attachment["kind"].as_str().unwrap_or("text"))),
            ("image", Some(url)) if url.starts_with("data:image/") => {
                out.push_str(&format!("\n\nAttached image: {path}"));
                images.push(json!({ "type": "image_url", "image_url": { "url": url } }));
            }
            ("folder", _) => out.push_str(&format!("\n\nAttached folder: {path} (list it with list_directory)")),
            (_, Some(content)) => out.push_str(&format!("\n\n<attachment kind=\"file\" name=\"{path}\">\n{content}\n</attachment>")),
            (_, None) if !path.is_empty() => out.push_str(&format!("\n\nAttached file: {path} (read it with read_file)")),
            _ => {}
        }
    }
    if images.is_empty() {
        return Value::String(out);
    }
    let mut parts = vec![json!({ "type": "text", "text": out })];
    parts.extend(images);
    Value::Array(parts)
}