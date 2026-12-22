//! Pure functions for processing tool output before it enters the conversation: terminal noise removal, spilling
//! large results to files, and deferring results that do not fit the context window.

use std::collections::HashSet;

/// Tools that page their own output (read_file) or whose output is the file itself: never spilled.
const NEVER_SPILLED: [&str; 4] = ["read_file", "todo_write", "ask_user", "exit_plan_mode"];

/// The head and tail a spilled result keeps in the conversation, and the middle it points to in its file.
const SPILL_HEAD_CHARS: usize = 12_000;
const SPILL_TAIL_CHARS: usize = 6_000;

/// Cleans terminal output before it enters the conversation: removes ANSI colour codes, keeps only the final state of
/// lines redrawn with a carriage return (progress bars), strips trailing spaces, collapses runs of blank lines and
/// runs of identical lines. Nothing but noise is removed, and it runs before the result is added to the history, so
/// messages already sent never change and a local server's prefix cache stays valid.
pub fn compact_tool_output_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            // A CSI sequence: ends at a final byte (@-~).
            Some('[') => {
                chars.next();
                while let Some(next) = chars.peek().copied() {
                    chars.next();
                    if ('@'..='~').contains(&next) || next == '~' {
                        break;
                    }
                }
            }
            // An OSC sequence: ends at BEL or ST.
            Some(']') => {
                chars.next();
                while let Some(next) = chars.peek().copied() {
                    chars.next();
                    if next == '\u{07}' || next == '\x1b' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    let mut lines: Vec<String> = out
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| {
            let redrawn: Vec<&str> = line.split('\r').filter(|s| !s.is_empty()).collect();
            let last = redrawn.last().copied().unwrap_or("");
            last.trim_end_matches([' ', '\t']).to_string()
        })
        .collect();
    let mut cleaned: Vec<String> = Vec::new();
    let mut blank = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].is_empty() {
            blank += 1;
            if blank <= 1 {
                cleaned.push(String::new());
            }
            i += 1;
            continue;
        }
        blank = 0;
        let mut j = i + 1;
        while j < lines.len() && lines[j] == lines[i] {
            j += 1;
        }
        let count = j - i;
        if count >= 3 {
            cleaned.push(lines[i].clone());
            cleaned.push(format!("[previous line repeated {} more times]", count - 1));
        } else {
            for k in i..j {
                cleaned.push(lines[k].clone());
            }
        }
        i = j;
    }
    cleaned.join("\n")
}

/// A tool result longer than the threshold is saved in full under the agent's temp folder, and the model gets its
/// start and end plus the file's path: it can read exactly the part it needs with read_file (offset/limit) or grep
/// instead of losing the middle, and the conversation does not carry tens of thousands of characters it may never need.
pub fn spill_large_output(tool: &str, text: &str, threshold: i64, temp_root: Option<&std::path::Path>) -> (String, Option<String>) {
    let chars = text.chars().count();
    if threshold <= 0 || chars as i64 <= threshold || NEVER_SPILLED.contains(&tool) {
        return (text.to_string(), None);
    }
    let safe_tool = tool.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-', "_").chars().take(40).collect::<String>();
    let safe_tool = if safe_tool.is_empty() { "tool".to_string() } else { safe_tool };
    let file = temp_root.map(|root| root.join("spill").join(format!("{}-{safe_tool}-{}.txt", crate::server::auth::now_ms(), crate::server::auth::random_token(3))));
    let saved = match &file {
        Some(path) => std::fs::create_dir_all(path.parent().unwrap_or(&std::env::temp_dir())).and_then(|_| std::fs::write(path, text)).is_ok(),
        None => false,
    };
    if !saved {
        // No place to save it: fall back to cutting the middle, as before.
        let all = text.chars().collect::<Vec<_>>();
        let head: String = all.iter().take(SPILL_HEAD_CHARS).collect();
        let tail: String = all[all.len().saturating_sub(SPILL_TAIL_CHARS)..].iter().collect();
        return (format!("{head}\n\n... [{} characters cut] ...\n\n{tail}", chars.saturating_sub(SPILL_HEAD_CHARS + SPILL_TAIL_CHARS)), None);
    }
    let path = file.unwrap();
    let lines = text.lines().count();
    let head: String = text.chars().take(SPILL_HEAD_CHARS).collect();
    let tail: String = text.chars().collect::<Vec<_>>()[chars.saturating_sub(SPILL_TAIL_CHARS)..].iter().collect();
    (format!(
        "{head}\n\n... [{} characters in the middle not shown] ...\n\n{tail}\n\n[Output too long: {chars} characters, {lines} lines. The full output is saved in {}. Read the part you need with read_file (file_path, offset, limit) or search it with grep; do not run the command again just to see more.]",
        chars.saturating_sub(SPILL_HEAD_CHARS + SPILL_TAIL_CHARS),
        path.display()
    ), Some(path.to_string_lossy().into_owned()))
}

/// Which results of this round do not fit what is left of the context window. Ten parallel file reads would
/// otherwise add more than the window holds, forcing a compaction, after which the same files are read again.
/// Results are never cut: the first ones are kept whole, and the rest are deferred (the model asks again).
pub fn deferred_result_ids(contents: &[(String, String)], read_only: &HashSet<String>, round_cap_tokens: Option<u64>) -> HashSet<String> {
    let mut deferred = HashSet::new();
    let Some(round_cap_tokens) = round_cap_tokens else { return deferred };
    let mut remaining = round_cap_tokens * 4;
    let mut kept = 0usize;
    for (id, text) in contents {
        if kept > 0 && text.chars().count() as u64 > remaining && read_only.contains(id) {
            deferred.insert(id.clone());
            continue;
        }
        remaining = remaining.saturating_sub(text.chars().count() as u64);
        kept += 1;
    }
    deferred
}

/// The temp folder the agent's processes write in (its scratchpad): TMPDIR when set, else the system temp.
pub fn agent_temp_root() -> Option<std::path::PathBuf> {
    std::env::var_os("TMPDIR").map(std::path::PathBuf::from).or_else(|| std::env::temp_dir().into())
}