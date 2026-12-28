//! Port of `agent/arzeno/SessionSearch.ts` (and the search of `ConversationSearch.ts` it uses): the session_search tool
//! finds earlier conversations of this project and reads them. It returns the stored messages themselves, so it costs no
//! model call and cannot invent what was said.

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use super::prompt::civil_from_days;

const PER_MESSAGE: usize = 1500;
const PER_CALL: usize = 12000;
const SNIPPET_RADIUS: usize = 70;
const HITS: usize = 8;

fn clip(text: &str, limit: usize) -> String {
    let length = text.chars().count();
    if length > limit { format!("{} \u{2026}[{} more characters]", text.chars().take(limit).collect::<String>(), length - limit) } else { text.to_string() }
}

fn day(time: u64) -> String {
    if time == 0 {
        return "unknown date".into();
    }
    let (y, m, d) = civil_from_days((time / 86_400_000) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Lower case without diacritics, so "conversatie" finds "conversație".
fn fold(text: &str) -> String {
    text.nfd().filter(|c| !('\u{300}'..='\u{36f}').contains(c)).collect::<String>().to_lowercase()
}

fn title(conversation: &Value) -> &str {
    conversation["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Conversation")
}

fn messages(conversation: &Value) -> Vec<(&str, &str)> {
    conversation["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| Some((m["role"].as_str().unwrap_or(""), m["content"].as_str().filter(|c| !c.is_empty())?)))
        .filter(|(role, _)| *role != "thinking")
        .collect()
}

/// The text around the first place of `word` (found in the folded message).
fn snippet(text: &str, folded: &str, word: &str) -> String {
    let index = folded.find(word).map_or(0, |byte| folded[..byte].chars().count());
    let length = text.chars().count();
    let start = index.saturating_sub(SNIPPET_RADIUS).min(length);
    let end = length.min(index + word.chars().count() + SNIPPET_RADIUS);
    let body: String = text.chars().skip(start).take(end - start).collect();
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{body}{}", if start > 0 { "\u{2026}" } else { "" }, if end < length { "\u{2026}" } else { "" })
}

struct Hit {
    in_title: bool,
    updated: u64,
    row: String,
}

/// Conversations whose title or messages contain every word of the query (any order, case and diacritics ignored).
/// Title matches come first, then the most recent. An empty query lists the most recent conversations.
fn hits(conversations: &[Value], query: &str) -> Vec<Hit> {
    let folded_query = fold(query);
    let words: Vec<&str> = folded_query.split_whitespace().collect();
    let mut found = Vec::new();
    for conversation in conversations {
        let count = conversation["messages"].as_array().map_or(0, Vec::len);
        let name = title(conversation);
        let updated = conversation["updatedAt"].as_u64().unwrap_or(0);
        let mut row = format!("- {} | {} | {name} ({count} messages)", conversation["id"].as_str().unwrap_or(""), day(updated));
        if words.is_empty() {
            if count > 0 {
                found.push(Hit { in_title: false, updated, row });
            }
            continue;
        }
        let folded_title = fold(name);
        let said = messages(conversation);
        let folded: Vec<String> = said.iter().map(|(_, content)| fold(content)).collect();
        let everywhere = format!("{folded_title}\n{}", folded.join("\n"));
        if !words.iter().all(|w| everywhere.contains(w)) {
            continue;
        }
        // The snippet shows the message that holds the most query words.
        let mut best: Option<usize> = None;
        let mut best_score = 0;
        for (index, text) in folded.iter().enumerate() {
            let score = words.iter().filter(|w| text.contains(**w)).count();
            if score > best_score {
                best = Some(index);
                best_score = score;
            }
        }
        if let Some(index) = best {
            let word = words.iter().find(|w| folded[index].contains(**w)).copied().unwrap_or("");
            let (role, content) = said[index];
            row.push_str(&format!("\n  {}: {}", if role == "user" { "user" } else { "agent" }, snippet(content, &folded[index], word)));
        }
        found.push(Hit { in_title: words.iter().all(|w| folded_title.contains(w)), updated, row });
    }
    found.sort_by(|a, b| b.in_title.cmp(&a.in_title).then(b.updated.cmp(&a.updated)));
    found.truncate(HITS);
    found
}

pub fn search_sessions(conversations: &[Value], query: &str, conversation_id: &str, from: u64) -> Result<String, String> {
    if !conversation_id.is_empty() {
        let conversation = conversations.iter().find(|c| c["id"] == conversation_id).ok_or_else(|| format!("No earlier conversation has the id \"{conversation_id}\". Search first."))?;
        let said = messages(conversation);
        let mut lines = Vec::new();
        let mut used = 0;
        let mut index = from.saturating_sub(1) as usize;
        while index < said.len() && used < PER_CALL {
            let (role, content) = said[index];
            let line = format!("[{}. {}]\n{}", index + 1, if role == "user" { "user" } else { "agent" }, clip(content, PER_MESSAGE));
            used += line.chars().count();
            lines.push(line);
            index += 1;
        }
        let more = if index < said.len() { format!("\n\n{} more messages: call again with from: {}.", said.len() - index, index + 1) } else { String::new() };
        let body = if lines.is_empty() { "No messages there.".to_string() } else { lines.join("\n\n") };
        return Ok(format!("{} ({}, {} messages)\n\n{body}{more}", title(conversation), day(conversation["updatedAt"].as_u64().unwrap_or(0)), said.len()));
    }
    let found = hits(conversations, query);
    if found.is_empty() {
        return Ok(if query.is_empty() { "This project has no earlier conversations.".into() } else { format!("No earlier conversation of this project mentions all of: {query}. Try fewer or different words.") });
    }
    let rows: Vec<String> = found.into_iter().map(|h| h.row).collect();
    Ok(format!("{} conversations of this project. Read one with conversation_id.\n{}", if query.is_empty() { "Most recent" } else { "Matching" }, rows.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_conversation_is_found_and_read() {
        // 2026-01-02
        let past = [json!({ "id": "c1", "title": "Deploy", "updatedAt": 1_767_312_000_000u64, "messages": [{ "role": "user", "content": "How did we deploy the API?" }, { "role": "agent", "content": "With docker compose." }] })];
        assert!(search_sessions(&past, "deploy", "", 1).unwrap().contains("c1 | 2026-01-02 | Deploy"));
        assert!(search_sessions(&past, "", "c1", 2).unwrap().contains("With docker compose."));
        assert!(search_sessions(&past, "kubernetes", "", 1).unwrap().contains("No earlier conversation"));
    }
}
