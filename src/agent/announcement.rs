//! Port of `isAnnouncementOnly` from `agent/arzeno/AgentText.ts`.

use std::sync::OnceLock;

use regex::Regex;

/// True when a short reply ends by announcing an action ("Let me check...", "I'll run...", "Voi explora...",
/// "O să verific...") rather than answering. Questions and long or structured answers are never matched.
pub fn is_announcement_only(content: &str) -> bool {
    static ENGLISH: OnceLock<Regex> = OnceLock::new();
    static ROMANIAN: OnceLock<Regex> = OnceLock::new();
    let text = content.trim();
    if text.is_empty() || text.chars().count() > 600 || text.ends_with('?') || text.lines().filter(|line| !line.trim().is_empty()).count() > 6 {
        return false;
    }
    // The last sentence: what follows the last ".", "!" or ":" that has a space after it.
    let mut last = text;
    let mut ends = false;
    for (at, c) in text.char_indices() {
        if ends && c.is_whitespace() && !text[at..].trim().is_empty() {
            last = text[at..].trim();
        }
        ends = matches!(c, '.' | '!' | ':');
    }
    let english = ENGLISH.get_or_init(|| Regex::new(r"(?i)\b(?:I(?:'ll| will| am going to|'m going to| need to (?:check|look|read|explore|search|find|run|inspect|open))|let me|let's|next,? I|now I|first,? I)\b").unwrap());
    let romanian = ROMANIAN.get_or_init(|| Regex::new(r"(?i)(?:^|[\s,])(?:voi|o să|am să|urmează să|hai să|să (?:verific|caut|citesc|explorez|analizez|rulez|văd|deschid)|acum (?:voi|o să|verific|caut|citesc|explorez|analizez|rulez)|mai întâi|încep (?:cu|prin))\s").unwrap());
    english.is_match(last) || romanian.is_match(&format!(" {last} "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_announced_step_is_told_from_an_answer() {
        for text in ["Let me check the config.", "I'll run the tests now.", "Am găsit fișierul. Voi explora structura:", "O să verific."] {
            assert!(is_announcement_only(text), "{text}");
        }
        for text in ["", "The tests pass.", "Should I run them? Let me know?", "Let me explain. The bug was a typo.", "Gata, am terminat."] {
            assert!(!is_announcement_only(text), "{text}");
        }
        assert!(!is_announcement_only(&format!("{} Let me check.", "x".repeat(600))));
    }
}
