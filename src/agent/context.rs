//! What the model receives, kept where the controller can read it while a run holds the agent, and the helpers that
//! build the user message from the prompt and its attachments.

use std::time::Instant;

use serde_json::Value;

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

pub fn message_tokens(message: &Value) -> u64 {
    estimate_tokens(&message.to_string())
}

/// The text the user typed with what they attached: pasted text and picked page elements travel as content, files and
/// folders as paths the agent reads itself.
pub fn build_user_content(prompt: &str, attachments: &[Value]) -> String {
    let mut out = prompt.to_string();
    for attachment in attachments {
        let path = attachment["path"].as_str().unwrap_or("");
        match (attachment["kind"].as_str().unwrap_or("file"), attachment["content"].as_str().filter(|c| !c.is_empty())) {
            ("pasted-text" | "element", Some(content)) => out.push_str(&format!("\n\n<attachment kind=\"{}\" name=\"{path}\">\n{content}\n</attachment>", attachment["kind"].as_str().unwrap_or("text"))),
            ("folder", _) => out.push_str(&format!("\n\nAttached folder: {path} (list it with list_directory)")),
            (_, Some(content)) => out.push_str(&format!("\n\n<attachment kind=\"file\" name=\"{path}\">\n{content}\n</attachment>")),
            (_, None) if !path.is_empty() => out.push_str(&format!("\n\nAttached file: {path} (read it with read_file)")),
            _ => {}
        }
    }
    out
}