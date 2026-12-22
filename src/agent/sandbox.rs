//! Port of `agent/arzeno/Sandbox.ts` and `ShellEnvironment.ts`: how the shell commands the agent runs are confined.
//!
//! The sandbox is bubblewrap (Linux, and so the Docker server): the whole file system is readable, but only the project
//! folder (workspace-write) or nothing but temp folders (read-only) can be written. The network stays open. Windows and
//! macOS have no such tool here: a mode other than "off" refuses to run commands there instead of pretending to confine
//! them. Separately, variables that look like secrets can be dropped from the environment of those commands.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum SandboxMode {
    #[default]
    Off,
    WorkspaceWrite,
    ReadOnly,
}

impl SandboxMode {
    pub fn from_settings(settings: &Value) -> Self {
        match settings["sandbox"].as_str() {
            Some("workspace-write") => Self::WorkspaceWrite,
            Some("read-only") => Self::ReadOnly,
            _ => Self::Off,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceWrite => "workspace-write",
            Self::ReadOnly => "read-only",
        }
    }
}

/// What applies to one command of the agent.
#[derive(Debug, Clone, Default)]
pub struct Confinement {
    pub mode: SandboxMode,
    /// The project folder: the only one that can be written in workspace-write.
    pub workspace: PathBuf,
    /// Drop the variables that look like secrets.
    pub scrub: bool,
}

impl Confinement {
    pub fn from_settings(settings: &Value, workspace: &Path) -> Self {
        Self { mode: SandboxMode::from_settings(settings), workspace: workspace.to_path_buf(), scrub: settings["scrubShellEnvironment"] == Value::Bool(true) }
    }

    /// The environment a command gets.
    pub fn environment(&self, env: &[(String, String)]) -> Vec<(String, String)> {
        if self.scrub {
            scrub_environment(env)
        } else {
            env.to_vec()
        }
    }

    /// The program and arguments to start: unchanged when there is no sandbox, otherwise wrapped in bwrap.
    pub fn wrap(&self, program: &str, args: Vec<String>, cwd: &Path) -> (String, Vec<String>) {
        match find_bubblewrap() {
            Some(bwrap) => wrap_with(bwrap, self.mode, &self.workspace, program, args, cwd, &std::env::temp_dir()),
            None => (program.to_string(), args),
        }
    }
}

// The mode chosen last, for the shell the user types into: it has no settings of its own.
static LAST_MODE: AtomicU8 = AtomicU8::new(0);

pub fn remember_mode(mode: SandboxMode) {
    LAST_MODE.store(mode as u8, Ordering::Relaxed);
}

pub fn last_mode() -> SandboxMode {
    match LAST_MODE.load(Ordering::Relaxed) {
        1 => SandboxMode::WorkspaceWrite,
        2 => SandboxMode::ReadOnly,
        _ => SandboxMode::Off,
    }
}

pub fn find_bubblewrap() -> Option<&'static str> {
    static BWRAP: OnceLock<Option<String>> = OnceLock::new();
    BWRAP
        .get_or_init(|| {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path).map(|folder| folder.join("bwrap")).find(|file| is_executable(file)).map(|file| file.to_string_lossy().into_owned())
        })
        .as_deref()
}

fn is_executable(file: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(file).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        file.is_file()
    }
}

/// Why commands cannot run in this mode on this machine, or `None` when they can.
pub fn unavailable_reason(mode: SandboxMode) -> Option<String> {
    if mode == SandboxMode::Off {
        return None;
    }
    let name = mode.name();
    if !cfg!(target_os = "linux") {
        return Some(format!("The sandbox ({name}) needs Linux with bubblewrap; this system cannot confine commands. Set the sandbox to \"off\" in settings.json to run commands unconfined."));
    }
    if find_bubblewrap().is_none() {
        return Some(format!("The sandbox ({name}) needs bubblewrap (bwrap), which is not installed. Install it (apt install bubblewrap) or set the sandbox to \"off\"."));
    }
    None
}

/// The bwrap arguments that confine `program args` as the mode says (which is not "off").
pub fn bubblewrap_arguments(mode: SandboxMode, workspace: &str, program: &str, args: &[String], extra_writable: &[String]) -> Vec<String> {
    let mut result: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--die-with-parent", "--new-session"].map(String::from).to_vec();
    if mode == SandboxMode::WorkspaceWrite {
        for folder in std::iter::once(workspace).chain(extra_writable.iter().map(String::as_str)) {
            result.extend(["--bind".to_string(), folder.to_string(), folder.to_string()]);
        }
    }
    result.extend(["--chdir".to_string(), workspace.to_string(), "--".to_string(), program.to_string()]);
    result.extend_from_slice(args);
    result
}

fn wrap_with(bwrap: &str, mode: SandboxMode, workspace: &Path, program: &str, args: Vec<String>, cwd: &Path, temp: &Path) -> (String, Vec<String>) {
    if mode == SandboxMode::Off {
        return (program.to_string(), args);
    }
    let cwd_text = cwd.to_string_lossy().into_owned();
    let workspace = if workspace.as_os_str().is_empty() { cwd } else { workspace };
    // /tmp stays the sandbox's own.
    let extra: Vec<String> = if temp == Path::new("/tmp") { Vec::new() } else { vec![temp.to_string_lossy().into_owned()] };
    let mut wrapped = bubblewrap_arguments(mode, &workspace.to_string_lossy(), program, &args, &extra);
    // A command run in a subfolder of the project keeps that folder as its working directory.
    if let Some(chdir) = wrapped.iter().position(|a| a == "--chdir") {
        wrapped[chdir + 1] = cwd_text;
    }
    (bwrap.to_string(), wrapped)
}

/// The variables whose names do not look like secrets (API keys, tokens, passwords).
pub fn scrub_environment(env: &[(String, String)]) -> Vec<(String, String)> {
    static SECRET_NAME: OnceLock<Regex> = OnceLock::new();
    let secret = SECRET_NAME.get_or_init(|| Regex::new(r"(?i)(KEY|SECRET|TOKEN|PASSWORD|PASSWD|CREDENTIAL|PRIVATE|AUTH)").expect("valid pattern"));
    // Names that look secret but are needed by ordinary tools and hold no secret.
    const KEEP: [&str; 5] = ["SSH_AUTH_SOCK", "GPG_AGENT_INFO", "KEYBOARD", "XDG_KEYBOARD", "MONKEY_PATCH"];
    env.iter().filter(|(name, _)| !secret.is_match(name) || KEEP.contains(&name.as_str())).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bubblewrap_arguments_follow_the_mode() {
        let args = strings(&["-c", "ls"]);
        let writable = bubblewrap_arguments(SandboxMode::WorkspaceWrite, "/work", "bash", &args, &[]);
        assert!(writable.join(" ").contains("--bind /work /work"));
        assert_eq!(writable[writable.len() - 3..], strings(&["bash", "-c", "ls"])[..]);
        let read_only = bubblewrap_arguments(SandboxMode::ReadOnly, "/work", "bash", &args, &strings(&["/x"]));
        assert!(!read_only.contains(&"--bind".to_string()));
        assert!(read_only.join(" ").contains("--ro-bind / /"));
    }

    #[test]
    fn wrapping_keeps_the_working_folder_and_the_sandbox_tmp() {
        let (program, args) = wrap_with("/usr/bin/bwrap", SandboxMode::WorkspaceWrite, Path::new("/work"), "bash", strings(&["-c", "ls"]), Path::new("/work/src"), Path::new("/tmp/"));
        let line = args.join(" ");
        assert_eq!(program, "/usr/bin/bwrap");
        assert!(line.contains("--bind /work /work --chdir /work/src -- bash -c ls"), "{line}");
        assert!(!line.contains("--bind /tmp"));
        let (_, args) = wrap_with("bwrap", SandboxMode::WorkspaceWrite, Path::new("/work"), "bash", vec![], Path::new("/work"), Path::new("/var/tmp"));
        assert!(args.join(" ").contains("--bind /var/tmp /var/tmp"));
        let (program, args) = wrap_with("bwrap", SandboxMode::Off, Path::new("/work"), "bash", strings(&["-c"]), Path::new("/work"), Path::new("/tmp"));
        assert_eq!((program.as_str(), args), ("bash", strings(&["-c"])));
    }

    #[test]
    fn settings_choose_the_confinement() {
        let off = Confinement::from_settings(&Value::Null, Path::new("/work"));
        assert_eq!((off.mode, off.scrub), (SandboxMode::Off, false));
        let on = Confinement::from_settings(&json!({ "sandbox": "read-only", "scrubShellEnvironment": true }), Path::new("/work"));
        assert_eq!((on.mode, on.scrub), (SandboxMode::ReadOnly, true));
        assert_eq!(SandboxMode::from_settings(&json!({ "sandbox": "other" })), SandboxMode::Off);
        assert_eq!(unavailable_reason(SandboxMode::Off), None);
        if !cfg!(target_os = "linux") {
            assert!(unavailable_reason(SandboxMode::WorkspaceWrite).unwrap().contains("needs Linux"));
        }
    }

    #[test]
    fn secret_looking_variables_are_dropped() {
        let env: Vec<(String, String)> = ["PATH", "OPENAI_API_KEY", "github_token", "DB_PASSWORD", "SSH_AUTH_SOCK", "HOME"].iter().map(|n| (n.to_string(), "x".to_string())).collect();
        let names: Vec<String> = scrub_environment(&env).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, strings(&["PATH", "SSH_AUTH_SOCK", "HOME"]));
    }
}
