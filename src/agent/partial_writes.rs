//! Port of `agent/arzeno/PartialWrites.ts`: replies that are cut off (at the output limit, or stopped because a
//! write_file part ran too long) and reasoning that runs away. The complete lines of a cut-off write are saved, and the
//! model is told how to continue.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::provider::ToolCall;
use crate::settings::file_part_lines;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Runaway {
    Length,
    Code,
}

/// Reasoning tokens after which a streamed reply that has not answered yet is stopped: a share of the output limit
/// that grows with the chosen level (low 30%, default and medium 50%, high 75%), never under 3000 tokens.
pub fn runaway_reasoning_limit(max_tokens: u64, level: Option<&str>) -> u64 {
    let high = matches!(level, Some("high" | "xhigh"));
    let (share, cap) = if level == Some("low") { (0.3, 6000) } else if high { (0.75, 24000) } else { (0.5, 12000) };
    ((max_tokens as f64 * share) as u64).min(cap).max(3000)
}

/// Whether streamed reasoning has run away: longer than `limit_tokens`, or drafting code (40 code-like lines) that
/// belongs in a tool call.
pub fn detect_runaway_reasoning(reasoning: &str, limit_tokens: u64) -> Option<Runaway> {
    static CODE_LINE: OnceLock<Regex> = OnceLock::new();
    let length = reasoning.chars().count();
    if length as u64 / 4 > limit_tokens {
        return Some(Runaway::Length);
    }
    if length < 2500 {
        return None;
    }
    let code = CODE_LINE.get_or_init(|| Regex::new(r"^\s*(?:[{}\])]|</?[a-z][\w-]*[\s>]|(?:const|let|var|function|class|return|if|for|while|import|export|def|async|this\.)\b|.*[;{}]\s*$)").unwrap());
    (reasoning.split('\n').filter(|line| code.is_match(line)).take(40).count() >= 40).then_some(Runaway::Code)
}

/// Longest block, in bytes, looked for by `repeated_text_end`.
const LOOP_PERIOD: usize = 400;
/// Copies of a block, and bytes of copies, before a reply counts as looping: enough that lists, tables and code with
/// a few equal lines are left alone.
const LOOP_COPIES: usize = 8;
const LOOP_BYTES: usize = 600;

/// Whether the text ends in one block written over and over (a model stuck on a line or a paragraph). Returns where to
/// cut it: after the first copy. A block with hardly any letters or digits (a rule, a row of dashes) does not count.
pub fn repeated_text_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    for period in 1..=LOOP_PERIOD.min(len / 2) {
        let needed = (period * LOOP_COPIES).max(LOOP_BYTES);
        if needed > len {
            continue;
        }
        let mut start = len - period;
        while start > 0 && bytes[start - 1] == bytes[start - 1 + period] {
            start -= 1;
        }
        if len - start < needed || bytes[len - period..].iter().filter(|b| b.is_ascii_alphanumeric()).count() < 3 {
            continue;
        }
        let mut cut = start + period;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return Some(cut);
    }
    None
}

/// Lines of one write_file part after which the reply is stopped and the part saved: half again the part size the
/// model is asked for, so a part a little over it is still written whole.
pub fn part_stop_lines_for(max_tokens: u64) -> usize {
    (file_part_lines(max_tokens) * 3).div_ceil(2) as usize
}

/// Lines in the JSON-escaped arguments written so far (each newline of the content is the two characters \n).
pub fn count_escaped_lines(raw: &str) -> usize {
    let mut lines = 0;
    let mut slashes = 0usize;
    for byte in raw.bytes() {
        match byte {
            b'\\' => slashes += 1,
            // "\\n" is an escaped backslash followed by n, not a newline.
            b'n' if slashes % 2 == 1 => {
                lines += 1;
                slashes = 0;
            }
            _ => slashes = 0,
        }
    }
    lines
}

/// The end of what a tool call still being written is about, for the UI to show under the status: the file text of a
/// write or edit, otherwise the command, search, address or path.
/// Only the end of the arguments is decoded: they can be tens of KB and this runs while they stream.
pub fn writing_preview(tool: &str, raw: &str) -> Option<String> {
    const PREVIEW_BYTES: usize = 3000;
    const PREVIEW_LINES: usize = 8;
    const PREVIEW_CHARS: usize = 800;
    // The argument that says what any other tool is about to do, the most telling first.
    const KEYS: [&str; 9] = ["\"command\"", "\"pattern\"", "\"query\"", "\"url\"", "\"file_path\"", "\"path\"", "\"prompt\"", "\"description\"", "\"action\""];
    let key = match tool {
        "write_file" => "\"content\"",
        "edit_file" | "multi_replace_string_in_file" => "\"new_string\"",
        _ => KEYS.into_iter().find(|key| raw.contains(key))?,
    };
    // A quoted key inside a string value is escaped, so it never matches.
    let mut start = raw.rmatch_indices(key).find_map(|(at, _)| {
        let value = raw[at + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
        Some(raw.len() - value.len())
    })?;
    if raw.len() - start > PREVIEW_BYTES {
        let mut from = raw.len() - PREVIEW_BYTES;
        while !raw.is_char_boundary(from) {
            from += 1;
        }
        // Start after an escaped newline, so the cut never falls inside an escape.
        let bytes = raw.as_bytes();
        let newline = raw[from..].match_indices("\\n").map(|(at, _)| from + at).find(|&at| bytes[..at].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 0);
        start = match newline {
            Some(at) => at + 2,
            None => {
                while bytes[from - 1] == b'\\' && from < bytes.len() {
                    from += 1;
                }
                from
            }
        };
    }
    let (text, _) = read_partial_json_string(&raw[start..]);
    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    let tail = lines[lines.len().saturating_sub(PREVIEW_LINES)..].join("\n");
    let skip = tail.chars().count().saturating_sub(PREVIEW_CHARS);
    Some(tail.chars().skip(skip).collect::<String>()).filter(|t| !t.is_empty())
}

/// Appends a part, starting it on a new line when the existing text does not end with one.
fn append_text(existing: &str, part: &str) -> String {
    if existing.is_empty() {
        part.to_string()
    } else if existing.ends_with('\n') || part.starts_with('\n') {
        format!("{existing}{part}")
    } else {
        format!("{existing}\n{part}")
    }
}

fn lines_of(content: &str) -> Vec<&str> {
    let content = content.strip_suffix('\n').map(|c| c.strip_suffix('\r').unwrap_or(c)).unwrap_or(content);
    content.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect()
}

fn last_six(content: &str) -> String {
    let lines = lines_of(content);
    lines[lines.len().saturating_sub(6)..].join("\n")
}

fn first_line(content: &str) -> &str {
    content.split('\n').find(|line| !line.trim().is_empty()).unwrap_or("").trim_end()
}

/// Whether content opens like a whole file rather than like a later part of one.
fn starts_like_whole_file(content: &str, file_path: &str) -> bool {
    static STARTS: OnceLock<Regex> = OnceLock::new();
    let first = first_line(content);
    if first.is_empty() {
        return false;
    }
    let starts = STARTS.get_or_init(|| {
        Regex::new(concat!(
            r#"(?i:^<!doctype\b|^<html\b|^<\?xml\b|^<svg\b|^@echo off\b)|^#!|^#include\b|^#pragma once\b"#,
            r#"|^import\s+[\w*{'"]|^from\s+[\w.]+\s+import\b|^package\s+[\w.]+;?$|^using\s+[\w.]+;$"#,
            r#"|^['"]use strict['"];?$|^///\s*<reference\b|^(?:const|let|var)\s+[\w{},\s]+=\s*require\("#
        ))
        .unwrap()
    });
    if starts.is_match(first) {
        return true;
    }
    let path = file_path.to_lowercase();
    if path.ends_with(".json") || path.ends_with(".jsonc") {
        first.starts_with(['{', '['])
    } else if path.ends_with(".md") || path.ends_with(".markdown") {
        first.starts_with("# ") || first == "---"
    } else {
        (path.ends_with(".yml") || path.ends_with(".yaml")) && first == "---"
    }
}

/// Whether content is the next part after the kept lines: it starts neither like them nor like a whole file.
fn continues_part(content: &str, kept: &str, file_path: &str) -> bool {
    first_line(content).trim() != first_line(kept).trim() && !starts_like_whole_file(content, file_path)
}

/// How a write_file part ended before its arguments were complete, for the notes to the model.
fn cut_phrase(max_tokens: u64, part_cut: Option<usize>) -> String {
    match part_cut {
        Some(lines) => format!("was stopped after {lines} lines, well past the ~{} lines one call may hold", file_part_lines(max_tokens)),
        None => format!("was cut off at the output limit ({max_tokens} tokens)"),
    }
}

/// The complete lines of a write_file cut off before its file_path, waiting for the next write_file.
#[derive(Debug, Clone)]
pub struct PendingPart {
    pub content: String,
    pub append: bool,
    pub lines: usize,
    pub max_tokens: u64,
    /// Set when Arzeno stopped the part for its size (lines written by then), not the output limit.
    pub part_cut: Option<usize>,
}

/// The note sent to the model after the lines of a write_file cut off before its file_path were kept.
pub fn describe_kept_part(part: &PendingPart) -> String {
    format!(
        "Your write_file call {} before you gave its file_path, so nothing was written yet. Arzeno KEPT the {} complete lines you wrote; they end with:\n```\n{}\n```\nContinue now: call write_file with the file_path of that file and, as content, only the NEXT part, starting right after those lines. The kept lines are written first, then your part. Do not repeat them. Keep each part well under the limit (at most ~{} lines per call), and write the remaining parts the same way until the file is complete.",
        cut_phrase(part.max_tokens, part.part_cut), part.lines, last_six(&part.content), file_part_lines(part.max_tokens)
    )
}

#[derive(Debug, Clone)]
pub struct SalvagedWrite {
    /// The write_file call that saves the complete lines, run in place of the cut-off one.
    pub call: ToolCall,
    pub file_path: String,
    pub append: bool,
    /// Complete lines saved from the cut-off call.
    pub lines: usize,
    /// The saved part, for the note's "it ends with" lines.
    pub tail: String,
    pub max_tokens: u64,
    pub part_cut: Option<usize>,
    /// The cut-off call was run_terminal writing the file with cat and a heredoc.
    pub via_terminal: bool,
}

/// Reads a JSON string value that may be cut off, from just after its opening quote: the decoded text and whether its
/// closing quote was reached.
fn read_partial_json_string(raw: &str) -> (String, bool) {
    let mut text = String::new();
    let mut chars = raw.chars();
    let hex = |chars: &mut std::str::Chars| -> Option<u32> {
        let mut value = 0;
        for _ in 0..4 {
            value = value * 16 + chars.next()?.to_digit(16)?;
        }
        Some(value)
    };
    while let Some(c) = chars.next() {
        match c {
            '"' => return (text, true),
            '\\' => {
                let Some(next) = chars.next() else { break };
                match next {
                    'n' => text.push('\n'),
                    't' => text.push('\t'),
                    'r' => text.push('\r'),
                    'b' => text.push('\u{8}'),
                    'f' => text.push('\u{c}'),
                    'u' => {
                        let Some(mut code) = hex(&mut chars) else { break };
                        // A character outside the basic plane is written as a surrogate pair.
                        if (0xd800..0xdc00).contains(&code) {
                            if chars.next() != Some('\\') || chars.next() != Some('u') {
                                break;
                            }
                            let Some(low) = hex(&mut chars).filter(|low| (0xdc00..0xe000).contains(low)) else { break };
                            code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                        }
                        text.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    other => text.push(other),
                }
            }
            c => text.push(c),
        }
    }
    (text, false)
}

/// Where the string value of `key` starts in unfinished arguments.
fn string_value<'a>(raw: &'a str, key: &Regex) -> Option<&'a str> {
    key.find(raw).map(|found| &raw[found.end()..])
}

#[derive(Debug, PartialEq)]
pub struct PartialFile {
    pub file_path: Option<String>,
    pub append: bool,
    pub content: String,
}

/// Reads a run_terminal call cut off while writing a file with a heredoc (cat > file << 'EOF', cat >> file << EOF,
/// cat << 'EOF' > file). `None` for any other command, or when no complete line was written.
pub fn parse_partial_heredoc(raw: &str) -> Option<PartialFile> {
    static COMMAND: OnceLock<Regex> = OnceLock::new();
    static TO_FILE: OnceLock<Regex> = OnceLock::new();
    static FROM_CAT: OnceLock<Regex> = OnceLock::new();
    let command = COMMAND.get_or_init(|| Regex::new(r#""command"\s*:\s*""#).unwrap());
    let (text, _) = read_partial_json_string(string_value(raw, command)?);
    let (head, rest) = text.split_once('\n')?;
    let head = head.trim();
    let to_file = TO_FILE.get_or_init(|| Regex::new(r#"^cat\s*(>>?)\s*(['"]?)([^\s'"<>|;&]+)(['"]?)\s*<<-?\s*(['"]?)(\w+)(['"]?)$"#).unwrap());
    let from_cat = FROM_CAT.get_or_init(|| Regex::new(r#"^cat\s*<<-?\s*(['"]?)(\w+)(['"]?)\s*(>>?)\s*(['"]?)([^\s'"<>|;&]+)(['"]?)$"#).unwrap());
    // The quotes around a name must match: the regex crate has no back references.
    let (operator, file_path, delimiter) = if let Some(m) = to_file.captures(head).filter(|m| m[2] == m[4] && m[5] == m[7]) {
        (m[1].to_string(), m[3].to_string(), m[6].to_string())
    } else {
        let m = from_cat.captures(head).filter(|m| m[1] == m[3] && m[5] == m[7])?;
        (m[4].to_string(), m[6].to_string(), m[2].to_string())
    };
    let mut lines: Vec<&str> = rest.split('\n').collect();
    // Up to the delimiter when it was reached; otherwise only complete lines (the last one is cut mid-line).
    match lines.iter().position(|line| line.trim() == delimiter) {
        Some(end) => lines.truncate(end),
        None => {
            lines.pop();
        }
    }
    let content = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
    (!content.trim().is_empty()).then_some(PartialFile { file_path: Some(file_path), append: operator == ">>", content })
}

/// Reads the arguments of a write_file call cut off part way (invalid JSON): its file_path, whether it appends, and the
/// content up to the last complete line (no path when the cut came before it).
pub fn parse_partial_write(raw: &str) -> Option<PartialFile> {
    static PATH: OnceLock<Regex> = OnceLock::new();
    static CONTENT: OnceLock<Regex> = OnceLock::new();
    static APPEND: OnceLock<Regex> = OnceLock::new();
    let path = PATH.get_or_init(|| Regex::new(r#""(?:file_path|path)"\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap());
    let content_key = CONTENT.get_or_init(|| Regex::new(r#""content"\s*:\s*""#).unwrap());
    let (mut content, closed) = read_partial_json_string(string_value(raw, content_key)?);
    // Some models write content before file_path (arguments in alphabetical order): a cut there has no path yet.
    let file_path = match path.captures(raw) {
        Some(found) => Some(serde_json::from_str::<String>(&format!("\"{}\"", &found[1])).ok()?),
        None => None,
    };
    // A cut-off string ends mid-line: keep only complete lines.
    if !closed {
        content.truncate(content.rfind('\n').map_or(0, |at| at + 1));
    }
    if content.trim().is_empty() {
        return None;
    }
    let append = APPEND.get_or_init(|| Regex::new(r#""append"\s*:\s*true"#).unwrap()).is_match(raw);
    Some(PartialFile { file_path, append, content })
}

/// The note sent to the model after the complete lines of its cut-off write_file were saved.
pub fn describe_salvaged_write(salvage: &SalvagedWrite) -> String {
    let path = &salvage.file_path;
    let call = if salvage.via_terminal { format!("run_terminal command writing {path} with cat and a heredoc") } else { format!("write_file call for {path}") };
    let no_shell = if salvage.via_terminal { " Do not write files through run_terminal (cat, echo, heredocs): a cut-off command is lost whole, while the complete lines of a write_file part are kept." } else { "" };
    format!(
        "Your {call} {}.{no_shell} The {} complete lines you wrote before the cut were {} {path}, so the file is INCOMPLETE. The saved part ends with:\n```\n{}\n```\nContinue the file now: call write_file with file_path \"{path}\", append: true, and the next part, starting right after those lines. Do not rewrite or repeat what is already saved. Keep each part well under the limit (at most ~{} lines per call) and repeat until the file is complete.",
        cut_phrase(salvage.max_tokens, salvage.part_cut), salvage.lines, if salvage.append { "appended to" } else { "saved to" }, last_six(&salvage.tail), file_part_lines(salvage.max_tokens)
    )
}

/// The note sent to the model after a reply was cut off at the output limit.
pub fn describe_length_cut(max_tokens: u64, cut: &[ToolCall], answered: bool, reasoning_chars: usize, part_cut: Option<usize>) -> String {
    let limit = format!("Your previous reply {}.", cut_phrase(max_tokens, part_cut));
    if !cut.is_empty() {
        let mut names: Vec<&str> = Vec::new();
        for call in cut {
            if !names.contains(&call.name.as_str()) {
                names.push(&call.name);
            }
        }
        return format!("{limit} The {} call you were writing was incomplete, so it was NOT executed and nothing was written. Keep each tool call well under that limit: write a large file in parts, the first with write_file and each next part with write_file and append: true (at most ~{} lines per call). Think briefly; do not draft the code in your reasoning first.", names.join(", "), file_part_lines(max_tokens));
    }
    if !answered {
        let spent = if reasoning_chars > 0 { format!(" (~{} tokens)", (reasoning_chars + 2) / 4) } else { String::new() };
        return format!("{limit} You spent it all on reasoning{spent} and produced no answer and no tool call, so nothing was done. Do not plan everything or draft code in your reasoning: take the next concrete step now by calling a tool. Write large files in parts (write_file for the first part, then write_file with append: true for each next one).");
    }
    format!("{limit} Continue exactly where you stopped, without repeating what you already wrote. If you were about to write a file, call the tool now and keep each call well under the limit.")
}

/// Lines of write_file calls cut off by the output limit: the complete lines kept from a cut before its file_path, and
/// the files already saved from a cut, so a rewrite of one is not mistaken for its continuation.
#[derive(Default)]
pub struct PartWriteTracker {
    pub pending: Option<PendingPart>,
    pub salvaged_files: HashSet<String>,
}

impl PartWriteTracker {
    /// The write_file call among `cut` whose complete lines can be saved, as a call to run in its place. A cut-off
    /// rewrite (no append) of a file already saved this way is not salvaged: it is most likely the continuation
    /// written without append: true, and saving it would replace the first part.
    pub fn salvage_cut_write(&mut self, cut: &[ToolCall], max_tokens: u64, part_cut: Option<usize>) -> Option<SalvagedWrite> {
        for call in cut {
            // A file written through the shell (cat > file << 'EOF') is saved the same way, as a write_file.
            let via_terminal = call.name == "run_terminal";
            let Some(raw) = call.raw_arguments.as_deref().filter(|_| call.name == "write_file" || via_terminal) else { continue };
            let Some(mut partial) = (if via_terminal { parse_partial_heredoc(raw) } else { parse_partial_write(raw) }) else { continue };
            let Some(file_path) = partial.file_path.take().filter(|p| !p.is_empty()) else { continue };
            // Lines kept from an earlier pathless cut belong in front of these, in the same file.
            if let Some(pending) = self.pending.as_ref().filter(|p| !via_terminal && !partial.append && continues_part(&partial.content, &p.content, &file_path)) {
                partial.content = append_text(&pending.content, &partial.content);
                self.pending = None;
            }
            if !partial.append && self.salvaged_files.contains(&file_path) {
                continue;
            }
            let mut parameters = json!({ "file_path": file_path, "content": partial.content });
            if partial.append {
                parameters["append"] = json!(true);
            }
            return Some(SalvagedWrite {
                call: ToolCall { id: call.id.clone(), name: "write_file".into(), parameters, invalid_arguments: false, raw_arguments: None },
                file_path,
                append: partial.append,
                lines: lines_of(&partial.content).len(),
                tail: partial.content,
                max_tokens,
                part_cut,
                via_terminal,
            });
        }
        None
    }

    /// Keeps the complete lines of a write_file cut off before its file_path, adding them to lines kept from an earlier
    /// cut when this one continues them.
    pub fn keep_pathless_part(&mut self, cut: &[ToolCall], max_tokens: u64, part_cut: Option<usize>) -> Option<PendingPart> {
        for call in cut {
            let Some(raw) = call.raw_arguments.as_deref().filter(|_| call.name == "write_file") else { continue };
            let Some(partial) = parse_partial_write(raw).filter(|p| p.file_path.is_none()) else { continue };
            let earlier = self.pending.take();
            let append = partial.append || earlier.as_ref().is_some_and(|e| e.append);
            let content = match &earlier {
                Some(earlier) if continues_part(&partial.content, &earlier.content, "") => append_text(&earlier.content, &partial.content),
                _ => partial.content,
            };
            let part = PendingPart { lines: lines_of(&content).len(), content, append, max_tokens, part_cut };
            self.pending = Some(part.clone());
            return Some(part);
        }
        None
    }

    /// Puts the kept lines in front of the next write_file's content, and says so. A write that starts like the kept
    /// lines, or like a whole file, is the whole file written again, so they are dropped.
    pub fn merge_pending_part(&mut self, call: &mut ToolCall) -> Option<String> {
        if call.name != "write_file" {
            return None;
        }
        let content = call.parameters["content"].as_str()?.to_string();
        let kept = self.pending.take()?;
        let file_path = call.parameters["file_path"].as_str().unwrap_or("").to_string();
        if !continues_part(&content, &kept.content, &file_path) {
            return None;
        }
        if kept.append {
            call.parameters["append"] = json!(true);
        }
        call.parameters["content"] = Value::String(append_text(&kept.content, &content));
        Some(format!("Writing the {} lines kept from the cut-off reply to {file_path}, followed by the new part.", kept.lines))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(name: &str, raw: &str) -> ToolCall {
        ToolCall { id: "c".into(), name: name.into(), parameters: json!({}), invalid_arguments: true, raw_arguments: Some(raw.into()) }
    }

    #[test]
    fn complete_lines_of_a_cut_write_are_saved() {
        let mut tracker = PartWriteTracker::default();
        let saved = tracker.salvage_cut_write(&[cut("write_file", r#"{"file_path":"a\\b.rs","content":"one\ntwo \u00e9 \ud83d\ude00\nthr"#)], 4000, None).unwrap();
        assert_eq!((saved.file_path.as_str(), saved.lines, saved.append), ("a\\b.rs", 2, false));
        assert_eq!(saved.call.parameters["content"], "one\ntwo é 😀\n");
        let note = describe_salvaged_write(&saved);
        assert!(note.contains("cut off at the output limit (4000 tokens)") && note.contains("saved to a\\b.rs") && note.contains("append: true"), "{note}");
        // A rewrite of a file already saved from a cut is not saved over the first part.
        tracker.salvaged_files.insert("a\\b.rs".into());
        assert!(tracker.salvage_cut_write(&[cut("write_file", r#"{"file_path":"a\\b.rs","content":"new\nx"#)], 4000, None).is_none());
        assert!(tracker.salvage_cut_write(&[cut("write_file", r#"{"file_path":"z","content":"no newline yet"#)], 4000, None).is_none());
        assert!(tracker.salvage_cut_write(&[cut("edit_file", r#"{"file_path":"z","content":"a\nb"#)], 4000, None).is_none());
    }

    #[test]
    fn lines_cut_before_the_path_are_kept_for_the_next_write() {
        let mut tracker = PartWriteTracker::default();
        let calls = [cut("write_file", r#"{"content":"import x\nfn one() {}\nfn tw"#)];
        assert!(tracker.salvage_cut_write(&calls, 4000, None).is_none());
        let kept = tracker.keep_pathless_part(&calls, 4000, None).unwrap();
        assert_eq!((kept.lines, kept.content.as_str()), (2, "import x\nfn one() {}\n"));
        assert!(describe_kept_part(&kept).contains("KEPT the 2 complete lines"));
        let mut next = ToolCall { id: "d".into(), name: "write_file".into(), parameters: json!({ "file_path": "a.rs", "content": "fn two() {}" }), invalid_arguments: false, raw_arguments: None };
        assert!(tracker.merge_pending_part(&mut next).unwrap().contains("2 lines kept"));
        assert_eq!(next.parameters["content"], "import x\nfn one() {}\nfn two() {}");
        assert!(tracker.pending.is_none());
        // The whole file written again drops the kept lines.
        tracker.keep_pathless_part(&calls, 4000, None).unwrap();
        next.parameters["content"] = json!("import x\nall of it");
        assert!(tracker.merge_pending_part(&mut next).is_none());
        assert_eq!(next.parameters["content"], "import x\nall of it");
    }

    #[test]
    fn a_heredoc_cut_off_in_the_shell_is_read() {
        let read = parse_partial_heredoc(r#"{"command":"cat > 'x.txt' << 'EOF'\nfirst\nsecond\nthi"#).unwrap();
        assert_eq!(read, PartialFile { file_path: Some("x.txt".into()), append: false, content: "first\nsecond\n".into() });
        let appended = parse_partial_heredoc(r#"{"command":"cat << EOF >> y\na\nEOF\necho done"#).unwrap();
        assert_eq!((appended.append, appended.content.as_str()), (true, "a\n"));
        assert!(parse_partial_heredoc(r#"{"command":"cat > 'x << EOF\na\nb"#).is_none());
        assert!(parse_partial_heredoc(r#"{"command":"npm test\nmore"#).is_none());
    }

    #[test]
    fn runaway_reasoning_and_part_sizes() {
        assert_eq!((runaway_reasoning_limit(4000, None), runaway_reasoning_limit(32000, Some("high")), runaway_reasoning_limit(32000, Some("low"))), (3000, 24000, 6000));
        assert_eq!(detect_runaway_reasoning(&"a".repeat(12_100), 3000), Some(Runaway::Length));
        let code = "  let value_of_something = compute(another_thing, 1);\n".repeat(60);
        assert_eq!(detect_runaway_reasoning(&code, 3000), Some(Runaway::Code));
        assert_eq!(detect_runaway_reasoning(&"Let me think about the layout of the project.\n".repeat(100), 3000), None);
        let line = "`0xB0000` = `0xFFFF8000001090F0` & `0xFFFFF`? `0x90F0` — nu.\n\n";
        let looping = format!("Verific adresa.\n\n{}`0xB000", line.repeat(20));
        let kept = &looping[..repeated_text_end(&looping).unwrap()];
        assert!(kept.starts_with("Verific adresa.") && kept.matches("0xB0000").count() == 1, "{kept}");
        assert_eq!(repeated_text_end(&line.repeat(7)), None);
        assert_eq!(repeated_text_end(&format!("| a | b |\n|{}|\n", "-".repeat(900))), None);
        assert_eq!(repeated_text_end(&(1..200).map(|i| format!("- item number {i}\n")).collect::<String>()), None);
        assert_eq!(part_stop_lines_for(2048), 225);
        assert_eq!(count_escaped_lines(r"a\nb\\nc\\\nd"), 2);
    }
}

#[cfg(test)]
mod preview_tests {
    use super::writing_preview;

    #[test]
    fn shows_the_end_of_the_text_being_written() {
        let body: String = (0..500).map(|i| format!("line {i} \\\"q\\\" \\\\n\\n")).collect();
        let preview = writing_preview("write_file", &format!(r#"{{"file_path":"a.rs","content":"{body}last"#)).unwrap();
        assert_eq!(preview.split('\n').count(), 8);
        assert!(preview.ends_with("line 499 \"q\" \\n\nlast"));
        assert_eq!(writing_preview("edit_file", r#"{"old_string":"before","new_string": "after\nțară"#).as_deref(), Some("after\nțară"));
        assert_eq!(writing_preview("edit_file", r#"{"old_string":"bef"#), None);
        assert_eq!(writing_preview("run_terminal", r#"{"description":"Build","command":"cargo bui"#).as_deref(), Some("cargo bui"));
        assert_eq!(writing_preview("grep", r#"{"pattern": "fn main","path":"src"}"#).as_deref(), Some("fn main"));
        assert_eq!(writing_preview("todo_write", r#"{"todos":["#), None);
    }
}
