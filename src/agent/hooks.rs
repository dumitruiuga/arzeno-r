//! Port of `agent/arzeno/HookRunner.ts`: commands the user runs around the agent (`hooks` in settings).
//!
//! The event is sent to the command as JSON on stdin. Exit code 2 blocks (PreToolUse: the tool call is refused with the
//! command's stderr; UserPromptSubmit: the request stops; Stop: the agent continues with that text); any other non-zero
//! code only shows a warning.

use std::path::Path;
use std::time::Duration;

use regex::RegexBuilder;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

const DEFAULT_TIMEOUT_S: u64 = 30;
const KEEP_CHARS: usize = 20_000;

#[derive(Debug, Default, PartialEq)]
pub struct HookOutcome {
    /// Set when a hook exited with code 2: the action must not go ahead, and this is why (the hook's stderr).
    pub blocked: Option<String>,
    /// What the hooks printed on stdout (exit code 0): extra context for the model after PostToolUse.
    pub output: String,
    /// Hooks that failed in another way (non-zero exit other than 2, timeout): shown, never blocking.
    pub warnings: Vec<String>,
}

/// The hooks of an event whose matcher (a regular expression on the tool name, matched whole) fits.
pub fn hooks_for(config: &Value, event: &str, tool: Option<&str>) -> Vec<Value> {
    config[event]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["command"].as_str().map(|c| !c.trim().is_empty()).unwrap_or(false))
        .filter(|entry| match (entry["matcher"].as_str().filter(|m| !m.is_empty()), tool) {
            (Some(matcher), Some(tool)) => RegexBuilder::new(&format!("^(?:{matcher})$")).case_insensitive(true).build().map(|r| r.is_match(tool)).unwrap_or(false),
            _ => true,
        })
        .cloned()
        .collect()
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

fn clip(mut text: String) -> String {
    if text.len() > KEEP_CHARS {
        let mut end = KEEP_CHARS;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

async fn run_one(entry: &Value, payload: &Value, cwd: &Path, env: &[(String, String)]) -> Ran {
    let command = entry["command"].as_str().unwrap_or("");
    // PowerShell's -Command turns every exit code but 0 into 1; hooks signal by exit code, so pass it through.
    let command = if cfg!(windows) { format!("{command}; if ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}") } else { command.to_string() };
    let mut variables = env.to_vec();
    variables.push(("ARZENO_PROJECT_DIR".into(), cwd.to_string_lossy().into_owned()));
    let mut child = match super::shell::build_command(&command, cwd, &variables).stdin(std::process::Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(error) => return Ran { code: None, stdout: String::new(), stderr: error.to_string(), timed_out: false },
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A hook that does not read its input closes the pipe: that is not an error.
        let _ = stdin.write_all(payload.to_string().as_bytes()).await;
        drop(stdin);
    }
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let read = |stream: Option<tokio::process::ChildStdout>| async move {
        use tokio::io::AsyncReadExt;
        let mut text = Vec::new();
        if let Some(mut s) = stream {
            let _ = s.read_to_end(&mut text).await;
        }
        clip(String::from_utf8_lossy(&text).into_owned())
    };
    let read_err = |stream: Option<tokio::process::ChildStderr>| async move {
        use tokio::io::AsyncReadExt;
        let mut text = Vec::new();
        if let Some(mut s) = stream {
            let _ = s.read_to_end(&mut text).await;
        }
        clip(String::from_utf8_lossy(&text).into_owned())
    };
    let limit = Duration::from_secs(entry["timeout"].as_u64().unwrap_or(DEFAULT_TIMEOUT_S).max(1));
    let pid = child.id();
    let work = async {
        let (stdout, stderr, status) = tokio::join!(read(out), read_err(err), child.wait());
        (stdout, stderr, status.ok().and_then(|s| s.code()))
    };
    match tokio::time::timeout(limit, work).await {
        Ok((stdout, stderr, code)) => Ran { code, stdout, stderr, timed_out: false },
        Err(_) => {
            if let Some(pid) = pid {
                super::shell::kill_tree(pid);
            }
            Ran { code: None, stdout: String::new(), stderr: String::new(), timed_out: true }
        }
    }
}

/// Runs every hook of an event in order; the first one that blocks ends the run.
pub async fn run_hooks(config: &Value, event: &str, payload: Value, cwd: &Path, env: &[(String, String)], tool: Option<&str>) -> HookOutcome {
    let mut outcome = HookOutcome::default();
    let mut full = json!({ "hook_event_name": event, "cwd": cwd.to_string_lossy() });
    if let (Some(base), Some(extra)) = (full.as_object_mut(), payload.as_object()) {
        base.extend(extra.clone());
    }
    for entry in hooks_for(config, event, tool) {
        let command = entry["command"].as_str().unwrap_or("").to_string();
        let ran = run_one(&entry, &full, cwd, env).await;
        if ran.timed_out {
            outcome.warnings.push(format!("Hook \"{command}\" timed out."));
            continue;
        }
        if ran.code == Some(2) {
            let reason = if !ran.stderr.trim().is_empty() { ran.stderr.trim().to_string() } else if !ran.stdout.trim().is_empty() { ran.stdout.trim().to_string() } else { format!("Blocked by the hook \"{command}\".") };
            outcome.blocked = Some(reason);
            return outcome;
        }
        if ran.code != Some(0) {
            let detail: String = (if ran.stderr.is_empty() { &ran.stdout } else { &ran.stderr }).trim().chars().take(300).collect();
            outcome.warnings.push(format!("Hook \"{command}\" failed (exit {}): {detail}", ran.code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into())));
            continue;
        }
        if !ran.stdout.trim().is_empty() {
            if !outcome.output.is_empty() {
                outcome.output.push('\n');
            }
            outcome.output.push_str(ran.stdout.trim());
        }
    }
    outcome
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A hook script written in Node (the same command line works in PowerShell and in bash). Skipped without Node.
    pub(crate) fn script(dir: &Path, name: &str, body: &str) -> Option<String> {
        if std::process::Command::new("node").arg("-v").output().is_err() {
            return None;
        }
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{name}.js"));
        std::fs::write(&path, format!("let input='';process.stdin.on('data',c=>input+=c).on('end',()=>{{const event=JSON.parse(input||'{{}}');{body}}});")).unwrap();
        Some(format!("node \"{}\"", path.display()))
    }

    pub(crate) fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("arzeno-hooks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn env() -> Vec<(String, String)> {
        std::env::vars().collect()
    }

    #[test]
    fn matchers_are_whole_case_insensitive_expressions_on_the_tool_name() {
        let config = json!({ "PreToolUse": [
            { "command": "a" }, { "matcher": "write_file|edit_file", "command": "b" }, { "matcher": "run_", "command": "c" },
            { "matcher": "(", "command": "broken" }, { "matcher": "READ_FILE", "command": "d" }, { "command": "  " }, { "matcher": "x" },
        ] });
        let names = |tool: &str| hooks_for(&config, "PreToolUse", Some(tool)).iter().map(|h| h["command"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names("write_file"), ["a", "b"]);
        assert_eq!(names("run_terminal"), ["a"], "a matcher fits the whole name, not a part of it");
        assert_eq!(names("read_file"), ["a", "d"]);
        assert_eq!(hooks_for(&config, "PreToolUse", None).len(), 5, "without a tool every hook with a command applies");
        assert!(hooks_for(&config, "Stop", None).is_empty() && hooks_for(&Value::Null, "Stop", None).is_empty());
    }

    #[tokio::test]
    async fn a_hook_gets_the_event_on_stdin_and_can_add_context_block_or_just_warn() {
        let d = dir("run");
        let Some(print) = script(&d, "print", "console.log(event.hook_event_name + ':' + event.tool_name + ':' + event.tool_input.file_path + ':' + process.env.ARZENO_PROJECT_DIR.length);") else { return };
        let block = script(&d, "block", "console.error('no writes to secrets'); process.exit(2);").unwrap();
        let warn = script(&d, "warn", "console.error('lint failed'); process.exit(1);").unwrap();
        let quiet = script(&d, "quiet", "process.exit(0);").unwrap();
        let hang = script(&d, "hang", "setTimeout(()=>{}, 60000);").unwrap();
        let ignore_input = "node -e \"process.exit(0)\"".to_string();
        let payload = json!({ "tool_name": "write_file", "tool_input": { "file_path": "a.txt" } });
        let cwd = std::env::temp_dir();

        let config = json!({ "PostToolUse": [{ "command": print }, { "command": quiet }, { "command": print }] });
        let out = run_hooks(&config, "PostToolUse", payload.clone(), &cwd, &env(), Some("write_file")).await;
        let line = format!("PostToolUse:write_file:a.txt:{}", cwd.to_string_lossy().len());
        assert_eq!((out.blocked, out.output.as_str(), out.warnings.len()), (None, format!("{line}\n{line}").as_str(), 0), "stdout of every hook is gathered, in order");

        let config = json!({ "PreToolUse": [{ "command": warn }, { "command": block }, { "command": print }] });
        let out = run_hooks(&config, "PreToolUse", payload.clone(), &cwd, &env(), Some("write_file")).await;
        assert_eq!(out.blocked.as_deref(), Some("no writes to secrets"), "exit code 2 blocks, with the hook's stderr as the reason");
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].starts_with("Hook \"") && out.warnings[0].contains("failed (exit 1): lint failed"), "{:?}", out.warnings);
        assert_eq!(out.output, "", "the hook after a blocking one never runs");

        let config = json!({ "Stop": [{ "command": ignore_input }, { "command": hang, "timeout": 1 }] });
        let started = std::time::Instant::now();
        let out = run_hooks(&config, "Stop", json!({}), &cwd, &env(), None).await;
        assert!(started.elapsed() < Duration::from_secs(20) && out.blocked.is_none());
        assert!(out.warnings[0].contains("timed out"), "{:?}", out.warnings);

        let bare = json!({ "Stop": [{ "command": script(&d, "silentblock", "process.exit(2);").unwrap() }] });
        assert!(run_hooks(&bare, "Stop", json!({}), &cwd, &env(), None).await.blocked.unwrap().starts_with("Blocked by the hook"));
        let missing = json!({ "Stop": [{ "command": "definitely-not-a-program-xyz" }] });
        let out = run_hooks(&missing, "Stop", json!({}), &cwd, &env(), None).await;
        assert!(out.blocked.is_none() && out.warnings.len() == 1, "a missing program is a warning, not a block: {out:?}");
    }
}
