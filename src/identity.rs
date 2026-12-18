//! Who the agent runs as. In a container the server runs as root (it owns the account, the sessions and the keys in the data
//! folder, which nobody else can read) while everything the agent starts (its shell, hooks, MCP servers, the browser, git)
//! runs as an ordinary user, `PUID:PGID`. Files the server itself creates in a project (an edit, an upload, an extracted
//! archive) are handed over to that user, so the agent's own commands can change them afterwards.
//!
//! Only on Unix and only when the server really is root; elsewhere this does nothing.

use std::path::Path;
use std::sync::OnceLock;

static IDENTITY: OnceLock<Option<(u32, u32)>> = OnceLock::new();

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Decides once, at start, who the agent is: `PUID`/`PGID` when the server is root, else nobody special.
pub fn init(uid: Option<u32>, gid: Option<u32>) -> Option<(u32, u32)> {
    #[cfg(unix)]
    let chosen = match (uid, gid) {
        (Some(uid), gid) if is_root() && uid != 0 => Some((uid, gid.unwrap_or(uid))),
        _ => None,
    };
    #[cfg(not(unix))]
    let chosen = {
        let _ = (uid, gid);
        None
    };
    *IDENTITY.get_or_init(|| chosen)
}

pub fn current() -> Option<(u32, u32)> {
    IDENTITY.get().copied().flatten()
}

/// Makes a process the agent starts run as the agent's user.
pub fn apply_tokio(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    if let Some((uid, gid)) = current() {
        command.uid(uid).gid(gid);
    }
    #[cfg(not(unix))]
    let _ = command;
}

pub fn apply_std(command: &mut std::process::Command) {
    #[cfg(unix)]
    if let Some((uid, gid)) = current() {
        use std::os::unix::process::CommandExt;
        command.uid(uid).gid(gid);
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// Hands one path to the agent's user (a link is left alone: it must not be followed).
pub fn claim(path: &Path) {
    #[cfg(unix)]
    if let Some((uid, gid)) = current() {
        if std::fs::symlink_metadata(path).map(|m| !m.file_type().is_symlink()).unwrap_or(false) {
            let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// A file or folder the server just created, and the folders it had to create on the way (those still owned by root, below
/// `boundary`, which is never touched).
pub fn claim_created(path: &Path, boundary: &Path) {
    #[cfg(unix)]
    if current().is_some() {
        claim(path);
        let mut folder = path.parent();
        while let Some(dir) = folder {
            if dir == boundary || !dir.starts_with(boundary) {
                break;
            }
            use std::os::unix::fs::MetadataExt;
            match std::fs::symlink_metadata(dir) {
                Ok(meta) if meta.uid() == 0 => claim(dir),
                _ => break,
            }
            folder = dir.parent();
        }
    }
    #[cfg(not(unix))]
    let _ = (path, boundary);
}

/// A new folder with everything in it (a project just made, an empty clone target).
pub fn claim_tree(path: &Path) {
    #[cfg(unix)]
    if current().is_some() {
        claim(path);
        for entry in walkdir::WalkDir::new(path).follow_links(false).into_iter().flatten() {
            claim(entry.path());
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn nothing_changes_unless_the_server_is_root_and_an_agent_user_is_set() {
        // The tests do not run as root, so the identity stays unset and every helper is a no-op.
        if !is_root() {
            assert_eq!(init(Some(1000), Some(1000)), None);
            let dir = std::env::temp_dir().join(format!("arzeno-identity-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("a/b")).unwrap();
            std::fs::write(dir.join("a/b/f.txt"), "x").unwrap();
            claim_created(&dir.join("a/b/f.txt"), &dir);
            claim_tree(&dir);
            let mut command = tokio::process::Command::new("true");
            apply_tokio(&mut command);
            assert!(dir.join("a/b/f.txt").exists());
        }
    }
}
