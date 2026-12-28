//! Port of `agent/arzeno/Redactor.ts`: sensitive values are replaced by stable placeholders (`[REDACTED_API_KEYS_1]`)
//! before text leaves for a model, and the real values are put back in what the model answers. The same value always
//! gets the same placeholder, so the text sent for earlier turns never changes and the model's prompt cache stays
//! valid. A `Redactor` must therefore live as long as the conversation, not only for one request.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use regex::{Regex, RegexBuilder};
use serde_json::Value;

use crate::provider::{ChatRequest, Completion, Delta};

/// What stands around a match; the `regex` crate has no look-behind, so it is checked by hand.
#[derive(Clone, Copy, PartialEq)]
enum Before {
    Anything,
    /// Not after a letter, digit or one of `_ / . + = -`.
    NotInToken,
    /// Not after a letter, digit, `_` or `.`.
    NotInWord,
}

#[derive(Clone)]
struct Rule {
    category: &'static str,
    pattern: Regex,
    /// The capture group that is the match (not 0 when the pattern also consumes what must follow it).
    whole: usize,
    /// The capture group to hide.
    hide: usize,
    validate: Option<fn(&str) -> bool>,
    before: Before,
}

fn luhn(value: &str) -> bool {
    let mut sum = 0u32;
    for (index, c) in value.chars().filter(|c| !matches!(c, ' ' | '-')).rev().enumerate() {
        let mut n = c.to_digit(10).unwrap_or(0);
        if index % 2 == 1 {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
    }
    sum % 10 == 0
}

fn iban_valid(value: &str) -> bool {
    let (head, tail) = value.split_at(4);
    let mut remainder = 0u32;
    for c in tail.chars().chain(head.chars()) {
        // A letter counts as two digits (A = 10 ... Z = 35).
        let code = c.to_digit(36).unwrap_or(0);
        remainder = (remainder * if code > 9 { 100 } else { 10 } + code) % 97;
    }
    remainder == 1
}

fn cnp_valid(value: &str) -> bool {
    let digits: Vec<u32> = value.chars().filter_map(|c| c.to_digit(10)).collect();
    if digits.len() != 13 {
        return false;
    }
    let sum: u32 = [2, 7, 9, 1, 4, 6, 3, 5, 8, 2, 7, 9].iter().zip(&digits).map(|(w, d)| w * d).sum();
    let check = if sum % 11 == 10 { 1 } else { sum % 11 };
    check == digits[12]
}

/// `password = loadPassword()` or `token: process.env.TOKEN` is code, not a secret.
fn looks_like_literal_secret(value: &str) -> bool {
    static CODE: OnceLock<Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| Regex::new(r"(?i)^(?:process|os|this|self|config|settings|env|args|params|input|options|request|req)(?-u:\b)").unwrap());
    !value.contains(['(', ')', '{', '}', '$', '<', '>']) && !code.is_match(value) && (value.chars().any(|c| c.is_ascii_digit()) || (value.chars().count() >= 12 && !value.contains('.')))
}

fn shannon(value: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    for c in value.chars() {
        *counts.entry(c).or_default() += 1;
    }
    let length = value.chars().count() as f64;
    counts.values().map(|&n| n as f64 / length).map(|p| -p * p.log2()).sum()
}

/// A long string of mixed letters and digits that is not a hash or an id: most likely a token or a key with no
/// recognisable prefix.
fn looks_random(value: &str) -> bool {
    let uuid_start = value.len() > 18 && value.bytes().take(19).enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18) { b == b'-' } else { b.is_ascii_hexdigit() });
    !value.bytes().all(|b| b.is_ascii_hexdigit())
        && !uuid_start
        && value.bytes().any(|b| b.is_ascii_lowercase())
        && value.bytes().any(|b| b.is_ascii_uppercase())
        && value.bytes().any(|b| b.is_ascii_digit())
        && shannon(value) >= 3.5
}

fn builtin_rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let rule = |category: &'static str, pattern: &str| Rule { category, pattern: Regex::new(pattern).expect("a built-in pattern is valid"), whole: 0, hide: 0, validate: None, before: Before::Anything };
        let group = |category, pattern| Rule { hide: 1, ..rule(category, pattern) };
        let checked = |category, pattern, validate: fn(&str) -> bool| Rule { validate: Some(validate), ..rule(category, pattern) };
        let bounded = |category, pattern, before| Rule { whole: 1, hide: 1, before, ..rule(category, pattern) };
        vec![
            rule("privateKeys", r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----"),
            group("connectionStrings", r"(?i)(?-u:\b)[a-z][a-z0-9+.-]*://[^\s:/@]+:([^\s@/]{3,})@"),
            group("connectionStrings", r#"(?i)(?-u:\b)(?:password|pwd)=([^;"'\s]{3,})"#),
            rule("apiKeys", r"(?-u:\b)sk-[A-Za-z0-9_-]{20,}"),
            rule("apiKeys", r"(?-u:\b)gh[pousr]_[A-Za-z0-9]{30,}"),
            rule("apiKeys", r"(?-u:\b)github_pat_[A-Za-z0-9_]{40,}"),
            rule("apiKeys", r"(?-u:\b)(?:AKIA|ASIA)[0-9A-Z]{16}(?-u:\b)"),
            rule("apiKeys", r"(?-u:\b)xox[baprs]-[A-Za-z0-9-]{10,}"),
            rule("apiKeys", r"(?-u:\b)AIza[0-9A-Za-z_-]{35}(?-u:\b)"),
            rule("apiKeys", r"(?-u:\b)eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"),
            group("apiKeys", r"(?-u:\b)Bearer\s+([A-Za-z0-9._~+/=-]{20,})"),
            Rule { validate: Some(looks_like_literal_secret), ..group("apiKeys", r#"(?i)(?-u:\b)(?:api[_-]?key|secret|token|passwd|password|pwd)["']?\s*[:=]\s*["']?([^\s"',;<>]{8,})"#) },
            Rule { validate: Some(looks_random), ..bounded("entropy", r"([A-Za-z0-9_-]{32,}={0,2})(?:[^A-Za-z0-9_/+-]|\z)", Before::NotInToken) },
            checked("iban", r"(?-u:\b)[A-Z]{2}[0-9]{2}[A-Z0-9]{11,30}(?-u:\b)", iban_valid),
            checked("cnp", r"(?-u:\b)[1-8][0-9]{12}(?-u:\b)", cnp_valid),
            checked("card", r"(?-u:\b)[0-9](?:[ -]?[0-9]){12,18}(?-u:\b)", luhn),
            rule("email", r"(?-u:\b)[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}(?-u:\b)"),
            bounded("phone", r"(\+[0-9]{1,3}[\s.-]?[0-9]{2,4}(?:[\s.-]?[0-9]{2,4}){2,3})(?:[^0-9]|\z)", Before::NotInWord),
            bounded("phone", r"(0[237][0-9]{8})(?:[^0-9]|\z)", Before::NotInWord),
        ]
    })
}

/// An entry of `customPatterns`: plain text (any case), or a regular expression written as `/pattern/flags`.
/// An expression the `regex` crate cannot compile (look-around, back-references) is skipped.
fn custom_rule(entry: &str) -> Option<Rule> {
    let text = entry.trim();
    if text.is_empty() {
        return None;
    }
    let written = text.strip_prefix('/').and_then(|rest| rest.rsplit_once('/')).filter(|(body, flags)| !body.is_empty() && flags.chars().all(|c| c.is_ascii_lowercase()));
    let pattern = match written {
        Some((body, flags)) => {
            let mut builder = RegexBuilder::new(body);
            let mut seen = HashSet::new();
            for flag in flags.chars() {
                if !seen.insert(flag) {
                    return None;
                }
                match flag {
                    'i' => builder.case_insensitive(true),
                    'm' => builder.multi_line(true),
                    's' => builder.dot_matches_new_line(true),
                    'g' | 'u' | 'y' | 'd' | 'v' => &mut builder,
                    _ => return None,
                };
            }
            builder.build().ok()?
        }
        None => RegexBuilder::new(&regex::escape(text)).case_insensitive(true).build().ok()?,
    };
    Some(Rule { category: "custom", pattern, whole: 0, hide: 0, validate: None, before: Before::Anything })
}

/// True for addresses on this machine or its local network, where a model server does not leave the user's own premises.
pub fn is_local_endpoint(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else { return false };
    let host = url.host_str().unwrap_or("").to_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host == "localhost" || host == "::1" || host == "host.docker.internal" || host.ends_with(".local") || host.ends_with(".localhost") || host.ends_with(".internal") {
        return true;
    }
    host.parse::<std::net::Ipv4Addr>().map(|ip| ip.is_loopback() || ip.is_private() || ip.is_link_local()).unwrap_or(false)
}

/// The values of secret-looking variables in the project's `.env` files, longest first.
fn env_values(project_root: &Path) -> Vec<String> {
    let file = Regex::new(r"^\.env(\..+)?$").unwrap();
    let sample = Regex::new(r"(?i)\.(example|sample|template)$").unwrap();
    let line_pattern = Regex::new(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_.-]*)\s*=\s*(.*)$").unwrap();
    let sensitive = Regex::new(r"(?i)key|secret|token|pass|pwd|auth|credential|private|dsn|salt|signature").unwrap();
    let mut names: Vec<String> = std::fs::read_dir(project_root).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| file.is_match(n) && !sample.is_match(n)).collect();
    names.sort();
    let mut seen = HashSet::new();
    let mut values = Vec::new();
    for name in names {
        let Ok(bytes) = std::fs::read(project_root.join(name)) else { continue };
        let text: String = String::from_utf8_lossy(&bytes).chars().take(200_000).collect();
        for line in text.lines() {
            let Some(found) = line_pattern.captures(line) else { continue };
            if !sensitive.is_match(&found[1]) {
                continue;
            }
            let mut value = found[2].trim();
            if value.len() >= 2 && (value.starts_with('"') && value.ends_with('"') || value.starts_with('\'') && value.ends_with('\'')) {
                value = &value[1..value.len() - 1];
            }
            if value.chars().count() >= 8 && seen.insert(value.to_string()) {
                values.push(value.to_string());
            }
        }
    }
    values.sort_by_key(|v| std::cmp::Reverse(v.chars().count()));
    values
}

#[derive(Default)]
struct State {
    /// (value, placeholder) in the order they were found.
    known: Vec<(String, String)>,
    to_placeholder: HashMap<String, String>,
    to_value: HashMap<String, String>,
    counters: HashMap<&'static str, usize>,
    env_values: Option<Vec<String>>,
    /// Distinct values found since the last notice: (category, where).
    fresh: Vec<(&'static str, &'static str)>,
}

impl State {
    fn placeholder_for(&mut self, value: &str, category: &'static str, place: &'static str) -> String {
        if let Some(known) = self.to_placeholder.get(value) {
            return known.clone();
        }
        let n = self.counters.entry(category).or_insert(0);
        *n += 1;
        let mut tag = String::new();
        for c in category.chars() {
            if c.is_ascii_uppercase() {
                tag.push('_');
            }
            tag.push(c.to_ascii_uppercase());
        }
        let placeholder = format!("[REDACTED_{tag}_{n}]");
        self.known.push((value.to_string(), placeholder.clone()));
        self.to_placeholder.insert(value.to_string(), placeholder.clone());
        self.to_value.insert(placeholder.clone(), value.to_string());
        self.fresh.push((category, place));
        placeholder
    }

    fn apply(&mut self, rule: &Rule, text: &str, place: &'static str) -> String {
        let mut out = String::new();
        let mut copied = 0;
        let mut at = 0;
        while at <= text.len() {
            let Some(found) = rule.pattern.captures_at(text, at) else { break };
            let Some(whole) = found.get(rule.whole) else { break };
            let previous = text[..whole.start()].chars().next_back().unwrap_or(' ');
            let refused = match rule.before {
                Before::Anything => false,
                Before::NotInToken => previous.is_ascii_alphanumeric() || "_/.+=-".contains(previous),
                Before::NotInWord => previous.is_ascii_alphanumeric() || "_.".contains(previous),
            };
            if refused {
                // Inside a long token every later start would be refused too: step over the whole run.
                let run = match rule.before {
                    Before::NotInToken => text[whole.start()..].bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')).count(),
                    _ => 1,
                };
                at = whole.start() + run.max(1);
                continue;
            }
            at = if whole.end() > whole.start() { whole.end() } else { whole.end() + text[whole.end()..].chars().next().map_or(1, char::len_utf8) };
            let Some(secret) = found.get(rule.hide) else { continue };
            if secret.is_empty() || secret.as_str().starts_with("[REDACTED_") || rule.validate.is_some_and(|ok| !ok(secret.as_str())) {
                continue;
            }
            out.push_str(&text[copied..secret.start()]);
            out.push_str(&self.placeholder_for(secret.as_str(), rule.category, place));
            copied = secret.end();
        }
        out.push_str(&text[copied..]);
        out
    }
}

/// Where the text of a message of this role comes from, for the notice.
fn place_of(role: &str) -> &'static str {
    match role {
        "system" => "the instructions",
        "user" => "your message",
        "assistant" => "a model reply",
        "tool" => "a tool result",
        _ => "",
    }
}

fn label(category: &str, one: bool) -> &str {
    let (single, many) = match category {
        "apiKeys" => ("API key", "API keys"),
        "privateKeys" => ("private key", "private keys"),
        "connectionStrings" => ("password in a connection string", "passwords in connection strings"),
        "envValues" => ("value from a .env file", "values from .env files"),
        "email" => ("email address", "email addresses"),
        "phone" => ("phone number", "phone numbers"),
        "iban" => ("IBAN", "IBANs"),
        "cnp" => ("personal ID number", "personal ID numbers"),
        "card" => ("card number", "card numbers"),
        "entropy" => ("random-looking secret", "random-looking secrets"),
        "custom" => ("custom match", "custom matches"),
        other => return other,
    };
    if one {
        single
    } else {
        many
    }
}

/// Masks what a model is sent and restores what comes back. Shared by reference: the request, its reply and the
/// helper calls of one conversation must use the same one.
pub struct Redactor {
    rules: Vec<Rule>,
    use_env: bool,
    project_root: PathBuf,
    state: Mutex<State>,
}

impl Redactor {
    /// The redactor for requests to `base_url`, or `None` when masking is off, or the address is local and only
    /// external providers are masked. `settings` is the whole settings object.
    pub fn for_settings(settings: &Value, base_url: &str, project_root: impl AsRef<Path>) -> Option<Redactor> {
        let config = &settings["redaction"];
        if !config["enabled"].as_bool().unwrap_or(true) || (config["externalOnly"].as_bool().unwrap_or(true) && is_local_endpoint(base_url)) {
            return None;
        }
        // Secrets are on by default; personal data is opt-in because masking it can break a task.
        let on = |category: &str| config["categories"][category].as_bool().unwrap_or(!matches!(category, "email" | "phone" | "iban" | "cnp" | "card"));
        let mut rules: Vec<Rule> = builtin_rules().iter().filter(|r| on(r.category)).cloned().collect();
        rules.extend(config["customPatterns"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(custom_rule));
        Some(Redactor { rules, use_env: on("envValues"), project_root: project_root.as_ref().to_path_buf(), state: Mutex::default() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mask_with(&self, state: &mut State, text: &str, place: &'static str) -> String {
        if text.is_empty() {
            return String::new();
        }
        if state.env_values.is_none() {
            state.env_values = Some(if self.use_env { env_values(&self.project_root) } else { Vec::new() });
        }
        let mut out = text.to_string();
        let env = state.env_values.clone().unwrap_or_default();
        for value in env {
            if out.contains(&value) {
                let placeholder = state.placeholder_for(&value, "envValues", place);
                out = out.replace(&value, &placeholder);
            }
        }
        // Values already known (found earlier, in any form) are always hidden again.
        for (value, placeholder) in &state.known {
            if value.chars().count() >= 6 && out.contains(value.as_str()) {
                out = out.replace(value.as_str(), placeholder);
            }
        }
        for rule in &self.rules {
            out = state.apply(rule, &out, place);
        }
        out
    }

    /// Arguments of a tool call: only the string values that hold something are rewritten, so the rest of the text
    /// (key order, spacing) stays as it was. Text that is not JSON is masked as a whole.
    fn mask_arguments(&self, state: &mut State, raw: &str, place: &'static str) -> String {
        if serde_json::from_str::<Value>(raw).is_err() {
            return self.mask_with(state, raw, place);
        }
        static STRING: OnceLock<Regex> = OnceLock::new();
        let string = STRING.get_or_init(|| Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap());
        let mut out = String::new();
        let mut copied = 0;
        for found in string.find_iter(raw) {
            if raw[found.end()..].trim_start().starts_with(':') {
                continue;
            }
            let Ok(value) = serde_json::from_str::<String>(found.as_str()) else { continue };
            let masked = self.mask_with(state, &value, place);
            if masked != value {
                out.push_str(&raw[copied..found.start()]);
                out.push_str(&Value::String(masked).to_string());
                copied = found.end();
            }
        }
        out.push_str(&raw[copied..]);
        out
    }

    /// The messages as the model may see them: text content, text parts and tool call arguments masked.
    pub fn mask_messages(&self, messages: &[Value]) -> Vec<Value> {
        let mut state = self.state();
        let mut out = messages.to_vec();
        for message in &mut out {
            let place = place_of(message["role"].as_str().unwrap_or(""));
            match message.get_mut("content") {
                Some(Value::String(text)) => *text = self.mask_with(&mut state, text, place),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if part["type"] != "text" {
                            continue;
                        }
                        if let Some(Value::String(text)) = part.get_mut("text") {
                            *text = self.mask_with(&mut state, text, place);
                        }
                    }
                }
                _ => {}
            }
            if let Some(Value::Array(calls)) = message.get_mut("tool_calls") {
                for call in calls {
                    if let Some(Value::String(arguments)) = call.get_mut("function").and_then(|f| f.get_mut("arguments")) {
                        *arguments = self.mask_arguments(&mut state, arguments, place);
                    }
                }
            }
        }
        out
    }

    /// The request to send instead of `request`. Call `take_notice` after it.
    pub fn mask_request(&self, request: &ChatRequest) -> ChatRequest {
        ChatRequest { messages: self.mask_messages(&request.messages), tools: request.tools.clone(), temperature: request.temperature, repeat_penalty: request.repeat_penalty, max_tokens: request.max_tokens, reasoning: request.reasoning.clone() }
    }

    /// Masks text only to show it (the context viewer): no notice is queued for it.
    pub fn mask_text(&self, text: &str) -> String {
        let mut state = self.state();
        let before = state.fresh.len();
        let out = self.mask_with(&mut state, text, "");
        state.fresh.truncate(before);
        out
    }

    fn unmask_with(&self, text: &str, escape: bool) -> String {
        let state = self.state();
        if state.to_value.is_empty() || !text.contains("[REDACTED_") {
            return text.to_string();
        }
        static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
        let pattern = PLACEHOLDER.get_or_init(|| Regex::new(r"\[REDACTED_[A-Z_]+_[0-9]+\]").unwrap());
        pattern
            .replace_all(text, |found: &regex::Captures| match state.to_value.get(&found[0]) {
                // `escape` is for text inside a JSON string.
                Some(value) if escape => {
                    let quoted = Value::String(value.clone()).to_string();
                    quoted[1..quoted.len() - 1].to_string()
                }
                Some(value) => value.clone(),
                None => found[0].to_string(),
            })
            .into_owned()
    }

    /// Puts the real values back.
    pub fn unmask(&self, text: &str) -> String {
        self.unmask_with(text, false)
    }

    /// Puts the real values back in every string of `value` (not in object keys).
    pub fn restore_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.unmask(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.restore_value(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.restore_value(item)),
            _ => {}
        }
    }

    /// Restores a finished reply: text, reasoning and the parameters of its tool calls.
    pub fn restore_completion(&self, completion: &mut Completion) {
        completion.content = self.unmask(&completion.content);
        completion.reasoning = self.unmask(&completion.reasoning);
        for call in &mut completion.tool_calls {
            self.restore_value(&mut call.parameters);
            if let Some(raw) = &mut call.raw_arguments {
                *raw = self.unmask_with(raw, true);
            }
        }
    }

    /// `text` without a placeholder that is still being written at its end.
    fn without_partial<'a>(&self, text: &'a str) -> &'a str {
        let Some(at) = text.rfind('[') else { return text };
        let tail = &text[at..];
        let partial = self.state().to_value.keys().any(|p| p.len() > tail.len() && p.starts_with(tail));
        if partial {
            &text[..at]
        } else {
            text
        }
    }

    /// Restores a streamed delta. `Content` and `Reasoning` carry the whole text so far, so a placeholder split across
    /// chunks is whole by the time it is replaced; until then it is held back, and the restored text only grows.
    pub fn restore_delta(&self, delta: Delta) -> Delta {
        match delta {
            Delta::Content(text) => Delta::Content(self.unmask(self.without_partial(&text))),
            Delta::Reasoning(text) => Delta::Reasoning(self.unmask(self.without_partial(&text))),
            Delta::ToolProgress { name, target, tokens, arguments } => Delta::ToolProgress { name, target: target.map(|t| self.unmask(&t)), tokens, arguments: self.unmask_with(&arguments, true) },
        }
    }

    /// What was newly hidden since the last call, as a sentence for the user; `None` when nothing new.
    pub fn take_notice(&self) -> Option<String> {
        let fresh = std::mem::take(&mut self.state().fresh);
        if fresh.is_empty() {
            return None;
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        let mut places: Vec<&str> = Vec::new();
        for (category, place) in fresh {
            match counts.iter_mut().find(|(c, _)| *c == category) {
                Some((_, n)) => *n += 1,
                None => counts.push((category, 1)),
            }
            if !place.is_empty() && !places.contains(&place) {
                places.push(place);
            }
        }
        counts.sort_by_key(|(category, _)| category.to_lowercase());
        let parts = counts.iter().map(|&(category, n)| format!("{n} {}", label(category, n == 1))).collect::<Vec<_>>().join(", ");
        let found = if places.is_empty() { String::new() } else { format!(" (found in {})", places.join(", ")) };
        Some(format!("Arzeno did not send {parts}{found}: replaced by placeholders, and put back when the model uses them in a tool."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;
    use serde_json::json;

    const KEY: &str = "sk-abcdefghijklmnopqrstuvwxyz123456";
    const REMOTE: &str = "https://api.openai.com/v1";

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("arzeno-redact-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn redactor(categories: Value, custom: Value) -> Redactor {
        Redactor::for_settings(&json!({ "redaction": { "categories": categories, "customPatterns": custom } }), REMOTE, folder("none")).unwrap()
    }

    #[test]
    fn hides_keys_tokens_and_passwords_and_puts_them_back() {
        let r = redactor(json!({}), json!([]));
        let text = format!("use {KEY} and postgres://admin:hunter2pass@db.local/app and token = \"ab12cd34ef56\"");
        let masked = r.mask_messages(&[json!({ "role": "user", "content": text })])[0]["content"].as_str().unwrap().to_string();
        assert!(!masked.contains(KEY) && !masked.contains("hunter2pass") && !masked.contains("ab12cd34ef56"), "{masked}");
        assert!(masked.contains("[REDACTED_API_KEYS_1]"));
        assert_eq!(r.mask_text(&text), masked);
        assert_eq!(r.unmask(&masked), text);
        assert_eq!(
            r.take_notice().unwrap(),
            "Arzeno did not send 2 API keys, 1 password in a connection string (found in your message): replaced by placeholders, and put back when the model uses them in a tool."
        );
        assert_eq!(r.take_notice(), None);
    }

    #[test]
    fn leaves_code_that_only_names_a_secret_and_personal_data_unless_asked() {
        let code = "password = loadPassword(); token: process.env.TOKEN; mail ana@example.com";
        assert_eq!(redactor(json!({}), json!([])).mask_text(code), code);
        let on = redactor(json!({ "email": true, "iban": true, "cnp": true, "card": true, "phone": true }), json!([]));
        let out = on.mask_text("ana@example.com RO49AAAA1B31007593840000 1800101221144 4111 1111 1111 1111 1234567890123");
        assert!(!["ana@example", "RO49AAAA", "1800101221144", "4111"].iter().any(|v| out.contains(v)), "{out}");
        assert!(out.contains("1234567890123"), "{out}");
        let phones = on.mask_text("+40 721 234 567, 0721234567; v.0721234567 x0721234567 07212345678");
        assert_eq!(phones, "[REDACTED_PHONE_1], [REDACTED_PHONE_2]; v.0721234567 x0721234567 07212345678");
    }

    #[test]
    fn hides_env_values_and_custom_entries() {
        let dir = folder("env");
        std::fs::write(dir.join(".env"), "DB_PASSWORD=\"correct-horse-battery\"\r\nPORT=3000\r\n").unwrap();
        std::fs::write(dir.join(".env.example"), "API_KEY=placeholder-value\n").unwrap();
        let settings = json!({ "redaction": { "customPatterns": ["ClientCorp", "/srv-\\d+/", "/(?=x)/", " "] } });
        let r = Redactor::for_settings(&settings, REMOTE, &dir).unwrap();
        let out = r.mask_text("pw correct-horse-battery for clientcorp on srv-42, port 3000, placeholder-value");
        assert_eq!(out, "pw [REDACTED_ENV_VALUES_1] for [REDACTED_CUSTOM_1] on [REDACTED_CUSTOM_2], port 3000, placeholder-value");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hides_a_long_mixed_token_but_not_hashes_ids_or_names() {
        let r = redactor(json!({}), json!([]));
        let token = "9ft1KjlhyI3oGY91wkaskhRvGQTvtzXL6HkL2g0COAE66i1BkrzGQ1Jz0TBGKy3R";
        let keep = ["da39a3ee5e6b4b0d3255bfef95601890afd80709", "123e4567-e89b-12d3-a456-426614174000", "getUserSubscriptionPaymentMethodConfigurationFactory", "/usr/local/lib/node_modules/some-package-name-here/index.js"];
        let out = r.mask_text(&format!("{token} {} /{token} {token}/x", keep.join(" ")));
        assert_eq!(out.matches("[REDACTED_ENTROPY_1]").count(), 1, "{out}");
        assert_eq!(r.mask_text(&out).matches("[REDACTED_ENTROPY_1]").count(), 3, "once known, it is hidden everywhere");
        assert!(keep.iter().all(|k| out.contains(k)), "{out}");
        let fresh = redactor(json!({}), json!([]));
        let paths = format!("/{token} {token}/x a.{token}");
        assert_eq!(fresh.mask_text(&paths), paths, "part of a path or a name is not a secret by itself");
        assert_eq!(fresh.mask_text(&format!("t={token} {token}==,")), format!("t={token} [REDACTED_ENTROPY_1],"));
    }

    #[test]
    fn categories_and_the_endpoint_decide_whether_to_mask() {
        for local in ["http://localhost:8080/v1", "http://192.168.1.5:8080/v1", "http://[::1]:1/v1", "http://172.20.0.1", "http://box.local/v1", "http://host.docker.internal:11434"] {
            assert!(is_local_endpoint(local), "{local}");
        }
        for remote in [REMOTE, "http://172.32.0.1", "not a url"] {
            assert!(!is_local_endpoint(remote), "{remote}");
        }
        let defaults = crate::settings::default_settings();
        assert!(Redactor::for_settings(&defaults, "http://localhost:11434/v1", ".").is_none());
        assert!(Redactor::for_settings(&defaults, REMOTE, ".").is_some());
        assert!(Redactor::for_settings(&json!({}), REMOTE, ".").is_some());
        assert!(Redactor::for_settings(&json!({ "redaction": { "enabled": false } }), REMOTE, ".").is_none());
        assert!(Redactor::for_settings(&json!({ "redaction": { "externalOnly": false } }), "http://localhost:1/v1", ".").is_some());
        assert_eq!(redactor(json!({ "apiKeys": false, "entropy": false }), json!([])).mask_text(KEY), KEY);
    }

    #[test]
    fn masks_the_whole_request_and_stays_the_same_on_the_next_one() {
        let r = redactor(json!({}), json!([]));
        let arguments = format!("{{ \"z\": \"curl -H \\\"k: {KEY}\\\"\", \"a\": [1, \"plain\"] }}");
        let mut request = ChatRequest {
            messages: vec![
                json!({ "role": "system", "content": "sys" }),
                json!({ "role": "user", "content": [{ "type": "text", "text": format!("key {KEY}") }, { "type": "image_url", "image_url": { "url": "data:x" } }] }),
                json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "t", "type": "function", "function": { "name": "run_terminal", "arguments": arguments } }] }),
                json!({ "role": "tool", "tool_call_id": "t", "content": "password=hunter2x;" }),
            ],
            tools: vec![json!({ "name": "run_terminal" })],
            max_tokens: Some(5),
            ..Default::default()
        };
        let first = r.mask_request(&request);
        let sent = serde_json::to_string(&first.messages).unwrap();
        assert!(!sent.contains(KEY) && !sent.contains("hunter2x"), "{sent}");
        assert_eq!((first.tools.len(), first.max_tokens), (1, Some(5)));
        assert_eq!(first.messages[2]["tool_calls"][0]["function"]["arguments"], "{ \"z\": \"curl -H \\\"k: [REDACTED_API_KEYS_1]\\\"\", \"a\": [1, \"plain\"] }");
        assert!(r.take_notice().is_some());
        request.messages.push(json!({ "role": "user", "content": "again hunter2x" }));
        let second = r.mask_request(&request);
        assert_eq!(second.messages[..4], first.messages[..]);
        assert_eq!(second.messages[4]["content"], "again [REDACTED_CONNECTION_STRINGS_1]");
        assert_eq!(r.take_notice(), None);
    }

    #[test]
    fn restores_the_reply_and_its_tool_arguments() {
        let r = redactor(json!({}), json!(["a \"quoted\" name"]));
        r.mask_text(&format!("{KEY} a \"quoted\" name"));
        let mut done = Completion {
            content: "ok [REDACTED_API_KEYS_1] [REDACTED_API_KEYS_9]".into(),
            reasoning: "use [REDACTED_API_KEYS_1]".into(),
            tool_calls: vec![ToolCall {
                id: "1".into(),
                name: "run_terminal".into(),
                parameters: json!({ "command": "curl [REDACTED_API_KEYS_1]", "list": ["[REDACTED_CUSTOM_1]"] }),
                invalid_arguments: true,
                raw_arguments: Some("{\"x\":\"[REDACTED_CUSTOM_1]".into()),
            }],
            ..Default::default()
        };
        r.restore_completion(&mut done);
        assert_eq!(done.content, format!("ok {KEY} [REDACTED_API_KEYS_9]"));
        assert_eq!(done.reasoning, format!("use {KEY}"));
        assert_eq!(done.tool_calls[0].parameters, json!({ "command": format!("curl {KEY}"), "list": ["a \"quoted\" name"] }));
        assert_eq!(done.tool_calls[0].raw_arguments.as_deref(), Some("{\"x\":\"a \\\"quoted\\\" name"));
    }

    #[test]
    fn a_placeholder_split_across_chunks_is_restored() {
        let r = redactor(json!({}), json!([]));
        r.mask_text(KEY);
        let whole = "key: [REDACTED_API_KEYS_1] [done]";
        let mut shown = String::new();
        for end in 1..=whole.len() {
            let Delta::Content(text) = r.restore_delta(Delta::Content(whole[..end].into())) else { panic!() };
            assert!(text.starts_with(&shown) && !text.contains("[R"), "{text}");
            shown = text;
        }
        assert_eq!(shown, format!("key: {KEY} [done]"));
        let Delta::Reasoning(text) = r.restore_delta(Delta::Reasoning("a [REDACTED_API_".into())) else { panic!() };
        assert_eq!(text, "a ");
        let Delta::ToolProgress { target, .. } = r.restore_delta(Delta::ToolProgress { name: "n".into(), target: Some("[REDACTED_API_KEYS_1]".into()), tokens: 1, arguments: String::new() }) else { panic!() };
        assert_eq!(target.as_deref(), Some(KEY));
    }
}
