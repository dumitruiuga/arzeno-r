//! Port of `server/FileService.ts`: browse, read, save and change the files of a project for the editor.
//!
//! Every path is relative to a project folder and must stay in it, also through links. (The TypeScript server also
//! re-checks each open file descriptor through /proc on Linux; that second check is not ported yet.)

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sha1::{Digest, Sha1};

const FIND_RESULTS: usize = 200;
const FIND_SCANNED: usize = 50_000;

pub const IGNORED_DIRECTORIES: &[&str] = &[
    "node_modules", ".git", "dist", "out", "build", ".next", ".nuxt", "target", "__pycache__", ".venv", "venv", ".gradle", ".idea", "bin", "obj", ".arzeno-trash",
];

pub fn image_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeEntry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: f64,
    pub link: bool,
    pub ignored: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind")]
pub enum ReadResult {
    #[serde(rename = "text")]
    Text { path: String, content: String, etag: String, eol: &'static str, bom: bool, size: u64, mtime: f64 },
    #[serde(rename = "image")]
    Image { path: String, etag: String, size: u64, mtime: f64 },
    #[serde(rename = "binary")]
    Binary { path: String, etag: String, size: u64, mtime: f64 },
    #[serde(rename = "too-large")]
    TooLarge { path: String, etag: String, size: u64, mtime: f64 },
}

#[derive(Debug, Clone, Serialize)]
pub struct WriteResult {
    pub etag: String,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct FileError {
    pub status: u16,
    pub message: String,
    /// Extra fields of the error body (a 409 carries the version on disk).
    pub detail: Option<Value>,
}

impl FileError {
    pub fn new(status: u16, message: &str) -> Self {
        Self { status, message: message.into(), detail: None }
    }
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for FileError {}

/// A file opened for download.
pub struct Download {
    pub path: PathBuf,
    pub size: u64,
    pub name: String,
    pub content_type: Option<&'static str>,
}

#[derive(Clone)]
pub struct FileService {
    max_edit_bytes: u64,
    max_upload_bytes: u64,
    trash_root: Option<PathBuf>,
}

impl Default for FileService {
    fn default() -> Self {
        Self { max_edit_bytes: 20 * 1024 * 1024, max_upload_bytes: 100 * 1024 * 1024, trash_root: None }
    }
}

fn io_error(error: &std::io::Error, missing: &str) -> FileError {
    match error.kind() {
        std::io::ErrorKind::NotFound => FileError::new(404, missing),
        std::io::ErrorKind::PermissionDenied => FileError::new(403, "Permission denied."),
        _ => FileError::new(400, "The operation failed."),
    }
}

pub fn etag_of(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

pub fn looks_binary(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(8000)];
    if sample.contains(&0) {
        return true;
    }
    // Mostly invalid UTF-8 is binary; a stray byte in a text file is not.
    let decoded = String::from_utf8_lossy(sample);
    let replaced = decoded.matches('\u{FFFD}').count();
    !sample.is_empty() && replaced as f64 / sample.len() as f64 > 0.1
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

fn is_inside(candidate: &Path, base: &Path) -> bool {
    candidate.starts_with(base)
}

impl FileService {
    pub fn new(max_edit_bytes: u64, max_upload_bytes: u64) -> Self {
        Self { max_edit_bytes, max_upload_bytes, trash_root: None }
    }

    /// Where deleted files go (a folder on the same volume).
    pub fn with_trash(mut self, root: PathBuf) -> Self {
        self.trash_root = Some(root);
        self
    }

    pub fn upload_limit(&self) -> u64 {
        self.max_upload_bytes
    }

    /// The absolute path of `relative` inside `project_root`, refusing anything that leaves it (also through links).
    pub fn resolve(&self, project_root: &Path, relative: &str) -> Result<PathBuf, FileError> {
        if relative.contains('\0') || relative.len() > 4096 {
            return Err(FileError::new(400, "Invalid path."));
        }
        let outside = || FileError::new(403, "That path is outside the project.");
        let mut target = project_root.to_path_buf();
        let cleaned = relative.replace('\\', "/");
        for part in cleaned.trim_start_matches('/').split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if target == project_root || !target.pop() || !is_inside(&target, project_root) {
                        return Err(outside());
                    }
                }
                // A drive letter or stream name inside a segment would leave the folder on Windows.
                _ if part.contains(':') && cfg!(windows) => return Err(outside()),
                _ => target.push(part),
            }
        }
        // Resolve links at the nearest existing ancestor, and require it to stay inside the real root.
        let real_root = project_root.canonicalize().map_err(|_| FileError::new(404, "Project not found."))?;
        let mut existing = target.clone();
        while !existing.exists() && existing != project_root {
            if !existing.pop() {
                break;
            }
        }
        let real = existing.canonicalize().unwrap_or_else(|_| existing.clone());
        if !is_inside(&real, &real_root) {
            return Err(FileError::new(403, "That path leads outside the project through a link."));
        }
        Ok(target)
    }

    pub fn relative(&self, project_root: &Path, absolute: &Path) -> String {
        absolute.strip_prefix(project_root).unwrap_or(absolute).components().filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        }).collect::<Vec<_>>().join("/")
    }

    pub fn tree(&self, project_root: &Path, directory: &str) -> Result<Vec<TreeEntry>, FileError> {
        let folder = self.resolve(project_root, directory)?;
        let entries = std::fs::read_dir(&folder).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { FileError::new(404, "Folder not found.") } else { FileError::new(400, if folder.is_file() { "Not a folder." } else { "Folder not found." }) }
        })?;
        let mut result = Vec::new();
        for entry in entries.flatten().take(5000) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let absolute = entry.path();
            let link = entry.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            let meta = std::fs::metadata(&absolute).ok();
            let mut dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            // A link is shown, but only as a folder when it stays inside the project.
            if link && dir && self.resolve(project_root, &self.relative(project_root, &absolute)).is_err() {
                dir = false;
            }
            result.push(TreeEntry {
                ignored: dir && IGNORED_DIRECTORIES.contains(&name.as_str()),
                path: self.relative(project_root, &absolute),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                mtime: meta.as_ref().map(mtime_ms).unwrap_or(0.0),
                name,
                dir,
                link,
            });
        }
        result.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| natural_key(&a.name).cmp(&natural_key(&b.name))));
        Ok(result)
    }

    fn read_verified(&self, target: &Path) -> Result<(Option<Vec<u8>>, String, std::fs::Metadata), FileError> {
        let meta = std::fs::metadata(target).map_err(|e| io_error(&e, "File not found."))?;
        if meta.is_dir() {
            return Err(FileError::new(400, "That is a folder."));
        }
        if meta.len() > self.max_edit_bytes {
            // Too large for the editor: an etag from size and time is enough to notice changes.
            let etag = format!("size-{}-{}", meta.len(), mtime_ms(&meta).round() as i64);
            return Ok((None, etag, meta));
        }
        let data = std::fs::read(target).map_err(|e| io_error(&e, "File not found."))?;
        let etag = etag_of(&data);
        Ok((Some(data), etag, meta))
    }

    pub fn read(&self, project_root: &Path, relative: &str) -> Result<ReadResult, FileError> {
        let target = self.resolve(project_root, relative)?;
        let shown = self.relative(project_root, &target);
        let (content, etag, meta) = self.read_verified(&target)?;
        let (size, mtime) = (meta.len(), mtime_ms(&meta));
        if image_type(&target).is_some() {
            return Ok(ReadResult::Image { path: shown, etag, size, mtime });
        }
        let Some(data) = content else { return Ok(ReadResult::TooLarge { path: shown, etag, size, mtime }) };
        if looks_binary(&data) {
            return Ok(ReadResult::Binary { path: shown, etag, size, mtime });
        }
        let mut text = String::from_utf8_lossy(&data).into_owned();
        let bom = text.starts_with('\u{feff}');
        if bom {
            text.remove(0);
        }
        let crlf = text.matches("\r\n").count();
        let lf = text.matches('\n').count() - crlf;
        // The editor works in \n; the file's own line ending comes back on save.
        Ok(ReadResult::Text { path: shown, content: text.replace("\r\n", "\n"), etag, eol: if crlf > lf { "crlf" } else { "lf" }, bom, size, mtime })
    }

    /// Saves `content` (with \n line endings) when the file on disk still has `etag` (None: the file must not exist
    /// yet). Otherwise 409 with the current version, so the editor can show both.
    pub fn write(&self, project_root: &Path, relative: &str, content: &str, etag: Option<&str>, crlf: bool, bom: bool) -> Result<WriteResult, FileError> {
        let target = self.resolve(project_root, relative)?;
        let exists = target.exists();
        if exists && target.is_dir() {
            return Err(FileError::new(400, "That is a folder."));
        }
        if exists {
            let (current, current_etag, _) = self.read_verified(&target)?;
            if Some(current_etag.as_str()) != etag {
                let disk = current.filter(|d| !looks_binary(d)).map(|d| String::from_utf8_lossy(&d).trim_start_matches('\u{feff}').replace("\r\n", "\n"));
                let mut error = FileError::new(409, "The file changed on disk since you opened it.");
                error.detail = Some(serde_json::json!({ "etag": current_etag, "content": disk }));
                return Err(error);
            }
            // The editor shows such a file with replacement characters; saving those would destroy the original letters.
            if current.is_some_and(|d| std::str::from_utf8(&d).is_err()) {
                return Err(FileError::new(400, "This file is not UTF-8 text (it may use an older encoding such as Windows-1250). Saving it here would damage it, so it was not saved."));
            }
        } else if etag.is_some() {
            let mut error = FileError::new(409, "The file was deleted on disk since you opened it.");
            error.detail = Some(serde_json::json!({ "etag": null }));
            return Err(error);
        }
        let normalized = content.replace("\r\n", "\n");
        let text = if crlf { normalized.replace('\n', "\r\n") } else { normalized };
        let data = if bom { format!("\u{feff}{text}") } else { text }.into_bytes();
        if data.len() as u64 > self.max_edit_bytes {
            return Err(FileError::new(413, "The file is too large to save from the editor."));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
        }
        std::fs::write(&target, &data).map_err(|e| io_error(&e, "Could not write the file."))?;
        if !exists {
            crate::identity::claim_created(&target, project_root);
        }
        Ok(WriteResult { etag: etag_of(&data), created: !exists })
    }

    pub fn create_file(&self, project_root: &Path, relative: &str) -> Result<(), FileError> {
        let target = self.resolve(project_root, relative)?;
        if target.exists() {
            return Err(FileError::new(409, "Something with that name already exists."));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
        }
        std::fs::write(&target, b"").map_err(|e| io_error(&e, "Could not write the file."))?;
        crate::identity::claim_created(&target, project_root);
        Ok(())
    }

    pub fn create_folder(&self, project_root: &Path, relative: &str) -> Result<(), FileError> {
        let target = self.resolve(project_root, relative)?;
        if target.exists() {
            return Err(FileError::new(409, "Something with that name already exists."));
        }
        std::fs::create_dir_all(&target).map_err(|e| io_error(&e, "Folder not found."))?;
        crate::identity::claim_created(&target, project_root);
        Ok(())
    }

    pub fn rename(&self, project_root: &Path, from: &str, to: &str) -> Result<(), FileError> {
        let source = self.resolve(project_root, from)?;
        let target = self.resolve(project_root, to)?;
        if source == project_root {
            return Err(FileError::new(400, "The project folder itself cannot be renamed here."));
        }
        if !source.exists() {
            return Err(FileError::new(404, "Not found."));
        }
        // On a case-insensitive volume readme.md -> README.md "exists" already: it is the same file, not a clash.
        let target_exists = target.exists();
        let case_only = target_exists
            && source != target
            && source.to_string_lossy().to_lowercase() == target.to_string_lossy().to_lowercase()
            && source.canonicalize().ok() == target.canonicalize().ok();
        if target_exists && !case_only {
            return Err(FileError::new(409, "Something with that name already exists."));
        }
        if !case_only && is_inside(&target, &source) {
            return Err(FileError::new(400, "A folder cannot move into itself."));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
        }
        std::fs::rename(&source, &target).map_err(|e| io_error(&e, "Not found."))
    }

    /// Moves a file or folder to the trash (kept with the deleted projects), never deletes it outright.
    /// Returns the trash entry, which `restore` takes.
    pub fn remove(&self, project_root: &Path, project_name: &str, relative: &str) -> Result<String, FileError> {
        let target = self.resolve(project_root, relative)?;
        if target == project_root {
            return Err(FileError::new(400, "Delete the project from the project list instead."));
        }
        if !target.exists() && std::fs::symlink_metadata(&target).is_err() {
            return Err(FileError::new(404, "Not found."));
        }
        let entry = format!("{project_name}-files-{}", crate::server::auth::now_ms());
        let destination = self.trash(project_root).join(&entry).join(self.relative(project_root, &target));
        std::fs::create_dir_all(destination.parent().unwrap()).map_err(|e| io_error(&e, "Not found."))?;
        std::fs::rename(&target, &destination).map_err(|e| io_error(&e, "Not found."))?;
        Ok(entry)
    }

    fn trash(&self, project_root: &Path) -> PathBuf {
        self.trash_root.clone().unwrap_or_else(|| project_root.parent().unwrap_or(project_root).join(".arzeno-trash"))
    }

    /// Brings back what `remove` moved to the trash entry `trash`; never over something that took its place.
    pub fn restore(&self, project_root: &Path, project_name: &str, relative: &str, trash: &str) -> Result<(), FileError> {
        let stamp = trash.strip_prefix(&format!("{project_name}-files-")).unwrap_or("");
        if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'T' | b'Z' | b'-')) {
            return Err(FileError::new(400, "Not a trash entry of this project."));
        }
        let gone = || FileError::new(404, "It is no longer in the trash.");
        let entry = self.trash(project_root).join(trash);
        if !std::fs::symlink_metadata(&entry).is_ok_and(|m| m.is_dir()) {
            return Err(gone());
        }
        let source = self.resolve(&entry, relative)?;
        let target = self.resolve(project_root, relative)?;
        if source == entry || std::fs::symlink_metadata(&source).is_err() {
            return Err(gone());
        }
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(FileError::new(409, "Something with that name already exists."));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
            crate::identity::claim_created(parent, project_root);
        }
        std::fs::rename(&source, &target).map_err(|e| io_error(&e, "Not found."))
    }

    /// Copies a file or folder inside the project. Links are left out, as in downloads.
    pub fn copy(&self, project_root: &Path, from: &str, to: &str) -> Result<(), FileError> {
        let source = self.resolve(project_root, from)?;
        let target = self.resolve(project_root, to)?;
        if source == project_root {
            return Err(FileError::new(400, "The project folder itself cannot be copied here."));
        }
        if !source.exists() {
            return Err(FileError::new(404, "Not found."));
        }
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(FileError::new(409, "Something with that name already exists."));
        }
        if is_inside(&target, &source) {
            return Err(FileError::new(400, "A folder cannot be copied into itself."));
        }
        if let Some(parent) = target.parent() {
            self.ensure_folder(project_root, &self.relative(project_root, parent))?;
        }
        for item in walkdir::WalkDir::new(&source).follow_links(false).follow_root_links(true) {
            let item = item.map_err(|_| FileError::new(400, "The operation failed."))?;
            let inner = item.path().strip_prefix(&source).unwrap_or(item.path());
            let place = if inner.as_os_str().is_empty() { target.clone() } else { target.join(inner) };
            // Checked for every item: a link swapped in meanwhile must not lead out of the project.
            self.resolve(project_root, &self.relative(project_root, item.path()))?;
            self.resolve(project_root, &self.relative(project_root, &place))?;
            if item.file_type().is_dir() {
                std::fs::create_dir(&place).map_err(|e| io_error(&e, "Folder not found."))?;
            } else if item.file_type().is_file() {
                std::fs::copy(item.path(), &place).map_err(|e| io_error(&e, "Not found."))?;
            } else {
                continue;
            }
            crate::identity::claim_created(&place, project_root);
        }
        Ok(())
    }

    /// Files and folders whose path has every word of `query` (any case), without going into ignored folders or links.
    /// The flag says that there may be more.
    pub fn find(&self, project_root: &Path, query: &str) -> (Vec<TreeEntry>, bool) {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut entries = Vec::new();
        if words.is_empty() {
            return (entries, false);
        }
        let mut queue = std::collections::VecDeque::from([project_root.to_path_buf()]);
        let mut seen = 0;
        while let Some(folder) = queue.pop_front() {
            let Ok(found) = std::fs::read_dir(&folder) else { continue };
            for entry in found.flatten() {
                seen += 1;
                if seen > FIND_SCANNED {
                    return (entries, true);
                }
                let (name, absolute) = (entry.file_name().to_string_lossy().into_owned(), entry.path());
                let kind = entry.file_type().ok();
                let dir = kind.is_some_and(|k| k.is_dir());
                let ignored = dir && IGNORED_DIRECTORIES.contains(&name.as_str());
                if dir && !ignored {
                    queue.push_back(absolute.clone());
                }
                let path = self.relative(project_root, &absolute);
                let lower = path.to_lowercase();
                if !words.iter().all(|w| lower.contains(w)) {
                    continue;
                }
                if entries.len() >= FIND_RESULTS {
                    return (entries, true);
                }
                let meta = std::fs::symlink_metadata(&absolute).ok();
                entries.push(TreeEntry { size: meta.as_ref().map(|m| m.len()).unwrap_or(0), mtime: meta.as_ref().map(mtime_ms).unwrap_or(0.0), link: kind.is_some_and(|k| k.is_symlink()), name, path, dir, ignored });
            }
        }
        (entries, false)
    }

    /// Creates a folder (and its parents) inside the project.
    pub fn ensure_folder(&self, project_root: &Path, relative: &str) -> Result<(), FileError> {
        let target = self.resolve(project_root, relative)?;
        if target.exists() {
            return if target.is_dir() { Ok(()) } else { Err(FileError::new(409, &format!("{relative} is a file."))) };
        }
        std::fs::create_dir_all(&target).map_err(|e| io_error(&e, "Folder not found."))?;
        crate::identity::claim_created(&target, project_root);
        // Checked again once it exists: a link swapped in meanwhile must not lead out of the project.
        self.resolve(project_root, relative).map(|_| ())
    }

    /// Opens a file for writing (created, or emptied when it exists), creating its folders. For writers that stream, such
    /// as archive extraction: the path is checked like every other access.
    pub fn open_writable(&self, project_root: &Path, relative: &str) -> Result<std::fs::File, FileError> {
        let target = self.resolve(project_root, relative)?;
        if target.is_dir() {
            return Err(FileError::new(409, &format!("{relative} is a folder.")));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
        }
        self.resolve(project_root, relative)?;
        let file = std::fs::File::create(&target).map_err(|e| io_error(&e, "Could not write the file."))?;
        crate::identity::claim_created(&target, project_root);
        Ok(file)
    }

    pub fn open_for_download(&self, project_root: &Path, relative: &str) -> Result<Download, FileError> {
        let target = self.resolve(project_root, relative)?;
        let meta = std::fs::metadata(&target).map_err(|e| io_error(&e, "File not found."))?;
        if !meta.is_file() {
            return Err(FileError::new(400, "Not a file."));
        }
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Download { content_type: image_type(&target), path: target, size: meta.len(), name })
    }

    /// Where an upload goes; refuses existing files unless `overwrite`.
    pub fn upload_target(&self, project_root: &Path, directory: &str, name: &str, overwrite: bool) -> Result<PathBuf, FileError> {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." || name.len() > 255 {
            return Err(FileError::new(400, "Invalid file name."));
        }
        let joined = if directory.is_empty() { name.to_string() } else { format!("{}/{name}", directory.trim_end_matches('/')) };
        let target = self.resolve(project_root, &joined)?;
        if !overwrite && target.exists() {
            return Err(FileError::new(409, &format!("{name} already exists.")));
        }
        Ok(target)
    }

    /// Writes an upload into place through a temporary file next to it, so a failure leaves nothing half-written.
    pub fn save_upload(&self, project_root: &Path, target: &Path, data: &[u8]) -> Result<u64, FileError> {
        if data.len() as u64 > self.max_upload_bytes {
            return Err(FileError::new(413, &format!("Uploads are limited to {} MB.", self.max_upload_bytes / 1_048_576)));
        }
        let parent = target.parent().ok_or_else(|| FileError::new(400, "Invalid file name."))?;
        std::fs::create_dir_all(parent).map_err(|e| io_error(&e, "Folder not found."))?;
        let temporary = parent.join(format!(".{}.{}.upload", target.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
        let written = std::fs::File::create(&temporary).and_then(|mut f| f.write_all(data).and_then(|_| f.flush()));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temporary);
            return Err(io_error(&error, "Folder not found."));
        }
        // Re-check after the write: the folder may have been swapped for a link in the meantime.
        if let Err(error) = self.resolve(project_root, &self.relative(project_root, target)) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        std::fs::rename(&temporary, target).map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            io_error(&e, "Folder not found.")
        })?;
        crate::identity::claim_created(target, project_root);
        Ok(data.len() as u64)
    }
}

/// Case-insensitive name with digit runs compared as numbers (file2 before file10), like `localeCompare` with numeric.
fn natural_key(name: &str) -> Vec<(u8, String, u64)> {
    let mut key = Vec::new();
    let mut digits = String::new();
    let mut letters = String::new();
    let flush_letters = |letters: &mut String, key: &mut Vec<(u8, String, u64)>| {
        if !letters.is_empty() {
            key.push((1, letters.to_lowercase(), 0));
            letters.clear();
        }
    };
    for c in name.chars() {
        if c.is_ascii_digit() {
            flush_letters(&mut letters, &mut key);
            digits.push(c);
        } else {
            if !digits.is_empty() {
                key.push((0, String::new(), digits.parse().unwrap_or(u64::MAX)));
                digits.clear();
            }
            letters.push(c);
        }
    }
    flush_letters(&mut letters, &mut key);
    if !digits.is_empty() {
        key.push((0, String::new(), digits.parse().unwrap_or(u64::MAX)));
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("arzeno-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project/src")).unwrap();
        std::fs::write(root.join("secret.txt"), "secret").unwrap();
        root.join("project")
    }

    #[test]
    fn resolve_keeps_paths_inside() {
        let root = project("resolve");
        let files = FileService::default();
        assert!(files.resolve(&root, "src/a.txt").is_ok());
        assert!(files.resolve(&root, "src/../b.txt").is_ok(), "a .. that stays inside is fine");
        assert!(files.resolve(&root, "/src/a.txt").is_ok(), "a leading slash is relative to the project");
        for bad in ["..", "../secret.txt", "src/../../secret.txt", "..\\secret.txt", "a/../../x"] {
            assert_eq!(files.resolve(&root, bad).unwrap_err().status, 403, "{bad}");
        }
        assert_eq!(files.resolve(&root, "a\0b").unwrap_err().status, 400);
    }

    #[test]
    fn files_are_copied_found_and_brought_back_from_the_trash() {
        let root = project("manage");
        let files = FileService::default();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        for file in ["src/Main.ts", "src/deep/main.test.ts", "node_modules/pkg/main.js"] {
            std::fs::write(root.join(file), file).unwrap();
        }
        files.copy(&root, "src", "copy/src").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("copy/src/deep/main.test.ts")).unwrap(), "src/deep/main.test.ts");
        files.copy(&root, "src/Main.ts", "Main copy.ts").unwrap();
        assert_eq!(files.copy(&root, "src/Main.ts", "Main copy.ts").unwrap_err().status, 409);
        assert_eq!(files.copy(&root, "src", "src/inside").unwrap_err().status, 400);
        assert_eq!(files.copy(&root, "src", "../out").unwrap_err().status, 403);

        let found: Vec<String> = files.find(&root, "MAIN src").0.into_iter().map(|e| e.path).collect();
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(files.find(&root, " ").0.is_empty() && !files.find(&root, "node_modules").0.iter().any(|e| e.path.contains('/')));

        let trash = files.remove(&root, "manage", "src/deep").unwrap();
        assert!(!root.join("src/deep").exists());
        assert_eq!(files.restore(&root, "other", "src/deep", &trash).unwrap_err().status, 400);
        assert_eq!(files.restore(&root, "manage", "src/deep", "manage-files-../..").unwrap_err().status, 400);
        assert_eq!(files.restore(&root, "manage", "../x", &trash).unwrap_err().status, 403);
        files.restore(&root, "manage", "src/deep", &trash).unwrap();
        assert!(root.join("src/deep/main.test.ts").exists());
        assert_eq!(files.restore(&root, "manage", "src/deep", &trash).unwrap_err().status, 404);
    }

    #[test]
    fn tree_sorts_folders_first_and_numbers_naturally() {
        let root = project("tree");
        let files = FileService::default();
        for name in ["file10.txt", "file2.txt", "B.txt", "a.txt"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        let tree = files.tree(&root, "").unwrap();
        let names: Vec<&str> = tree.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["node_modules", "src", "a.txt", "B.txt", "file2.txt", "file10.txt"]);
        assert!(tree[0].ignored && !tree[1].ignored);
        assert_eq!(files.tree(&root, "src/x").unwrap_err().status, 404);
    }

    #[test]
    fn read_normalises_line_endings_and_bom() {
        let root = project("read");
        let files = FileService::default();
        std::fs::write(root.join("w.txt"), "\u{feff}a\r\nb\r\n").unwrap();
        let ReadResult::Text { content, eol, bom, etag, .. } = files.read(&root, "w.txt").unwrap() else { panic!("text") };
        assert_eq!((content.as_str(), eol, bom), ("a\nb\n", "crlf", true));
        assert_eq!(etag.len(), 40);
        std::fs::write(root.join("b.bin"), [0u8, 1, 2]).unwrap();
        assert!(matches!(files.read(&root, "b.bin").unwrap(), ReadResult::Binary { .. }));
        std::fs::write(root.join("p.png"), [1u8, 2]).unwrap();
        assert!(matches!(files.read(&root, "p.png").unwrap(), ReadResult::Image { .. }));
        assert_eq!(files.read(&root, "src").unwrap_err().status, 400);
        assert_eq!(files.read(&root, "none.txt").unwrap_err().status, 404);
        let small = FileService::new(4, 10);
        std::fs::write(root.join("big.txt"), "123456").unwrap();
        assert!(matches!(small.read(&root, "big.txt").unwrap(), ReadResult::TooLarge { .. }));
    }

    #[test]
    fn write_checks_the_etag_and_keeps_the_line_endings() {
        let root = project("write");
        let files = FileService::default();
        let created = files.write(&root, "n/new.txt", "a\nb\n", None, true, true).unwrap();
        assert!(created.created);
        assert_eq!(std::fs::read(root.join("n/new.txt")).unwrap(), b"\xef\xbb\xbfa\r\nb\r\n");
        // Saving again without the etag, or with an old one, is a conflict that carries the disk version.
        let clash = files.write(&root, "n/new.txt", "x", None, false, false).unwrap_err();
        assert_eq!(clash.status, 409);
        assert_eq!(clash.detail.as_ref().unwrap()["content"], "a\nb\n");
        let saved = files.write(&root, "n/new.txt", "c\n", Some(&created.etag), false, false).unwrap();
        assert!(!saved.created && saved.etag != created.etag);
        // A deleted file that the editor still has an etag for.
        assert_eq!(files.write(&root, "gone.txt", "x", Some("abc"), false, false).unwrap_err().status, 409);
        assert_eq!(files.write(&root, "src", "x", None, false, false).unwrap_err().status, 400);
        assert_eq!(files.write(&root, "../secret.txt", "x", None, false, false).unwrap_err().status, 403);
        assert_eq!(std::fs::read_to_string(root.parent().unwrap().join("secret.txt")).unwrap(), "secret");
    }

    #[test]
    fn create_rename_and_remove() {
        let root = project("ops");
        let files = FileService::default().with_trash(root.parent().unwrap().join("trash"));
        files.create_file(&root, "a/b.txt").unwrap();
        assert_eq!(files.create_file(&root, "a/b.txt").unwrap_err().status, 409);
        files.create_folder(&root, "dir/sub").unwrap();
        files.rename(&root, "a/b.txt", "dir/c.txt").unwrap();
        assert!(root.join("dir/c.txt").exists() && !root.join("a/b.txt").exists());
        assert_eq!(files.rename(&root, "dir", "dir/sub/dir").unwrap_err().status, 400, "not into itself");
        assert_eq!(files.rename(&root, "", "x").unwrap_err().status, 400);
        assert_eq!(files.rename(&root, "nope", "x").unwrap_err().status, 404);
        files.remove(&root, "proj", "dir/c.txt").unwrap();
        assert!(!root.join("dir/c.txt").exists(), "moved to the trash, not deleted");
        assert!(std::fs::read_dir(root.parent().unwrap().join("trash")).unwrap().next().is_some());
        assert_eq!(files.remove(&root, "proj", "").unwrap_err().status, 400);
    }

    #[test]
    fn uploads_land_whole_or_not_at_all() {
        let root = project("upload");
        let files = FileService::new(1024, 8);
        assert_eq!(files.upload_target(&root, "", "../x", false).unwrap_err().status, 400);
        assert_eq!(files.upload_target(&root, "", "a/b", false).unwrap_err().status, 400);
        let target = files.upload_target(&root, "up", "f.bin", false).unwrap();
        assert_eq!(files.save_upload(&root, &target, b"12345").unwrap(), 5);
        assert_eq!(files.upload_target(&root, "up", "f.bin", false).unwrap_err().status, 409);
        assert!(files.upload_target(&root, "up", "f.bin", true).is_ok());
        assert_eq!(files.save_upload(&root, &target, b"123456789").unwrap_err().status, 413);
        assert_eq!(std::fs::read(&target).unwrap(), b"12345", "a refused upload leaves the old file");
        assert_eq!(std::fs::read_dir(root.join("up")).unwrap().count(), 1, "no temporary file is left");
    }
}
