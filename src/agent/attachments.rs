//! Port of `agent/attachments/DocumentReader.ts`: turns a file the user attaches into something a model can read.
//!
//! Images stay images (data URLs), documents (PDF, Word, Excel, PowerPoint, OpenDocument, RTF) become their text, other
//! text files are read as they are, and binary files are described instead of being sent as garbage. The full text of a
//! long document is saved in the agent's temp folder and the attachment names that file: the chat carries only the first
//! part, and the agent reads the rest with read_file.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};

pub const MAX_ATTACHED_TEXT: usize = 50_000;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const DOCUMENT_TYPES: &[&str] = &["pdf", "docx", "docm", "xlsx", "xlsm", "pptx", "pptm", "odt", "ods", "odp", "rtf"];

fn extension_of(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn image_type(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    })
}

fn attachment(path: &str, kind: &str, content: impl Into<String>) -> Value {
    json!({ "path": path, "kind": kind, "content": content.into() })
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1_048_576 { format!("{:.1} MB", bytes as f64 / 1_048_576.0) } else { format!("{} KB", (bytes / 1024).max(1)) }
}

/// Reads a file from disk; `display_path` is the name shown in the chat (project-relative when possible).
pub fn read_attachment_file(absolute: &Path, display_path: &str, temp_dir: &Path) -> Value {
    match std::fs::read(absolute) {
        Ok(data) => read_attachment(display_path, &data, temp_dir),
        Err(error) => attachment(display_path, "file", format!("(Unable to read file: {error})")),
    }
}

/// Same for bytes that arrived without a path (a file dropped on the chat, or picked on a phone).
pub fn read_attachment(display_path: &str, data: &[u8], temp_dir: &Path) -> Value {
    let extension = extension_of(display_path);
    if let Some(kind) = image_type(&extension) {
        if data.len() > MAX_IMAGE_BYTES {
            return attachment(display_path, "file", format!("(Image of {} MB is too large to attach.)", data.len() / 1_048_576));
        }
        return attachment(display_path, "image", format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)));
    }
    if DOCUMENT_TYPES.contains(&extension.as_str()) {
        let text = match extract_document_text(&extension, data) {
            Ok(text) => text,
            Err(error) => return attachment(display_path, "file", format!("(Could not read the text of this {} file: {error})", extension.to_uppercase())),
        };
        let blank_end = Regex::new(r"[ \t]+\n").unwrap();
        let many_lines = Regex::new(r"\n{3,}").unwrap();
        let text = many_lines.replace_all(&blank_end.replace_all(&text, "\n"), "\n\n").trim().to_string();
        if text.is_empty() {
            return attachment(display_path, "file", "(The document has no extractable text; it may be scanned images. Attach page screenshots instead if the model accepts images.)");
        }
        return attachment(display_path, "file", with_full_text_note(display_path, &text, temp_dir));
    }
    if data.iter().take(8000).any(|b| *b == 0) {
        return attachment(display_path, "file", format!("(Binary file, {}: it cannot be attached as text.)", format_size(data.len())));
    }
    attachment(display_path, "file", String::from_utf8_lossy(data).chars().take(MAX_ATTACHED_TEXT).collect::<String>())
}

/// Long documents: the chat gets the beginning plus the path of a text file with everything.
fn with_full_text_note(display_path: &str, text: &str, temp_dir: &Path) -> String {
    let total = text.chars().count();
    if total <= MAX_ATTACHED_TEXT {
        return text.to_string();
    }
    let head: String = text.chars().take(MAX_ATTACHED_TEXT).collect();
    let folder = temp_dir.join("attachments");
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let safe: String = Path::new(display_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    let file = folder.join(format!("{stamp:x}-{safe}.txt"));
    match std::fs::create_dir_all(&folder).and_then(|_| std::fs::write(&file, text)) {
        Ok(()) => format!("{head}\n\n[The document continues: {total} characters in all. Its full text is in {}; read it with read_file using offset/limit.]", file.display()),
        Err(_) => format!("{head}\n\n[The document continues; only the first {MAX_ATTACHED_TEXT} characters were attached.]"),
    }
}

pub fn extract_document_text(extension: &str, data: &[u8]) -> Result<String, String> {
    match extension {
        "pdf" => pdf_text(data),
        "docx" | "docm" => word_text(&read_zip(data)?),
        "xlsx" | "xlsm" => excel_text(&read_zip(data)?),
        "pptx" | "pptm" => powerpoint_text(&read_zip(data)?),
        "odt" | "ods" | "odp" => open_document_text(&read_zip(data)?),
        "rtf" => Ok(rtf_text(&data.iter().map(|b| *b as char).collect::<String>())),
        _ => Ok(String::from_utf8_lossy(data).into_owned()),
    }
}

fn pdf_text(data: &[u8]) -> Result<String, String> {
    let document = lopdf::Document::load_mem(data).map_err(|e| e.to_string())?;
    let mut pages = Vec::new();
    for (index, number) in document.get_pages().keys().enumerate() {
        let text = document.extract_text(&[*number]).unwrap_or_default();
        pages.push(format!("--- Page {} ---\n{text}", index + 1));
    }
    Ok(pages.join("\n\n"))
}

// ===== Office Open XML and OpenDocument (zip files of XML) =====

/// The XML parts of a zip document, by name.
fn read_zip(data: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|_| "not a zip-based document".to_string())?;
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else { continue };
        let name = entry.name().map(|n| n.to_string()).unwrap_or_default();
        let lower = name.to_lowercase();
        if entry.is_dir() || !(lower.ends_with(".xml") || lower.ends_with(".rels")) {
            continue;
        }
        let mut text = String::new();
        // A part that is not valid UTF-8 text is not one of the parts read here.
        if entry.by_ref().take(64 * 1024 * 1024).read_to_string(&mut text).is_ok() {
            files.insert(name, text);
        }
    }
    Ok(files)
}

fn decode_xml(text: &str) -> String {
    let numeric = Regex::new(r"&#(\d+);").unwrap();
    let hex = Regex::new(r"(?i)&#x([0-9a-f]+);").unwrap();
    let text = text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'");
    let text = numeric.replace_all(&text, |c: &regex::Captures| c[1].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default()).into_owned();
    let text = hex.replace_all(&text, |c: &regex::Captures| u32::from_str_radix(&c[1], 16).ok().and_then(char::from_u32).map(String::from).unwrap_or_default()).into_owned();
    text.replace("&amp;", "&")
}

fn xml_text(xml: &str) -> String {
    decode_xml(&Regex::new(r"<[^>]+>").unwrap().replace_all(xml, ""))
}

fn number_of(name: &str) -> u64 {
    Regex::new(r"(\d+)\.xml$").unwrap().captures(name).and_then(|c| c[1].parse().ok()).unwrap_or(0)
}

fn word_text(files: &BTreeMap<String, String>) -> Result<String, String> {
    let xml = files.get("word/document.xml").ok_or("word/document.xml is missing")?;
    let xml = Regex::new(r"<w:tab/>").unwrap().replace_all(xml, "\t").into_owned();
    let xml = Regex::new(r"<w:br[^>]*/>").unwrap().replace_all(&xml, "\n").into_owned();
    Ok(xml_text(&xml.replace("</w:tc>", "\t").replace("</w:p>", "\n")))
}

fn powerpoint_text(files: &BTreeMap<String, String>) -> Result<String, String> {
    let slide = Regex::new(r"^ppt/slides/slide\d+\.xml$").unwrap();
    let mut slides: Vec<&String> = files.keys().filter(|n| slide.is_match(n)).collect();
    slides.sort_by_key(|n| number_of(n));
    if slides.is_empty() {
        return Err("no slides found".into());
    }
    Ok(slides
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let body = xml_text(&files[*name].replace("<a:br/>", "\n").replace("</a:p>", "\n")).trim().to_string();
            let notes = files.get(&name.replace("slides/slide", "notesSlides/notesSlide")).map(|n| xml_text(&n.replace("</a:p>", "\n")).trim().to_string()).filter(|n| !n.is_empty());
            format!("--- Slide {} ---\n{body}{}", index + 1, notes.map(|n| format!("\n[Notes] {n}")).unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn column_index(letters: &str) -> Option<usize> {
    if letters.is_empty() {
        return None;
    }
    Some(letters.bytes().fold(0usize, |total, b| total * 26 + (b - b'A') as usize + 1) - 1)
}

fn excel_text(files: &BTreeMap<String, String>) -> Result<String, String> {
    let shared_items = Regex::new(r"(?s)<si>(.*?)</si>").unwrap();
    let phonetic = Regex::new(r"(?s)<rPh.*?</rPh>").unwrap();
    let shared: Vec<String> = shared_items.captures_iter(files.get("xl/sharedStrings.xml").map(String::as_str).unwrap_or("")).map(|c| xml_text(&phonetic.replace_all(&c[1], ""))).collect();
    let sheet_names: Vec<String> = Regex::new(r#"<sheet [^>]*name="([^"]*)""#).unwrap().captures_iter(files.get("xl/workbook.xml").map(String::as_str).unwrap_or("")).map(|c| decode_xml(&c[1])).collect();
    let sheet_file = Regex::new(r"^xl/worksheets/sheet\d+\.xml$").unwrap();
    let mut sheets: Vec<&String> = files.keys().filter(|n| sheet_file.is_match(n)).collect();
    sheets.sort_by_key(|n| number_of(n));
    let (row_re, cell_re) = (Regex::new(r"(?s)<row[^>]*>(.*?)</row>").unwrap(), Regex::new(r"(?s)<c ([^>]*?)(?:/>|>(.*?)</c>)").unwrap());
    let (ref_re, type_re, value_re, inline_re) = (Regex::new(r#"r="([A-Z]+)\d+""#).unwrap(), Regex::new(r#"t="(\w+)""#).unwrap(), Regex::new(r"(?s)<v>(.*?)</v>").unwrap(), Regex::new(r"(?s)<is>(.*?)</is>").unwrap());
    let mut out = Vec::new();
    let mut rows_left: i64 = 5000;
    for (index, name) in sheets.iter().enumerate() {
        let mut rows = Vec::new();
        for row in row_re.captures_iter(&files[*name]) {
            rows_left -= 1;
            if rows_left < 0 {
                break;
            }
            let mut cells: Vec<String> = Vec::new();
            for cell in cell_re.captures_iter(&row[1]) {
                let attributes = &cell[1];
                let column = ref_re.captures(attributes).and_then(|c| column_index(&c[1]));
                let kind = type_re.captures(attributes).map(|c| c[1].to_string());
                let inner = cell.get(2).map(|m| m.as_str()).unwrap_or("");
                let value = value_re.captures(inner).map(|c| c[1].to_string());
                let text = match kind.as_deref() {
                    Some("s") => value.and_then(|v| v.parse::<usize>().ok()).and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                    Some("inlineStr") => xml_text(inline_re.captures(inner).map(|c| c[1].to_string()).unwrap_or_default().as_str()),
                    _ => decode_xml(&value.unwrap_or_default()),
                };
                let text = Regex::new(r"[\t\n]+").unwrap().replace_all(&text, " ").into_owned();
                match column {
                    Some(column) => {
                        if cells.len() <= column {
                            cells.resize(column + 1, String::new());
                        }
                        cells[column] = text;
                    }
                    None => cells.push(text),
                }
            }
            if cells.iter().any(|c| !c.is_empty()) {
                rows.push(cells.join("\t"));
            }
        }
        out.push(format!("--- Sheet {} ---\n{}", sheet_names.get(index).cloned().unwrap_or_else(|| (index + 1).to_string()), rows.join("\n")));
    }
    if out.is_empty() {
        return Err("no worksheets found".into());
    }
    Ok(out.join("\n\n") + if rows_left < 0 { "\n\n[More rows were left out.]" } else { "" })
}

fn open_document_text(files: &BTreeMap<String, String>) -> Result<String, String> {
    let xml = files.get("content.xml").ok_or("content.xml is missing")?;
    let xml = xml.replace("<text:tab/>", "\t").replace("<text:line-break/>", "\n").replace("</table:table-cell>", "\t");
    let xml = Regex::new(r"</(?:text:p|text:h|table:table-row)>").unwrap().replace_all(&xml, "\n").into_owned();
    Ok(xml_text(&xml))
}

fn rtf_text(rtf: &str) -> String {
    let par = Regex::new(r"\\par[d]?\b").unwrap().replace_all(rtf, "\n").into_owned();
    let tab = Regex::new(r"\\tab\b").unwrap().replace_all(&par, "\t").into_owned();
    let hex = Regex::new(r"(?i)\\'([0-9a-f]{2})").unwrap().replace_all(&tab, |c: &regex::Captures| u8::from_str_radix(&c[1], 16).map(|b| (b as char).to_string()).unwrap_or_default()).into_owned();
    let uni = Regex::new(r"\\u(-?\d+)\??").unwrap().replace_all(&hex, |c: &regex::Captures| {
        let code: i32 = c[1].parse().unwrap_or(0);
        char::from_u32(if code < 0 { (code + 65536) as u32 } else { code as u32 }).map(String::from).unwrap_or_default()
    }).into_owned();
    let no_dest = Regex::new(r"\{\\\*[^{}]*\}").unwrap().replace_all(&uni, "").into_owned();
    let no_words = Regex::new(r"(?i)\\[a-z]+-?\d* ?").unwrap().replace_all(&no_dest, "").into_owned();
    no_words.replace(['{', '}'], "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            for (name, body) in parts {
                writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
                writer.write_all(body.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        buffer.into_inner()
    }

    #[test]
    fn images_text_binaries_and_documents_are_each_read_their_own_way() {
        let temp = std::env::temp_dir().join(format!("arzeno-att-{}", std::process::id()));
        let image = read_attachment("shot.PNG", &[1, 2, 3], &temp);
        assert_eq!((image["kind"].as_str(), image["content"].as_str().unwrap().starts_with("data:image/png;base64,")), (Some("image"), true));
        assert_eq!(read_attachment("notes.txt", "Salut, lume ș".as_bytes(), &temp)["content"], "Salut, lume ș");
        assert!(read_attachment("blob.bin", &[0, 1, 2], &temp)["content"].as_str().unwrap().starts_with("(Binary file, 1 KB"));
        let docx = zip_of(&[("word/document.xml", "<w:document><w:p><w:r><w:t>Primul rand</w:t></w:r></w:p><w:p><w:r><w:t>Al &amp; doilea</w:t><w:tab/><w:t>cu tab</w:t></w:r></w:p></w:document>")]);
        assert_eq!(read_attachment("raport.docx", &docx, &temp)["content"], "Primul rand\nAl & doilea\tcu tab");
        let xlsx = zip_of(&[
            ("xl/workbook.xml", r#"<workbook><sheets><sheet name="Vanzari" sheetId="1"/></sheets></workbook>"#),
            ("xl/sharedStrings.xml", "<sst><si><t>Produs</t></si><si><t>Cafea</t></si></sst>"),
            ("xl/worksheets/sheet1.xml", r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>Pret</v></c></row><row r="2"><c r="A2" t="s"><v>1</v></c><c r="C2"><v>12.5</v></c></row></sheetData></worksheet>"#),
        ]);
        assert_eq!(read_attachment("tabel.xlsx", &xlsx, &temp)["content"], "--- Sheet Vanzari ---\nProdus\tPret\nCafea\t\t12.5");
        let pptx = zip_of(&[("ppt/slides/slide2.xml", "<p><a:p>Doi</a:p></p>"), ("ppt/slides/slide1.xml", "<p><a:p>Unu</a:p></p>")]);
        assert_eq!(read_attachment("s.pptx", &pptx, &temp)["content"], "--- Slide 1 ---\nUnu\n\n--- Slide 2 ---\nDoi");
        assert!(read_attachment("rupt.docx", b"not a zip", &temp)["content"].as_str().unwrap().starts_with("(Could not read the text of this DOCX file"));
    }

    #[test]
    fn a_long_document_keeps_its_beginning_in_the_chat_and_the_rest_in_a_file() {
        let temp = std::env::temp_dir().join(format!("arzeno-att-long-{}", std::process::id()));
        let word = "cuvant ".repeat(12_000);
        let docx = zip_of(&[("word/document.xml", &format!("<w:p>{word}</w:p>"))]);
        let content = read_attachment("lung.docx", &docx, &temp)["content"].as_str().unwrap().to_string();
        assert!(content.contains("The document continues: ") && content.contains("read it with read_file"), "{}", &content[content.len() - 200..]);
        let saved: Vec<_> = std::fs::read_dir(temp.join("attachments")).unwrap().collect();
        assert_eq!(saved.len(), 1);
        let _ = std::fs::remove_dir_all(&temp);
    }
}
