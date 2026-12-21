//! Port of `server/UserShell.ts`: a shell the user types into, in the project folder (the page's "Shell" view).
//!
//! It runs with the same rights as the commands the agent runs and keeps its state (cd, variables) between commands.
//! Input goes to the shell's stdin, with no pseudo-terminal: full-screen programs (vim, top) and password prompts do
//! not work; everything line-based does.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, Mutex};

const MAX_CHUNK: usize = 64 * 1024;

pub struct UserShell {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pid: Option<u32>,
}

/// Escape sequences a terminal would act on, which have no place in a text view.
fn strip_terminal_codes(text: &str) -> String {
    use std::sync::OnceLock;
    static ANSI: OnceLock<regex::Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").unwrap());
    let cleaned = ansi.replace_all(text, "");
    // A lone carriage return (a progress line rewriting itself) is dropped; "\r\n" stays.
    let mut out = String::with_capacity(cleaned.len());
    let mut chars = cleaned.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() != Some(&'\n') {
            continue;
        }
        out.push(c);
    }
    out
}

/// The longest prefix of `bytes` that is whole UTF-8, and what is left of a character cut by the chunk boundary.
fn split_utf8(bytes: &[u8]) -> (&str, &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(text) => (text, &[]),
        Err(error) if error.error_len().is_none() => {
            let valid = error.valid_up_to();
            (std::str::from_utf8(&bytes[..valid]).unwrap_or(""), &bytes[valid..])
        }
        Err(error) => {
            // Invalid bytes in the middle: keep what is valid before them and skip them.
            let valid = error.valid_up_to();
            (std::str::from_utf8(&bytes[..valid]).unwrap_or(""), &bytes[(valid + error.error_len().unwrap_or(1)).min(bytes.len())..])
        }
    }
}

impl UserShell {
    /// Starts the shell in `cwd`. Output goes to `out` as `shell-data` messages, and `shell-exit` when it ends.
    pub fn start(cwd: &Path, env: &[(String, String)], out: mpsc::Sender<Value>) -> Result<Self, String> {
        let mut command = crate::agent::shell::interactive_command(cwd, env);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child: Child = command.spawn().map_err(|e| format!("The shell could not start: {e}"))?;
        let pid = child.id();
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let mut readers = Vec::new();
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)].into_iter().flatten() {
            let out = out.clone();
            readers.push(tokio::spawn(async move {
                let mut stream = stream;
                let (mut buffer, mut pending) = (vec![0u8; 8192], Vec::<u8>::new());
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buffer[..n]);
                            let (text, rest) = split_utf8(&pending);
                            let text = strip_terminal_codes(text);
                            let rest = rest.to_vec();
                            pending = rest;
                            let chars: Vec<char> = text.chars().collect();
                            for piece in chars.chunks(MAX_CHUNK) {
                                if out.send(json!({ "type": "shell-data", "data": piece.iter().collect::<String>() })).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }));
        }
        let finished = stdin.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            for reader in readers {
                let _ = reader.await;
            }
            finished.lock().await.take();
            let code = status.ok().and_then(|s| s.code());
            let _ = out.send(json!({ "type": "shell-exit", "code": code })).await;
        });
        let shell = Self { stdin, pid };
        if cfg!(windows) {
            // Redirected PowerShell output uses the OEM code page by default, which garbles diacritics.
            let stdin = shell.stdin.clone();
            tokio::spawn(async move {
                if let Some(input) = stdin.lock().await.as_mut() {
                    let _ = input.write_all(b"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8\n").await;
                }
            });
        }
        Ok(shell)
    }

    pub async fn write(&self, text: &str) {
        if let Some(input) = self.stdin.lock().await.as_mut() {
            let _ = input.write_all(text.as_bytes()).await;
            let _ = input.flush().await;
        }
    }

    /// Ctrl-C: interrupts what runs in the shell without closing it.
    pub async fn interrupt(&self) {
        #[cfg(windows)]
        self.write("\x03").await;
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let _ = std::process::Command::new("kill").args(["-INT", "--", &format!("-{pid}")]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }

    pub fn close(&self) {
        if let Some(pid) = self.pid {
            crate::agent::shell::kill_tree(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect(rx: &mut mpsc::Receiver<Value>, until: impl Fn(&str) -> bool) -> (String, Option<Value>) {
        let mut text = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(message)) = tokio::time::timeout(left, rx.recv()).await else { return (text, None) };
            if message["type"] == "shell-exit" {
                return (text, Some(message));
            }
            text.push_str(message["data"].as_str().unwrap_or(""));
            if until(&text) {
                return (text, None);
            }
        }
    }

    #[test]
    fn terminal_codes_go_and_utf8_cut_by_a_chunk_is_kept_whole() {
        assert_eq!(strip_terminal_codes("\x1b[31mred\x1b[0m and\r progress\r\nnext"), "red and progress\r\nnext");
        let bytes = "ș".as_bytes();
        let (text, rest) = split_utf8(&bytes[..1]);
        assert_eq!((text, rest.len()), ("", 1));
        assert_eq!(split_utf8(bytes).0, "ș");
    }

    #[tokio::test]
    async fn the_shell_keeps_its_state_between_commands_and_reports_when_it_ends() {
        let dir = std::env::temp_dir().join(format!("arzeno-ushell-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let env: Vec<(String, String)> = std::env::vars().collect();
        let shell = UserShell::start(&dir, &env, tx).expect("the shell starts");
        let (set, cd, show, exit) = if cfg!(windows) {
            ("$greeting = 'hola'\n", "Set-Location sub\n", "Write-Output \"$greeting from $((Get-Location).Path)\"\n", "exit 3\n")
        } else {
            ("greeting=hola\n", "cd sub\n", "echo \"$greeting from $(pwd)\"\n", "exit 3\n")
        };
        shell.write(set).await;
        shell.write(cd).await;
        shell.write(show).await;
        let (text, _) = collect(&mut rx, |t| t.contains("hola from")).await;
        assert!(text.contains("hola from") && text.contains("sub"), "variables and the folder persist between commands: {text:?}");
        shell.write(exit).await;
        let (_, ended) = collect(&mut rx, |_| false).await;
        assert_eq!(ended.expect("the page is told the shell ended")["code"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
