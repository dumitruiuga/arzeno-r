//! Port of `agent/arzeno/TurnSnapshots.ts`: per-turn checkpoints of the project folder, kept in a private git repository
//! outside the project (`<agent home>/.arzeno/snapshots/<id>`) whose work tree is the project, so files changed by shell
//! commands (which no edit tool saw) can be restored too. Nothing is ever written to the project's own repository or index.
//! It is a convenience, not a backup: ignored files, dependency folders and large media are not covered.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use sha1::{Digest, Sha1};

const TIMEOUT: Duration = Duration::from_secs(20);
const EXCLUDES: &[&str] = &[
    "node_modules/", ".venv/", "venv/", "__pycache__/", "*.pyc", ".mypy_cache/", ".pytest_cache/", ".next/", "dist/", "out/", "build/", "target/", ".git/", ".DS_Store", "*.zip", "*.7z", "*.rar", "*.tar", "*.gz", "*.iso", "*.mp4",
    "*.mov", "*.mkv", "*.avi", "*.psd", "*.exe", "*.dll", "*.bin", "*.db", "*.sqlite", "*.log",
];

pub struct TurnSnapshots {
    git_dir: PathBuf,
    project_root: PathBuf,
}

/// Files that differ between a checkpoint and now.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Changed or deleted since: they are put back.
    pub restore: Vec<String>,
    /// Created since: they are removed.
    pub remove: Vec<String>,
}

impl TurnSnapshots {
    pub fn new(project_root: &Path, data_root: &Path) -> Self {
        let id = hex::encode(Sha1::digest(project_root.to_string_lossy().to_lowercase().as_bytes()));
        Self { git_dir: data_root.join(&id[..16]), project_root: project_root.to_path_buf() }
    }

    async fn git(&self, args: &[&str]) -> (i32, String) {
        let mut command = tokio::process::Command::new("git");
        command.args(["--git-dir"]).arg(&self.git_dir).args(["--work-tree"]).arg(&self.project_root);
        command.args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "core.autocrlf=false", "-c", "user.name=arzeno", "-c", "user.email=arzeno@localhost", "-c", "commit.gpgsign=false"]).args(args);
        crate::identity::apply_tokio(&mut command);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        match tokio::time::timeout(TIMEOUT, command.output()).await {
            Ok(Ok(output)) => (output.status.code().unwrap_or(-1), String::from_utf8_lossy(&output.stdout).into_owned()),
            Ok(Err(_)) => (-2, String::new()),
            Err(_) => (-1, String::new()),
        }
    }

    async fn init(&self) -> bool {
        if !self.git_dir.join("HEAD").exists() {
            if std::fs::create_dir_all(&self.git_dir).is_err() || self.git(&["init", "-q"]).await.0 != 0 {
                return false;
            }
        }
        std::fs::create_dir_all(self.git_dir.join("info")).is_ok() && std::fs::write(self.git_dir.join("info").join("exclude"), EXCLUDES.join("\n") + "\n").is_ok()
    }

    /// Commits the current files and returns the checkpoint id; `None` when snapshots are unavailable.
    pub async fn checkpoint(&self, label: &str) -> Option<String> {
        if !self.init().await || self.git(&["add", "-A"]).await.0 != 0 {
            return None;
        }
        let label: String = label.chars().take(80).collect();
        if self.git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", if label.is_empty() { "turn" } else { &label }]).await.0 != 0 {
            return None;
        }
        let (code, head) = self.git(&["rev-parse", "HEAD"]).await;
        (code == 0).then(|| head.trim().to_string()).filter(|h| !h.is_empty())
    }

    pub async fn changed_since(&self, id: &str) -> Option<Changes> {
        if !self.init().await || self.git(&["add", "-A"]).await.0 != 0 {
            return None;
        }
        let (code, diff) = self.git(&["diff", "--cached", "--name-status", "-z", "--no-renames", id]).await;
        if code != 0 {
            return None;
        }
        let parts: Vec<&str> = diff.split('\0').filter(|p| !p.is_empty()).collect();
        let mut changes = Changes::default();
        for pair in parts.chunks(2).filter(|p| p.len() == 2) {
            if pair[0] == "A" { changes.remove.push(pair[1].to_string()) } else { changes.restore.push(pair[1].to_string()) }
        }
        Some(changes)
    }

    /// Puts the project files back as they were at the checkpoint; returns how many were restored or removed.
    pub async fn restore(&self, id: &str) -> Option<usize> {
        let changes = self.changed_since(id).await?;
        let root = std::fs::canonicalize(&self.project_root).unwrap_or_else(|_| self.project_root.clone());
        for file in &changes.remove {
            let target = root.join(file);
            // Never outside the project, whatever the repository says.
            if target.components().any(|c| matches!(c, std::path::Component::ParentDir)) || !target.starts_with(&root) {
                continue;
            }
            let _ = std::fs::remove_file(&target);
        }
        for batch in changes.restore.chunks(100) {
            let mut args = vec!["checkout", id, "--"];
            args.extend(batch.iter().map(String::as_str));
            if self.git(&args).await.0 != 0 {
                return None;
            }
        }
        Some(changes.restore.len() + changes.remove.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(name: &str) -> (TurnSnapshots, PathBuf) {
        let base = std::env::temp_dir().join(format!("arzeno-snap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        (TurnSnapshots::new(&project, &base.join("snapshots")), project)
    }

    #[tokio::test]
    async fn files_changed_by_anything_come_back_as_they_were() {
        let (snaps, project) = setup("restore");
        std::fs::write(project.join("a.txt"), "one").unwrap();
        std::fs::write(project.join("src/b.txt"), "two").unwrap();
        std::fs::create_dir_all(project.join("node_modules")).unwrap();
        std::fs::write(project.join("node_modules/dep.js"), "dep").unwrap();
        let first = snaps.checkpoint("before message 0").await.expect("git is available");
        assert_eq!(snaps.changed_since(&first).await, Some(Changes::default()), "nothing changed yet");
        // What a model and its shell commands might do.
        std::fs::write(project.join("a.txt"), "changed").unwrap();
        std::fs::remove_file(project.join("src/b.txt")).unwrap();
        std::fs::write(project.join("new.txt"), "created by a command").unwrap();
        std::fs::write(project.join("node_modules/dep.js"), "not covered").unwrap();
        let changes = snaps.changed_since(&first).await.unwrap();
        assert_eq!((changes.restore.clone(), changes.remove.clone()), (vec!["a.txt".to_string(), "src/b.txt".to_string()], vec!["new.txt".to_string()]), "dependency folders are not covered");
        assert_eq!(snaps.restore(&first).await, Some(3));
        assert_eq!((std::fs::read_to_string(project.join("a.txt")).unwrap().as_str(), std::fs::read_to_string(project.join("src/b.txt")).unwrap().as_str()), ("one", "two"));
        assert!(!project.join("new.txt").exists());
        assert_eq!(std::fs::read_to_string(project.join("node_modules/dep.js")).unwrap(), "not covered");
        // A later checkpoint is a different point in time.
        std::fs::write(project.join("a.txt"), "second state").unwrap();
        let second = snaps.checkpoint("before message 1").await.unwrap();
        assert_ne!(first, second);
        std::fs::write(project.join("a.txt"), "third").unwrap();
        assert_eq!(snaps.restore(&second).await, Some(1));
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "second state");
        assert_eq!(snaps.restore("0000000000000000000000000000000000000000").await, None, "an unknown checkpoint restores nothing");
    }

    #[tokio::test]
    async fn the_project_repository_is_never_touched() {
        let (snaps, project) = setup("private");
        std::fs::write(project.join("a.txt"), "x").unwrap();
        let status = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&project).output().unwrap();
        status(&["init", "-q"]);
        let before = std::fs::read_dir(project.join(".git")).unwrap().count();
        snaps.checkpoint("turn").await.unwrap();
        assert!(!project.join(".git").join("refs").join("heads").join("master").exists() && !project.join(".git").join("refs").join("heads").join("main").exists(), "no commit in the project's own repository");
        assert_eq!(std::fs::read_dir(project.join(".git")).unwrap().count(), before);
        assert!(String::from_utf8_lossy(&status(&["status", "--porcelain"]).stdout).contains("?? a.txt"), "its index is as the user left it");
    }
}
