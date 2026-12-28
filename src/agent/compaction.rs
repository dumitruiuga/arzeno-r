//! The summary behind Compress context, as `agent/arzeno/ContextCompaction.ts` writes it.

use crate::provider::ChatRequest;
use serde_json::{json, Value};

const SYSTEM: &str = r#"You summarize coding-agent conversations so the work can continue in a fresh context. Be precise and complete; never invent details. Do not call tools."#;

fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(|p| p["text"].as_str().unwrap_or("[image]")).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The first and last characters of a text too long for its place.
fn clip(text: &str, limit: usize, head: usize, gap: &str) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_string();
    }
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(count - (limit - head)).collect();
    format!("{start}{gap}{end}")
}

/// The history as plain text for the summarizer: long messages keep head and tail, and the whole is capped.
/// The most one summary request reads: a local server then answers before the idle timeout, whatever the history's size.
const PART_CHARS: usize = 48_000;

/// The conversation as text, cut between messages into parts small enough to be summarized one at a time.
pub fn parts(history: &[Value], budget_tokens: u64) -> Vec<String> {
    let size = (budget_tokens as usize * 12 / 5).clamp(16_000, PART_CHARS);
    let mut parts: Vec<String> = Vec::new();
    history
        .iter()
        .map(|m| {
            let calls: String = m["tool_calls"].as_array().into_iter().flatten().map(|c| format!("\n-> {}({})", c["function"]["name"].as_str().unwrap_or(""), c["function"]["arguments"].as_str().unwrap_or("").chars().take(600).collect::<String>())).collect();
            let role = m["role"].as_str().unwrap_or("");
            let label = if role == "tool" { "tool result" } else { role };
            format!("[{label}]\n{}{calls}", clip(&text_of(m), 4000, 2000, "\n...\n"))
        })
        .for_each(|entry| match parts.last_mut() {
            Some(part) if part.len() + entry.len() + 2 <= size => {
                part.push_str("\n\n");
                part.push_str(&entry);
            }
            _ => parts.push(entry),
        });
    parts
}

/// The summary without what a model that thinks anyway wrote around it: kept, the thinking would take back the room the
/// compaction just freed. A reply whose thinking never ended has no summary.
pub fn strip_thinking(text: &str) -> String {
    let mut text = text.to_string();
    while let Some(start) = text.find("<think>") {
        match text[start..].find("</think>") {
            Some(end) => text.replace_range(start..start + end + "</think>".len(), ""),
            None => text.truncate(start),
        }
    }
    // Some chat templates open the block in the prompt, so only its end is in the reply.
    if let Some(end) = text.rfind("</think>") {
        text.replace_range(..end + "</think>".len(), "");
    }
    text.trim().to_string()
}

/// What stands in for the summary when the model cannot write one and the window is full: the end of the transcript.
pub fn transcript_tail(history: &[Value], budget_tokens: u64) -> String {
    let text = parts(history, budget_tokens).join("\n\n");
    let limit = (budget_tokens as usize * 6 / 5).max(2000);
    let skip = text.chars().count().saturating_sub(limit);
    format!("(The automatic summary failed; the end of the transcript follows.)\n{}", text.chars().skip(skip).collect::<String>())
}

/// What the summary must contain; `conversation` says where the model finds it.
pub fn instruction(conversation: &str, max_tokens: u64) -> String {
    // Well under the limit (a word is more than a token in some languages), so it is finished before being cut off.
    let words = ((max_tokens * 45 / 100 + 25) / 50 * 50).max(150);
    let most = words * 13 / 10;
    format!(
        r#"Write a detailed summary of the conversation {conversation} so another instance can continue the work seamlessly. Use these sections:
1. Primary request and intent - every explicit user request, in detail.
2. Key technical concepts - technologies, frameworks, conventions.
3. Files and code sections - each file examined, modified or created, why it matters, and the important code snippets or exact changes.
4. Collected data - every value, name, number, path, identifier, command or short passage that was read or computed and that the final result may need, copied EXACTLY (never described, never rounded), as compact "source: value" lines, one per item. This is what the next context cannot afford to re-read: if the task is to gather or transform information from many files, list the finished items here (for example "src/config.ts: timeout=30s" or "api/users.md: 14 endpoints"), and say which sources are still unread. Do not copy bulk text; copy only what the result depends on.
5. Errors and fixes - errors encountered, how they were fixed, and any user feedback.
6. Problem solving - what was solved and what is still being investigated.
7. All user messages - every user message (not tool results), verbatim when short.
8. Pending tasks - what was asked and is not done yet, naming the items still to do.
9. Current work - exactly what was being done immediately before this summary, with file names and code.
10. Next step - the single next step that directly continues the current work, quoting the most recent instruction it serves.
Style: telegraphic and dense, to fit as much exact detail as possible in few tokens. Use short lines and lists; no filler, no repetition between sections, no restating the instructions above. For files that were only read, give one line (path, role, line ranges that matter) and do not paste their content, unless the content is collected data (section 4). Prefer exact identifiers, paths, numbers and error text over paraphrase.
Length: aim for about {words} words in total, and never more than {most}: you are cut off at the limit, and a cut-off summary is lost, so finish every section. If space runs short, shorten the long sections (3, 6, 9) before leaving out the later ones.
Write the summary in the same language as the user."#
    )
}

pub fn request(source: &str, max_tokens: u64) -> ChatRequest {
    let prompt = format!("{}\n\n<conversation>\n{source}\n</conversation>", instruction("below", max_tokens));
    ChatRequest {
        messages: vec![json!({ "role": "system", "content": SYSTEM }), json!({ "role": "user", "content": prompt })],
        temperature: Some(0.0),
        repeat_penalty: None,
        max_tokens: Some(max_tokens),
        // A summary needs no thinking: a reasoning model would spend the whole limit on it.
        reasoning: Some("off".into()),
        ..Default::default()
    }
}

/// The one message the history becomes. The user's own messages are carried over word for word, also the ones an
/// earlier summary already carried.
pub fn replacement(summary: &str, history: &[Value], todos: &[Value], budget_tokens: u64) -> String {
    const JOURNAL: &str = "All messages the user wrote in this session, verbatim (these are authoritative; the summary above may be imperfect):";
    const END: &str = "Continue from where the conversation left off without asking the user further questions. Continue with the last task you were asked to work on, and re-read files before editing them. Never guess file names: use glob or list_directory to find files that are not listed above.";
    let room = (budget_tokens as usize).clamp(6000, 32_000);
    let mut said = String::new();
    for message in history.iter().filter(|m| m["role"] == "user") {
        let text = text_of(message);
        if let Some((_, carried)) = text.split_once(JOURNAL) {
            said.push_str(carried.split(END).next().unwrap_or("").split("\n\n<system-reminder>").next().unwrap_or("").trim());
        } else if !text.starts_with("<system-reminder>") && !text.starts_with("Images from the tool calls above:") {
            said.push_str(&format!("\n\n- {}", clip(&text, 1500, 1000, "\n...\n")));
        }
    }
    let said = clip(said.trim(), room, room * 3 / 10, "\n\n[...older messages omitted for space...]\n\n");
    let mut parts = vec!["This session is being continued from a previous conversation that ran out of context. The conversation is summarized below:".to_string(), summary.to_string(), format!("{JOURNAL}\n\n{said}")];
    if !todos.is_empty() {
        parts.push(format!("<system-reminder>Current todo list:\n{}</system-reminder>", super::exec::format_todos(todos)));
    }
    parts.push(END.to_string());
    parts.join("\n\n")
}
