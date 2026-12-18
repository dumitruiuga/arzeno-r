//! Port of `server/ArchiveService.ts`: a project folder downloads as a .zip, and a .zip, .tar.gz or .tar extracts into a project.
//!
//! The server runs with more rights than the agent, so extraction trusts nothing in the archive: every entry name is cleaned
//! (no absolute paths, drive letters or `..`, no `__MACOSX`), links in a tar are never created (a zip link is just a small
//! file), each file is written through the same checked writer as the editor, and the total size and number of files are
//! limited (no "zip bomb" fills the disk).

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::file_service::{FileError, FileService};

#[derive(Debug, Clone, Copy)]
pub struct ExtractLimits {
    pub max_bytes: u64,
    pub max_entries: usize,
}

pub const DEFAULT_EXTRACT_LIMITS: ExtractLimits = ExtractLimits { max_bytes: 2 * 1024 * 1024 * 1024, max_entries: 100_000 };

/// Left out of a download unless the user asks for everything: dependencies and build output.
pub const DOWNLOAD_SKIP: &[&str] = &["node_modules", "dist", "out", "build", ".next", ".nuxt", "target", "__pycache__", ".venv", "venv", ".gradle", "bin", "obj", ".arzeno-trash"];

const CHUNK: usize = 256 * 1024;

/// A clean relative path for an archive entry, or `None` when it must be skipped.
pub fn safe_entry_path(name: &str) -> Option<String> {
    let normalized = name.replace('\\', "/");
    let mut parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.iter().any(|p| *p == ".." || p.contains('\0')) {
        return None;
    }
    if let Some(first) = parts.first() {
        let drive = first.len() == 2 && first.as_bytes()[0].is_ascii_alphabetic() && first.as_bytes()[1] == b':';
        if drive {
            parts.remove(0);
        }
    }
    if parts.is_empty() || parts[0] == "__MACOSX" {
        return None;
    }
    Some(parts.join("/"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    TarGz,
    Tar,
}

pub fn detect_format(head: &[u8]) -> Option<Format> {
    if head.len() >= 4 && head[0] == 0x50 && head[1] == 0x4b && (head[2] == 3 || head[2] == 5) && (head[3] == 4 || head[3] == 6) {
        return Some(Format::Zip);
    }
    if head.len() >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Some(Format::TarGz);
    }
    if head.len() >= 262 && &head[257..262] == b"ustar" {
        return Some(Format::Tar);
    }
    None
}

/// Name of the folder an archive extracts into: "site.tar.gz" gives "site".
pub fn archive_base_name(file: &str) -> String {
    let base = file.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string();
    let lower = base.to_lowercase();
    let stripped = [".tar.gz", ".tgz", ".zip", ".tar"].iter().find(|ext| lower.ends_with(**ext)).map(|ext| base[..base.len() - ext.len()].to_string()).unwrap_or(base);
    if stripped.is_empty() { "archive".into() } else { stripped }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub files: usize,
    pub bytes: u64,
}

#[derive(Clone)]
pub struct ArchiveService {
    files: FileService,
    limits: ExtractLimits,
}

fn bad_zip(error: impl std::fmt::Display) -> FileError {
    FileError::new(400, &format!("The zip archive could not be read: {error}"))
}

/// A date as the zip format has it (1980 to 2107).
fn zip_time(time: std::time::SystemTime) -> Option<zip::DateTime> {
    let seconds = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let (year, month, day) = crate::agent::prompt::civil_from_days((seconds / 86_400) as i64);
    let rest = seconds % 86_400;
    zip::DateTime::from_date_and_time(u16::try_from(year).ok()?, month as u8, day as u8, (rest / 3600) as u8, (rest % 3600 / 60) as u8, (rest % 60) as u8).ok()
}

impl ArchiveService {
    pub fn new(files: FileService, limits: ExtractLimits) -> Self {
        Self { files, limits }
    }

    // ===== Download =====

    /// Writes a folder of the project as a zip (its name as the top folder) and returns how many files went in. Meant for a
    /// thread of its own: `out` may block (back-pressure from a slow download). Links are skipped, so nothing outside the
    /// project can be picked up.
    pub fn zip_folder<W: Write>(&self, project_root: &Path, relative: &str, out: W, all: bool) -> Result<usize, FileError> {
        let folder = self.files.resolve(project_root, relative)?;
        if !folder.is_dir() {
            return Err(FileError::new(404, "Folder not found."));
        }
        let top = if relative.is_empty() { project_root.file_name() } else { folder.file_name() }.map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "project".into());
        let mut zip = zip::ZipWriter::new_stream(out);
        let mut count = 0;
        let mut files: Vec<PathBuf> = WalkDir::new(&folder)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !e.file_type().is_dir() || all || !DOWNLOAD_SKIP.contains(&e.file_name().to_string_lossy().as_ref()))
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        files.sort();
        let mut buffer = vec![0u8; CHUNK];
        for path in files {
            let inside = path.strip_prefix(&folder).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            // Checked like every other access: the file must really be inside the project.
            let relative_to_project = self.files.relative(project_root, &path);
            let readable = self.files.resolve(project_root, &relative_to_project).ok().and_then(|p| File::open(p).ok());
            let meta = readable.as_ref().and_then(|f| f.metadata().ok());
            let mut options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(6));
            if let Some(date) = meta.as_ref().and_then(|m| m.modified().ok()).and_then(zip_time) {
                options = options.last_modified_time(date);
            }
            if meta.as_ref().map(|m| m.len() > u32::MAX as u64).unwrap_or(false) {
                options = options.large_file(true);
            }
            zip.start_file(format!("{top}/{inside}"), options).map_err(|e| FileError::new(500, &format!("zip: {e}")))?;
            // A file that vanished or cannot be read is closed empty, the download goes on.
            if let Some(mut file) = readable {
                loop {
                    let read = match file.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    zip.write_all(&buffer[..read]).map_err(|e| FileError::new(500, &format!("zip: {e}")))?;
                }
            }
            count += 1;
        }
        zip.finish().map_err(|e| FileError::new(500, &format!("zip: {e}")))?;
        Ok(count)
    }

    // ===== Extraction =====

    /// Extracts an archive file (already on the server) into a folder of the project. On a limit or a broken archive it
    /// fails; the caller removes the half-made folder.
    pub fn extract(&self, archive: &Path, project_root: &Path, destination: &str) -> Result<Counters, FileError> {
        let mut head = [0u8; 512];
        let length = File::open(archive).and_then(|mut f| f.read(&mut head)).map_err(|e| FileError::new(400, &format!("The archive could not be read: {e}")))?;
        let format = detect_format(&head[..length]).ok_or_else(|| FileError::new(415, "Not a .zip, .tar.gz or .tar archive."))?;
        self.files.ensure_folder(project_root, destination)?;
        let mut counters = Counters::default();
        let join = |name: &str| if destination.is_empty() { name.to_string() } else { format!("{destination}/{name}") };
        match format {
            Format::Zip => self.extract_zip(archive, project_root, &join, &mut counters)?,
            Format::TarGz => self.extract_tar(Box::new(flate2::read::MultiGzDecoder::new(File::open(archive).map_err(bad_zip)?)), project_root, &join, &mut counters)?,
            Format::Tar => self.extract_tar(Box::new(File::open(archive).map_err(bad_zip)?), project_root, &join, &mut counters)?,
        }
        Ok(counters)
    }

    fn next_file(&self, counters: &mut Counters) -> Result<(), FileError> {
        counters.files += 1;
        if counters.files > self.limits.max_entries {
            return Err(FileError::new(413, &format!("The archive has more than {} files.", self.limits.max_entries)));
        }
        Ok(())
    }

    /// Copies an entry's data, counting what is really written (not what the archive claims).
    fn write_entry(&self, source: &mut dyn Read, target: &mut File, counters: &mut Counters) -> Result<(), FileError> {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = source.read(&mut buffer).map_err(|e| FileError::new(400, &format!("The archive could not be read: {e}")))?;
            if read == 0 {
                return Ok(());
            }
            counters.bytes += read as u64;
            if counters.bytes > self.limits.max_bytes {
                return Err(FileError::new(413, &format!("The archive unpacks to more than {} MB.", self.limits.max_bytes / 1_048_576)));
            }
            target.write_all(&buffer[..read]).map_err(|e| FileError::new(500, &format!("Could not write the file: {e}")))?;
        }
    }

    fn extract_zip(&self, archive: &Path, project_root: &Path, join: &dyn Fn(&str) -> String, counters: &mut Counters) -> Result<(), FileError> {
        let mut zip = zip::ZipArchive::new(File::open(archive).map_err(bad_zip)?).map_err(bad_zip)?;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).map_err(bad_zip)?;
            let raw_name = entry.name().map_err(bad_zip)?.into_owned();
            let Some(name) = safe_entry_path(&raw_name) else { continue };
            if raw_name.ends_with('/') || raw_name.ends_with('\\') || entry.is_dir() {
                self.files.ensure_folder(project_root, &join(&name))?;
                continue;
            }
            self.next_file(counters)?;
            let mut file = self.files.open_writable(project_root, &join(&name))?;
            self.write_entry(&mut entry, &mut file, counters)?;
        }
        Ok(())
    }

    /// Regular files and folders are written; everything else (links, devices) is skipped. Long names and pax paths are
    /// resolved by the reader. Data is streamed, never held whole in memory.
    fn extract_tar(&self, source: Box<dyn Read>, project_root: &Path, join: &dyn Fn(&str) -> String, counters: &mut Counters) -> Result<(), FileError> {
        let bad = |e: std::io::Error| FileError::new(400, &format!("The tar archive could not be read: {e}"));
        let mut archive = tar::Archive::new(source);
        for entry in archive.entries().map_err(bad)? {
            let mut entry = entry.map_err(bad)?;
            let raw = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            let kind = entry.header().entry_type();
            let name = safe_entry_path(&raw);
            if kind.is_file() {
                let Some(name) = name else { continue };
                self.next_file(counters)?;
                let mut file = self.files.open_writable(project_root, &join(&name))?;
                self.write_entry(&mut entry, &mut file, counters)?;
            } else if kind.is_dir() {
                if let Some(name) = name {
                    self.files.ensure_folder(project_root, &join(&name))?;
                }
            }
        }
        Ok(())
    }

    /// A project imported from "repo-main.zip" usually has one top folder: its content moves up to the project root.
    pub fn lift_single_folder(&self, project_root: &Path) -> Result<(), FileError> {
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(project_root).map_err(|e| FileError::new(500, &e.to_string()))?.flatten().collect();
        let [only] = entries.as_slice() else { return Ok(()) };
        let is_plain_folder = only.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false);
        if !is_plain_folder {
            return Ok(());
        }
        let name = only.file_name().to_string_lossy().into_owned();
        let inner = only.path();
        let moved = format!("{name}.moved");
        for child in std::fs::read_dir(&inner).map_err(|e| FileError::new(500, &e.to_string()))?.flatten() {
            let child_name = child.file_name().to_string_lossy().into_owned();
            let target = project_root.join(if child_name == name { &moved } else { &child_name });
            std::fs::rename(child.path(), target).map_err(|e| FileError::new(500, &e.to_string()))?;
        }
        std::fs::remove_dir(&inner).map_err(|e| FileError::new(500, &e.to_string()))?;
        if project_root.join(&moved).exists() {
            std::fs::rename(project_root.join(&moved), project_root.join(&name)).map_err(|e| FileError::new(500, &e.to_string()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    pub(crate) fn project(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("arzeno-archive-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("site");
        std::fs::create_dir_all(&root).unwrap();
        (base, root)
    }

    pub(crate) fn service() -> ArchiveService {
        ArchiveService::new(FileService::default(), DEFAULT_EXTRACT_LIMITS)
    }

    /// A zip with exactly these entry names (a name ending in `/` is a folder).
    pub(crate) fn make_zip(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            if name.ends_with('/') {
                zip.add_directory(name.to_string(), options).unwrap();
            } else {
                zip.start_file(name.to_string(), options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    /// A tar written by hand, so that names the tar crate would refuse (`../x`) can be tested. `kind` is the type flag.
    pub(crate) fn make_tar(entries: &[(&str, u8, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, kind, content) in entries {
            let mut header = [0u8; 512];
            header[..name.len().min(100)].copy_from_slice(&name.as_bytes()[..name.len().min(100)]);
            header[100..107].copy_from_slice(b"0000644");
            header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
            header[136..147].copy_from_slice(b"00000000000");
            header[156] = *kind;
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|b| *b as u32).sum();
            header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            header[155] = b' ';
            out.extend_from_slice(&header);
            out.extend_from_slice(content.as_bytes());
            out.extend(std::iter::repeat(0).take((512 - content.len() % 512) % 512));
        }
        out.extend(std::iter::repeat(0).take(1024));
        out
    }

    pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn read_zip(bytes: &[u8]) -> Vec<(String, String)> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap();
        (0..archive.len())
            .map(|i| {
                let mut entry = archive.by_index(i).unwrap();
                let mut text = String::new();
                let _ = entry.read_to_string(&mut text);
                (entry.name().unwrap().into_owned(), text)
            })
            .collect()
    }

    fn put(path: &Path, bytes: &[u8]) -> PathBuf {
        let archive = path.parent().unwrap().join(path.file_name().unwrap());
        std::fs::write(&archive, bytes).unwrap();
        archive
    }

    #[test]
    fn entry_names_are_cleaned_and_dangerous_ones_dropped() {
        assert_eq!(safe_entry_path("a/b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(safe_entry_path("./a//b/./c.txt").as_deref(), Some("a/b/c.txt"));
        assert_eq!(safe_entry_path("/etc/passwd").as_deref(), Some("etc/passwd"), "an absolute path becomes relative");
        assert_eq!(safe_entry_path("C:\\Windows\\win.ini").as_deref(), Some("Windows/win.ini"));
        assert_eq!(safe_entry_path("dir\\file.txt").as_deref(), Some("dir/file.txt"));
        for refused in ["../evil", "a/../../evil", "a/..", "..\\evil", "__MACOSX/x", "__MACOSX/._a", "", "/", "./", "C:", "a\0b"] {
            assert_eq!(safe_entry_path(refused), None, "{refused:?}");
        }
        assert_eq!(archive_base_name("dir/site.tar.gz"), "site");
        assert_eq!(archive_base_name("a\\Site.ZIP"), "Site");
        assert_eq!(archive_base_name("x.tgz"), "x");
        assert_eq!(archive_base_name(".zip"), "archive");
        assert_eq!(archive_base_name("plain"), "plain");
    }

    #[test]
    fn formats_are_told_by_their_first_bytes() {
        assert_eq!(detect_format(&make_zip(&[("a", "x")])), Some(Format::Zip));
        assert_eq!(detect_format(&gzip(b"x")), Some(Format::TarGz));
        assert_eq!(detect_format(&make_tar(&[("a", b'0', "x")])), Some(Format::Tar));
        assert_eq!(detect_format(b"plain text, not an archive"), None);
        assert_eq!(detect_format(b""), None);
    }

    #[test]
    fn a_folder_is_zipped_without_dependencies_or_links_unless_all_is_asked() {
        let (_, root) = project("zip");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("README.md"), "hello").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(root.join("target/out.bin"), "x").unwrap();
        std::fs::write(root.parent().unwrap().join("secret.txt"), "outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.parent().unwrap().join("secret.txt"), root.join("link.txt")).unwrap();
        let mut out = Vec::new();
        let count = service().zip_folder(&root, "", &mut out, false).unwrap();
        let entries = read_zip(&out);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["site/README.md", "site/src/main.rs"], "the project's name is the top folder; dependencies and build output are left out");
        assert_eq!(count, 2);
        assert_eq!(entries[1].1, "fn main() {}");
        let mut everything = Vec::new();
        service().zip_folder(&root, "", &mut everything, true).unwrap();
        let all: Vec<String> = read_zip(&everything).into_iter().map(|(n, _)| n).collect();
        assert!(all.contains(&"site/node_modules/pkg/index.js".to_string()) && all.contains(&"site/target/out.bin".to_string()));
        assert!(!all.iter().any(|n| n.contains("link.txt") || n.contains("secret")), "a link is never followed");
        // One folder of the project: its own name is the top folder.
        let mut only = Vec::new();
        service().zip_folder(&root, "src", &mut only, false).unwrap();
        assert_eq!(read_zip(&only).into_iter().map(|(n, _)| n).collect::<Vec<_>>(), ["src/main.rs"]);
        assert_eq!(service().zip_folder(&root, "nope", Vec::new(), false).unwrap_err().status, 404);
        assert_eq!(service().zip_folder(&root, "README.md", Vec::new(), false).unwrap_err().status, 404);
        assert_eq!(service().zip_folder(&root, "../", Vec::new(), false).unwrap_err().status, 403);
    }

    #[test]
    fn a_zip_extracts_with_its_folders_and_nothing_escapes_the_project() {
        let (base, root) = project("zipslip");
        let archive = put(&base.join("in.zip"), &make_zip(&[
            ("docs/", ""), ("docs/guide.md", "guide"), ("../evil.txt", "evil"), ("a/../../evil2.txt", "evil"), ("/abs/file.txt", "abs"),
            ("C:\\win\\file.txt", "win"), ("__MACOSX/._guide", "junk"), ("src\\win.rs", "backslash"), ("empty/", ""),
        ]));
        let counters = service().extract(&archive, &root, "site").unwrap();
        assert_eq!(counters.files, 4);
        let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
        assert_eq!((read("site/docs/guide.md").as_str(), read("site/abs/file.txt").as_str(), read("site/win/file.txt").as_str(), read("site/src/win.rs").as_str()), ("guide", "abs", "win", "backslash"));
        assert!(root.join("site/empty").is_dir() && !root.join("site/__MACOSX").exists());
        for escaped in [base.join("evil.txt"), root.join("evil.txt"), base.join("evil2.txt"), root.join("evil2.txt"), root.parent().unwrap().join("abs")] {
            assert!(!escaped.exists(), "{escaped:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_link_inside_the_project_cannot_carry_a_file_out() {
        let (base, root) = project("link");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let archive = put(&base.join("in.zip"), &make_zip(&[("out/pwned.txt", "x")]));
        let error = service().extract(&archive, &root, "").unwrap_err();
        assert_eq!(error.status, 403);
        assert!(!outside.join("pwned.txt").exists());
    }

    #[test]
    fn tar_and_tar_gz_extract_files_and_folders_and_skip_links() {
        let (base, root) = project("tar");
        let tar = make_tar(&[("pkg/", b'5', ""), ("pkg/a.txt", b'0', "alpha"), ("pkg/link", b'2', ""), ("pkg/hard", b'1', ""), ("../evil.txt", b'0', "evil"), ("/abs.txt", b'0', "abs"), ("pkg/dev", b'3', ""), ("pkg/big.txt", b'0', &"b".repeat(1000))]);
        for (name, bytes) in [("plain.tar", tar.clone()), ("packed.tar.gz", gzip(&tar))] {
            let archive = put(&base.join(name), &bytes);
            let dest = archive_base_name(name);
            let counters = service().extract(&archive, &root, &dest).unwrap();
            assert_eq!(counters.files, 3, "{name}");
            assert_eq!(std::fs::read_to_string(root.join(&dest).join("pkg/a.txt")).unwrap(), "alpha");
            assert_eq!(std::fs::read_to_string(root.join(&dest).join("abs.txt")).unwrap(), "abs");
            assert_eq!(std::fs::read_to_string(root.join(&dest).join("pkg/big.txt")).unwrap().len(), 1000, "a file longer than a block");
            assert!(!root.join(&dest).join("pkg/link").exists() && !root.join(&dest).join("pkg/hard").exists() && !root.join(&dest).join("pkg/dev").exists(), "links and devices are skipped");
            assert!(!base.join("evil.txt").exists() && !root.join("evil.txt").exists());
        }
        // A tar made by a real tool, with a long name.
        let mut builder = tar::Builder::new(Vec::new());
        let long = format!("deep/{}/file.txt", "d".repeat(150));
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        builder.append_data(&mut header, &long, &b"long"[..]).unwrap();
        let archive = put(&base.join("real.tar"), &builder.into_inner().unwrap());
        service().extract(&archive, &root, "real").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("real").join(&long)).unwrap(), "long");
    }

    #[test]
    fn limits_stop_a_bomb_and_a_flood_and_unknown_or_broken_archives_are_refused() {
        let (base, root) = project("limits");
        let small = ArchiveService::new(FileService::default(), ExtractLimits { max_bytes: 1_000_000, max_entries: 3 });
        // Five megabytes that compress to almost nothing, in an archive that declares only a few bytes.
        let bomb = put(&base.join("bomb.zip"), &make_zip(&[("zeros.bin", &"\0".repeat(5_000_000))]));
        let error = small.extract(&bomb, &root, "bomb").unwrap_err();
        assert_eq!((error.status, error.message.as_str()), (413, "The archive unpacks to more than 0 MB."), "{}", error.message);
        let flood = put(&base.join("flood.zip"), &make_zip(&[("1", "x"), ("2", "x"), ("3", "x"), ("4", "x")]));
        assert_eq!(small.extract(&flood, &root, "flood").unwrap_err().message, "The archive has more than 3 files.");
        let tar_flood = put(&base.join("flood.tar"), &make_tar(&[("1", b'0', "x"), ("2", b'0', "x"), ("3", b'0', "x"), ("4", b'0', "x")]));
        assert_eq!(small.extract(&tar_flood, &root, "flood2").unwrap_err().status, 413);
        let notes = put(&base.join("notes.txt"), b"just text");
        assert_eq!(service().extract(&notes, &root, "x").unwrap_err().status, 415);
        let truncated = {
            let zip = make_zip(&[("a.txt", "hello world")]);
            put(&base.join("cut.zip"), &zip[..zip.len() / 2])
        };
        let broken = service().extract(&truncated, &root, "cut").unwrap_err();
        assert!(broken.status == 400 && broken.message.starts_with("The zip archive could not be read"), "{}", broken.message);
        let bad_gz = put(&base.join("bad.tar.gz"), &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3]);
        assert_eq!(service().extract(&bad_gz, &root, "bad").unwrap_err().status, 400);
        assert_eq!(service().extract(&base.join("missing.zip"), &root, "m").unwrap_err().status, 400);
    }

    #[test]
    fn a_single_top_folder_moves_up_to_the_project_root() {
        let (_, root) = project("lift");
        std::fs::create_dir_all(root.join("repo-main/src")).unwrap();
        std::fs::write(root.join("repo-main/README.md"), "r").unwrap();
        std::fs::write(root.join("repo-main/src/a.rs"), "a").unwrap();
        service().lift_single_folder(&root).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("README.md")).unwrap(), "r");
        assert!(root.join("src/a.rs").exists() && !root.join("repo-main").exists());
        // A folder that holds a folder of its own name keeps it.
        let (_, nested) = project("lift-nested");
        std::fs::create_dir_all(nested.join("app/app")).unwrap();
        std::fs::write(nested.join("app/app/x.txt"), "x").unwrap();
        std::fs::write(nested.join("app/top.txt"), "t").unwrap();
        service().lift_single_folder(&nested).unwrap();
        assert!(nested.join("app/x.txt").exists() && nested.join("top.txt").exists() && !nested.join("app/app").exists());
        // Two entries, or a single file: nothing moves.
        let (_, two) = project("lift-two");
        std::fs::create_dir_all(two.join("a")).unwrap();
        std::fs::write(two.join("b.txt"), "b").unwrap();
        service().lift_single_folder(&two).unwrap();
        assert!(two.join("a").is_dir() && two.join("b.txt").exists());
        let (_, file_only) = project("lift-file");
        std::fs::write(file_only.join("only.txt"), "o").unwrap();
        service().lift_single_folder(&file_only).unwrap();
        assert!(file_only.join("only.txt").exists());
    }
}
