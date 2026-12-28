//! Port of `agent/arzeno/DirectoryInstructions.ts`: AGENTS.md files of subfolders, given to the model with the first tool
//! result that touches their folder. The system prompt holds only the root one, and adding to it later would throw away
//! the model's prompt cache.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_CHARS: usize = 8000;

#[derive(Default)]
pub struct DirectoryInstructions {
    shown: Mutex<HashSet<PathBuf>>,
}

impl DirectoryInstructions {
    /// Forget what was shown: after a compaction the earlier tool results are gone.
    pub fn reset(&self) {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The instructions not yet shown that apply to a file inside the project, outermost first.
    pub fn for_file(&self, root: &Path, absolute: &Path) -> String {
        let Some(relative) = absolute.parent().and_then(|parent| parent.strip_prefix(root).ok()) else { return String::new() };
        let Ok(real_root) = root.canonicalize() else { return String::new() };
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let mut parts = Vec::new();
        let mut folder = root.to_path_buf();
        let mut name = Vec::new();
        for segment in relative.components() {
            folder.push(segment);
            name.push(segment.as_os_str().to_string_lossy().into_owned());
            let file = folder.join("AGENTS.md");
            if shown.contains(&file) || file == absolute {
                continue;
            }
            // A link that leaves the project would put an outside file in the conversation.
            let Ok(real) = file.canonicalize() else { continue };
            if !real.starts_with(&real_root) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&real) else { continue };
            shown.insert(file);
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim_start_matches('\u{feff}').trim();
            if !text.is_empty() {
                parts.push(format!("Instructions for files under {}/ (its AGENTS.md):\n{}", name.join("/"), text.chars().take(MAX_CHARS).collect::<String>()));
            }
        }
        if parts.is_empty() { String::new() } else { format!("\n\n<system-reminder>\n{}\n</system-reminder>", parts.join("\n\n")) }
    }
}
