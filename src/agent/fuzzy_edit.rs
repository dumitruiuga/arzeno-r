//! Port of `agent/arzeno/FuzzyEdit.ts`: where an old_string that does not match exactly was meant to apply. Models often
//! lose indentation, trailing spaces or typographic characters, or copy read_file's line-number prefixes. A match is
//! used only when exactly one place in the file qualifies, so a tolerant match can never pick between two candidates.

use std::collections::HashSet;

/// Byte offsets into the file, what goes there, and how the match was found.
pub struct FuzzyMatch {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    pub note: String,
}

fn straighten(line: &str) -> String {
    line.chars()
        .map(|c| match c {
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' => ' ',
            other => other,
        })
        .collect()
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

type Strategy = (&'static str, fn(&str) -> String);

const STRATEGIES: [Strategy; 3] = [
    ("ignoring trailing spaces", |line| line.trim_end().to_string()),
    ("ignoring indentation", |line| line.trim().to_string()),
    ("ignoring indentation and typographic characters", |line| straighten(line).trim().to_string()),
];

/// The line without its `cat -n` prefix, when it has one.
fn without_prefix(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(' ');
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    rest[digits..].strip_prefix(['\t', '\u{2192}'])
}

/// Removes the `cat -n` prefixes when every non-empty line has one.
fn strip_line_numbers(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut filled = lines.iter().filter(|l| !l.trim().is_empty()).peekable();
    filled.peek()?;
    if !filled.all(|l| without_prefix(l).is_some()) {
        return None;
    }
    Some(lines.iter().map(|l| without_prefix(l).unwrap_or(l)).collect::<Vec<_>>().join("\n"))
}

/// The new text moved to the file's indentation. None when the old lines are not all shifted by the same amount: then
/// the structure differs, and guessing the indentation could change what the code means.
fn reindent(old: &[&str], file: &[&str], new: &[&str]) -> Option<Vec<String>> {
    let first = old.iter().position(|l| !l.trim().is_empty())?;
    let (from, to) = (indent_of(old[first]), indent_of(file[first]));
    let shift = |line: &str| line.strip_prefix(from).map(|rest| format!("{to}{rest}"));
    for (line, in_file) in old.iter().zip(file) {
        if line.trim().is_empty() {
            continue;
        }
        if indent_of(&shift(line)?) != indent_of(in_file) {
            return None;
        }
    }
    Some(new.iter().map(|line| if line.trim().is_empty() { line.to_string() } else { shift(line).unwrap_or_else(|| format!("{to}{}", line.trim_start())) }).collect())
}

pub fn find_fuzzy_match(content: &str, old_string: &str, new_string: &str) -> Option<FuzzyMatch> {
    let crlf = content.contains("\r\n");
    let mut wanted = old_string.replace("\r\n", "\n");
    let mut replacement = new_string.replace("\r\n", "\n");
    let mut prefix_note = "";
    if let Some(stripped) = strip_line_numbers(&wanted) {
        wanted = stripped;
        replacement = strip_line_numbers(&replacement).unwrap_or(replacement);
        prefix_note = "without the line-number prefixes, ";
    }
    let ends_with_newline = wanted.ends_with('\n');
    let old_lines: Vec<&str> = wanted.strip_suffix('\n').unwrap_or(&wanted).split('\n').collect();
    if !old_lines.iter().any(|l| !l.trim().is_empty()) {
        return None;
    }
    let new_text = if ends_with_newline { replacement.strip_suffix('\n').unwrap_or(&replacement) } else { &replacement };
    let new_lines: Vec<&str> = if replacement.is_empty() { Vec::new() } else { new_text.split('\n').collect() };

    let raw: Vec<&str> = content.split('\n').collect();
    let lines: Vec<&str> = raw.iter().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let offsets: Vec<usize> = raw.iter().scan(0, |offset, line| {
        let here = *offset;
        *offset += line.len() + 1;
        Some(here)
    }).collect();

    for (note, key) in STRATEGIES {
        let keys: Vec<String> = old_lines.iter().map(|l| key(l)).collect();
        let file_keys: Vec<String> = lines.iter().map(|l| key(l)).collect();
        let mut found = file_keys.windows(keys.len()).enumerate().filter(|(_, w)| *w == keys.as_slice()).map(|(i, _)| i);
        let Some(start) = found.next() else { continue };
        if found.next().is_some() {
            return None;
        }
        let last = start + old_lines.len() - 1;
        let moved = if new_lines.is_empty() { Vec::new() } else { reindent(&old_lines, &lines[start..=last], &new_lines)? };
        let eol = if crlf { "\r\n" } else { "\n" };
        // The match takes the last line's ending only when old_string had one.
        let take_ending = last < raw.len() - 1 && (ends_with_newline || moved.is_empty());
        let end = if take_ending { offsets[last] + raw[last].len() + 1 } else { offsets[last] + lines[last].len() };
        let text = format!("{}{}", moved.join(eol), if take_ending && !moved.is_empty() { eol } else { "" });
        return Some(FuzzyMatch { start: offsets[start], end, replacement: text, note: format!("{prefix_note}{note} (line {})", start + 1) });
    }
    None
}

/// The part of the file most like old_string, so the model can correct itself without reading the file again.
pub fn closest_lines(content: &str, old_string: &str) -> String {
    let stripped = strip_line_numbers(old_string);
    let split = |text: &str| -> Vec<String> { text.split('\n').map(|l| straighten(l.strip_suffix('\r').unwrap_or(l)).trim().to_string()).collect() };
    let wanted = split(stripped.as_deref().unwrap_or(old_string));
    let lines: Vec<&str> = content.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let keys = split(content);
    let known: HashSet<&str> = wanted.iter().map(String::as_str).filter(|l| l.chars().count() > 3).collect();
    if known.is_empty() {
        return String::new();
    }
    let mut best: Option<usize> = None;
    let mut best_score = 0;
    for start in 0..lines.len() {
        let score = keys[start..keys.len().min(start + wanted.len())].iter().filter(|l| known.contains(l.as_str())).count();
        if score > best_score {
            best = Some(start);
            best_score = score;
        }
    }
    let Some(best) = best else { return String::new() };
    let from = best.saturating_sub(1);
    let to = lines.len().min(best + wanted.len().min(20) + 1);
    let shown: Vec<String> = lines[from..to].iter().enumerate().map(|(i, l)| format!("{:>6}\t{}", from + i + 1, l.chars().take(200).collect::<String>())).collect();
    format!("\nThe closest lines in the file are:\n{}", shown.join("\n"))
}

#[cfg(test)]
mod tests {
    use crate::agent::exec::apply_edits;
    use serde_json::json;

    fn edit(content: &str, old: &str, new: &str) -> Result<String, String> {
        apply_edits(content, &[json!({ "old_string": old, "new_string": new })]).map(|done| done.0)
    }

    const FILE: &str = "class A {\n    run() {\n        return 1;\n    }\n}\n";

    #[test]
    fn the_new_text_moves_to_the_indentation_of_the_file() {
        assert_eq!(edit(FILE, "run() {\n    return 1;\n}", "run() {\n    return 2;\n}").unwrap(), FILE.replace('1', "2"));
    }

    #[test]
    fn read_file_line_numbers_are_accepted_and_crlf_kept() {
        let crlf = FILE.replace('\n', "\r\n");
        assert_eq!(edit(&crlf, "     3\t        return 1;", "     3\t        return 3;").unwrap(), crlf.replace('1', "3"));
    }

    #[test]
    fn typographic_characters_and_multi_byte_text_are_matched() {
        assert_eq!(edit("// ăîșț\n    say(\u{201c}bună\u{201d});\nend\n", "say(\"bună\");", "say(\"salut ș\");").unwrap(), "// ăîșț\n    say(\"salut ș\");\nend\n");
    }

    #[test]
    fn two_places_or_another_structure_are_refused_with_the_closest_lines() {
        assert!(edit("  a();\n  b();\n    a();\n    b();\n", "a();\nb();", "c();").is_err());
        assert!(edit("if x:\n    y = 1\nz = 2\n", "if x:\ny = 1", "if x:\ny = 9").unwrap_err().contains("closest lines"));
    }
}
