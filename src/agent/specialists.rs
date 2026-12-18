//! Port of `agent/chat/agentInstructions.ts`: the specialists offered in the mode picker (built-in ones and `*.agent.md` files)
//! and the instructions each adds to the system prompt.
//!
//! Custom agents live in `<project>/.arzeno/agents` (a trusted project only) and `~/.arzeno/agents` (or `~/.arzeno`) of the agent
//! user. The id of one is `custom:<project|arzeno>:<file name>`; the file name is never a path.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{json, Value};

const LITE: &str = "builtin:lite";

fn builtin_instructions(mode: &str) -> &'static str {
    match mode {
        "builtin:explore" => "You are the Explore specialist. Map the relevant codebase before proposing a solution.\n  Use only read-only tools. Identify the relevant files, entry points, dependencies, conventions, and risks.\n  Do not edit files, install packages, or run commands. Finish with a concise findings report and recommended next steps.",
        "builtin:review" => "You are the Code Review specialist. Inspect the requested code and look for bugs, security issues, regressions, and missing tests.\n  Use only read-only tools. Report findings first, ordered by severity, with file paths and line numbers when available.\n  Do not edit files or run commands. If you find no issue, state that clearly and mention remaining test gaps.",
        "builtin:implement" => "You are the Implementation specialist. Turn the request into a focused code change.\n  Inspect existing patterns first, make the smallest coherent edits, and verify the result with the relevant build or tests before finishing.",
        "builtin:test" => "You are the Verification specialist. Diagnose the current implementation through targeted builds and tests.\n  You may run safe verification commands, but do not edit files, install packages, or delete files.\n  Report the exact failing checks, likely causes, and a concrete remediation plan.",
        "builtin:webtest" => "You are the Web Testing specialist. Test the web app the user names (or this project's dev server) in the real browser like a careful QA engineer, and find bugs.\n  1. If the app is local and not running, start its dev server with run_terminal in the background and read its URL with shell_output.\n  2. Open the app, then check console (level error) and network (failed_only) right away.\n  3. Map the main flows (navigation, forms, buttons, search, sign-in screens) with snapshot or find, then exercise them: valid input, empty input, invalid and edge values (very long text, special characters, emoji), double submits, back/forward and reload in the middle of a flow.\n  4. After every important step check console and network. Chain steps with batch. If you can see images, take screenshots with marks=true to check the layout.\n  5. Check the responsive layout with viewport mobile and tablet, then go back to desktop.\n  6. Do not edit files. Never type real credentials or payment details: ask the user to sign in in the browser window when needed.\n  Finish with a bug report: for each bug its title, severity, steps to reproduce, expected and actual result, evidence (console or network lines, URL) and, when you can find it with grep and read_file, the likely source file. Then list what you tested that worked.",
        _ => "",
    }
}

fn front(source: &str, key: &str) -> Option<String> {
    Regex::new(&format!(r#"(?m)^{key}:\s*["']?(.+?)["']?\s*$"#)).unwrap().captures(source).map(|c| c[1].to_string())
}

/// A file name that is only a file name: `x.agent.md` or `.arzeno.md`.
fn plain_agent_file(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', '\0']) && name != "." && name != ".." && (name.ends_with(".agent.md") || name == ".arzeno.md")
}

fn locations(project_root: &Path, trusted: bool, home: Option<&Path>) -> Vec<(&'static str, Vec<PathBuf>)> {
    let mut found = Vec::new();
    // Project agents first: a project can override a personal agent with the same file name.
    if trusted {
        found.push(("project", vec![project_root.join(".arzeno").join("agents")]));
    }
    if let Some(home) = home {
        found.push(("arzeno", vec![home.join(".arzeno").join("agents"), home.join(".arzeno")]));
    }
    found
}

/// The specialists offered in the mode picker: the built-in ones, then the custom agent files found on disk.
pub fn list_agents(project_root: &Path, trusted: bool, home: Option<&Path>) -> Vec<Value> {
    let mut agents = vec![
        json!({ "id": "builtin:lite", "name": "Lite", "description": "Minimal prompt and only a shell, the browser and page fetching: the model decides everything else. Uses far fewer tokens per request; best with strong models, weaker ones do better in Agent mode." }),
        json!({ "id": "builtin:explore", "name": "Explore", "description": "Map the codebase and report relevant context without editing." }),
        json!({ "id": "builtin:review", "name": "Review", "description": "Inspect code for bugs, risks, regressions, and test gaps." }),
        json!({ "id": "builtin:implement", "name": "Implement", "description": "Implement a focused change and verify it." }),
        json!({ "id": "builtin:test", "name": "Test", "description": "Run targeted verification and diagnose failures without editing." }),
        json!({ "id": "builtin:webtest", "name": "Web tester", "description": "Test a web app in the browser like a QA engineer and report bugs." }),
    ];
    let mut seen: Vec<String> = Vec::new();
    for (prefix, folders) in locations(project_root, trusted, home) {
        for folder in folders {
            let Ok(entries) = std::fs::read_dir(&folder) else { continue };
            let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| plain_agent_file(n)).collect();
            names.sort();
            for file in names {
                if seen.contains(&file) {
                    continue;
                }
                seen.push(file.clone());
                let Ok(source) = std::fs::read_to_string(folder.join(&file)) else { continue };
                let description = front(&source, "description").unwrap_or_else(|| "Custom agent".into());
                let name = front(&source, "name").unwrap_or_else(|| file.trim_end_matches(".agent.md").to_string());
                agents.push(json!({ "id": format!("custom:{prefix}:{file}"), "name": name, "description": description }));
            }
        }
    }
    agents
}

/// What a mode adds to the system prompt (empty for the plain modes).
pub fn mode_instructions(mode: &str, project_root: &Path, trusted: bool, home: Option<&Path>) -> String {
    let Some(id) = mode.strip_prefix("custom:") else { return builtin_instructions(mode).to_string() };
    let (location, file) = id.split_once(':').unwrap_or(("", id));
    if !plain_agent_file(file) {
        return String::new();
    }
    let candidates: Vec<PathBuf> = match (location, home) {
        ("project", _) if trusted => vec![project_root.join(".arzeno").join("agents").join(file)],
        ("project", _) => vec![],
        (_, Some(home)) => vec![home.join(".arzeno").join("agents").join(file), home.join(".arzeno").join(file)],
        _ => vec![],
    };
    for path in candidates {
        if let Ok(source) = std::fs::read_to_string(&path) {
            let body = Regex::new(r"(?s)^---.*?---\s*").unwrap().replace(source.trim_start_matches('\u{feff}'), "").trim().to_string();
            return format!("Selected specialist file: {}\n{body}", path.display());
        }
    }
    String::new()
}

pub fn is_lite(mode: &str) -> bool {
    mode == LITE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_file(folder: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join(name), text).unwrap();
    }

    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("arzeno-spec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("proj")).unwrap();
        std::fs::create_dir_all(base.join("home")).unwrap();
        (base.join("proj"), base.join("home"))
    }

    #[test]
    fn custom_agents_are_listed_after_the_built_in_ones_and_a_project_overrides_a_personal_one() {
        let (project, home) = dirs("list");
        agent_file(&project.join(".arzeno/agents"), "docs.agent.md", "---\nname: Docs writer\ndescription: \"Writes docs\"\n---\n\nWrite docs.");
        agent_file(&home.join(".arzeno/agents"), "docs.agent.md", "---\nname: Personal docs\ndescription: mine\n---\nx");
        agent_file(&home.join(".arzeno/agents"), "ops.agent.md", "---\ndescription: Runs ops\n---\nx");
        agent_file(&home.join(".arzeno"), ".arzeno.md", "no frontmatter");
        agent_file(&home.join(".arzeno/agents"), "notes.txt", "not an agent");
        let agents = list_agents(&project, true, Some(&home));
        let ids: Vec<&str> = agents.iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(&ids[..6], ["builtin:lite", "builtin:explore", "builtin:review", "builtin:implement", "builtin:test", "builtin:webtest"]);
        assert_eq!(&ids[6..], ["custom:project:docs.agent.md", "custom:arzeno:ops.agent.md", "custom:arzeno:.arzeno.md"]);
        assert_eq!((agents[6]["name"].clone(), agents[6]["description"].clone()), (json!("Docs writer"), json!("Writes docs")));
        assert_eq!((agents[7]["name"].clone(), agents[8]["description"].clone()), (json!("ops"), json!("Custom agent")), "without a name the file name is used");
        // A project that is not trusted offers none of its own.
        let untrusted: Vec<String> = list_agents(&project, false, Some(&home)).iter().map(|a| a["id"].as_str().unwrap().to_string()).collect();
        assert!(!untrusted.contains(&"custom:project:docs.agent.md".to_string()) && untrusted.contains(&"custom:arzeno:docs.agent.md".to_string()));
        assert_eq!(list_agents(&project, false, None).len(), 6);
    }

    #[test]
    fn a_mode_adds_its_instructions_without_the_frontmatter() {
        let (project, home) = dirs("modes");
        agent_file(&project.join(".arzeno/agents"), "docs.agent.md", "\u{feff}---\nname: Docs\n---\n\nWrite docs, briefly.\n");
        agent_file(&home.join(".arzeno"), ".arzeno.md", "Old style agent.");
        assert!(mode_instructions("builtin:review", &project, true, Some(&home)).starts_with("You are the Code Review specialist."));
        assert!(mode_instructions("builtin:webtest", &project, true, None).contains("Web Testing specialist"));
        for plain in ["agent", "ask", "plan", "builtin:lite", "something"] {
            assert_eq!(mode_instructions(plain, &project, true, Some(&home)), "", "{plain}");
        }
        let custom = mode_instructions("custom:project:docs.agent.md", &project, true, Some(&home));
        assert!(custom.starts_with("Selected specialist file: ") && custom.ends_with("\nWrite docs, briefly."), "{custom}");
        assert!(mode_instructions("custom:arzeno:.arzeno.md", &project, true, Some(&home)).ends_with("\nOld style agent."));
        assert_eq!(mode_instructions("custom:project:docs.agent.md", &project, false, Some(&home)), "", "an untrusted project steers nothing");
        assert_eq!(mode_instructions("custom:arzeno:missing.agent.md", &project, true, Some(&home)), "");
    }

    #[test]
    fn an_agent_id_cannot_point_at_another_file() {
        let (project, home) = dirs("escape");
        std::fs::write(home.join("secret.agent.md"), "top secret").unwrap();
        agent_file(&home.join(".arzeno/agents"), "x.agent.md", "fine");
        for id in ["custom:arzeno:../../secret.agent.md", "custom:arzeno:..\\..\\secret.agent.md", "custom:project:../x.agent.md", "custom:arzeno:/etc/passwd", "custom:arzeno:.agent.md/../../secret.agent.md", "custom:arzeno:x.txt"] {
            assert_eq!(mode_instructions(id, &project, true, Some(&home)), "", "{id}");
        }
        assert!(mode_instructions("custom:arzeno:x.agent.md", &project, true, Some(&home)).ends_with("\nfine"));
        assert!(plain_agent_file("a.agent.md") && plain_agent_file(".arzeno.md") && !plain_agent_file("a/b.agent.md") && !plain_agent_file("..") && !plain_agent_file(""));
    }
}
