//! Port of `agent/arzeno/JsonRepair.ts` and the name repair of `ToolCallNormalizer.ts`.

use std::collections::HashSet;

use serde_json::Value;

use crate::provider::ToolCall;

/// Tool arguments that are complete but not valid JSON: raw line breaks or tabs inside strings, trailing commas, surplus
/// closing brackets, a Markdown fence around them. Nothing that would have to invent content is repaired: an unfinished
/// string or object means the reply was cut off, and stays invalid.
pub fn repair_json_object(raw: &str) -> Option<Value> {
    let mut text = raw.trim();
    if let Some(rest) = text.strip_prefix("```") {
        let rest = rest.get(..4).filter(|tag| tag.eq_ignore_ascii_case("json")).map_or(rest, |_| &rest[4..]);
        text = rest.trim_start();
    }
    if let Some(rest) = text.strip_suffix("```") {
        text = rest.trim_end();
    }
    if !text.starts_with('{') {
        return None;
    }
    let mut output = String::new();
    let mut open: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if in_string {
            if c == '\\' {
                output.push(c);
                output.extend(chars.next());
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            if c < ' ' {
                let escaped = Value::String(c.to_string()).to_string();
                output.push_str(&escaped[1..escaped.len() - 1]);
            } else {
                output.push(c);
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => open.push('}'),
            '[' => open.push(']'),
            '}' | ']' => {
                if open.pop() != Some(c) {
                    return None;
                }
                let kept = output.trim_end();
                if let Some(without_comma) = kept.strip_suffix(',') {
                    output.truncate(without_comma.len());
                }
                output.push(c);
                if open.is_empty() {
                    // Only more closing brackets may follow the object.
                    if !chars.as_str().chars().all(|c| c.is_whitespace() || c == '}' || c == ']') {
                        return None;
                    }
                    break;
                }
                continue;
            }
            _ => {}
        }
        output.push(c);
    }
    if in_string || !open.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(&output).ok().filter(Value::is_object)
}

fn squash(name: &str) -> String {
    let plain: String = name.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
    plain.strip_suffix("tool").map(str::to_string).unwrap_or(plain)
}

/// "ReadFile", "read-file" or "read_file_tool" for read_file: only when exactly one offered tool fits.
fn offered_name(name: &str, offered: &HashSet<String>) -> String {
    if offered.contains(name) {
        return name.to_string();
    }
    let wanted = squash(name);
    let mut matches = offered.iter().filter(|o| squash(o) == wanted);
    match (matches.next(), matches.next()) {
        (Some(only), None) => only.clone(),
        _ => name.to_string(),
    }
}

/// Repairs what a model commonly gets wrong in a tool call: its name and complete-but-invalid arguments.
pub fn repair_tool_call(call: &mut ToolCall, offered: &HashSet<String>) {
    let name = call.name.trim();
    let name = name.strip_prefix("functions.").unwrap_or(name);
    call.name = offered_name(name, offered);
    if call.invalid_arguments {
        if let Some(parameters) = call.raw_arguments.as_deref().and_then(repair_json_object) {
            call.parameters = parameters;
            call.invalid_arguments = false;
            call.raw_arguments = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn complete_but_invalid_arguments_are_repaired_never_cut_off_ones() {
        assert_eq!(repair_json_object("{\"content\": \"a\nb\", \"n\": [1, 2,],}}"), Some(json!({ "content": "a\nb", "n": [1, 2] })));
        assert_eq!(repair_json_object("```json\n{\"a\": 1,}\n```"), Some(json!({ "a": 1 })));
        assert_eq!(repair_json_object("{\"content\": \"a"), None);
        assert_eq!(repair_json_object("{\"content\": \"a\""), None);
    }

    #[test]
    fn the_tool_name_is_fixed_and_the_invalid_flag_cleared() {
        let offered = HashSet::from(["read_file".to_string()]);
        let mut call = ToolCall { id: "1".into(), name: "ReadFile".into(), parameters: json!({}), invalid_arguments: true, raw_arguments: Some("{\"file_path\": \"a.ts\",}".into()) };
        repair_tool_call(&mut call, &offered);
        assert_eq!((call.name.as_str(), &call.parameters, call.invalid_arguments), ("read_file", &json!({ "file_path": "a.ts" }), false));
    }
}
