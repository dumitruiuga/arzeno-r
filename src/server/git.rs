//! Port of `server/GitService.ts` and `server/GitCredentials.ts`: the Git panel (status, commit, pull, push) and the
//! access tokens for private repositories.
//!
//! Commands run with the agent's HOME, so they use the same saved token and author name as the agent's own git in its
//! shell. Arguments go straight to git (no shell); paths come after `--`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::http::{percent_decode_path, percent_encode};

#[derive(Debug, Clone)]
pub struct GitError {
    pub status: u16,
    pub message: String,
}

impl GitError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for GitError {}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GitFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Index (staged) and work tree letters, as in `git status --short`.
    pub index: String,
    pub worktree: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedStatus {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<GitFile>,
}

pub struct RunResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl RunResult {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }
    fn combined(&self) -> String {
        [self.stdout.as_str(), self.stderr.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("\n").trim().to_string()
    }
}

#[derive(Clone)]
pub struct GitService {
    binary: String,
    home: PathBuf,
    temp: PathBuf,
}

impl GitService {
    pub fn new(home: PathBuf) -> Self {
        Self { binary: "git".into(), home, temp: std::env::temp_dir() }
    }

    /// The agent's temp folder, for git and its hooks.
    pub fn with_temp(mut self, temp: PathBuf) -> Self {
        self.temp = temp;
        self
    }

    pub async fn run(&self, cwd: &Path, args: &[&str], timeout: Duration) -> Result<RunResult, GitError> {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .current_dir(cwd)
            // Repository hooks run here: none of the server's own settings or secrets reach them.
            .env_clear()
            .envs(crate::config::agent_environment(&self.home, &self.temp))
            .env("USERPROFILE", &self.home)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "echo")
            .env("GIT_EDITOR", "true")
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::identity::apply_tokio(&mut command);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|e| GitError::new(500, format!("git could not start: {e}")))?;
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let work = async {
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let (a, b) = tokio::join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr));
            let _ = (a, b);
            let status = child.wait().await.ok().and_then(|s| s.code());
            (status, stdout, stderr)
        };
        match tokio::time::timeout(timeout, work).await {
            Ok((code, stdout, stderr)) => Ok(RunResult { code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr: String::from_utf8_lossy(&stderr).into_owned() }),
            Err(_) => Err(GitError::new(504, "git took too long and was stopped.")),
        }
    }

    async fn quick(&self, cwd: &Path, args: &[&str]) -> Result<RunResult, GitError> {
        self.run(cwd, args, Duration::from_secs(60)).await
    }

    async fn must(&self, cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, GitError> {
        let result = self.run(cwd, args, timeout).await?;
        if !result.ok() {
            let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
            return Err(GitError::new(400, if message.is_empty() { format!("git {} failed (exit {}).", args[0], result.code.unwrap_or(-1)) } else { message }));
        }
        Ok(result.combined())
    }

    pub async fn status(&self, folder: &Path) -> Result<Value, GitError> {
        let inside = self.quick(folder, &["rev-parse", "--is-inside-work-tree"]).await?;
        if !inside.ok() || inside.stdout.trim() != "true" {
            return Ok(json!({ "repo": false }));
        }
        let result = self.quick(folder, &["status", "--porcelain=v1", "--branch", "-z", "--untracked-files=all"]).await?;
        if !result.ok() {
            let message = clean_message(&result.stderr);
            return Err(GitError::new(400, if message.is_empty() { "git status failed.".into() } else { message }));
        }
        let parsed = parse_status(&result.stdout);
        let operation = self.operation(folder).await?;
        let stashes = self.quick(folder, &["stash", "list"]).await?.stdout.lines().filter(|l| !l.is_empty()).count();
        let identity = self.identity(folder).await?;
        Ok(json!({
            "repo": true, "branch": parsed.branch, "upstream": parsed.upstream, "ahead": parsed.ahead, "behind": parsed.behind,
            "files": parsed.files, "identity": identity, "merging": operation == Some("merge"), "operation": operation, "stashes": stashes
        }))
    }

    async fn git_directory(&self, folder: &Path) -> Result<PathBuf, GitError> {
        Ok(folder.join(self.must(folder, &["rev-parse", "--git-dir"], Duration::from_secs(60)).await?.trim()))
    }

    /// What git is in the middle of: it must be continued or cancelled before the branch can move again.
    pub async fn operation(&self, folder: &Path) -> Result<Option<&'static str>, GitError> {
        let directory = self.git_directory(folder).await?;
        let has = |name: &str| directory.join(name).exists();
        // A rebase first: while it replays a commit it may leave the other markers too.
        Ok(if has("rebase-merge") || has("rebase-apply") {
            Some("rebase")
        } else if has("MERGE_HEAD") {
            Some("merge")
        } else if has("CHERRY_PICK_HEAD") {
            Some("cherry-pick")
        } else if has("REVERT_HEAD") {
            Some("revert")
        } else {
            None
        })
    }

    async fn unmerged(&self, folder: &Path) -> Result<Vec<String>, GitError> {
        let result = self.quick(folder, &["diff", "--name-only", "--diff-filter=U", "-z"]).await?;
        Ok(result.stdout.split('\0').filter(|f| !f.is_empty()).map(str::to_string).collect())
    }

    /// Settles one conflicted file: `mine` or `incoming` takes that side whole (also when that side deleted the file),
    /// `edited` takes it as it is now, once no conflict markers are left in it.
    pub async fn resolve(&self, folder: &Path, relative: &str, side: &str) -> Result<String, GitError> {
        let target = checked_path(folder, relative)?;
        let wait = Duration::from_secs(60);
        if !self.unmerged(folder).await?.contains(&target) {
            return Err(GitError::new(400, format!("{target} has no conflict.")));
        }
        if side == "edited" {
            if std::fs::read_to_string(folder.join(&target)).is_ok_and(|c| has_conflict_markers(&c)) {
                return Err(GitError::new(409, format!("{target} still has <<<<<<<, ======= or >>>>>>> lines.")));
            }
            self.must(folder, &["--literal-pathspecs", "add", "--all", "--", &target], wait).await?;
            return Ok(format!("{target} marked as resolved."));
        }
        if side != "mine" && side != "incoming" {
            return Err(GitError::new(400, "Choose which version to keep."));
        }
        // During a rebase git's "ours" is the branch being rebased onto, so your own change is "theirs". The same when
        // stashed changes are brought back (conflicts with no operation): yours are the stashed ones.
        let operation = self.operation(folder).await?;
        let ours = (side == "mine") != matches!(operation, Some("rebase") | None);
        let stages = self.must(folder, &["--literal-pathspecs", "ls-files", "-u", "--", &target], wait).await?;
        let wanted = if ours { "2" } else { "3" };
        if stages.lines().any(|line| line.split_whitespace().nth(2) == Some(wanted)) {
            self.must(folder, &["--literal-pathspecs", "checkout", if ours { "--ours" } else { "--theirs" }, "--", &target], wait).await?;
            self.must(folder, &["--literal-pathspecs", "add", "--", &target], wait).await?;
            return Ok(format!("{target}: kept {} version.", if side == "mine" { "your" } else { "the incoming" }));
        }
        self.must(folder, &["--literal-pathspecs", "rm", "-f", "-q", "--", &target], wait).await?;
        Ok(format!("{target} removed: {} side had deleted it.", if side == "mine" { "your" } else { "the incoming" }))
    }

    /// Finishes the step git stopped at, once every conflict is settled.
    pub async fn continue_operation(&self, folder: &Path, message: &str) -> Result<String, GitError> {
        let Some(operation) = self.operation(folder).await? else {
            return Err(GitError::new(400, "There is nothing to continue."));
        };
        if operation == "merge" {
            return self.finish_merge(folder, message.trim()).await;
        }
        self.settle_all(folder).await?;
        self.must(folder, &[operation, "--continue"], Duration::from_secs(180)).await
    }

    /// Cancels what git is in the middle of; the branch goes back to where it was.
    pub async fn abort_operation(&self, folder: &Path) -> Result<String, GitError> {
        let Some(operation) = self.operation(folder).await? else {
            return Err(GitError::new(400, "There is nothing to cancel."));
        };
        self.must(folder, &[operation, "--abort"], Duration::from_secs(60)).await?;
        Ok(format!("The {operation} was cancelled."))
    }

    /// Leaves out the commit the rebase (or cherry-pick, revert) stopped at.
    pub async fn skip(&self, folder: &Path) -> Result<String, GitError> {
        match self.operation(folder).await? {
            Some(operation) if operation != "merge" => self.must(folder, &[operation, "--skip"], Duration::from_secs(180)).await,
            _ => Err(GitError::new(400, "There is no commit to skip.")),
        }
    }

    /// Refuses while a conflicted file still has markers, so a conflict is never committed by accident; then adds all.
    async fn settle_all(&self, folder: &Path) -> Result<(), GitError> {
        let unresolved: Vec<String> = self.unmerged(folder).await?.into_iter()
            .filter(|file| std::fs::read_to_string(folder.join(file)).is_ok_and(|c| has_conflict_markers(&c)))
            .collect();
        if !unresolved.is_empty() {
            return Err(GitError::new(409, format!("Fix the conflicts first (look for <<<<<<<, ======= and >>>>>>> lines) in:\n{}", unresolved.join("\n"))));
        }
        self.must(folder, &["add", "-u"], Duration::from_secs(60)).await?;
        Ok(())
    }

    /// Throws away the changes of the given files: back to the last commit, or deleted when they are new.
    pub async fn discard(&self, folder: &Path, paths: &[String]) -> Result<String, GitError> {
        if paths.is_empty() {
            return Err(GitError::new(400, "Choose a file."));
        }
        let wait = Duration::from_secs(60);
        let targets: Vec<String> = paths.iter().map(|p| checked_path(folder, p)).collect::<Result<_, _>>()?;
        for target in &targets {
            if self.quick(folder, &["cat-file", "-e", &format!("HEAD:{target}")]).await?.ok() {
                self.must(folder, &["--literal-pathspecs", "checkout", "-q", "HEAD", "--", target], wait).await?;
            } else {
                self.must(folder, &["--literal-pathspecs", "rm", "-r", "-f", "-q", "--cached", "--ignore-unmatch", "--", target], wait).await?;
                if let Err(e) = std::fs::remove_file(folder.join(target)) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(GitError::new(400, format!("{target} could not be deleted: {e}")));
                    }
                }
            }
        }
        Ok(format!("Changes discarded in {}.", targets.join(", ")))
    }

    pub async fn branches(&self, folder: &Path) -> Result<Value, GitError> {
        let lines = |text: &str| text.lines().filter(|l| !l.is_empty()).map(str::to_string).collect::<Vec<_>>();
        let local = lines(&self.quick(folder, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]).await?.stdout);
        // Only the remote branches with no local one yet; switching to one creates it.
        let mut remote: Vec<String> = Vec::new();
        for name in lines(&self.quick(folder, &["for-each-ref", "--format=%(refname:short)", "refs/remotes"]).await?.stdout) {
            if let Some((_, short)) = name.split_once('/') {
                let short = short.to_string();
                if short != "HEAD" && !local.contains(&short) && !remote.contains(&short) {
                    remote.push(short);
                }
            }
        }
        Ok(json!({ "local": local, "remote": remote }))
    }

    pub async fn switch_branch(&self, folder: &Path, name: &str, create: bool) -> Result<String, GitError> {
        let branch = name.trim();
        if branch.is_empty() || branch.starts_with('-') || !self.quick(folder, &["check-ref-format", "--branch", branch]).await?.ok() {
            return Err(GitError::new(400, "That is not a valid branch name."));
        }
        let args: &[&str] = if create { &["switch", "-c", branch] } else { &["switch", branch] };
        self.must(folder, args, Duration::from_secs(60)).await?;
        Ok(if create { format!("Created {branch} and switched to it.") } else { format!("Switched to {branch}.") })
    }

    /// Sets every change aside (new files too), for a pull or a branch switch that would overwrite them.
    pub async fn stash(&self, folder: &Path) -> Result<String, GitError> {
        self.must(folder, &["stash", "push", "--include-untracked"], Duration::from_secs(60)).await
    }

    pub async fn stash_pop(&self, folder: &Path) -> Result<String, GitError> {
        let result = self.quick(folder, &["stash", "pop"]).await?;
        if result.ok() {
            return Ok("The changes you set aside are back.".into());
        }
        if !self.unmerged(folder).await?.is_empty() {
            return Err(GitError::new(409, "The changes are back, but some conflict with the current files: settle them below. The stash is kept until you drop it."));
        }
        let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
        Err(GitError::new(400, if message.is_empty() { "git stash pop failed.".into() } else { message }))
    }

    pub async fn log(&self, folder: &Path) -> Result<Value, GitError> {
        let result = self.quick(folder, &["log", "-n", "20", "--pretty=format:%h%x1f%an%x1f%ar%x1f%s"]).await?;
        let commits: Vec<Value> = if result.ok() {
            result.stdout.lines().filter(|l| !l.is_empty()).map(|line| {
                let mut parts = line.split('\u{1f}');
                let mut next = || parts.next().unwrap_or("").to_string();
                json!({ "hash": next(), "author": next(), "when": next(), "subject": next() })
            }).collect()
        } else {
            Vec::new()
        };
        Ok(json!({ "commits": commits }))
    }

    /// Takes back the last commit that was not pushed yet; its changes stay in the files.
    pub async fn undo_commit(&self, folder: &Path) -> Result<String, GitError> {
        if self.operation(folder).await?.is_some() {
            return Err(GitError::new(409, "Finish or cancel what git is doing first."));
        }
        let ahead = self.quick(folder, &["rev-list", "--count", "@{u}..HEAD"]).await?;
        if ahead.ok() && ahead.stdout.trim() == "0" {
            return Err(GitError::new(409, "The last commit is already on the remote."));
        }
        if !self.quick(folder, &["rev-parse", "-q", "--verify", "HEAD~1"]).await?.ok() {
            return Err(GitError::new(400, "This is the first commit; it cannot be taken back."));
        }
        self.must(folder, &["reset", "--soft", "HEAD~1"], Duration::from_secs(60)).await?;
        Ok("The last commit was taken back; its changes are still in your files.".into())
    }

    /// Removes the index lock a killed git left behind.
    pub async fn unlock(&self, folder: &Path) -> Result<String, GitError> {
        let lock = self.git_directory(folder).await?.join("index.lock");
        if !lock.exists() {
            return Ok("There is no lock file.".into());
        }
        std::fs::remove_file(&lock).map_err(|e| GitError::new(400, format!("The lock file could not be removed: {e}")))?;
        Ok("The lock file was removed.".into())
    }

    /// True while a merge is waiting to be finished (conflicts to fix, then a commit).
    pub async fn is_merging(&self, folder: &Path) -> Result<bool, GitError> {
        Ok(self.quick(folder, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await?.ok())
    }

    /// The file as of the last commit ('' when it is new).
    pub async fn committed_content(&self, folder: &Path, relative: &str) -> Result<String, GitError> {
        let target = checked_path(folder, relative)?;
        let result = self.quick(folder, &["show", &format!("HEAD:{target}")]).await?;
        Ok(if result.ok() { result.stdout } else { String::new() })
    }

    /// Commits the given paths (or every change), adding new files.
    pub async fn commit(&self, folder: &Path, message: &str, paths: Option<&[String]>) -> Result<String, GitError> {
        let text = message.trim();
        let in_progress = self.operation(folder).await?.is_some();
        // A merge or rebase in progress has its own message ready, so an empty one is fine then.
        if text.is_empty() && !in_progress {
            return Err(GitError::new(400, "Write a commit message."));
        }
        if text.len() > 10_000 {
            return Err(GitError::new(400, "The commit message is too long."));
        }
        let identity = self.identity(folder).await?;
        if identity["name"].is_null() || identity["email"].is_null() {
            return Err(GitError::new(400, "Set the Git author name and email first."));
        }
        let wait = Duration::from_secs(60);
        if in_progress {
            return self.continue_operation(folder, text).await;
        }
        match paths {
            Some(paths) if !paths.is_empty() => {
                let checked: Vec<String> = paths.iter().map(|p| checked_path(folder, p)).collect::<Result<_, _>>()?;
                let mut add = vec!["add", "--all", "--"];
                add.extend(checked.iter().map(String::as_str));
                self.must(folder, &add, wait).await?;
                let mut commit = vec!["commit", "-m", text, "--"];
                commit.extend(checked.iter().map(String::as_str));
                self.must(folder, &commit, wait).await
            }
            _ => {
                self.must(folder, &["add", "--all"], wait).await?;
                self.must(folder, &["commit", "-m", text], wait).await
            }
        }
    }

    /// Completes a merge once none of the conflicted files still has conflict markers (never commits a conflict).
    async fn finish_merge(&self, folder: &Path, message: &str) -> Result<String, GitError> {
        self.settle_all(folder).await?;
        let wait = Duration::from_secs(60);
        if message.is_empty() { self.must(folder, &["commit", "--no-edit"], wait).await } else { self.must(folder, &["commit", "-m", message], wait).await }
    }

    pub async fn abort_merge(&self, folder: &Path) -> Result<String, GitError> {
        if !self.is_merging(folder).await? {
            return Err(GitError::new(400, "There is no merge in progress."));
        }
        self.must(folder, &["merge", "--abort"], Duration::from_secs(60)).await?;
        Ok("The merge was cancelled; your files are as they were before the pull.".into())
    }

    /// Pull with a merge commit; on conflicts the merge stays open with markers in the files.
    pub async fn pull_merge(&self, folder: &Path) -> Result<String, GitError> {
        if self.is_merging(folder).await? {
            return Err(GitError::new(409, "A merge is already in progress: fix its conflicts and commit, or abort it."));
        }
        let result = self.run(folder, &["pull", "--no-rebase", "--no-edit"], Duration::from_secs(180)).await?;
        if result.ok() {
            return Ok(result.combined());
        }
        if self.is_merging(folder).await? {
            let conflicted: Vec<String> = self.quick(folder, &["diff", "--name-only", "--diff-filter=U"]).await?.stdout.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
            return Err(GitError::new(409, format!(
                "Merge stopped: the same lines were changed on both sides in {} file(s). They now contain conflict markers (<<<<<<<, =======, >>>>>>>). Settle each one in the list (keep a side, or edit the lines between <<<<<<< and >>>>>>>), then Finish merge, or Cancel.\n{}",
                conflicted.len(), conflicted.join("\n")
            )));
        }
        let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
        Err(GitError::new(400, if message.is_empty() { "git pull failed.".into() } else { message }))
    }

    /// Updates what is known about the remote (ahead/behind), without touching the files.
    pub async fn fetch(&self, folder: &Path) -> Result<String, GitError> {
        self.must(folder, &["fetch", "--prune"], Duration::from_secs(60)).await
    }

    /// Fast-forward by default (never a merge commit behind your back); `rebase` puts your commits on top, and a
    /// conflict leaves the rebase open: settle the files, then continue, skip or cancel.
    pub async fn pull(&self, folder: &Path, rebase: bool) -> Result<String, GitError> {
        let wait = Duration::from_secs(180);
        if !rebase {
            let result = self.run(folder, &["pull", "--ff-only"], wait).await?;
            if result.ok() {
                return Ok(result.combined());
            }
            let lower = result.stderr.to_lowercase();
            if lower.contains("not possible to fast-forward") || lower.contains("diverg") {
                return Err(GitError::new(409, "Your branch and the remote both have new commits. Use \"Pull (rebase)\" to put yours on top of the remote ones."));
            }
            let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
            return Err(GitError::new(400, if message.is_empty() { "git pull failed.".into() } else { message }));
        }
        let dirty = self.quick(folder, &["status", "--porcelain", "--untracked-files=no"]).await?;
        if !dirty.stdout.trim().is_empty() {
            return Err(GitError::new(409, "Commit (or undo) your changes first: a rebase needs a clean working tree."));
        }
        let result = self.run(folder, &["pull", "--rebase"], wait).await?;
        if result.ok() {
            return Ok(result.combined());
        }
        if self.operation(folder).await? == Some("rebase") {
            let conflicted = self.unmerged(folder).await?;
            return Err(GitError::new(409, format!(
                "Rebase stopped: your commits and the remote ones changed the same lines in {} file(s). Settle each one in the list, then Continue, or Cancel.\n{}",
                conflicted.len(), conflicted.join("\n")
            )));
        }
        let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
        Err(GitError::new(409, if message.is_empty() { "git pull --rebase failed.".into() } else { message }))
    }

    pub async fn push(&self, folder: &Path) -> Result<String, GitError> {
        let upstream = self.quick(folder, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]).await?;
        let args: &[&str] = if upstream.ok() { &["push"] } else { &["push", "--set-upstream", "origin", "HEAD"] };
        let result = self.run(folder, args, Duration::from_secs(180)).await?;
        if result.ok() {
            return Ok(result.combined());
        }
        let lower = result.stderr.to_lowercase();
        if lower.contains("non-fast-forward") || lower.contains("fetch first") || lower.contains("rejected") {
            return Err(GitError::new(409, "The remote has commits you do not have yet. Pull first (Pull, or Pull (rebase) when both sides changed), then push."));
        }
        let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
        Err(GitError::new(400, if message.is_empty() { "git push failed.".into() } else { message }))
    }

    pub async fn init(&self, folder: &Path) -> Result<String, GitError> {
        self.must(folder, &["init"], Duration::from_secs(60)).await
    }

    /// Author name and email (the agent user's global Git config, shared by every project).
    pub async fn identity(&self, folder: &Path) -> Result<Value, GitError> {
        let name = self.quick(folder, &["config", "user.name"]).await?.stdout.trim().to_string();
        let email = self.quick(folder, &["config", "user.email"]).await?.stdout.trim().to_string();
        Ok(json!({ "name": (!name.is_empty()).then_some(name), "email": (!email.is_empty()).then_some(email) }))
    }

    pub async fn set_identity(&self, folder: &Path, name: &str, email: &str) -> Result<(), GitError> {
        let name = name.trim();
        let email = email.trim();
        if name.is_empty() || name.len() > 200 || name.contains(['\n', '<', '>']) {
            return Err(GitError::new(400, "Enter a name."));
        }
        let valid_email = email.split_once('@').map(|(a, b)| !a.is_empty() && !b.is_empty() && !email.contains(char::is_whitespace) && !email.contains(['<', '>']) && email.matches('@').count() == 1).unwrap_or(false);
        if !valid_email {
            return Err(GitError::new(400, "Enter an email address."));
        }
        let wait = Duration::from_secs(60);
        self.must(folder, &["config", "--global", "user.name", name], wait).await?;
        self.must(folder, &["config", "--global", "user.email", email], wait).await?;
        Ok(())
    }

    /// Clones an https repository into `target`; the error says which host wants a token when it was refused.
    pub async fn clone(&self, url: &str, target: &Path, cwd: &Path) -> Result<(), CloneError> {
        let target_text = target.to_string_lossy().into_owned();
        let result = self.run(cwd, &["clone", "--", url, &target_text], Duration::from_secs(600)).await.map_err(|e| CloneError { message: e.message, needs_token: None })?;
        if result.ok() {
            return Ok(());
        }
        let message = clean_message(&if result.stderr.is_empty() { result.stdout.clone() } else { result.stderr.clone() });
        let refused = ["authentication failed", "could not read username", "invalid username or password", "invalid username or token", "terminal prompts disabled", "repository not found", "403"];
        let lower = message.to_lowercase();
        let needs_token = refused.iter().any(|r| lower.contains(r)).then(|| repository_host(url)).flatten();
        Err(CloneError { message: if message.is_empty() { "git clone failed.".into() } else { message }, needs_token })
    }
}

#[derive(Debug)]
pub struct CloneError {
    pub message: String,
    pub needs_token: Option<String>,
}

fn has_conflict_markers(content: &str) -> bool {
    content.lines().any(|line| ["<<<<<<<", "=======", ">>>>>>>"].iter().any(|m| line == *m || line.starts_with(&format!("{m} "))))
}

/// A project-relative path that stays in the project, written the way git expects.
fn checked_path(folder: &Path, relative: &str) -> Result<String, GitError> {
    if relative.is_empty() || relative.contains('\0') {
        return Err(GitError::new(400, "Invalid path."));
    }
    let outside = || GitError::new(400, "That path is outside the project.");
    let normalized = relative.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized.trim_start_matches('/').split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or_else(outside)?;
            }
            other => parts.push(other),
        }
    }
    let _ = folder;
    if parts.is_empty() {
        return Err(outside());
    }
    Ok(parts.join("/"))
}

pub fn parse_status(output: &str) -> ParsedStatus {
    let parts: Vec<&str> = output.split('\0').collect();
    let mut status = ParsedStatus::default();
    let mut index = 0;
    while index < parts.len() {
        let entry = parts[index];
        index += 1;
        if entry.is_empty() {
            continue;
        }
        if let Some(header) = entry.strip_prefix("## ") {
            let (names, counts) = match header.strip_suffix(']').and_then(|h| h.rsplit_once(" [")) {
                Some((names, counts)) => (names, counts),
                None => (header, ""),
            };
            let (branch, upstream) = match names.split_once("...") {
                Some((b, u)) => (b, Some(u.split_whitespace().next().unwrap_or(u).to_string())),
                None => (names, None),
            };
            let branch = branch.strip_prefix("No commits yet on ").unwrap_or(branch);
            status.branch = Some(if branch == "HEAD (no branch)" { "HEAD".into() } else { branch.to_string() });
            status.upstream = upstream;
            let number = |word: &str| counts.split(", ").find_map(|c| c.strip_prefix(word)).and_then(|n| n.trim().parse().ok()).unwrap_or(0);
            status.ahead = number("ahead ");
            status.behind = number("behind ");
            continue;
        }
        let mut chars = entry.chars();
        let (i, w) = (chars.next().unwrap_or(' '), chars.next().unwrap_or(' '));
        let path: String = entry.chars().skip(3).collect();
        // A rename or copy is followed by its old path.
        let from = if i == 'R' || i == 'C' {
            let old = parts.get(index).map(|s| s.to_string());
            index += 1;
            old
        } else {
            None
        };
        status.files.push(GitFile { path, from, index: i.to_string(), worktree: w.to_string() });
    }
    status
}

fn clean_message(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("hint:")).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

// ===== Access tokens =====

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GitCredential {
    pub host: String,
    pub username: String,
}

struct Entry {
    host: String,
    username: String,
    token: String,
}

/// Tokens in `<agent home>/.git-credentials` (git's "store" helper, switched on in `.gitconfig`). The server never
/// returns a stored token, only the hosts and user names. The newest account of a host is its default.
#[derive(Clone)]
pub struct GitCredentials {
    file: PathBuf,
    config: PathBuf,
    home: PathBuf,
}

fn host_ok(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') && port.map(|p| (1..=5).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit())).unwrap_or(true)
}

impl GitCredentials {
    pub fn new(agent_home: &Path) -> Self {
        Self { file: agent_home.join(".git-credentials"), config: agent_home.join(".gitconfig"), home: agent_home.to_path_buf() }
    }

    pub fn list(&self) -> Vec<GitCredential> {
        self.entries().into_iter().map(|e| GitCredential { host: e.host, username: e.username }).collect()
    }

    pub fn has(&self, host: &str, username: Option<&str>) -> bool {
        let host = host.to_lowercase();
        self.entries().iter().any(|e| e.host == host && username.map(|u| e.username == u).unwrap_or(true))
    }

    pub fn save(&self, host: &str, username: &str, token: &str) -> Result<(), String> {
        let host = host.trim().to_lowercase();
        if !host_ok(&host) {
            return Err("Use a host name such as github.com.".into());
        }
        let token = token.trim();
        if token.is_empty() || token.contains(char::is_whitespace) || token.len() > 500 {
            return Err("Paste the access token (a single word, no spaces).".into());
        }
        // GitHub accepts any user name with a token; x-access-token is the documented one.
        let user = if username.trim().is_empty() { "x-access-token" } else { username.trim() };
        if user.contains(char::is_whitespace) || user.len() > 100 {
            return Err("The user name cannot contain spaces.".into());
        }
        // The same host and user replace each other; another user is another account. The newest one is the default.
        let mut entries = vec![Entry { host: host.clone(), username: user.to_string(), token: token.to_string() }];
        entries.extend(self.entries().into_iter().filter(|e| !(e.host == host && e.username == user)));
        self.write(&entries).map_err(|e| e.to_string())
    }

    /// Removes one account of a host, or every account of it when no user name is given.
    pub fn remove(&self, host: &str, username: Option<&str>) -> Result<(), String> {
        let host = host.to_lowercase();
        let kept: Vec<Entry> = self.entries().into_iter().filter(|e| !(e.host == host && username.map(|u| e.username == u).unwrap_or(true))).collect();
        self.write(&kept).map_err(|e| e.to_string())
    }

    fn entries(&self) -> Vec<Entry> {
        let Ok(text) = std::fs::read_to_string(&self.file) else { return Vec::new() };
        text.lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("https://")?;
                let (credentials, host) = rest.rsplit_once('@')?;
                let (user, token) = credentials.split_once(':')?;
                if token.is_empty() || host.is_empty() {
                    return None;
                }
                Some(Entry { host: host.to_lowercase(), username: percent_decode_path(user)?, token: percent_decode_path(token)? })
            })
            .collect()
    }

    fn write(&self, entries: &[Entry]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.home)?;
        let lines: Vec<String> = entries.iter().map(|e| format!("https://{}:{}@{}", percent_encode(&e.username), percent_encode(&e.token), e.host)).collect();
        let body = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
        write_private(&self.file, body.as_bytes())?;
        self.enable_store_helper()
    }

    /// Turns on git's "store" helper for the agent's user, keeping whatever else its .gitconfig has.
    fn enable_store_helper(&self) -> std::io::Result<()> {
        let current = std::fs::read_to_string(&self.config).unwrap_or_default();
        let enabled = current.lines().any(|l| l.trim().replace(' ', "").starts_with("helper=store"));
        if enabled {
            return Ok(());
        }
        let separator = if !current.is_empty() && !current.ends_with('\n') { "\n" } else { "" };
        std::fs::write(&self.config, format!("{current}{separator}[credential]\n\thelper = store\n"))
    }
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
        return file.write_all(data);
    }
    #[cfg(not(unix))]
    std::fs::write(path, data)
}

/// The host of an https repository address (github.com), for matching it with a stored token.
pub fn repository_host(url: &str) -> Option<String> {
    let rest = url.trim().strip_prefix("https://").or_else(|| url.trim().strip_prefix("HTTPS://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    (!host.is_empty()).then(|| host.to_lowercase())
}

/// The repository address with a user name in it (https://user@github.com/...), which makes git pick that user's token.
pub fn with_user(url: &str, username: &str) -> String {
    let url = url.trim();
    let Some(rest) = url.strip_prefix("https://") else { return url.to_string() };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    format!("https://{}@{host}{tail}", percent_encode(username))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_header_and_files() {
        let out = "## main...origin/main [ahead 2, behind 1]\0 M src/a.rs\0?? new.txt\0R  b.rs\0a.rs\0";
        let s = parse_status(out);
        assert_eq!((s.branch.as_deref(), s.upstream.as_deref(), s.ahead, s.behind), (Some("main"), Some("origin/main"), 2, 1));
        assert_eq!(s.files.len(), 3);
        assert_eq!((s.files[0].index.as_str(), s.files[0].worktree.as_str(), s.files[0].path.as_str()), (" ", "M", "src/a.rs"));
        assert_eq!(s.files[2].from.as_deref(), Some("a.rs"), "a rename carries its old path");
        let fresh = parse_status("## No commits yet on master\0");
        assert_eq!((fresh.branch.as_deref(), fresh.upstream, fresh.ahead), (Some("master"), None, 0));
        assert_eq!(parse_status("## HEAD (no branch)\0").branch.as_deref(), Some("HEAD"));
        assert_eq!(parse_status("## main...origin/main [behind 3]\0").behind, 3);
    }

    #[test]
    fn paths_must_stay_in_the_project() {
        let folder = Path::new("/p");
        assert_eq!(checked_path(folder, "src\\a.rs").unwrap(), "src/a.rs");
        assert_eq!(checked_path(folder, "src/../b.rs").unwrap(), "b.rs");
        for bad in ["", "..", "../x", "a/../../x", "."] {
            assert!(checked_path(folder, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn repository_addresses() {
        assert_eq!(repository_host("https://GitHub.com/o/r.git").as_deref(), Some("github.com"));
        assert_eq!(repository_host("https://me@gitlab.com:8443/o/r").as_deref(), Some("gitlab.com:8443"));
        assert_eq!(repository_host("git@github.com:o/r.git"), None);
        assert_eq!(with_user("https://github.com/o/r.git", "bob"), "https://bob@github.com/o/r.git");
        assert_eq!(with_user("https://old@github.com/o/r", "new"), "https://new@github.com/o/r");
        assert!(has_conflict_markers("a\n<<<<<<< HEAD\nb"));
        assert!(!has_conflict_markers("a ======= b"));
    }

    #[test]
    fn credentials_keep_accounts_apart_and_never_list_tokens() {
        let home = std::env::temp_dir().join(format!("arzeno-cred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let creds = GitCredentials::new(&home);
        assert!(creds.list().is_empty());
        creds.save("GitHub.com", "", "tok one").unwrap_err();
        creds.save("GitHub.com", "", "tok1").unwrap();
        creds.save("github.com", "alice", "p@ss:word/1").unwrap();
        creds.save("github.com", "alice", "p@ss:word/2").unwrap();
        assert_eq!(creds.list(), vec![GitCredential { host: "github.com".into(), username: "alice".into() }, GitCredential { host: "github.com".into(), username: "x-access-token".into() }]);
        assert!(creds.has("GITHUB.com", Some("alice")) && !creds.has("github.com", Some("bob")) && !creds.has("gitlab.com", None));
        assert!(std::fs::read_to_string(home.join(".git-credentials")).unwrap().starts_with("https://alice:p%40ss%3Aword%2F2@github.com"));
        assert!(std::fs::read_to_string(home.join(".gitconfig")).unwrap().contains("helper = store"));
        assert!(creds.save("bad host!", "", "tok").is_err());
        creds.remove("github.com", Some("alice")).unwrap();
        assert_eq!(creds.list().len(), 1);
        creds.remove("github.com", None).unwrap();
        assert!(creds.list().is_empty());
    }

    async fn repo(name: &str) -> (GitService, PathBuf) {
        let root = std::env::temp_dir().join(format!("arzeno-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, folder) = (root.join("home"), root.join("repo"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        (GitService::new(home), folder)
    }

    #[tokio::test]
    async fn init_identity_commit_and_status() {
        let (git, folder) = repo("flow").await;
        assert_eq!(git.status(&folder).await.unwrap()["repo"], false);
        git.init(&folder).await.unwrap();
        std::fs::write(folder.join("a.txt"), "one\n").unwrap();
        assert_eq!(git.commit(&folder, "first", None).await.unwrap_err().message, "Set the Git author name and email first.");
        assert_eq!(git.set_identity(&folder, "Ana", "not-an-email").await.unwrap_err().message, "Enter an email address.");
        git.set_identity(&folder, "Ana Test", "ana@example.com").await.unwrap();
        let status = git.status(&folder).await.unwrap();
        assert_eq!((status["repo"].clone(), status["identity"]["name"].clone(), status["files"][0]["path"].clone()), (json!(true), json!("Ana Test"), json!("a.txt")));
        assert_eq!(git.commit(&folder, "  ", None).await.unwrap_err().message, "Write a commit message.");
        git.commit(&folder, "first", None).await.unwrap();
        assert_eq!(git.status(&folder).await.unwrap()["files"].as_array().unwrap().len(), 0);
        assert_eq!(git.committed_content(&folder, "a.txt").await.unwrap(), "one\n");
        std::fs::write(folder.join("a.txt"), "two\n").unwrap();
        std::fs::write(folder.join("b.txt"), "other\n").unwrap();
        // Only the chosen path is committed.
        git.commit(&folder, "second", Some(&["a.txt".to_string()])).await.unwrap();
        let left = git.status(&folder).await.unwrap();
        assert_eq!(left["files"].as_array().unwrap().len(), 1);
        assert_eq!(left["files"][0]["path"], "b.txt");
        assert_eq!(git.commit(&folder, "x", Some(&["../escape".to_string()])).await.unwrap_err().status, 400);
        assert_eq!(git.committed_content(&folder, "new-file.txt").await.unwrap(), "");
        assert_eq!(git.abort_merge(&folder).await.unwrap_err().message, "There is no merge in progress.");
        assert!(!left["merging"].as_bool().unwrap());
    }

    #[tokio::test]
    async fn push_pull_and_divergence_against_a_local_remote() {
        let (git, first) = repo("remote").await;
        let root = first.parent().unwrap().to_path_buf();
        let remote = root.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        let wait = Duration::from_secs(60);
        git.must(&remote, &["init", "--bare", "-b", "main"], wait).await.unwrap();
        git.init(&first).await.unwrap();
        git.must(&first, &["checkout", "-b", "main"], wait).await.unwrap();
        git.set_identity(&first, "Ana", "ana@example.com").await.unwrap();
        git.must(&first, &["remote", "add", "origin", &remote.to_string_lossy()], wait).await.unwrap();
        std::fs::write(first.join("a.txt"), "1\n").unwrap();
        git.commit(&first, "one", None).await.unwrap();
        git.push(&first).await.unwrap();
        let status = git.status(&first).await.unwrap();
        assert_eq!((status["upstream"].clone(), status["ahead"].clone()), (json!("origin/main"), json!(0)));

        let second = root.join("second");
        git.clone(&remote.to_string_lossy(), &second, &root).await.unwrap();
        std::fs::write(second.join("b.txt"), "2\n").unwrap();
        git.commit(&second, "two", None).await.unwrap();
        git.push(&second).await.unwrap();

        git.fetch(&first).await.unwrap();
        assert_eq!(git.status(&first).await.unwrap()["behind"], 1);
        git.pull(&first, false).await.unwrap();
        assert!(first.join("b.txt").exists());

        // Both sides have new commits: a fast-forward pull is refused, a rebase pull works.
        std::fs::write(second.join("c.txt"), "3\n").unwrap();
        git.commit(&second, "three", None).await.unwrap();
        git.push(&second).await.unwrap();
        std::fs::write(first.join("d.txt"), "4\n").unwrap();
        git.commit(&first, "four", None).await.unwrap();
        assert_eq!(git.push(&first).await.unwrap_err().status, 409, "rejected: the remote is ahead");
        assert_eq!(git.pull(&first, false).await.unwrap_err().status, 409);
        git.pull(&first, true).await.unwrap();
        git.push(&first).await.unwrap();
        assert!(first.join("c.txt").exists() && first.join("d.txt").exists());
    }

    #[tokio::test]
    async fn a_conflicting_pull_stays_open_until_fixed_or_aborted() {
        let (git, first) = repo("conflict").await;
        let root = first.parent().unwrap().to_path_buf();
        let remote = root.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        let wait = Duration::from_secs(60);
        git.must(&remote, &["init", "--bare", "-b", "main"], wait).await.unwrap();
        git.init(&first).await.unwrap();
        git.must(&first, &["checkout", "-b", "main"], wait).await.unwrap();
        git.set_identity(&first, "Ana", "ana@example.com").await.unwrap();
        git.must(&first, &["remote", "add", "origin", &remote.to_string_lossy()], wait).await.unwrap();
        std::fs::write(first.join("f.txt"), "base\n").unwrap();
        git.commit(&first, "base", None).await.unwrap();
        git.push(&first).await.unwrap();
        let second = root.join("second");
        git.clone(&remote.to_string_lossy(), &second, &root).await.unwrap();
        std::fs::write(second.join("f.txt"), "theirs\n").unwrap();
        git.commit(&second, "theirs", None).await.unwrap();
        git.push(&second).await.unwrap();
        std::fs::write(first.join("f.txt"), "mine\n").unwrap();
        git.commit(&first, "mine", None).await.unwrap();

        let stopped = git.pull_merge(&first).await.unwrap_err();
        assert_eq!(stopped.status, 409);
        assert!(stopped.message.contains("f.txt"));
        assert!(git.status(&first).await.unwrap()["merging"].as_bool().unwrap());
        let unresolved = git.commit(&first, "", None).await.unwrap_err();
        assert_eq!(unresolved.status, 409, "a conflict is never committed by accident");
        git.abort_merge(&first).await.unwrap();
        let read = || std::fs::read_to_string(first.join("f.txt")).unwrap().replace("\r\n", "\n");
        assert_eq!(read(), "mine\n");

        // A conflicting rebase stays open; keeping my side and continuing finishes it.
        assert_eq!(git.pull(&first, true).await.unwrap_err().status, 409);
        assert_eq!(git.operation(&first).await.unwrap(), Some("rebase"));
        assert_eq!(git.continue_operation(&first, "").await.unwrap_err().status, 409);
        assert_eq!(git.resolve(&first, "f.txt", "edited").await.unwrap_err().status, 409);
        git.resolve(&first, "f.txt", "mine").await.unwrap();
        git.continue_operation(&first, "").await.unwrap();
        assert_eq!((git.operation(&first).await.unwrap(), read()), (None, "mine\n".to_string()));

        // Set aside, switch branch, bring back, discard, take back a commit.
        std::fs::write(first.join("f.txt"), "draft\n").unwrap();
        std::fs::write(first.join("new.txt"), "n\n").unwrap();
        git.discard(&first, &["new.txt".to_string()]).await.unwrap();
        assert!(!first.join("new.txt").exists());
        git.stash(&first).await.unwrap();
        assert_eq!(git.status(&first).await.unwrap()["stashes"], 1);
        git.switch_branch(&first, "side", true).await.unwrap();
        assert!(git.branches(&first).await.unwrap()["local"].as_array().unwrap().contains(&json!("side")));
        git.stash_pop(&first).await.unwrap();
        assert_eq!(read(), "draft\n");
        git.discard(&first, &["f.txt".to_string()]).await.unwrap();
        assert_eq!(read(), "mine\n");
        assert_eq!(git.switch_branch(&first, "-x", false).await.unwrap_err().status, 400);
        git.switch_branch(&first, "main", false).await.unwrap();
        assert_eq!(git.log(&first).await.unwrap()["commits"][0]["subject"], "mine");
        git.undo_commit(&first).await.unwrap();
        assert_eq!(git.log(&first).await.unwrap()["commits"][0]["subject"], "theirs");
        assert_eq!(read(), "mine\n");
    }

    #[tokio::test]
    async fn clone_failure_names_the_host_that_wants_a_token() {
        let (git, folder) = repo("clone").await;
        let error = git.clone("https://127.0.0.1:1/none/none.git", &folder.join("x"), &folder).await.unwrap_err();
        assert!(!error.message.is_empty());
    }
}
