//! Port of `agent/arzeno/ArzenoToolExecutor.ts`: the tools the model calls (files, search, shell, todo list).
//!
//! Every path stays inside the project folder (also through links). Files must be read before they are changed, and
//! a change is refused when the file changed on disk since the read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::dir_instructions::DirectoryInstructions;
use super::fuzzy_edit::{closest_lines, find_fuzzy_match};
use super::sandbox::{self, Confinement, SandboxMode};
use super::shell::{assess_command, cap_output, run_shell, BackgroundShells};
use crate::provider::ToolCall;
use crate::settings::{default_shell_timeout_ms, max_shell_timeout_ms};
use crate::server::file_service::FileService;

pub const READ_DEFAULT_LINE_LIMIT: usize = 2000;
pub const READ_MAX_LINE_CHARS: usize = 2000;
const READ_MAX_OUTPUT_CHARS: usize = 100_000;
const GREP_DEFAULT_HEAD_LIMIT: usize = 250;
const GREP_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GLOB_RESULT_LIMIT: usize = 100;

const SKIPPED_FOLDERS: &[&str] = &["node_modules", ".git", "dist", "out", "build", ".next", ".nuxt", "target", "__pycache__", ".venv", "venv", ".gradle", ".idea", "bin", "obj", ".arzeno-trash"];

#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
    /// `{ filePath, oldContent, newContent, created }` of a change this call made.
    pub change: Option<Value>,
    pub file_path: Option<String>,
    /// (data URL, caption) for models that accept images, e.g. browser screenshots.
    pub images: Vec<(String, String)>,
}

impl ToolResult {
    fn ok(output: impl Into<String>) -> Self {
        Self { success: true, output: output.into(), ..Default::default() }
    }
    fn fail(error: impl Into<String>) -> Self {
        Self { success: false, error: Some(error.into()), ..Default::default() }
    }
    fn at(mut self, path: &str) -> Self {
        self.file_path = Some(path.to_string());
        self
    }
    fn changed(mut self, path: &str, old: &str, new: &str, created: bool) -> Self {
        self.change = Some(json!({ "filePath": path, "oldContent": old, "newContent": new, "created": created }));
        self.file_path = Some(path.to_string());
        self
    }
}

/// Where skills live and how the online catalog is reached.
#[derive(Clone, Default)]
pub struct SkillsConfig {
    pub trusted: bool,
    /// The agent user's home: its skills are in .arzeno/skills there.
    pub home: Option<PathBuf>,
    pub store: super::skills::StoreOptions,
}

#[derive(Clone)]
pub struct ExecOptions {
    /// The environment of the commands the agent starts (its own HOME and temp folder, none of the server's settings).
    pub env: Vec<(String, String)>,
    /// Owner of the background commands it starts: Stop ends them all.
    pub shell_owner: String,
    pub shells: BackgroundShells,
    pub web: super::web::WebOptions,
    pub skills: SkillsConfig,
}

pub struct Executor {
    directory_instructions: DirectoryInstructions,
    root: PathBuf,
    files: FileService,
    options: ExecOptions,
    read_state: Mutex<HashMap<PathBuf, (u128, u64)>>,
    todos: Mutex<Vec<Value>>,
    settings: Mutex<Value>,
    goal: Mutex<Option<Goal>>,
    /// Critical commands the user said yes to, each good for one run: nothing else may start one.
    critical_approvals: Mutex<std::collections::HashSet<String>>,
}

/// A larger objective the agent keeps working on until it is complete, blocked or paused.
#[derive(Debug, Clone)]
struct Goal {
    objective: String,
    status: &'static str,
    note: Option<String>,
}

fn type_extensions(kind: &str) -> Vec<String> {
    let list: &[&str] = match kind {
        "ts" | "typescript" => &[".ts", ".tsx", ".mts", ".cts"],
        "js" | "javascript" => &[".js", ".jsx", ".mjs", ".cjs"],
        "py" | "python" => &[".py", ".pyi"],
        "rust" | "rs" => &[".rs"],
        "go" => &[".go"],
        "java" => &[".java"],
        "cs" | "csharp" => &[".cs"],
        "cpp" => &[".cpp", ".cc", ".cxx", ".hpp", ".hh", ".h"],
        "c" => &[".c", ".h"],
        "json" => &[".json"],
        "md" | "markdown" => &[".md", ".mdx"],
        "css" => &[".css", ".scss", ".sass", ".less"],
        "html" => &[".html", ".htm"],
        "xml" => &[".xml", ".xaml", ".csproj", ".props", ".targets"],
        "yaml" | "yml" => &[".yml", ".yaml"],
        "sql" => &[".sql"],
        "php" => &[".php"],
        "rb" | "ruby" => &[".rb"],
        "kt" => &[".kt", ".kts"],
        "swift" => &[".swift"],
        "sh" => &[".sh", ".bash"],
        "ps" => &[".ps1", ".psm1"],
        other => return vec![format!(".{other}")],
    };
    list.iter().map(|s| s.to_string()).collect()
}

/// `**/*.{ts,tsx}` as a regular expression over `/`-separated relative paths.
pub fn glob_to_regex(pattern: &str) -> Regex {
    let chars: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let mut out = String::from("^");
    let mut i = 0;
    let mut braces = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    out.push_str("(?:.*/)?");
                    i += 2;
                } else {
                    out.push_str(".*");
                    i += 1;
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '{' => {
                braces += 1;
                out.push_str("(?:");
            }
            '}' if braces > 0 => {
                braces -= 1;
                out.push(')');
            }
            ',' if braces > 0 => out.push('|'),
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    out.push('$');
    RegexBuilder::new(&out).case_insensitive(cfg!(windows)).build().unwrap_or_else(|_| Regex::new("^$").unwrap())
}

fn mtime_ms(path: &Path) -> u128 {
    std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis()).unwrap_or(0)
}

fn count_occurrences(text: &str, needle: &str) -> usize {
    if needle.is_empty() { 0 } else { text.matches(needle).count() }
}

/// Applies the edits one after the other; the first that does not fit stops everything and nothing is written.
pub fn apply_edits(original: &str, edits: &[Value]) -> Result<(String, usize, Vec<String>), String> {
    let mut notes = Vec::new();
    let uses_crlf = original.contains("\r\n");
    let mut updated = original.to_string();
    let mut first_change: Option<usize> = None;
    for (index, edit) in edits.iter().enumerate() {
        let label = if edits.len() > 1 { format!(" (edit {} of {})", index + 1, edits.len()) } else { String::new() };
        let old = edit.get("old_string").or_else(|| edit.get("oldString")).and_then(Value::as_str);
        let new = edit.get("new_string").or_else(|| edit.get("newString")).and_then(Value::as_str);
        let (Some(mut old), Some(mut new)) = (old.map(str::to_string), new.map(str::to_string)) else {
            return Err(format!("old_string and new_string must be strings{label}."));
        };
        if old == new {
            return Err(format!("No changes to make: old_string and new_string are exactly the same{label}."));
        }
        if old.is_empty() {
            return Err(format!("old_string cannot be empty for an existing file{label}. Use write_file to replace the whole file."));
        }
        if uses_crlf && !old.contains("\r\n") && old.contains('\n') && !updated.contains(&old) {
            old = old.replace('\n', "\r\n");
        }
        // Keep a CRLF file CRLF even when a single-line old_string is replaced by several lines.
        if uses_crlf && new.contains('\n') {
            new = new.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let occurrences = count_occurrences(&updated, &old);
        let replace_all = edit.get("replace_all") == Some(&Value::Bool(true));
        if occurrences == 0 {
            let fuzzy = (!replace_all).then(|| find_fuzzy_match(&updated, &old, &new)).flatten();
            let Some(fuzzy) = fuzzy else {
                return Err(format!("String to replace not found in file{label}. old_string must match exactly, including whitespace and indentation, and must not include read_file line-number prefixes. Re-read the relevant range if unsure. No changes were written.{}", closest_lines(&updated, &old)));
            };
            first_change = Some(first_change.map_or(fuzzy.start, |f| f.min(fuzzy.start)));
            updated.replace_range(fuzzy.start..fuzzy.end, &fuzzy.replacement);
            notes.push(fuzzy.note);
            continue;
        }
        if occurrences > 1 && !replace_all {
            return Err(format!("Found {occurrences} matches of the string to replace{label}, but replace_all is false. Add more surrounding context to make old_string unique, or set replace_all: true. No changes were written."));
        }
        let position = updated.find(&old).unwrap_or(0);
        first_change = Some(first_change.map_or(position, |f| f.min(position)));
        updated = if replace_all { updated.replace(&old, &new) } else { format!("{}{}{}", &updated[..position], new, &updated[position + old.len()..]) };
    }
    Ok((updated, first_change.unwrap_or(0), notes))
}

/// A warning when an edit leaves a JSON file unreadable. Files that did not parse before (comments) are left alone.
fn syntax_warning(path: &Path, before: &str, after: &str) -> Option<String> {
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) || !after.trim_end().ends_with(['}', ']']) {
        return None;
    }
    let parse = |text: &str| serde_json::from_str::<serde::de::IgnoredAny>(text.strip_prefix('\u{feff}').unwrap_or(text));
    if !before.trim().is_empty() && parse(before).is_err() {
        return None;
    }
    parse(after).err().map(|error| format!("Warning: the file is no longer valid JSON ({error}). Fix it now."))
}

fn snippet_around(text: &str, index: usize) -> String {
    let line = text[..index.min(text.len())].matches('\n').count();
    let lines: Vec<&str> = text.split('\n').collect();
    let from = line.saturating_sub(4);
    let to = (line + 5).min(lines.len());
    lines[from..to].iter().enumerate().map(|(i, l)| format!("{:>6}\t{}", from + i + 1, l.trim_end_matches('\r'))).collect::<Vec<_>>().join("\n")
}

fn is_critical(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/").to_lowercase();
    let segments: Vec<&str> = normalized.split('/').collect();
    if [".git", "node_modules", "bin", "obj", "__pycache__"].iter().any(|c| segments.contains(c)) {
        return true;
    }
    let base = segments.last().copied().unwrap_or("");
    normalized.ends_with(".env") || normalized.starts_with(".env") || base.starts_with(".env.") || [".exe", ".dll", ".so", ".dylib"].iter().any(|e| normalized.ends_with(e))
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

fn text_param(p: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| p.get(*k).and_then(Value::as_str)).unwrap_or("").to_string()
}

impl Executor {
    /// Sets a goal without the model asking for it (marathon mode), unless one is already active.
    pub fn set_auto_goal(&self, objective: String) {
        let mut goal = self.goal.lock().unwrap_or_else(|e| e.into_inner());
        if goal.as_ref().map(|g| g.status == "active").unwrap_or(false) {
            return;
        }
        *goal = Some(Goal { objective, status: "active", note: None });
    }

    /// The goal while it is active (complete, blocked and paused ones no longer keep the agent going).
    pub fn active_goal(&self) -> Option<String> {
        self.goal.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|g| g.status == "active").map(|g| g.objective.clone())
    }

    fn goal_tool(&self, p: &Value) -> ToolResult {
        let mut goal = self.goal.lock().unwrap_or_else(|e| e.into_inner());
        match p["action"].as_str().unwrap_or("") {
            "set" => {
                let objective = p["objective"].as_str().unwrap_or("").trim().to_string();
                if objective.is_empty() {
                    return ToolResult::fail("objective is required.".to_string());
                }
                *goal = Some(Goal { objective: objective.clone(), status: "active", note: None });
                ToolResult::ok(format!("Goal set: {objective}\nKeep working until it is met and verified, then call goal with action \"complete\". If you need something only the user can give, call it with \"blocked\"."))
            }
            "get" => ToolResult::ok(match goal.as_ref() {
                Some(g) => format!("Goal ({}): {}{}", g.status, g.objective, g.note.as_ref().map(|n| format!("\nNote: {n}")).unwrap_or_default()),
                None => "No goal is set.".to_string(),
            }),
            action @ ("complete" | "blocked" | "pause") => {
                let Some(current) = goal.as_mut() else { return ToolResult::fail("No goal is set.".to_string()) };
                let reason = p["reason"].as_str().map(str::trim).filter(|r| !r.is_empty());
                if action == "complete" && reason.is_none() {
                    return ToolResult::fail("reason is required to complete a goal: state what you ran or checked (a test, build, command output) and what it showed. If you have not verified it yet, verify first.".to_string());
                }
                current.status = match action { "complete" => "complete", "blocked" => "blocked", _ => "paused" };
                current.note = p["reason"].as_str().map(str::to_string);
                ToolResult::ok(format!("Goal marked {}.", current.status))
            }
            _ => ToolResult::fail("action must be set, get, complete, blocked or pause.".to_string()),
        }
    }

    /// Adds the AGENTS.md of the touched file's folder to a successful result, the first time it is touched.
    pub fn add_directory_instructions(&self, call: &ToolCall, result: &mut ToolResult) {
        if !result.success || !self.options.skills.trusted || !matches!(call.name.as_str(), "read_file" | "write_file" | "edit_file" | "multi_replace_string_in_file") {
            return;
        }
        if let Ok(absolute) = self.resolve(&text_param(&call.parameters, &["file_path", "path"])) {
            result.output.push_str(&self.directory_instructions.for_file(&self.root, &absolute));
        }
    }

    pub fn forget_directory_instructions(&self) {
        self.directory_instructions.reset();
    }

    pub fn new(root: PathBuf, options: ExecOptions) -> Self {
        Self { directory_instructions: Default::default(), root, files: FileService::default(), options, read_state: Mutex::new(HashMap::new()), todos: Mutex::new(Vec::new()), settings: Mutex::new(Value::Null), goal: Mutex::new(None), critical_approvals: Default::default() }
    }

    /// The settings the tools read (the web search engine, the shell's timeouts, sandbox and environment).
    pub fn set_settings(&self, settings: Value) {
        sandbox::remember_mode(SandboxMode::from_settings(&settings));
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings;
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn todos(&self) -> Vec<Value> {
        self.todos.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_todos(&self, todos: Vec<Value>) {
        *self.todos.lock().unwrap_or_else(|e| e.into_inner()) = todos;
    }

    /// The absolute path of a path the model wrote: relative to the project, or absolute but inside it.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let raw = raw.trim();
        let mut relative = raw.to_string();
        let path = Path::new(raw);
        if path.is_absolute() {
            let normalize = |p: &Path| {
                let s = p.to_string_lossy().replace('\\', "/");
                if cfg!(windows) { s.to_lowercase() } else { s }
            };
            let (given, root) = (normalize(path), normalize(&self.root));
            match given.strip_prefix(&root) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                    let cut = path.to_string_lossy().replace('\\', "/");
                    relative = cut[root.len().min(cut.len())..].trim_start_matches('/').to_string();
                }
                _ => return Err(format!("{raw} is outside the project. Only files inside {} can be used here.", self.root.display())),
            }
        }
        self.files.resolve(&self.root, &relative).map_err(|e| format!("{raw}: {}", e.message))
    }

    fn relative(&self, absolute: &Path) -> String {
        self.files.relative(&self.root, absolute)
    }

    fn assert_writable(&self, absolute: &Path) -> Result<(), String> {
        let relative = self.relative(absolute);
        if is_critical(&relative) {
            return Err(format!("Refusing to modify protected path: {relative} (.git, node_modules, bin/obj, .env and binaries are protected)."));
        }
        Ok(())
    }

    fn check_fresh_read(&self, absolute: &Path) -> Option<String> {
        let state = self.read_state.lock().unwrap_or_else(|e| e.into_inner());
        let Some((mtime, size)) = state.get(absolute) else {
            return Some("File has not been read yet. Read it first with read_file before writing to it.".into());
        };
        let meta = std::fs::metadata(absolute).ok()?;
        (mtime_ms(absolute) != *mtime || meta.len() != *size).then(|| "File has been modified since it was last read, either by the user or by a linter/formatter. Read it again before attempting to write it.".to_string())
    }

    fn remember_read(&self, absolute: &Path) {
        if let Ok(meta) = std::fs::metadata(absolute) {
            self.read_state.lock().unwrap_or_else(|e| e.into_inner()).insert(absolute.to_path_buf(), (mtime_ms(absolute), meta.len()));
        }
    }

    pub async fn execute(&self, call: &ToolCall, cancel: &CancellationToken) -> ToolResult {
        let p = &call.parameters;
        match call.name.as_str() {
            "read_file" => self.read_file(&text_param(p, &["file_path", "path"]), p["offset"].as_u64(), p["limit"].as_u64()),
            "write_file" => self.write_file(&text_param(p, &["file_path", "path"]), p.get("content"), p["append"] == json!(true)),
            "edit_file" => self.edit_file(&text_param(p, &["file_path", "path"]), &[json!({ "old_string": p["old_string"], "new_string": p["new_string"], "replace_all": p["replace_all"] })]),
            "multi_replace_string_in_file" => self.edit_file(&text_param(p, &["file_path", "path"]), p["edits"].as_array().map(Vec::as_slice).unwrap_or(&[])),
            "glob" => self.glob(p.get("pattern"), p["path"].as_str()),
            "grep" => self.grep(p),
            "list_directory" => self.list_directory(p["path"].as_str().or_else(|| p["dir_path"].as_str()).unwrap_or(".")),
            "run_terminal" => self.run_terminal(p, cancel).await,
            "shell_output" => match self.options.shells.read(p["shell_id"].as_str().unwrap_or(""), p["filter"].as_str()) {
                Ok(text) => ToolResult::ok(text),
                Err(e) => ToolResult::fail(e),
            },
            "kill_shell" => match self.options.shells.kill(p["shell_id"].as_str().unwrap_or("")) {
                Ok(text) => ToolResult::ok(text),
                Err(e) => ToolResult::fail(e),
            },
            "list_skills" => self.list_skills(p["query"].as_str()),
            "load_skill" => self.load_skill(p["name"].as_str()),
            "search_skills" => self.search_skills(p["query"].as_str()).await,
            "install_skill" => self.install_skill(p["skill_id"].as_str()).await,
            "web_fetch" => self.web_fetch(p, cancel).await,
            "web_search" => self.web_search(p, cancel).await,
            "todo_write" => self.todo_write(&p["todos"]),
            "goal" => self.goal_tool(p),
            "delete_file" => self.delete_file(&text_param(p, &["file_path", "path"])),
            other => ToolResult::fail(format!("Unknown tool: {other}")),
        }
    }

    // ===== Files =====

    pub fn read_file(&self, file_path: &str, offset: Option<u64>, limit: Option<u64>) -> ToolResult {
        let absolute = match self.resolve(file_path) {
            Ok(p) => p,
            Err(e) => return ToolResult::fail(e),
        };
        if !absolute.exists() {
            let parent = absolute.parent().map(|d| d.to_path_buf()).filter(|d| d.is_dir());
            let siblings = parent.map(|d| std::fs::read_dir(d).map(|e| e.flatten().take(12).map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()).unwrap_or_default()).unwrap_or_default();
            let hint = if siblings.is_empty() { String::new() } else { format!("\nThe folder has: {}", siblings.join(", ")) };
            return ToolResult::fail(format!("File does not exist: {file_path}{hint}\nDo not retry this path; use glob or list_directory to find the right file.")).at(file_path);
        }
        if absolute.is_dir() {
            return ToolResult::fail(format!("{file_path} is a directory. Use list_directory or glob instead.")).at(file_path);
        }
        let Ok(bytes) = std::fs::read(&absolute) else { return ToolResult::fail(format!("Could not read {file_path}.")).at(file_path) };
        self.remember_read(&absolute);
        if bytes[..bytes.len().min(8000)].contains(&0) {
            return ToolResult::ok(format!("(binary file, {} bytes; content not shown)", bytes.len())).at(file_path);
        }
        let text = String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_string();
        if text.is_empty() {
            return ToolResult::ok("<system-reminder>Warning: the file exists but its contents are empty.</system-reminder>").at(file_path);
        }
        let mut lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
        if lines.len() > 1 && lines.last() == Some(&"") {
            lines.pop();
        }
        let start = offset.filter(|o| *o > 0).unwrap_or(1) as usize;
        let count = limit.filter(|l| *l > 0).map(|l| l as usize).unwrap_or(READ_DEFAULT_LINE_LIMIT);
        if start > lines.len() {
            return ToolResult::ok(format!("<system-reminder>Warning: the file has only {} lines, but offset {start} was requested.</system-reminder>", lines.len())).at(file_path);
        }
        let end = lines.len().min(start + count - 1);
        let mut output = String::new();
        let mut last = start - 1;
        for number in start..=end {
            let raw = lines[number - 1];
            let line = if raw.chars().count() > READ_MAX_LINE_CHARS { format!("{}... [line truncated]", raw.chars().take(READ_MAX_LINE_CHARS).collect::<String>()) } else { raw.to_string() };
            let formatted = format!("{number:>6}\t{line}\n");
            if output.len() + formatted.len() > READ_MAX_OUTPUT_CHARS {
                break;
            }
            output.push_str(&formatted);
            last = number;
        }
        if last < lines.len() {
            output.push_str(&format!("\n(Showing lines {start}-{last} of {}. Use offset={} to continue reading.)", lines.len(), last + 1));
        }
        ToolResult::ok(output.trim_end()).at(file_path)
    }

    /// A file's text for changing it. Refused when it is not UTF-8: its bytes would be lost when written back.
    fn read_for_change(&self, absolute: &Path) -> Result<String, String> {
        let relative = self.relative(absolute);
        let bytes = std::fs::read(absolute).map_err(|e| format!("Could not read {relative}: {e}. Nothing was changed."))?;
        String::from_utf8(bytes).map_err(|_| format!("{relative} is not UTF-8 text (it is binary, or in another encoding such as Windows-1250). Changing it with this tool would damage it, so nothing was changed. Use a command that keeps its encoding, or convert the file to UTF-8 first if the user agrees."))
    }

    pub fn write_file(&self, file_path: &str, content: Option<&Value>, append: bool) -> ToolResult {
        let Some(Value::String(content)) = content else { return ToolResult::fail("content must be a string.") };
        let absolute = match self.resolve(file_path) {
            Ok(p) => p,
            Err(e) => return ToolResult::fail(e),
        };
        if let Err(e) = self.assert_writable(&absolute) {
            return ToolResult::fail(e);
        }
        let existed = absolute.exists();
        let mut old = String::new();
        if existed {
            if absolute.is_dir() {
                return ToolResult::fail(format!("{file_path} is a directory."));
            }
            if let Some(stale) = self.check_fresh_read(&absolute) {
                return ToolResult::fail(stale).at(file_path);
            }
            old = match self.read_for_change(&absolute) {
                Ok(text) => text,
                Err(e) => return ToolResult::fail(e).at(file_path),
            };
        }
        let relative = self.relative(&absolute);
        if append && !old.is_empty() && old.ends_with(content.as_str()) && !content.is_empty() {
            // The same part sent again (a retry after a cut or an error): adding it twice would duplicate code.
            return ToolResult::ok(format!("{relative} already ends with this content; nothing was added. It has {} lines and ends with:\n{}", old.lines().count(), last_lines(&old, 4))).at(&relative);
        }
        let new = if append { if old.is_empty() || old.ends_with('\n') { format!("{old}{content}") } else { format!("{old}\n{content}") } } else { content.clone() };
        if let Some(parent) = absolute.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return ToolResult::fail(format!("Could not create the folder: {e}"));
            }
        }
        if let Err(e) = std::fs::write(&absolute, &new) {
            return ToolResult::fail(format!("Could not write {file_path}: {e}"));
        }
        if !existed {
            crate::identity::claim_created(&absolute, &self.root);
        }
        self.remember_read(&absolute);
        let line_count = new.split('\n').count();
        let added = content.split('\n').count();
        let output = if append {
            format!("Appended {added} lines to {relative}; it now has {line_count} lines and ends with:\n{}", last_lines(&new, 6))
        } else if existed {
            let warning = syntax_warning(&absolute, &old, &new).map(|w| format!(" {w}")).unwrap_or_default();
            format!("The file {relative} has been overwritten ({line_count} lines).{warning}")
        } else {
            let warning = syntax_warning(&absolute, "", &new).map(|w| format!("\n{w}")).unwrap_or_default();
            format!("File created successfully at: {relative}{warning}")
        };
        ToolResult::ok(output).changed(&relative, &old, &new, !existed)
    }

    pub fn edit_file(&self, file_path: &str, edits: &[Value]) -> ToolResult {
        if edits.is_empty() {
            return ToolResult::fail("edits must be a non-empty array.");
        }
        let absolute = match self.resolve(file_path) {
            Ok(p) => p,
            Err(e) => return ToolResult::fail(e),
        };
        if let Err(e) = self.assert_writable(&absolute) {
            return ToolResult::fail(e);
        }
        let relative = self.relative(&absolute);
        if !absolute.exists() {
            // An empty old_string on a missing file creates it.
            if edits.len() == 1 && edits[0]["old_string"] == json!("") && edits[0]["new_string"].is_string() {
                return self.write_file(file_path, edits[0].get("new_string"), false);
            }
            return ToolResult::fail(format!("File does not exist: {file_path}. Use write_file to create it.")).at(file_path);
        }
        if let Some(stale) = self.check_fresh_read(&absolute) {
            return ToolResult::fail(stale).at(file_path);
        }
        let original = match self.read_for_change(&absolute) {
            Ok(text) => text,
            Err(e) => return ToolResult::fail(e).at(file_path),
        };
        let (updated, first, notes) = match apply_edits(&original, edits) {
            Ok(done) => done,
            Err(e) => return ToolResult::fail(e).at(file_path),
        };
        if let Err(e) = std::fs::write(&absolute, &updated) {
            return ToolResult::fail(format!("Could not write {file_path}: {e}"));
        }
        self.remember_read(&absolute);
        let matched = if notes.is_empty() { String::new() } else { format!("old_string did not match exactly, so it was matched {}. Check the result. ", notes.join("; ")) };
        let warning = syntax_warning(&absolute, &original, &updated).map(|w| format!("{w}\n")).unwrap_or_default();
        ToolResult::ok(format!("{matched}{warning}The file {relative} has been updated. Here's the result of running `cat -n` on a snippet of the edited file:\n{}", snippet_around(&updated, first))).changed(&relative, &original, &updated, false)
    }

    pub fn delete_file(&self, file_path: &str) -> ToolResult {
        let absolute = match self.resolve(file_path) {
            Ok(p) => p,
            Err(e) => return ToolResult::fail(e),
        };
        if let Err(e) = self.assert_writable(&absolute) {
            return ToolResult::fail(e);
        }
        if !absolute.exists() {
            return ToolResult::fail(format!("File does not exist: {file_path}"));
        }
        if absolute.is_dir() {
            return ToolResult::fail(format!("{file_path} is a directory; delete_file only removes files."));
        }
        let old = match std::fs::read(&absolute) {
            Ok(bytes) => String::from_utf8(bytes).ok(),
            Err(e) => return ToolResult::fail(format!("Could not read {file_path}: {e}. Nothing was deleted.")),
        };
        if let Err(e) = std::fs::remove_file(&absolute) {
            return ToolResult::fail(format!("Could not delete {file_path}: {e}"));
        }
        self.read_state.lock().unwrap_or_else(|e| e.into_inner()).remove(&absolute);
        let relative = self.relative(&absolute);
        match old {
            Some(old) => ToolResult::ok(format!("Deleted {relative}. The deletion can be undone from the chat.")).changed(&relative, &old, "", false),
            // Undo works on text: without the original bytes it would bring back an empty file, so it is not offered.
            None => ToolResult::ok(format!("Deleted {relative}. It was not UTF-8 text, so this deletion cannot be undone from the chat.")).at(&relative),
        }
    }

    /// The change a write or edit call would make, without touching the disk, for the approval card's diff.
    pub fn preview_change(&self, call: &ToolCall) -> Option<Value> {
        let p = &call.parameters;
        let absolute = self.resolve(&text_param(p, &["file_path", "path"])).ok()?;
        let relative = self.relative(&absolute);
        let exists = absolute.is_file();
        let old = if exists { self.read_for_change(&absolute).ok()? } else { String::new() };
        match call.name.as_str() {
            "write_file" => {
                let content = p["content"].as_str()?;
                let new = if p["append"] == json!(true) { if old.is_empty() || old.ends_with('\n') { format!("{old}{content}") } else { format!("{old}\n{content}") } } else { content.to_string() };
                Some(json!({ "filePath": relative, "oldContent": old, "newContent": new, "created": !exists }))
            }
            "delete_file" => exists.then(|| json!({ "filePath": relative, "oldContent": old, "newContent": "", "created": false })),
            "edit_file" | "multi_replace_string_in_file" => {
                let edits = if call.name == "edit_file" { vec![json!({ "old_string": p["old_string"], "new_string": p["new_string"], "replace_all": p["replace_all"] })] } else { p["edits"].as_array()?.clone() };
                if !exists {
                    return (edits.len() == 1 && edits[0]["old_string"] == json!("") && edits[0]["new_string"].is_string()).then(|| json!({ "filePath": relative, "oldContent": "", "newContent": edits[0]["new_string"], "created": true }));
                }
                let (updated, ..) = apply_edits(&old, &edits).ok()?;
                Some(json!({ "filePath": relative, "oldContent": old, "newContent": updated, "created": false }))
            }
            _ => None,
        }
    }

    // ===== Search =====

    fn walk_files(&self, start: &Path, pattern_names_folders: bool) -> Vec<PathBuf> {
        WalkDir::new(start)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !e.file_type().is_dir() || pattern_names_folders || !SKIPPED_FOLDERS.contains(&e.file_name().to_string_lossy().as_ref()))
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect()
    }

    pub fn glob(&self, pattern: Option<&Value>, search_path: Option<&str>) -> ToolResult {
        let Some(pattern) = pattern.and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) else { return ToolResult::fail("pattern is required.") };
        if pattern.starts_with('!') {
            return ToolResult::fail("Negated patterns are not supported. Dependency and build folders (node_modules, bin, obj, dist, .git...) are already skipped; pass a positive pattern such as \"**/*.cs\".");
        }
        let start = match search_path.filter(|p| !p.is_empty() && *p != "undefined") {
            Some(p) => match self.resolve(p) {
                Ok(path) => path,
                Err(e) => return ToolResult::fail(e),
            },
            None => self.root.clone(),
        };
        if !start.is_dir() {
            return ToolResult::fail(format!("Directory does not exist: {}", search_path.unwrap_or(".")));
        }
        let names_folders = SKIPPED_FOLDERS.iter().any(|f| pattern.contains(f));
        let by_name = !pattern.contains('/');
        let matcher = glob_to_regex(pattern);
        let mut found: Vec<(u128, String)> = self
            .walk_files(&start, names_folders)
            .into_iter()
            .filter_map(|file| {
                let subject = if by_name {
                    file.file_name()?.to_string_lossy().into_owned()
                } else {
                    file.strip_prefix(&start).ok()?.to_string_lossy().replace('\\', "/")
                };
                matcher.is_match(&subject).then(|| (mtime_ms(&file), self.relative(&file)))
            })
            .collect();
        if found.is_empty() {
            return ToolResult::ok("No files found");
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let shown: Vec<&str> = found.iter().take(GLOB_RESULT_LIMIT).map(|(_, p)| p.as_str()).collect();
        let note = if found.len() > GLOB_RESULT_LIMIT { format!("\n(Results are truncated: showing {GLOB_RESULT_LIMIT} of {}. Use a more specific path or pattern.)", found.len()) } else { String::new() };
        ToolResult::ok(format!("{}{note}", shown.join("\n")))
    }

    pub fn grep(&self, p: &Value) -> ToolResult {
        let Some(pattern) = p["pattern"].as_str().filter(|s| !s.is_empty()) else { return ToolResult::fail("pattern is required.") };
        let insensitive = p["case_insensitive"] == json!(true) || p["-i"] == json!(true);
        let multiline = p["multiline"] == json!(true);
        let regex = match RegexBuilder::new(pattern).case_insensitive(insensitive).multi_line(!multiline).dot_matches_new_line(multiline).build() {
            Ok(r) => r,
            Err(e) => return ToolResult::fail(format!("Invalid regular expression: {e}")),
        };
        let mode = match p["output_mode"].as_str() {
            Some("content") => "content",
            Some("count") => "count",
            _ => "files_with_matches",
        };
        let numbers = p["line_numbers"] != json!(false) && p["-n"] != json!(false);
        let number = |keys: &[&str]| keys.iter().find_map(|k| p[*k].as_u64()).unwrap_or(0) as usize;
        let context = number(&["context", "-C"]);
        let (after, before) = (number(&["context_after", "-A"]).max(context), number(&["context_before", "-B"]).max(context));
        let glob = p["glob"].as_str().map(str::trim).filter(|g| !g.is_empty()).map(|g| glob_to_regex(&if g.contains('/') { g.replace('\\', "/") } else { format!("**/{g}") }));
        let extensions = p["type"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(|t| type_extensions(t.to_lowercase().trim_start_matches('.')));
        let head_limit = p["head_limit"].as_u64().filter(|l| *l > 0).map(|l| l as usize).unwrap_or(GREP_DEFAULT_HEAD_LIMIT);
        let skip = p["offset"].as_u64().unwrap_or(0) as usize;
        let target = match p["path"].as_str().filter(|s| !s.is_empty() && *s != "undefined") {
            Some(path) => match self.resolve(path) {
                Ok(t) => t,
                Err(e) => return ToolResult::fail(e),
            },
            None => self.root.clone(),
        };
        if !target.exists() {
            return ToolResult::fail(format!("Path does not exist: {}", p["path"].as_str().unwrap_or(".")));
        }
        let (base, files) = if target.is_file() { (target.parent().unwrap_or(&target).to_path_buf(), vec![target.clone()]) } else { (target.clone(), self.walk_files(&target, false)) };
        let mut entries: Vec<String> = Vec::new();
        let mut matched: Vec<(String, usize, u128)> = Vec::new();
        for file in files {
            let inside = file.strip_prefix(&base).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            if glob.as_ref().map(|g| !g.is_match(&inside)).unwrap_or(false) {
                continue;
            }
            if let Some(exts) = &extensions {
                let name = file.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                if !exts.iter().any(|e| name.ends_with(e.as_str())) {
                    continue;
                }
            }
            let Ok(meta) = std::fs::metadata(&file) else { continue };
            if meta.len() > GREP_MAX_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&file) else { continue };
            if bytes[..bytes.len().min(8000)].contains(&0) {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes).into_owned();
            let relative = self.relative(&file);
            if multiline {
                let hits: Vec<regex::Match> = regex.find_iter(&content).collect();
                if hits.is_empty() {
                    continue;
                }
                matched.push((relative.clone(), hits.len(), mtime_ms(&file)));
                if mode == "content" {
                    for hit in hits {
                        let line = content[..hit.start()].matches('\n').count() + 1;
                        entries.push(format!("{relative}:{}{}", if numbers { format!("{line}:") } else { String::new() }, hit.as_str().replace('\r', "")));
                    }
                }
                continue;
            }
            let lines: Vec<&str> = content.split('\n').map(|l| l.trim_end_matches('\r')).collect();
            let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| regex.is_match(l)).map(|(i, _)| i).collect();
            if hits.is_empty() {
                continue;
            }
            matched.push((relative.clone(), hits.len(), mtime_ms(&file)));
            if mode != "content" {
                continue;
            }
            if before == 0 && after == 0 {
                for i in hits {
                    entries.push(format!("{relative}:{}{}", if numbers { format!("{}:", i + 1) } else { String::new() }, lines[i]));
                }
                continue;
            }
            let hit_set: std::collections::HashSet<usize> = hits.iter().copied().collect();
            let mut last_printed: i64 = -2;
            for i in hits {
                let from = i.saturating_sub(before);
                let to = (i + after).min(lines.len() - 1);
                if last_printed >= 0 && from as i64 > last_printed + 1 {
                    entries.push("--".into());
                }
                for line in from.max((last_printed + 1).max(0) as usize)..=to {
                    let separator = if hit_set.contains(&line) { ':' } else { '-' };
                    entries.push(format!("{relative}{separator}{}{}", if numbers { format!("{}{separator}", line + 1) } else { String::new() }, lines[line]));
                }
                last_printed = last_printed.max(to as i64);
            }
        }
        let total: usize = matched.iter().map(|m| m.1).sum();
        let results: Vec<String> = match mode {
            "files_with_matches" => {
                matched.sort_by(|a, b| b.2.cmp(&a.2));
                matched.iter().map(|m| m.0.clone()).collect()
            }
            "count" => matched.iter().map(|m| format!("{}:{}", m.0, m.1)).collect(),
            _ => entries.into_iter().map(|l| if l.chars().count() > READ_MAX_LINE_CHARS { format!("{}...", l.chars().take(READ_MAX_LINE_CHARS).collect::<String>()) } else { l }).collect(),
        };
        if results.is_empty() {
            return ToolResult::ok(if mode == "files_with_matches" { "No files found" } else { "No matches found" });
        }
        let page: Vec<&String> = results.iter().skip(skip).take(head_limit).collect();
        let header = match mode {
            "files_with_matches" => format!("Found {} file{}\n", results.len(), if results.len() == 1 { "" } else { "s" }),
            "count" => format!("Found {total} matches across {} files\n", matched.len()),
            _ => String::new(),
        };
        let more = if skip + head_limit < results.len() { format!("\n(Showing {}-{} of {}. Use offset={} for more, or narrow the search.)", skip + 1, skip + page.len(), results.len(), skip + head_limit) } else { String::new() };
        ToolResult::ok(cap_output(&format!("{header}{}{more}", page.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n")), 30_000))
    }

    pub fn list_directory(&self, dir: &str) -> ToolResult {
        let absolute = match self.resolve(dir) {
            Ok(p) => p,
            Err(e) => return ToolResult::fail(e),
        };
        if !absolute.exists() {
            return ToolResult::fail(format!("Directory does not exist: {dir}"));
        }
        if !absolute.is_dir() {
            return ToolResult::fail(format!("{dir} is a file. Use read_file instead."));
        }
        let mut entries: Vec<(bool, String)> = std::fs::read_dir(&absolute).map(|r| r.flatten().map(|e| (e.path().is_dir(), e.file_name().to_string_lossy().into_owned())).filter(|(_, n)| n != ".git").collect()).unwrap_or_default();
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        let shown: Vec<String> = entries.iter().take(500).map(|(d, n)| if *d { format!("  {n}/") } else { format!("  {n}") }).collect();
        let more = if entries.len() > 500 { format!("\n({} more entries not shown)", entries.len() - 500) } else { String::new() };
        let relative = self.relative(&absolute);
        ToolResult::ok(format!("{relative}/\n{}{more}", if shown.is_empty() { "  (empty)".to_string() } else { shown.join("\n") }))
    }

    // ===== Shell =====

    pub fn approve_critical(&self, command: &str) {
        self.critical_approvals.lock().unwrap_or_else(|e| e.into_inner()).insert(command.to_string());
    }

    async fn run_terminal(&self, p: &Value, cancel: &CancellationToken) -> ToolResult {
        let command = p["command"].as_str().map(str::trim).unwrap_or("");
        if command.is_empty() {
            return ToolResult::fail("command is required.");
        }
        let assessment = assess_command(command);
        if assessment.critical && !self.critical_approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(command) {
            return ToolResult::fail(format!("Command refused for safety, the user has not approved it: {}", assessment.reason.unwrap_or_default()));
        }
        let cwd = match self.resolve(p["cwd"].as_str().map(str::trim).filter(|c| !c.is_empty()).unwrap_or(".")) {
            Ok(c) => c,
            Err(e) => return ToolResult::fail(e),
        };
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let confinement = Confinement::from_settings(&settings, &self.root);
        if let Some(reason) = sandbox::unavailable_reason(confinement.mode) {
            return ToolResult::fail(reason);
        }
        if p["run_in_background"] == json!(true) {
            return match self.options.shells.start(command, &cwd, &self.options.env, &confinement, &self.options.shell_owner) {
                Ok(id) => ToolResult::ok(format!("Command running in background with ID: {id}. Use shell_output to read its output and kill_shell to stop it.")),
                Err(e) => ToolResult::fail(e),
            };
        }
        let timeout_ms = p["timeout_ms"].as_u64().filter(|t| *t > 0).or_else(|| p["timeout_seconds"].as_u64().filter(|t| *t > 0).map(|s| s * 1000)).unwrap_or(default_shell_timeout_ms(&settings));
        let result = run_shell(command, &cwd, &self.options.env, &confinement, timeout_ms, cancel, 400_000, max_shell_timeout_ms(&settings)).await;
        let body = if result.output.trim().is_empty() { "(no output)".to_string() } else { result.output.trim().to_string() };
        let failed = |error: String| ToolResult { success: false, output: body.clone(), error: Some(error), ..Default::default() };
        if result.interrupted {
            return failed(format!("{body}\n[Command interrupted by the user]"));
        }
        if result.timed_out {
            return failed(format!("{body}\n[Command timed out after {}s. For long-running processes use run_in_background.]", timeout_ms / 1000));
        }
        match result.exit_code {
            Some(0) => ToolResult::ok(body),
            code => failed(format!("{body}\n[Exit code: {}]", code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into()))),
        }
    }

    // ===== Skills =====

    fn skill_store(&self) -> super::skills::SkillStore {
        super::skills::SkillStore::new(&self.root, self.options.skills.trusted, self.options.skills.home.as_deref())
    }

    fn agent_store(&self) -> Option<super::skills::AgentStore> {
        self.options.skills.home.clone().map(|home| super::skills::AgentStore::new(home, self.options.skills.store.clone()))
    }

    fn list_skills(&self, query: Option<&str>) -> ToolResult {
        let needle = query.map(|q| q.trim().to_lowercase()).unwrap_or_default();
        let skills: Vec<_> = self.skill_store().list().into_iter().filter(|s| needle.is_empty() || s.name.to_lowercase().contains(&needle) || s.description.to_lowercase().contains(&needle)).collect();
        if skills.is_empty() {
            return ToolResult::ok("No skills found. Add a skill at .github/skills/<name>/SKILL.md, .arzeno/skills/<name>/SKILL.md, or ~/.arzeno/skills/<name>/SKILL.md.");
        }
        ToolResult::ok(format!("Installed skills:\n{}", skills.iter().map(|s| format!("- {}: {}", s.name, s.description)).collect::<Vec<_>>().join("\n")))
    }

    fn load_skill(&self, name: Option<&str>) -> ToolResult {
        let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else { return ToolResult::fail("Skill name is required.") };
        match self.skill_store().load(name) {
            Some((info, instructions)) => ToolResult::ok(format!("Skill activated: {}\nSource: {}\n\n{instructions}", info.name, info.file_path.display())),
            None => ToolResult::fail(format!("Skill not found: {name}. Use list_skills first.")),
        }
    }

    async fn search_skills(&self, query: Option<&str>) -> ToolResult {
        let query = query.map(str::trim).unwrap_or("");
        if query.chars().count() < 2 {
            return ToolResult::fail("Skill search requires at least 2 characters.");
        }
        let Some(store) = self.agent_store() else { return ToolResult::fail("Could not search skills.sh: no home folder for installed skills.") };
        match store.search(query).await {
            Err(error) => ToolResult::fail(format!("Could not search skills.sh: {error}")),
            Ok(skills) if skills.is_empty() => ToolResult::ok(format!("No online skills matched \"{query}\". Try a shorter search with one or two concrete keywords.")),
            Ok(skills) => ToolResult::ok(format!(
                "Online skills matching \"{query}\":\n{}\n\nChoose the most relevant result and call install_skill with its exact skill_id. The extension shows the user an approval card with the skill description; do not ask for a separate confirmation in chat.",
                skills.iter().map(|s| format!("- {}: {} \u{2014} {}", s.id, s.name, s.description)).collect::<Vec<_>>().join("\n")
            )),
        }
    }

    async fn install_skill(&self, skill_id: Option<&str>) -> ToolResult {
        let Some(id) = skill_id.map(str::trim).filter(|i| !i.is_empty()) else { return ToolResult::fail("skill_id is required. Use search_skills first.") };
        let id = if id.starts_with("skills.sh:") {
            id.to_string()
        } else if id.contains('/') {
            format!("skills.sh:{id}")
        } else {
            return ToolResult::fail(format!("Invalid skill_id \"{id}\". Call search_skills and use an id exactly as listed (e.g. skills.sh:owner/repo/skill)."));
        };
        let Some(store) = self.agent_store() else { return ToolResult::fail("Could not install skill: no home folder for installed skills.") };
        match store.install(&id).await {
            Err(error) => ToolResult::fail(format!("Could not install skill: {error}")),
            Ok(skill) => match self.skill_store().load(&skill.file_name) {
                Some((info, instructions)) => ToolResult::ok(format!("Skill installed and activated: {}\nSource: {}\n\n{instructions}", skill.name, info.file_path.display())),
                None => ToolResult::ok(format!("Skill installed: {}\nIt is available locally, but activation failed. Call load_skill with \"{}\".", skill.name, skill.file_name)),
            },
        }
    }

    // ===== The web =====

    async fn web_fetch(&self, p: &Value, cancel: &CancellationToken) -> ToolResult {
        let url = p["url"].as_str().unwrap_or("").trim().to_string();
        match super::web::fetch_page(&url, &self.options.web, cancel).await {
            Err(error) => ToolResult::fail(error),
            Ok(page) => {
                // A page the model asked a question about is kept longer, so the question can be answered from it.
                let cap = if p["prompt"].as_str().map(|s| !s.trim().is_empty()).unwrap_or(false) { 200_000 } else { super::web::WEB_FETCH_MAX_CHARS };
                let asked = reqwest::Url::parse(&url).map(|u| u.to_string()).unwrap_or_else(|_| url.clone());
                let note = if page.final_url != asked { format!("(Redirected to {})\n", page.final_url) } else { String::new() };
                ToolResult::ok(format!("{note}{}", cap_output(&page.text, cap)))
            }
        }
    }

    async fn web_search(&self, p: &Value, cancel: &CancellationToken) -> ToolResult {
        let query = p["query"].as_str().map(str::trim).unwrap_or("");
        if query.is_empty() {
            return ToolResult::fail("query is required.");
        }
        let config = self.settings.lock().unwrap_or_else(|e| e.into_inner())["webSearch"].clone();
        match super::web::search_web(query, &config, &self.options.web, cancel).await {
            Ok(text) => ToolResult::ok(text),
            Err(error) => ToolResult::fail(format!("Search failed: {error}. A SearXNG, Brave or Tavily search can be set in settings.json (webSearch); meanwhile use web_fetch on a page you know.")),
        }
    }

    fn todo_write(&self, todos: &Value) -> ToolResult {
        let Some(list) = todos.as_array() else { return ToolResult::fail("todos must be an array.") };
        let mut normalized = Vec::new();
        for (index, raw) in list.iter().enumerate() {
            let content = raw["content"].as_str().map(str::trim).unwrap_or("");
            let status = raw["status"].as_str().unwrap_or("");
            if content.is_empty() {
                return ToolResult::fail(format!("Todo {} is missing content.", index + 1));
            }
            if !matches!(status, "pending" | "in_progress" | "completed") {
                return ToolResult::fail(format!("Todo {} has invalid status \"{status}\". Use pending, in_progress, or completed.", index + 1));
            }
            normalized.push(json!({ "content": content, "status": status, "activeForm": raw["activeForm"].as_str() }));
        }
        let in_progress = normalized.iter().filter(|t| t["status"] == "in_progress").count();
        self.set_todos(normalized);
        let warning = if in_progress > 1 { "\nNote: keep exactly one task in_progress at a time." } else { "" };
        ToolResult::ok(format!("Todos have been modified successfully. Ensure that you continue to use the todo list to track your progress. Please proceed with the current tasks if applicable.{warning}"))
    }
}

/// The todo list as shown in the chat.
pub fn format_todos(todos: &[Value]) -> String {
    if todos.is_empty() {
        return "(todo list is empty)".into();
    }
    todos
        .iter()
        .map(|t| {
            let mark = match t["status"].as_str() {
                Some("completed") => "[x]",
                Some("in_progress") => "[~]",
                _ => "[ ]",
            };
            let text = if t["status"] == "in_progress" { t["activeForm"].as_str().unwrap_or_else(|| t["content"].as_str().unwrap_or("")) } else { t["content"].as_str().unwrap_or("") };
            format!("{mark} {text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executor(name: &str) -> (Executor, PathBuf) {
        let base = std::env::temp_dir().join(format!("arzeno-exec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(base.join("secret.txt"), "secret").unwrap();
        let options = ExecOptions { env: std::env::vars().collect(), shell_owner: "c1".into(), shells: BackgroundShells::default(), web: Default::default(), skills: Default::default() };
        (Executor::new(root.clone(), options), root)
    }

    fn call(name: &str, parameters: Value) -> ToolCall {
        ToolCall { id: "1".into(), name: name.into(), parameters, invalid_arguments: false, raw_arguments: None }
    }

    async fn run(e: &Executor, name: &str, parameters: Value) -> ToolResult {
        e.execute(&call(name, parameters), &CancellationToken::new()).await
    }

    #[test]
    fn glob_patterns_become_regexes() {
        let m = |p: &str, s: &str| glob_to_regex(p).is_match(s);
        assert!(m("**/*.ts", "a.ts") && m("**/*.ts", "src/deep/a.ts") && !m("**/*.ts", "a.tsx"));
        assert!(m("src/**/*.{ts,tsx}", "src/a/b.tsx") && !m("src/**/*.{ts,tsx}", "lib/a.ts"));
        assert!(m("*.md", "README.md") && !m("*.md", "docs/README.md"));
        assert!(m("a?c", "abc") && !m("a?c", "a/c"));
        assert!(m("src/**", "src/x/y.rs"));
        assert!(!m("a.b", "axb"), "a dot is a dot");
    }

    #[test]
    fn edits_must_match_exactly_once_unless_replace_all() {
        let edit = |o: &str, n: &str, all: bool| json!({ "old_string": o, "new_string": n, "replace_all": all });
        assert_eq!(apply_edits("a b a", &[edit("b", "c", false)]).unwrap().0, "a c a");
        assert!(apply_edits("a b a", &[edit("a", "x", false)]).unwrap_err().contains("Found 2 matches"));
        assert_eq!(apply_edits("a b a", &[edit("a", "x", true)]).unwrap().0, "x b x");
        assert!(apply_edits("a", &[edit("z", "y", false)]).unwrap_err().contains("not found"));
        assert!(apply_edits("a", &[edit("a", "a", false)]).unwrap_err().contains("exactly the same"));
        assert!(apply_edits("a", &[edit("", "a", false)]).unwrap_err().contains("cannot be empty"));
        // A failing second edit writes nothing; a CRLF file stays CRLF.
        assert!(apply_edits("a b", &[edit("a", "x", false), edit("q", "y", false)]).unwrap_err().contains("edit 2 of 2"));
        assert_eq!(apply_edits("a\r\nb\r\n", &[edit("a\nb", "x\ny", false)]).unwrap().0, "x\r\ny\r\n");
    }

    #[tokio::test]
    async fn read_numbers_lines_pages_and_remembers_the_read() {
        let (e, root) = executor("read");
        std::fs::write(root.join("a.txt"), (1..=5).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let all = run(&e, "read_file", json!({ "file_path": "a.txt" })).await;
        assert!(all.success && all.output.starts_with("     1\tline 1") && all.output.ends_with("     5\tline 5"));
        let page = run(&e, "read_file", json!({ "file_path": "a.txt", "offset": 2, "limit": 2 })).await;
        assert!(page.output.contains("     2\tline 2") && page.output.contains("Use offset=4 to continue"), "{}", page.output);
        assert!(run(&e, "read_file", json!({ "file_path": "a.txt", "offset": 9 })).await.output.contains("only 5 lines"));
        let missing = run(&e, "read_file", json!({ "file_path": "nope.txt" })).await;
        assert!(!missing.success && missing.error.unwrap().contains("a.txt"), "the error lists what is there");
        assert!(run(&e, "read_file", json!({ "file_path": "src" })).await.error.unwrap().contains("is a directory"));
        std::fs::write(root.join("e.txt"), "").unwrap();
        assert!(run(&e, "read_file", json!({ "file_path": "e.txt" })).await.output.contains("empty"));
        std::fs::write(root.join("b.bin"), [0u8, 1, 2]).unwrap();
        assert!(run(&e, "read_file", json!({ "file_path": "b.bin" })).await.output.contains("binary file"));
    }

    #[tokio::test]
    async fn nothing_outside_the_project_can_be_touched() {
        let (e, root) = executor("outside");
        let secret = root.parent().unwrap().join("secret.txt");
        for path in ["../secret.txt", "src/../../secret.txt", &secret.to_string_lossy()] {
            let read = run(&e, "read_file", json!({ "file_path": path })).await;
            assert!(!read.success && !read.output.contains("secret"), "{path}: {:?}", read);
            assert!(!run(&e, "write_file", json!({ "file_path": path, "content": "x" })).await.success, "{path}");
        }
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret");
        // An absolute path inside the project is fine.
        std::fs::write(root.join("in.txt"), "ok").unwrap();
        assert!(run(&e, "read_file", json!({ "file_path": root.join("in.txt").to_string_lossy() })).await.success);
        assert!(!run(&e, "run_terminal", json!({ "command": "echo x", "cwd": ".." })).await.success);
    }

    #[tokio::test]
    async fn a_file_must_be_read_first_and_unchanged_since() {
        let (e, root) = executor("fresh");
        let path = root.join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let blind = run(&e, "write_file", json!({ "file_path": "a.txt", "content": "x" })).await;
        assert!(blind.error.unwrap().contains("has not been read yet"));
        assert!(run(&e, "edit_file", json!({ "file_path": "a.txt", "old_string": "one", "new_string": "two" })).await.error.unwrap().contains("not been read"));
        run(&e, "read_file", json!({ "file_path": "a.txt" })).await;
        let edited = run(&e, "edit_file", json!({ "file_path": "a.txt", "old_string": "one", "new_string": "two" })).await;
        assert!(edited.success && edited.output.contains("cat -n"), "{:?}", edited);
        assert_eq!(edited.change.as_ref().unwrap()["newContent"], "two\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        // Changed behind the agent's back.
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&path, "three, longer\n").unwrap();
        let stale = run(&e, "write_file", json!({ "file_path": "a.txt", "content": "x" })).await;
        assert!(stale.error.unwrap().contains("modified since it was last read"));
        run(&e, "read_file", json!({ "file_path": "a.txt" })).await;
        assert!(run(&e, "write_file", json!({ "file_path": "a.txt", "content": "x" })).await.success);
    }

    #[tokio::test]
    async fn write_creates_folders_appends_in_parts_and_protects_critical_paths() {
        let (e, root) = executor("write");
        let created = run(&e, "write_file", json!({ "file_path": "src/new/mod.rs", "content": "part one\n" })).await;
        assert!(created.success && created.output.contains("File created successfully"));
        assert_eq!(created.change.as_ref().unwrap()["created"], true);
        let part = run(&e, "write_file", json!({ "file_path": "src/new/mod.rs", "content": "part two\n", "append": true })).await;
        assert!(part.success && part.output.contains("Appended 2 lines") && part.output.contains("now has"), "{:?}", part.output);
        assert_eq!(std::fs::read_to_string(root.join("src/new/mod.rs")).unwrap(), "part one\npart two\n");
        let again = run(&e, "write_file", json!({ "file_path": "src/new/mod.rs", "content": "part two\n", "append": true })).await;
        assert!(again.output.contains("already ends with this content"), "a retried part is not added twice");
        for path in [".env", ".git/config", "node_modules/x/index.js", "bin/tool.exe", "app.dll", "sub/.env.local"] {
            let refused = run(&e, "write_file", json!({ "file_path": path, "content": "x" })).await;
            assert!(refused.error.unwrap_or_default().contains("protected path"), "{path}");
        }
        assert!(!run(&e, "write_file", json!({ "file_path": "src", "content": "x" })).await.success);
        assert!(run(&e, "write_file", json!({ "file_path": "a.txt", "content": 5 })).await.error.unwrap().contains("must be a string"));
        // An empty old_string on a missing file creates it.
        let made = run(&e, "edit_file", json!({ "file_path": "fresh.txt", "old_string": "", "new_string": "hi" })).await;
        assert!(made.success, "{:?}", made);
    }

    #[tokio::test]
    async fn preview_shows_the_change_without_writing_it() {
        let (e, root) = executor("preview");
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let edit = call("edit_file", json!({ "file_path": "a.txt", "old_string": "one", "new_string": "two" }));
        let preview = e.preview_change(&edit).unwrap();
        assert_eq!((preview["oldContent"].clone(), preview["newContent"].clone(), preview["created"].clone()), (json!("one\n"), json!("two\n"), json!(false)));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\n");
        assert!(e.preview_change(&call("edit_file", json!({ "file_path": "a.txt", "old_string": "zzz", "new_string": "y" }))).is_none(), "a call that would fail has no preview");
        let new = e.preview_change(&call("write_file", json!({ "file_path": "n.txt", "content": "x" }))).unwrap();
        assert_eq!(new["created"], true);
        assert!(e.preview_change(&call("delete_file", json!({ "file_path": "a.txt" }))).is_some());
    }

    #[tokio::test]
    async fn glob_finds_files_newest_first_and_skips_dependency_folders() {
        let (e, root) = executor("glob");
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("src/old.rs"), "x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(root.join("src/new.rs"), "x").unwrap();
        std::fs::write(root.join("node_modules/pkg/dep.rs"), "x").unwrap();
        std::fs::write(root.join("README.md"), "x").unwrap();
        let found = run(&e, "glob", json!({ "pattern": "**/*.rs" })).await;
        assert_eq!(found.output, "src/new.rs\nsrc/old.rs");
        assert_eq!(run(&e, "glob", json!({ "pattern": "*.md" })).await.output, "README.md");
        assert_eq!(run(&e, "glob", json!({ "pattern": "**/*.zip" })).await.output, "No files found");
        assert!(run(&e, "glob", json!({ "pattern": "node_modules/**/*.rs" })).await.output.contains("dep.rs"), "named folders are searched");
        assert!(run(&e, "glob", json!({ "pattern": "!x" })).await.error.unwrap().contains("Negated"));
        assert!(run(&e, "glob", json!({ "pattern": "*.rs", "path": "src" })).await.output.contains("src/new.rs"));
        assert!(!run(&e, "glob", json!({ "pattern": "*.rs", "path": "nope" })).await.success);
    }

    #[tokio::test]
    async fn grep_modes_context_filters_and_paging() {
        let (e, root) = executor("grep");
        std::fs::write(root.join("src/a.rs"), "fn main() {\n    let x = 1;\n    todo!();\n}\n").unwrap();
        std::fs::write(root.join("src/b.py"), "# TODO later\nprint('x')\n").unwrap();
        let files = run(&e, "grep", json!({ "pattern": "todo", "case_insensitive": true })).await;
        assert!(files.output.starts_with("Found 2 files") && files.output.contains("src/a.rs") && files.output.contains("src/b.py"));
        let content = run(&e, "grep", json!({ "pattern": "let x", "output_mode": "content" })).await;
        assert_eq!(content.output, "src/a.rs:2:    let x = 1;");
        let around = run(&e, "grep", json!({ "pattern": "let x", "output_mode": "content", "context": 1 })).await;
        assert_eq!(around.output, "src/a.rs-1-fn main() {\nsrc/a.rs:2:    let x = 1;\nsrc/a.rs-3-    todo!();");
        let count = run(&e, "grep", json!({ "pattern": "TODO|todo", "output_mode": "count" })).await;
        assert!(count.output.starts_with("Found 2 matches across 2 files"));
        assert_eq!(run(&e, "grep", json!({ "pattern": "todo", "case_insensitive": true, "type": "py" })).await.output, "Found 1 file\nsrc/b.py");
        assert_eq!(run(&e, "grep", json!({ "pattern": "todo", "case_insensitive": true, "glob": "*.rs" })).await.output, "Found 1 file\nsrc/a.rs");
        assert_eq!(run(&e, "grep", json!({ "pattern": "nothing-here" })).await.output, "No files found");
        assert_eq!(run(&e, "grep", json!({ "pattern": "nothing-here", "output_mode": "content" })).await.output, "No matches found");
        assert!(run(&e, "grep", json!({ "pattern": "(" })).await.error.unwrap().contains("Invalid regular expression"));
        let paged = run(&e, "grep", json!({ "pattern": ".", "output_mode": "content", "head_limit": 2 })).await;
        assert!(paged.output.contains("Showing 1-2 of") && paged.output.contains("offset=2"), "{}", paged.output);
        let multi = run(&e, "grep", json!({ "pattern": "main\\(\\) \\{.*todo", "output_mode": "content", "multiline": true })).await;
        assert!(multi.output.starts_with("src/a.rs:1:"), "{}", multi.output);
    }

    #[tokio::test]
    async fn list_directory_puts_folders_first() {
        let (e, root) = executor("list");
        std::fs::write(root.join("b.txt"), "x").unwrap();
        std::fs::write(root.join("A.txt"), "x").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        assert_eq!(run(&e, "list_directory", json!({})).await.output, "/\n  src/\n  A.txt\n  b.txt");
        assert!(run(&e, "list_directory", json!({ "path": "A.txt" })).await.error.unwrap().contains("is a file"));
        assert_eq!(run(&e, "list_directory", json!({ "path": "src" })).await.output, "src/\n  (empty)");
    }

    #[tokio::test]
    async fn the_sandbox_setting_never_runs_a_command_unconfined() {
        let (e, _) = executor("sandbox");
        e.set_settings(json!({ "sandbox": "workspace-write" }));
        let reason = sandbox::unavailable_reason(SandboxMode::WorkspaceWrite);
        for background in [false, true] {
            // With bubblewrap the command runs confined; without it, it is refused.
            if let Some(reason) = &reason {
                let result = run(&e, "run_terminal", json!({ "command": "echo hi", "run_in_background": background })).await;
                assert!(!result.success);
                assert_eq!(result.error.as_ref(), Some(reason));
            }
        }
        e.set_settings(json!({ "sandbox": "off" }));
        assert!(run(&e, "run_terminal", json!({ "command": "echo hi" })).await.success);
    }

    #[tokio::test]
    async fn secrets_are_hidden_from_commands_when_asked() {
        let (mut e, _) = executor("scrub");
        e.options.env.push(("ARZENO_TEST_API_KEY".into(), "visible-value".into()));
        let command = if cfg!(windows) { "echo \"[$env:ARZENO_TEST_API_KEY]\"" } else { "echo \"[$ARZENO_TEST_API_KEY]\"" };
        assert!(run(&e, "run_terminal", json!({ "command": command })).await.output.contains("[visible-value]"));
        e.set_settings(json!({ "scrubShellEnvironment": true }));
        assert!(run(&e, "run_terminal", json!({ "command": command })).await.output.contains("[]"));
    }

    #[tokio::test]
    async fn shell_runs_in_the_project_and_reports_failures() {
        let (e, root) = executor("shell");
        std::fs::write(root.join("marker.txt"), "x").unwrap();
        let listing = if cfg!(windows) { "Get-ChildItem -Name" } else { "ls" };
        let ok = run(&e, "run_terminal", json!({ "command": listing, "description": "list" })).await;
        assert!(ok.success && ok.output.contains("marker.txt"), "{:?}", ok);
        let failed = run(&e, "run_terminal", json!({ "command": "exit 4" })).await;
        assert!(!failed.success && failed.error.unwrap().contains("[Exit code: 4]"));
        // Critical (by its words only): runs once per approval, never without one.
        let critical = json!({ "command": "echo sudo" });
        assert!(run(&e, "run_terminal", critical.clone()).await.error.unwrap().contains("refused for safety"));
        e.approve_critical("echo sudo");
        assert!(run(&e, "run_terminal", critical.clone()).await.success);
        assert!(!run(&e, "run_terminal", critical).await.success);
        assert!(run(&e, "run_terminal", json!({})).await.error.unwrap().contains("command is required"));
        let silent = run(&e, "run_terminal", json!({ "command": if cfg!(windows) { "$null" } else { "true" } })).await;
        assert_eq!(silent.output, "(no output)");
    }

    #[tokio::test]
    async fn todo_list_is_validated_and_formatted() {
        let (e, _) = executor("todo");
        assert!(run(&e, "todo_write", json!({ "todos": "x" })).await.error.unwrap().contains("must be an array"));
        assert!(run(&e, "todo_write", json!({ "todos": [{ "content": " ", "status": "pending" }] })).await.error.unwrap().contains("missing content"));
        assert!(run(&e, "todo_write", json!({ "todos": [{ "content": "a", "status": "done" }] })).await.error.unwrap().contains("invalid status"));
        let done = run(&e, "todo_write", json!({ "todos": [{ "content": "Run tests", "activeForm": "Running tests", "status": "in_progress" }, { "content": "Ship", "status": "pending" }, { "content": "Plan", "status": "completed" }] })).await;
        assert!(done.success && !done.output.contains("exactly one"));
        assert_eq!(format_todos(&e.todos()), "[~] Running tests\n[ ] Ship\n[x] Plan");
        assert_eq!(format_todos(&[]), "(todo list is empty)");
        let two = run(&e, "todo_write", json!({ "todos": [{ "content": "a", "status": "in_progress" }, { "content": "b", "status": "in_progress" }] })).await;
        assert!(two.output.contains("keep exactly one task in_progress"));
    }

    #[tokio::test]
    async fn files_that_are_not_utf8_are_never_rewritten() {
        let (e, root) = executor("encoding");
        // "țară, bună" in Windows-1250.
        let original = b"\xfear\xe3, bun\xe3\nend\n";
        std::fs::write(root.join("old.txt"), original).unwrap();
        assert!(run(&e, "read_file", json!({ "file_path": "old.txt" })).await.success);
        for (tool, parameters) in [
            ("write_file", json!({ "file_path": "old.txt", "content": "more", "append": true })),
            ("write_file", json!({ "file_path": "old.txt", "content": "new" })),
            ("edit_file", json!({ "file_path": "old.txt", "old_string": "end", "new_string": "END" })),
        ] {
            assert!(run(&e, tool, parameters).await.error.unwrap().contains("not UTF-8"), "{tool}");
            assert_eq!(std::fs::read(root.join("old.txt")).unwrap(), original);
        }
        let gone = run(&e, "delete_file", json!({ "file_path": "old.txt" })).await;
        assert!(gone.success && gone.change.is_none() && gone.output.contains("cannot be undone"));
    }

    #[tokio::test]
    async fn delete_removes_one_file_and_returns_what_it_held() {
        let (e, root) = executor("delete");
        std::fs::write(root.join("a.txt"), "bye").unwrap();
        let gone = run(&e, "delete_file", json!({ "file_path": "a.txt" })).await;
        assert!(gone.success && !root.join("a.txt").exists());
        assert_eq!(gone.change.unwrap()["oldContent"], "bye");
        assert!(!run(&e, "delete_file", json!({ "file_path": "src" })).await.success);
        assert!(!run(&e, "delete_file", json!({ "file_path": ".git/HEAD" })).await.success);
        assert!(run(&e, "frobnicate", json!({})).await.error.unwrap().contains("Unknown tool"));
    }
}
