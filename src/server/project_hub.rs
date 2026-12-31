//! Port of `server/ProjectHub.ts`: the projects under the projects root and everything live about them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::controller::{AppContext, Controller};

/// 1 to 64 letters, digits, dots, dashes or underscores, starting with a letter or digit.
pub fn project_name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len()) && bytes[0].is_ascii_alphanumeric() && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub const TRASH_FOLDER: &str = ".arzeno-trash";
const TRASH_RETENTION_DAYS: u64 = 7;
const HIDDEN_KEY: &str = "web.hiddenProjects";
const UNTRUSTED_KEY: &str = "web.untrustedProjects";

/// When an entry of the trash was put there (milliseconds), from the end of its name: milliseconds, or an ISO time (the
/// TypeScript server, which can share the folder). Not its modification time: a move keeps that, so an old project would
/// look expired at once. None for anything else, which is left alone.
fn trashed_at(entry: &str) -> Option<u64> {
    if let Some((_, stamp)) = entry.rsplit_once('-') {
        if stamp.len() == 13 && stamp.bytes().all(|b| b.is_ascii_digit()) {
            return stamp.parse().ok();
        }
    }
    static ISO: OnceLock<regex::Regex> = OnceLock::new();
    let iso = ISO.get_or_init(|| regex::Regex::new(r"-(\d{4})-(\d{2})-(\d{2})T(\d{2})-(\d{2})-(\d{2})-(\d{3})Z$").unwrap());
    let parts = iso.captures(entry)?;
    let n = |i: usize| parts[i].parse::<i64>().unwrap_or(0);
    // Days since 1970 of a date (years counted from March, so the leap day comes last).
    let (year, month) = if n(2) <= 2 { (n(1) - 1, n(2) + 9) } else { (n(1), n(2) - 3) };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + n(3) - 1 - 719_468;
    u64::try_from((((days * 24 + n(4)) * 60 + n(5)) * 60 + n(6)) * 1000 + n(7)).ok()
}

/// Why a project could not be created or removed; `needs_token` names a host that refused a clone.
#[derive(Debug)]
pub struct ProjectError {
    pub message: String,
    pub needs_token: Option<String>,
}

impl ProjectError {
    fn plain(message: &str) -> Self {
        Self { message: message.into(), needs_token: None }
    }
}

/// What the hub tells an open page.
pub enum PageSignal {
    /// A message on the page's "srv" channel.
    Send(Value),
    /// The session ended: close the socket with this reason.
    Close(&'static str),
}

struct Page {
    project: String,
    session: String,
    signals: mpsc::UnboundedSender<PageSignal>,
}

#[derive(Default)]
struct Pages {
    next: u64,
    open: std::collections::HashMap<u64, Page>,
}

/// The projects hub: one chat controller per project, created when first opened.
#[derive(Clone)]
pub struct ProjectHub {
    root: PathBuf,
    controllers: Arc<StdMutex<std::collections::HashMap<String, Controller>>>,
    context: Arc<OnceLock<Arc<AppContext>>>,
    /// The pages with an open socket.
    pages: Arc<StdMutex<Pages>>,
    /// How many times each project's controller was removed: a page keeps only the one it opened with.
    generations: Arc<StdMutex<std::collections::HashMap<String, u64>>>,
    state: crate::storage::StateStore,
    /// A single folder served as the only project (the folder an editor has open), under this name.
    fixed: Option<(String, PathBuf)>,
}

/// A folder name as a project name: letters, digits, dot, dash and underscore, starting with a letter or digit.
pub fn project_name_from_folder(folder: &Path) -> String {
    let raw = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut name: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    name = name.trim_start_matches(['.', '_', '-']).chars().take(64).collect();
    if name.is_empty() { "workspace".into() } else { name }
}

impl ProjectHub {
    pub fn new(root: PathBuf) -> Self {
        std::fs::create_dir_all(&root).ok();
        Self { root, controllers: Arc::new(StdMutex::new(std::collections::HashMap::new())), context: Arc::new(OnceLock::new()), pages: Arc::default(), generations: Arc::default(), state: crate::storage::StateStore::in_memory(), fixed: None }
    }

    /// The same hub with its state (hidden and untrusted projects) kept in `state.json`.
    pub fn with_state(mut self, state: crate::storage::StateStore) -> Self {
        self.state = state;
        self
    }

    /// What the controllers share; set once, after the hub exists (the context refers back to the hub).
    pub fn set_context(&self, context: Arc<AppContext>) {
        let _ = self.context.set(context);
    }

    /// Serves one folder as the only project.
    pub fn with_fixed_project(mut self, folder: PathBuf) -> Self {
        self.fixed = Some((project_name_from_folder(&folder), folder));
        self
    }

    // ===== Open pages =====

    /// Registers the socket of a page; `detach` it when the socket ends.
    pub fn attach(&self, project: &str, session: &str) -> (u64, mpsc::UnboundedReceiver<PageSignal>) {
        let (signals, receiver) = mpsc::unbounded_channel();
        let mut pages = self.pages.lock().unwrap();
        pages.next += 1;
        let id = pages.next;
        pages.open.insert(id, Page { project: project.to_string(), session: session.to_string(), signals });
        (id, receiver)
    }

    pub fn detach(&self, id: u64) {
        self.pages.lock().unwrap().open.remove(&id);
    }

    /// Closes at once the sockets of the sessions that match (signed out, password changed).
    pub fn close_pages(&self, matches: impl Fn(&str) -> bool, reason: &'static str) {
        for page in self.pages.lock().unwrap().open.values().filter(|p| matches(&p.session)) {
            let _ = page.signals.send(PageSignal::Close(reason));
        }
    }

    fn tell_project_pages(&self, project: &str, message: Value) {
        for page in self.pages.lock().unwrap().open.values().filter(|p| p.project == project) {
            let _ = page.signals.send(PageSignal::Send(message.clone()));
        }
    }

    /// Changes when the project's controller is removed: what was opened before must not be used again.
    pub fn generation(&self, name: &str) -> u64 {
        self.generations.lock().unwrap().get(name).copied().unwrap_or(0)
    }

    /// Removes a project's controller and stops everything it runs.
    fn drop_controller(&self, name: &str) {
        *self.generations.lock().unwrap().entry(name.to_string()).or_default() += 1;
        let removed = self.controllers.lock().unwrap().remove(name);
        if let Some(controller) = removed {
            controller.stop_all();
        }
    }

    pub fn is_fixed(&self) -> bool {
        self.fixed.is_some()
    }

    /// Project folders under the root, sorted: names the rule allows that really are folders inside the root.
    pub fn project_names(&self) -> Vec<String> {
        if let Some((name, folder)) = &self.fixed {
            return if folder.is_dir() { vec![name.clone()] } else { Vec::new() };
        }
        let Ok(entries) = std::fs::read_dir(&self.root) else { return Vec::new() };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| self.project_path(name).is_some())
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        names
    }

    /// The folder of a project, only for a valid name that is a folder inside the root (also through links).
    pub fn project_path(&self, name: &str) -> Option<PathBuf> {
        if let Some((fixed, folder)) = &self.fixed {
            return (name == fixed && folder.is_dir()).then(|| folder.clone());
        }
        if !project_name_ok(name) {
            return None;
        }
        let folder = self.root.join(name);
        let real = folder.canonicalize().ok()?;
        let real_root = self.root.canonicalize().ok()?;
        (real.is_dir() && real.starts_with(&real_root)).then_some(folder)
    }

    /// A path relative to the projects root, refusing anything that leaves it (also through links).
    pub fn resolve_in_root(&self, relative: &str) -> Option<PathBuf> {
        if relative.contains('\0') {
            return None;
        }
        let target = self.root.join(relative.trim_start_matches(['/', '\\']));
        let real_root = self.root.canonicalize().ok()?;
        let real = target.canonicalize().ok()?;
        real.starts_with(&real_root).then_some(real)
    }

    /// The answer to a page's `list-dir`: the entries of a folder under the projects root, folders first.
    pub fn list_dir(&self, request_id: &str, relative: &str) -> Value {
        let Some(folder) = self.resolve_in_root(relative) else {
            return json!({ "type": "list-dir-result", "requestId": request_id, "path": relative, "entries": [], "error": "Outside the projects folder." });
        };
        let real_root = self.root.canonicalize().unwrap_or_else(|_| self.root.clone());
        let shown = folder.strip_prefix(&real_root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        match std::fs::read_dir(&folder) {
            Ok(read) => {
                let mut entries: Vec<(String, bool)> = read
                    .filter_map(|e| e.ok())
                    .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
                    .filter(|(name, _)| name != TRASH_FOLDER && name != ".git")
                    .collect();
                entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
                entries.truncate(2000);
                json!({ "type": "list-dir-result", "requestId": request_id, "path": shown, "entries": entries.into_iter().map(|(name, dir)| json!({ "name": name, "dir": dir })).collect::<Vec<_>>() })
            }
            Err(error) => json!({ "type": "list-dir-result", "requestId": request_id, "path": shown, "entries": [], "error": error.to_string() }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Kept for callers that only need the names.
    pub fn list_projects(&self) -> Result<Vec<String>> {
        Ok(self.project_names())
    }

    // ===== Visibility, trust, create, trash =====

    fn names_in(&self, key: &str) -> std::collections::BTreeSet<String> {
        self.state.get::<Vec<String>>(key).unwrap_or_default().into_iter().collect()
    }

    fn set_in(&self, key: &str, name: &str, present: bool) {
        let mut names = self.names_in(key);
        if present { names.insert(name.to_string()); } else { names.remove(name); }
        self.state.update(key, serde_json::json!(names));
    }

    pub fn is_hidden(&self, name: &str) -> bool {
        self.names_in(HIDDEN_KEY).contains(name)
    }

    pub fn set_hidden(&self, name: &str, hidden: bool) {
        self.set_in(HIDDEN_KEY, name, hidden);
    }

    /// A cloned or uploaded project is untrusted until its owner trusts it: its own instructions and skills are not loaded.
    pub fn is_trusted(&self, name: &str) -> bool {
        !self.names_in(UNTRUSTED_KEY).contains(name)
    }

    pub fn set_trusted(&self, name: &str, trusted: bool) {
        self.set_in(UNTRUSTED_KEY, name, !trusted);
    }

    /// Creates an empty project, or clones an https repository. Something from outside is untrusted at first; a new
    /// empty folder is the owner's own.
    pub async fn create_project(&self, name: &str, git_url: Option<&str>, git: &crate::server::git::GitService) -> Result<PathBuf, ProjectError> {
        if self.fixed.is_some() {
            return Err(ProjectError::plain("This server shows one folder only: open another folder in the editor instead."));
        }
        if !project_name_ok(name) {
            return Err(ProjectError::plain("Use 1 to 64 letters, digits, dots, dashes or underscores, starting with a letter or digit."));
        }
        let folder = self.root.join(name);
        if folder.exists() {
            return Err(ProjectError::plain(&format!("A project named {name} already exists.")));
        }
        let url = git_url.map(str::trim).unwrap_or("");
        if !url.is_empty() {
            let valid = url.len() > 8 && url[..8].eq_ignore_ascii_case("https://") && !url.contains(char::is_whitespace) && url[8..].split_once('/').map(|(host, rest)| !host.is_empty() && !host.contains('@') && !rest.is_empty()).unwrap_or(false);
            if !valid {
                return Err(ProjectError::plain("Only https:// repository addresses can be cloned here."));
            }
            if let Err(error) = git.clone(url, &folder, &self.root).await {
                let _ = std::fs::remove_dir_all(&folder);
                return Err(match error.needs_token {
                    Some(host) => {
                        let said = error.message.lines().find_map(|l| l.strip_prefix("remote: ")).map(str::trim).filter(|s| !s.is_empty());
                        let quoted = said.map(|s| format!(" (\"{s}\")")).unwrap_or_default();
                        ProjectError { message: format!("{host} refused access to this repository{quoted}. If it is private, add an access token for {host} that can read it (on GitHub: the repository selected and Contents permission) and try again."), needs_token: Some(host) }
                    }
                    None => ProjectError::plain(&error.message),
                });
            }
        } else {
            std::fs::create_dir(&folder).map_err(|e| ProjectError::plain(&e.to_string()))?;
            crate::identity::claim_tree(&folder);
        }
        self.set_trusted(name, url.is_empty());
        self.set_hidden(name, false);
        Ok(folder)
    }

    /// Moves a project folder to the trash (same volume, so a rename).
    pub fn trash_project(&self, name: &str) -> Result<(), ProjectError> {
        if self.fixed.is_some() {
            return Err(ProjectError::plain("This server shows one folder only; it cannot be moved to the trash from here."));
        }
        let folder = self.project_path(name).ok_or_else(|| ProjectError::plain(&format!("There is no project named {name}.")))?;
        if self.is_working(name) {
            return Err(ProjectError::plain("An agent is still working in that project. Stop it first."));
        }
        let trash = self.root.join(TRASH_FOLDER);
        std::fs::create_dir_all(&trash).map_err(|e| ProjectError::plain(&e.to_string()))?;
        let target = trash.join(format!("{name}-{}", crate::server::auth::now_ms()));
        self.drop_controller(name);
        std::fs::rename(&folder, &target).map_err(|e| ProjectError::plain(&e.to_string()))?;
        self.tell_project_pages(name, json!({ "type": "navigate" }));
        self.refresh_project_lists();
        Ok(())
    }

    /// Every project's conversations that match a query (the projects page's search).
    pub fn search_history(&self, query: &str) -> Value {
        match self.context.get() {
            Some(ctx) => crate::controller::search_conversations(ctx, None, query),
            None => json!({ "results": [], "projects": [] }),
        }
    }

    /// Deletes the saved conversations of a project (never its files). Refused while an agent works there.
    pub fn delete_history(&self, workspace_id: &str) -> Result<(), String> {
        if workspace_id.len() != 16 || !workspace_id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err("Not a project id.".into());
        }
        let live = self.controllers.lock().unwrap().iter().find(|(_, c)| c.workspace_id() == workspace_id).map(|(name, _)| name.clone());
        if let Some(name) = &live {
            if self.is_working(name) {
                return Err("An agent is still working in that project. Stop it first, then delete the project.".into());
            }
            self.drop_controller(name);
        }
        if let Some(ctx) = self.context.get() {
            crate::controller::delete_stored_conversations(ctx, workspace_id);
        }
        // Tabs showing that project start over on an empty history.
        if let Some(name) = &live {
            self.tell_project_pages(name, json!({ "type": "navigate", "project": name }));
        }
        self.refresh_project_lists();
        Ok(())
    }

    /// Opens a conversation of a project (the next page that shows the project starts on it).
    pub fn select_conversation(&self, name: &str, conversation: &str) -> bool {
        let Some(controller) = self.controller(name) else { return false };
        self.set_hidden(name, false);
        controller.select_conversation(conversation);
        true
    }

    /// Empties trash entries older than a week.
    pub fn purge_trash(&self) {
        let trash = self.root.join(TRASH_FOLDER);
        // The agent can write here: a link in place of the trash must not empty the folder it points to.
        if !std::fs::symlink_metadata(&trash).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(trash) else { return };
        let oldest = crate::server::auth::now_ms().saturating_sub(TRASH_RETENTION_DAYS * 86_400_000);
        for entry in entries.flatten() {
            if trashed_at(&entry.file_name().to_string_lossy()).is_some_and(|since| since < oldest) {
                let _ = std::fs::remove_dir_all(entry.path()).or_else(|_| std::fs::remove_file(entry.path()));
            }
        }
    }

    /// The chat of a project, created the first time it is needed.
    pub fn controller(&self, name: &str) -> Option<Controller> {
        let folder = self.project_path(name)?;
        let mut controllers = self.controllers.lock().unwrap();
        if let Some(controller) = controllers.get(name) {
            return Some(controller.clone());
        }
        let controller = Controller::new(name.to_string(), folder, self.context.get()?.clone());
        controllers.insert(name.to_string(), controller.clone());
        Some(controller)
    }

    pub fn existing_controller(&self, name: &str) -> Option<Controller> {
        self.controllers.lock().unwrap().get(name).cloned()
    }

    /// Every open page gets the project list again: which projects work has changed.
    pub fn refresh_project_lists(&self) {
        let controllers: Vec<Controller> = self.controllers.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for controller in controllers {
            controller.refresh_projects();
        }
    }

    pub fn is_working(&self, name: &str) -> bool {
        self.existing_controller(name).map(|c| c.is_working()).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trash_is_emptied_by_the_time_of_the_deletion() {
        assert_eq!(trashed_at("site-2024-02-29T12-30-15-250Z"), Some(1_709_209_815_250));
        assert_eq!(trashed_at("site-files-1709209815250"), Some(1_709_209_815_250));
        assert_eq!(trashed_at("something-else"), None);
        let dir = std::env::temp_dir().join(format!("arzeno-trash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let trash = dir.join(TRASH_FOLDER);
        let now = crate::server::auth::now_ms();
        let (fresh, expired) = (format!("a-{now}"), format!("b-{}", now - 8 * 86_400_000));
        for name in [fresh.as_str(), expired.as_str(), "unknown"] {
            std::fs::create_dir_all(trash.join(name)).unwrap();
        }
        ProjectHub::new(dir).purge_trash();
        assert!(trash.join(&fresh).exists() && trash.join("unknown").exists() && !trash.join(&expired).exists());
    }

    #[test]
    fn hub_lists_projects() {
        let dir = std::env::temp_dir().join(format!("arzeno-hub-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("proj-a")).unwrap();
        std::fs::create_dir_all(dir.join("proj-b")).unwrap();
        std::fs::create_dir_all(dir.join(".arzeno-trash")).unwrap();
        let hub = ProjectHub::new(dir);
        assert_eq!(hub.project_names(), ["proj-a", "proj-b"]);
        assert!(hub.project_path("proj-a").is_some() && hub.project_path("nope").is_none() && hub.project_path("../x").is_none());
    }
}
