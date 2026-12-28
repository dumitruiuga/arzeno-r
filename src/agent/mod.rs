//! The agent: model → tool calls → results → model, until the model answers without a tool.

pub mod announcement;
pub mod attachments;
pub mod browser;
pub mod compaction;
pub mod context;
pub mod dir_instructions;
pub mod exec;
pub mod fuzzy_edit;
pub mod hooks;
pub mod host;
pub mod json_repair;
pub mod mcp;
pub mod memory;
pub mod model_window;
pub mod output;
pub mod overflow;
pub mod partial_writes;
pub mod prompt;
pub mod redact;
pub mod reread;
pub mod run;
pub mod sandbox;
pub mod session_search;
pub mod shell;
pub mod skills;
pub mod snapshots;
pub mod specialists;
pub mod web;

use std::collections::HashSet;
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::provider::ToolCall;
use shell::has_shell_metacharacters;

struct Catalog {
    tools: Vec<Value>,
    read_only_task: Value,
    explore_tools: Vec<String>,
    exit_plan_mode: Value,
    tool_search: Value,
    rare: Vec<String>,
    read_only: HashSet<String>,
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let file: Value = serde_json::from_str(include_str!("tools.json")).expect("tools.json is valid");
        Catalog {
            tools: file["tools"].as_array().cloned().unwrap_or_default(),
            read_only_task: file["readOnlyTask"].clone(),
            tool_search: file["toolSearch"].clone(),
            rare: file["rare"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect(),
            explore_tools: file["exploreTools"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect(),
            exit_plan_mode: file["exitPlanMode"].clone(),
            read_only: file["readOnly"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(str::to_string)).collect(),
        }
    })
}

/// Reading and searching only.
const ASK_MODE_TOOLS: &[&str] = &["read_file", "glob", "grep", "list_directory"];
const READ_ONLY_MODE_TOOLS: &[&str] = &["read_file", "glob", "grep", "list_directory", "session_search", "list_skills", "load_skill", "search_skills", "todo_write", "ask_user", "task", "web_fetch", "web_search", "browser"];

/// A sub-agent: it only searches (explore) or also edits and runs commands (general-purpose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentType {
    Explore,
    GeneralPurpose,
}

impl SubagentType {
    pub fn name(self) -> &'static str {
        match self {
            SubagentType::Explore => "explore",
            SubagentType::GeneralPurpose => "general-purpose",
        }
    }
}

/// Only agent mode may launch a sub-agent that edits files (test mode runs commands but must not edit).
pub fn resolve_subagent_type(call: &ToolCall, mode: &str) -> SubagentType {
    if mode != "agent" || call.parameters["subagent_type"] != "general-purpose" { SubagentType::Explore } else { SubagentType::GeneralPurpose }
}

/// The tools of a sub-agent: explore only searches; a general-purpose one has the parent's except what needs the user or
/// is the parent's own (task, todo_write, ask_user).
pub fn subagent_tools(kind: SubagentType) -> Vec<Value> {
    let catalog = catalog();
    match kind {
        SubagentType::Explore => catalog.tools.iter().filter(|t| catalog.explore_tools.iter().any(|n| t["name"] == n.as_str())).cloned().collect(),
        SubagentType::GeneralPurpose => catalog.tools.iter().filter(|t| !["task", "todo_write", "ask_user", "install_skill", "search_skills", "goal", "memory", "session_search"].contains(&t["name"].as_str().unwrap_or(""))).cloned().collect(),
    }
}

/// One line naming a sub-agent in its progress logs ("[sub-agent: label] ...") and its report, so the page can group them.
pub fn subagent_label(call: &ToolCall) -> String {
    let cleaned: String = call.parameters["description"].as_str().unwrap_or("").chars().map(|c| if matches!(c, ']' | '\r' | '\n') { ' ' } else { c }).collect();
    let squeezed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if squeezed.is_empty() { "Sub-agent task".into() } else { squeezed }
}

/// Built-in tools that are rarely needed: with deferRareTools they are listed only after tool_search finds them.
pub fn rare_builtin_tools() -> &'static [String] {
    &catalog().rare
}

/// Offered while some tools are hidden: finds them by keyword and makes them callable.
pub fn tool_search_schema() -> Value {
    catalog().tool_search.clone()
}

/// The schema of a built-in tool by name.
pub fn builtin_schema(name: &str) -> Option<Value> {
    catalog().tools.iter().find(|t| t["name"] == name).cloned()
}

/// Names of the tools the agent has itself: an MCP tool with one of these names is left out.
pub fn builtin_tool_names() -> Vec<String> {
    let catalog = catalog();
    let mut names: Vec<String> = catalog.tools.iter().filter_map(|t| t["name"].as_str().map(str::to_string)).collect();
    names.extend(["exit_plan_mode".to_string(), "tool_search".to_string()]);
    names
}

pub fn is_read_only_tool(name: &str) -> bool {
    catalog().read_only.contains(name)
}

pub fn is_read_only_mode(mode: &str) -> bool {
    matches!(mode, "plan" | "ask" | "builtin:explore" | "builtin:review")
}

/// The tool definitions offered in a mode.
pub fn tools_for_mode(mode: &str, can_approve_plans: bool) -> Vec<Value> {
    let all = &catalog().tools;
    // In read-only modes only the read-only explore sub-agent exists.
    let pick = |names: &[&str]| -> Vec<Value> { all.iter().filter(|t| names.contains(&t["name"].as_str().unwrap_or(""))).map(|t| if t["name"] == "task" && mode != "agent" { catalog().read_only_task.clone() } else { t.clone() }).collect() };
    match mode {
        "ask" => pick(ASK_MODE_TOOLS),
        "plan" | "builtin:explore" | "builtin:review" => {
            let mut tools = pick(READ_ONLY_MODE_TOOLS);
            if mode == "plan" && can_approve_plans {
                tools.push(catalog().exit_plan_mode.clone());
            }
            tools
        }
        // Verification runs commands (tests, the dev server) but edits nothing.
        // Lite: a shell, the browser and page fetching; nothing else.
        "builtin:lite" => pick(&["run_terminal", "shell_output", "kill_shell", "browser", "web_fetch"]),
        "builtin:test" | "builtin:webtest" => pick(&[READ_ONLY_MODE_TOOLS, &["run_terminal", "shell_output", "kill_shell"]].concat()),
        _ => all.clone(),
    }
}

/// Checks a call against its schema (required parameters, types) and the tools the mode offers; numbers and booleans
/// the model wrote as text are converted. An error message goes back to the model.
pub fn validate_tool_call(call: &mut ToolCall, offered: &HashSet<String>, mode: &str, extra: &[Value]) -> Option<String> {
    if call.invalid_arguments {
        return Some(format!("InputValidationError: the arguments for {} were not valid JSON. Send a JSON object matching the tool schema.", call.name));
    }
    let catalog = catalog();
    let schema = catalog.tools.iter().chain([&catalog.exit_plan_mode, &catalog.tool_search]).chain(extra.iter()).find(|t| t["name"] == call.name.as_str());
    let Some(schema) = schema else { return Some(format!("Unknown tool: {}. Use only the tools in your tool definitions.", call.name)) };
    if !offered.is_empty() && !offered.contains(&call.name) {
        let label = mode.trim_start_matches("builtin:");
        return Some(format!("{} is not available in {label} mode. Use only the tools in your current tool definitions{}.", call.name, if label == "plan" { ", and present your plan instead of making changes" } else { "" }));
    }
    let properties = &schema["parameters"]["properties"];
    for required in schema["parameters"]["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if call.parameters.get(required).map(Value::is_null).unwrap_or(true) {
            return Some(format!("InputValidationError: {} requires the \"{required}\" parameter.", call.name));
        }
    }
    let Some(map) = call.parameters.as_object_mut() else { return Some(format!("InputValidationError: the arguments for {} must be an object.", call.name)) };
    for (name, value) in map.iter_mut() {
        let Some(expected) = properties[name.as_str()]["type"].as_str() else { continue };
        if value.is_null() {
            continue;
        }
        if matches!(expected, "integer" | "number") {
            if let Some(number) = value.as_str().and_then(|s| s.trim().parse::<f64>().ok()) {
                *value = if number.fract() == 0.0 { json!(number as i64) } else { json!(number) };
                continue;
            }
        }
        if expected == "boolean" {
            match value.as_str() {
                Some("true") => {
                    *value = json!(true);
                    continue;
                }
                Some("false") => {
                    *value = json!(false);
                    continue;
                }
                _ => {}
            }
        }
        let actual = match value {
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::String(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::Null => "null",
        };
        let ok = expected == actual || (expected == "integer" && (value.is_i64() || value.is_u64()));
        if !ok {
            return Some(format!("InputValidationError: \"{name}\" for {} must be {expected}, got {actual}.", call.name));
        }
    }
    None
}

/// What a call does, in a few lines, for the approval card.
pub fn describe_call(call: &ToolCall) -> String {
    let p = &call.parameters;
    let text = |key: &str| p[key].as_str().unwrap_or("").to_string();
    match call.name.as_str() {
        "run_terminal" => {
            let cwd = text("cwd");
            format!(
                "{}$ {}{}{}",
                if p["description"].as_str().unwrap_or("").is_empty() { String::new() } else { format!("{}\n", text("description")) },
                text("command"),
                if !cwd.is_empty() && cwd != "." { format!("\n(cwd: {cwd})") } else { String::new() },
                if p["run_in_background"] == json!(true) { "\n(background)" } else { "" }
            )
        }
        "write_file" => format!("{} {} ({} lines)", if p["append"] == json!(true) { "Append to" } else { "Write" }, text("file_path"), text("content").split('\n').count()),
        "edit_file" => format!("Edit {}{}", text("file_path"), if p["replace_all"] == json!(true) { " (replace all)" } else { "" }),
        "multi_replace_string_in_file" => format!("Apply {} edits to {}", p["edits"].as_array().map(Vec::len).unwrap_or(0), text("file_path")),
        "delete_file" => format!("Delete {}", text("file_path")),
        "memory" => format!(
            "{} ({}):\n{}",
            match p["action"].as_str() { Some("remove") => "Forget", Some("replace") => "Change a memory", _ => "Remember" },
            if p["target"] == "user" { "about you, all projects" } else { "this project" },
            if p["action"] == "remove" { text("old_text") } else { text("content") }
        ),
        "web_fetch" => format!("Fetch {}", text("url")),
        "browser" => browser::describe_call(p, &browser::active_host_now()),
        "web_search" => format!("Search the web: {}", text("query")),
        _ => p
            .as_object()
            .map(|m| m.iter().map(|(k, v)| format!("{k}: {}", match v { Value::String(s) => s.chars().take(300).collect::<String>(), other => other.to_string().chars().take(300).collect::<String>() })).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default(),
    }
}

const SUBCOMMAND_PROGRAMS: &[&str] = &["npm", "pnpm", "yarn", "npx", "bun", "git", "dotnet", "cargo", "go", "mvn", "gradle", "make", "docker", "kubectl", "pip", "poetry", "uv"];

/// The "allow for this session" scope of a state-changing call. Compound shell commands (pipes, &&, redirection) and
/// deletions get none, so they are always confirmed.
pub fn approval_scope(call: &ToolCall) -> Option<(String, String)> {
    match call.name.as_str() {
        "edit_file" | "multi_replace_string_in_file" | "write_file" => Some(("edits".into(), "file edits".into())),
        "kill_shell" => Some(("kill_shell".into(), "stopping background commands".into())),
        "delete_file" => None,
        "browser" => {
            let host = browser::action_host(&call.parameters, &browser::active_host_now());
            let host = if host.is_empty() { "local pages".to_string() } else { host };
            Some(match (browser::action_kind(&call.parameters), call.parameters["action"].as_str()) {
                (browser::Kind::Navigate, _) => (format!("browse:{host}"), format!("opening pages on {host}")),
                (_, Some("evaluate")) => (format!("browser-js:{host}"), format!("running JavaScript on {host}")),
                _ => (format!("browser-interact:{host}"), format!("clicks and typing on {host}")),
            })
        }
        "memory" => Some(("memory".into(), "saving to memory".into())),
        "web_search" => Some(("web_search".into(), "web searches".into())),
        "web_fetch" => reqwest::Url::parse(call.parameters["url"].as_str().unwrap_or("")).ok().and_then(|u| u.host_str().map(|h| (format!("fetch:{h}"), format!("fetches from {h}")))),
        "run_terminal" => {
            let command = call.parameters["command"].as_str().unwrap_or("").trim();
            if command.is_empty() || command.contains(['|', ';', '&']) || has_shell_metacharacters(command) {
                return None;
            }
            let tokens: Vec<&str> = command.split_whitespace().collect();
            let program = tokens[0].trim_matches(|c| c == '"' || c == '\'').to_lowercase();
            let program = ["exe", "cmd", "bat"].iter().find_map(|e| program.strip_suffix(&format!(".{e}"))).unwrap_or(&program).to_string();
            let mut parts = vec![program.clone()];
            if SUBCOMMAND_PROGRAMS.contains(&program.as_str()) {
                if let Some(second) = tokens.get(1).filter(|t| !t.starts_with('-')) {
                    parts.push(second.to_string());
                    if matches!(*second, "run" | "exec" | "x") {
                        if let Some(third) = tokens.get(2).filter(|t| !t.starts_with('-')) {
                            parts.push(third.to_string());
                        }
                    }
                }
            }
            let prefix = parts.join(" ");
            Some((format!("run:{prefix}"), format!("`{prefix}` commands")))
        }
        other => Some((format!("tool:{other}"), format!("{other} calls"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, parameters: Value) -> ToolCall {
        ToolCall { id: "1".into(), name: name.into(), parameters, invalid_arguments: false, raw_arguments: None }
    }

    fn names(tools: &[Value]) -> Vec<String> {
        tools.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn each_mode_offers_only_what_it_may_use() {
        let agent = names(&tools_for_mode("agent", true));
        for tool in ["read_file", "write_file", "edit_file", "glob", "grep", "list_directory", "run_terminal", "todo_write", "ask_user", "delete_file"] {
            assert!(agent.contains(&tool.to_string()), "{tool}");
        }
        assert!(!agent.contains(&"exit_plan_mode".to_string()));
        assert_eq!(names(&tools_for_mode("ask", true)), ["read_file", "glob", "grep", "list_directory"]);
        let plan = names(&tools_for_mode("plan", true));
        assert!(plan.contains(&"exit_plan_mode".to_string()) && !plan.contains(&"run_terminal".to_string()) && !plan.contains(&"write_file".to_string()));
        assert!(!names(&tools_for_mode("plan", false)).contains(&"exit_plan_mode".to_string()));
        assert!(names(&tools_for_mode("builtin:test", true)).contains(&"run_terminal".to_string()));
        assert!(!names(&tools_for_mode("builtin:test", true)).contains(&"edit_file".to_string()));
        assert!(is_read_only_tool("grep") && !is_read_only_tool("write_file") && !is_read_only_tool("run_terminal"));
        assert!(is_read_only_mode("ask") && !is_read_only_mode("agent"));
    }

    #[test]
    fn calls_are_checked_against_their_schema() {
        let offered: HashSet<String> = names(&tools_for_mode("agent", false)).into_iter().collect();
        let mut ok = call("read_file", json!({ "file_path": "a", "offset": "5" }));
        assert_eq!(validate_tool_call(&mut ok, &offered, "agent", &[]), None);
        assert_eq!(ok.parameters["offset"], 5, "a number written as text is converted");
        let mut flag = call("edit_file", json!({ "file_path": "a", "old_string": "x", "new_string": "y", "replace_all": "true" }));
        assert_eq!(validate_tool_call(&mut flag, &offered, "agent", &[]), None);
        assert_eq!(flag.parameters["replace_all"], true);
        assert!(validate_tool_call(&mut call("read_file", json!({})), &offered, "agent", &[]).unwrap().contains("requires the \"file_path\""));
        assert!(validate_tool_call(&mut call("read_file", json!({ "file_path": 5 })), &offered, "agent", &[]).unwrap().contains("must be string, got number"));
        assert!(validate_tool_call(&mut call("read_file", json!({ "file_path": "a", "offset": 1.5 })), &offered, "agent", &[]).unwrap().contains("must be integer"));
        assert!(validate_tool_call(&mut call("frobnicate", json!({})), &offered, "agent", &[]).unwrap().contains("Unknown tool"));
        let ask: HashSet<String> = names(&tools_for_mode("ask", false)).into_iter().collect();
        assert!(validate_tool_call(&mut call("write_file", json!({ "file_path": "a", "content": "x" })), &ask, "ask", &[]).unwrap().contains("not available in ask mode"));
        let mut cut = call("write_file", json!({}));
        cut.invalid_arguments = true;
        assert!(validate_tool_call(&mut cut, &offered, "agent", &[]).unwrap().contains("not valid JSON"));
    }

    #[test]
    fn approval_scopes_group_commands_but_never_compound_ones() {
        let scope = |command: &str| approval_scope(&call("run_terminal", json!({ "command": command })));
        assert_eq!(scope("npm test"), Some(("run:npm test".into(), "`npm test` commands".into())));
        assert_eq!(scope("npm run build --silent"), Some(("run:npm run build".into(), "`npm run build` commands".into())));
        assert_eq!(scope("cargo.exe build"), Some(("run:cargo build".into(), "`cargo build` commands".into())));
        assert_eq!(scope("make"), Some(("run:make".into(), "`make` commands".into())));
        assert_eq!(scope("npm test && rm -rf x"), None);
        assert_eq!(scope("ls | wc"), None);
        assert_eq!(scope("echo hi > a"), None);
        assert_eq!(approval_scope(&call("write_file", json!({}))), Some(("edits".into(), "file edits".into())));
        assert_eq!(approval_scope(&call("delete_file", json!({}))), None);
    }

    #[test]
    fn calls_are_described_for_the_approval_card() {
        assert_eq!(describe_call(&call("run_terminal", json!({ "command": "npm test", "description": "Run tests", "cwd": "app" }))), "Run tests\n$ npm test\n(cwd: app)");
        assert_eq!(describe_call(&call("write_file", json!({ "file_path": "a.rs", "content": "a\nb" }))), "Write a.rs (2 lines)");
        assert_eq!(describe_call(&call("edit_file", json!({ "file_path": "a.rs", "replace_all": true }))), "Edit a.rs (replace all)");
        assert_eq!(describe_call(&call("delete_file", json!({ "file_path": "a.rs" }))), "Delete a.rs");
        assert!(describe_call(&call("kill_shell", json!({ "shell_id": "shell_1" }))).contains("shell_id: shell_1"));
    }

    #[test]
    fn sub_agents_get_their_own_tool_sets_and_labels() {
        let explore: Vec<String> = names(&subagent_tools(SubagentType::Explore));
        assert_eq!(explore, ["read_file", "glob", "grep", "list_directory"]);
        let general = names(&subagent_tools(SubagentType::GeneralPurpose));
        assert!(general.contains(&"write_file".to_string()) && general.contains(&"run_terminal".to_string()));
        for banned in ["task", "todo_write", "ask_user"] {
            assert!(!general.contains(&banned.to_string()), "{banned}");
        }
        assert_eq!(resolve_subagent_type(&call("task", json!({ "subagent_type": "general-purpose" })), "agent"), SubagentType::GeneralPurpose);
        assert_eq!(resolve_subagent_type(&call("task", json!({ "subagent_type": "general-purpose" })), "plan"), SubagentType::Explore);
        assert_eq!(resolve_subagent_type(&call("task", json!({})), "agent"), SubagentType::Explore);
        assert_eq!(subagent_label(&call("task", json!({ "description": "  Find [the]\nmain  " }))), "Find [the main");
        assert_eq!(subagent_label(&call("task", json!({}))), "Sub-agent task");
        let plan = names(&tools_for_mode("plan", false));
        assert!(plan.contains(&"task".to_string()) && !names(&tools_for_mode("ask", false)).contains(&"task".to_string()));
        assert!(is_read_only_tool("task"));
    }
}
