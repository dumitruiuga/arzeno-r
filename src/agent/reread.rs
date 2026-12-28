//! Port of `agent/arzeno/RereadGuard.ts`: notices a model that keeps re-reading files it already read in this request.
//! Only a read of lines already read since the file's last edit counts, so a big file read in sections is not a loop.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::provider::ToolCall;

const MAX_REPEATED_READS: u32 = 8;

#[derive(Default)]
pub struct RereadGuard {
    /// Line ranges of each file read since its last edit.
    reads: HashMap<String, Vec<(u64, u64)>>,
    repeated: u32,
    /// Set once the re-reads pass the limit: the reason to give for ending the run with an answer.
    pub forced_answer: String,
}

impl RereadGuard {
    /// Start of a request.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn track(&mut self, call: &ToolCall, success: bool, resolve: impl Fn(&str) -> Result<PathBuf, String>) {
        let p = &call.parameters;
        let Some(file_path) = p["file_path"].as_str().or_else(|| p["path"].as_str()).filter(|_| success) else { return };
        let Ok(path) = resolve(file_path) else { return };
        let key = path.to_string_lossy().to_lowercase();
        // Models also send numbers as text.
        let number = |name: &str| p[name].as_u64().or_else(|| p[name].as_str().and_then(|s| s.parse().ok())).filter(|n| *n > 0);
        match call.name.as_str() {
            "read_file" => {
                let start = number("offset").unwrap_or(1);
                let end = start.saturating_add(number("limit").unwrap_or(2000) - 1);
                let earlier = self.reads.entry(key).or_default();
                if earlier.iter().any(|(from, to)| start <= *to && end >= *from) {
                    self.repeated += 1;
                }
                earlier.push((start, end));
                if self.repeated > MAX_REPEATED_READS {
                    self.forced_answer = "You keep re-reading files you already read in this request.".into();
                }
            }
            "edit_file" | "write_file" | "multi_replace_string_in_file" | "delete_file" => {
                self.reads.remove(&key);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn call(name: &str, parameters: Value) -> ToolCall {
        ToolCall { id: "c".into(), name: name.into(), parameters, invalid_arguments: false, raw_arguments: None }
    }

    #[test]
    fn only_reading_the_same_lines_again_counts() {
        let resolve = |p: &str| Ok(PathBuf::from(p));
        let mut guard = RereadGuard::default();
        for part in 0..20 {
            guard.track(&call("read_file", json!({ "file_path": "big", "offset": part * 100 + 1, "limit": 100 })), true, resolve);
        }
        assert!(guard.forced_answer.is_empty(), "sections are not a loop");
        for _ in 0..20 {
            guard.track(&call("read_file", json!({ "file_path": "a" })), true, resolve);
            guard.track(&call("write_file", json!({ "file_path": "A" })), true, resolve);
        }
        assert!(guard.forced_answer.is_empty(), "an edit in between makes the read new");
        for _ in 0..9 {
            guard.track(&call("read_file", json!({ "file_path": "a" })), true, resolve);
        }
        assert!(guard.forced_answer.is_empty());
        guard.track(&call("read_file", json!({ "file_path": "a" })), true, resolve);
        assert!(guard.forced_answer.contains("re-reading"));
        guard.reset();
        assert!(guard.forced_answer.is_empty());
    }
}
