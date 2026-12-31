<p align="center"><img src="docs/screenshots/hero.png" alt="Arzeno: an autonomous coding agent that reads, edits, runs and verifies your code"></p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/server-Rust-f97316?logo=rust&logoColor=white">
  <img alt="axum + tokio" src="https://img.shields.io/badge/axum%20%2B%20tokio-single%20binary-9a3412">
  <a href="https://github.com/dumitruiuga/arzeno-r/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/dumitruiuga/arzeno-r?include_prereleases&color=f97316"></a>
  <a href="https://github.com/dumitruiuga/arzeno-r/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/dumitruiuga/arzeno-r/total?color=f97316"></a>
  <a href="#self-hosted-server-docker"><img alt="Docker" src="https://img.shields.io/badge/docker-ghcr.io-f97316?logo=docker&logoColor=white"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/Windows%20%7C%20Linux%20%7C%20macOS-d9531e">
  <a href="#license"><img alt="License" src="https://img.shields.io/badge/license-free%20for%20personal%20use-9a3412"></a>
</p>

# Arzeno (Rust)

**Arzeno** is an autonomous coding agent that you use from **any browser**: it reads and searches your code, edits files, runs your builds and tests, drives a real browser to check the result, and asks before it changes anything. This repository is the **Rust server** of Arzeno: one small binary (axum + tokio) plus the React web UI, with the same chat, agent and tools as the TypeScript version. It works with any OpenAI-compatible provider, with Google Gemini and with Anthropic, including local models (Ollama, LM Studio, llama.cpp, vLLM) that never leave your machine.

The UI shows an orange mark and a **Rust** badge next to the name, and the tab is titled *Arzeno (Rust)*, so it is never mistaken for the TypeScript server. The data files and the token and hash formats are the TypeScript server's own, so an existing data folder works with either.

## Get Arzeno

| | | |
|---|---|---|
| **Desktop app** | [**Download for Windows, macOS, Linux**](https://github.com/dumitruiuga/arzeno-r/releases/latest) | installer and portable `.exe`, `.dmg`, `.AppImage`, `.deb` |
| **VS Code extension** | [**Download the `.vsix` for your system**](https://github.com/dumitruiuga/arzeno-r/releases/latest) | `code --install-extension arzeno-r-<version>-<system>.vsix` |
| **Self-hosted** | [**Docker image**](#self-hosted-server-docker) | `docker pull ghcr.io/dumitruiuga/arzeno-r` |
| **From source** | [**Build with cargo**](#build-and-run) | `cargo run`, then open `http://127.0.0.1:8765` |
| **Server binaries** | [**Download for Windows, Linux, macOS**](https://github.com/dumitruiuga/arzeno-r/releases/latest) | the server and the web UI: `.zip` (Windows x64), `.tar.gz` (Linux x64, macOS arm64 and x64) |

## See it work

<p align="center"><img src="docs/screenshots/chat.png" alt="Arzeno builds a page: every change is shown as a diff you keep or undo"></p>
<p align="center"><sub>The agent builds, opens the page in a real browser and checks it on a phone-sized screen. Every change is a diff you keep or undo.</sub></p>

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/git.png" alt="Git panel with a commit message suggested by the model"><br><sub><b>Git, built in.</b> Review changes, commit and push.</sub></td>
    <td width="50%"><img src="docs/screenshots/browser.png" alt="The page the agent built, in the live browser view"><br><sub><b>A real browser.</b> The agent opens your app, clicks through it and reads console errors.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/files.png" alt="Code editor with the file tree"><br><sub><b>Files and editor.</b> Browse, edit and diff your project without leaving the chat.</sub></td>
    <td width="50%"><img src="docs/screenshots/both.png" alt="Chat and editor side by side"><br><sub><b>Chat and code side by side.</b> Follow the agent while it works in your files.</sub></td>
  </tr>
</table>

<sub>Screenshots of the TypeScript version's UI, which is the same page (the Rust build adds the orange mark and the **Rust** badge).</sub>

## What Arzeno does

- **Works like a senior engineer in your repo.** Plans multi-step work with a visible task list, reads files before editing them, searches with ripgrep, runs real shell commands (foreground and background) and verifies its work with your own test and build commands.
- **You stay in control.** Every edit shows its diff before you approve it: **Yes**, **Yes for this session** (all file edits, or every `npm test`), or **No**, and tell it what to do instead. Read-only actions run without interrupting you. Permission rules apply on top. Destructive commands (Docker removals, `terraform destroy`, `sudo`, deleting a drive…) ask every time in a red card, whatever the rules and auto-approve say; the worst ones are confirmed twice.
- **Plan mode.** Arzeno investigates read-only and hands you a plan; approve it and it implements in the same turn.
- **Asks when it should.** Questions appear as cards with options in the chat, not as guesses.
- **Parallel sub-agents.** Independent investigations run at the same time, each in its own card with live progress.
- **Specialists.** Lite, Explore, Review, Implement, Test and Web tester modes, plus your own `*.agent.md` files.
- **Long sessions.** When the context fills up, the conversation is compacted into a structured summary; everything you wrote is kept verbatim.
- **Rewind, fork, delete.** Go back to before any message and the files change back with it (a checkpoint is taken before each turn in a private git repository outside your project), fork a conversation from a message, or delete one.
- **Project instructions.** Put your conventions in `AGENTS.md` (or `.arzeno/AGENTS.md`) of a trusted project; Arzeno follows them. An `AGENTS.md` in a subfolder is read when the agent first works there.
- **Memory between conversations.** With your approval the agent notes your preferences (`~/.arzeno/memory/USER.md`) and facts about the project; later conversations start with them. It can also search and read earlier conversations of the project.
- **Skills, MCP and hooks.** `SKILL.md` workflows (installable from the skills.sh catalog), MCP servers whose tools the agent can use, and hook commands around the agent (`PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`).
- **A real browser.** The `browser` tool drives Chrome, Edge, Brave or Chromium through the DevTools protocol, in its own profile: open pages and local dev servers, read them, click, type, read console errors and network requests, take screenshots. Opening a page and interacting with a site ask for approval per site.
- **The web, safely.** `web_fetch` turns a page into text and `web_search` uses DuckDuckGo, SearXNG, Brave or Tavily. A fetch never reaches the server's own network: addresses are checked after DNS, the connection is pinned to them and every redirect is checked again.
- **Several projects.** Create an empty project or clone one from git, import a `.zip` / `.tar.gz`, extract an archive inside a project, download a project or folder as a zip.
- **Search every conversation.** `Ctrl+Shift+F` searches the saved conversations of every project by title and text.

## Build and run

Requirements: **Rust (stable)**. Node.js is needed only to rebuild the UI. The UI is prebuilt in `web/`, so the server runs without Node.

```bash
cargo run          # the first start prints a one-time password; open http://127.0.0.1:8765
cargo test         # the whole suite, with a real browser
```

On first start the log shows a one-time password: enter it in the browser, then choose your user name and password. Then open **Settings → Providers** and set a base URL and model:

| Provider | Type | Base URL |
|---|---|---|
| Anthropic | Anthropic | `https://api.anthropic.com` (a Claude model and your key) |
| Google Gemini | Google Gemini | `https://generativelanguage.googleapis.com/v1beta/openai` |
| OpenAI | OpenAI-compatible | `https://api.openai.com/v1` |
| Ollama | OpenAI-compatible | `http://localhost:11434/v1` |
| LM Studio | OpenAI-compatible | `http://localhost:1234/v1` |

Settings are stored in `state.json`; API keys are encrypted in `secrets.enc.json` (AES-256-GCM, the same format as the TypeScript server).

**Environment** (all optional):

| Variable | Default | |
|---|---|---|
| `ARZENO_PORT` | `8765` | port |
| `ARZENO_HOST` | `0.0.0.0` | address to listen on |
| `ARZENO_PROJECTS_ROOT` | `~/projects` | one folder per project |
| `ARZENO_DATA_DIR` | `~/.arzeno-server` | account, sessions, keys, settings, conversations |
| `ARZENO_WEB_ROOT` | `./web` | the built UI |
| `ARZENO_ALLOW_INSECURE_HTTP` | | `1`: sign-in cookies without `Secure`, for plain HTTP on a trusted LAN |
| `ARZENO_PUBLIC_URL`, `ARZENO_TRUST_PROXY` | | behind a reverse proxy with HTTPS |
| `ARZENO_BROWSER`, `ARZENO_BROWSER_HEADLESS`, `ARZENO_BROWSER_ARGS`, `ARZENO_BROWSER_PROFILE` | | the agent's browser: executable, hidden window, extra flags (`--no-sandbox` in a container), profile folder |
| `ARZENO_BROWSER_IDLE_MINUTES` | 10 when headless, else 0 | minutes without agent actions or input in the live view after which the browser is closed (0: never) |
| `PUID`, `PGID` | | as root (a container), everything the agent starts runs as this user and cannot read the server's data |

Rebuild the UI after changing `frontend/`:

```bash
cd frontend && npm install && npm run build   # rewrites web/
```

> `frontend/package.json` pins `webpack` to 5.110.3 on purpose: 5.114 produced a bundle that mounts React but renders nothing.

On Windows the project was developed with `rustup` `stable-x86_64-pc-windows-gnu` and MinGW (`winget install BrechtSanders.WinLibs.POSIX.UCRT`), because the MSVC Build Tools need administrator rights. With MSVC installed, the default toolchain works as well.

## Self-hosted server (Docker)

Arzeno runs on a server or a NAS and is used from any browser (PC or phone). Projects are folders inside one projects volume.

Each release publishes the image `ghcr.io/dumitruiuga/arzeno-r` (tags: the version and `latest`, amd64 and arm64). Use it in place of `arzeno-rust` below to skip the build.

```bash
docker build -t arzeno-rust .
docker run -d --name arzeno -p 8765:8765 \
  -v arzeno-data:/data -v arzeno-projects:/projects -v arzeno-agent:/agent-home arzeno-rust
docker logs arzeno        # shows the one-time password for the first sign-in
```

The image is Debian with **git, ripgrep, Node** (MCP servers, skills), **Chromium** (the browser tool, headless), a **build toolchain** (build-essential, cmake, pkg-config, OpenSSL headers, Python with pip and venv), debugging tools (`jq`, `strace`, `sqlite3`, `dig`, `ping`, `zip`, `wget`) and the **Docker client** with compose and buildx. Mount `/var/run/docker.sock` to let the agent use it.

The server starts as root only to prepare the volumes, `/data` stays `0700 root`, and everything the agent starts (shell, hooks, MCP servers, git, Chromium) runs as `PUID:PGID` (default 1000), so the agent cannot read the account, keys or settings.

> **Plain HTTP (for example `http://192.168.0.5:8765` on your home network):** the browser refuses the sign-in cookies unless you set `ARZENO_ALLOW_INSECURE_HTTP=1`. Everything sent over plain HTTP, including the password, travels unencrypted: use it only on a trusted network, and HTTPS for anything reachable from the internet.

A `docker-compose.yml` for a server behind a reverse proxy:

```yaml
services:
  arzeno:
    build: .                           # or the image you pushed
    container_name: arzeno
    restart: unless-stopped
    ports:
      - "127.0.0.1:8765:8765"          # only the reverse proxy on this machine reaches it
    environment:
      PUID: "1000"                     # owner of the project files on the host (id -u)
      PGID: "1000"                     # their group (id -g)
      TZ: Europe/Bucharest
      #ARZENO_PUBLIC_URL: https://arzeno.example.com
      #ARZENO_TRUST_PROXY: "1"
    volumes:
      - ./projects:/projects           # one folder per project
      - arzeno-data:/data              # account, settings, conversations, encrypted API keys
      - arzeno-agent-home:/agent-home  # the agent's home and browser profile
    shm_size: 1gb                      # the agent's browser needs shared memory
    cap_drop: [ALL]
    cap_add: [CHOWN, DAC_OVERRIDE, FOWNER, SETUID, SETGID, KILL]
    security_opt: ["no-new-privileges:true"]

volumes:
  arzeno-data:
  arzeno-agent-home:
```

A model server on the same host is reached at `http://host.docker.internal:11434/v1` once you add `extra_hosts: ["host.docker.internal:host-gateway"]`.

The whole test suite passes on Linux too (Debian, with Chromium and Node): `docker run --rm -v <this folder>:/src -w /src -e CARGO_TARGET_DIR=/target -v arzeno-target:/target <image with rust, node, git, ripgrep, chromium> cargo test`.

## Desktop app

`desktop/` is the window around the server: it starts the server on a free local port, signs in by itself and asks for the project folder (**File → Open Folder** changes it). No account or password to set up. To build it: `cargo build --release`, copy the binary, `web/`, `LICENSE` and `THIRD_PARTY_NOTICES.md` into `desktop/stage/`, then `npm ci && npm run dist` in `desktop/`. The installers are not code-signed, so Windows and macOS warn on first start.

## VS Code extension

`vscode-extension/` holds **Arzeno-R**, an extension that starts this server on a free local port and shows the chat in the sidebar, working on the folder you have open. `npm run package` there builds the release server, copies it and the web UI into the extension and runs `vsce` for your system. Each release attaches it for Windows x64, Linux x64 and macOS (arm64 and x64).

## Layout

| | |
|---|---|
| `src/` | the Rust server: config, auth, http, file service, git, project hub, chat controller, providers, agent and tools |
| `web/` | the built browser UI, served by the server (committed, so it runs without Node) |
| `frontend/` | the UI source (React + CodeMirror); `npm run build` rewrites `web/` |
| `vscode-extension/` | the VS Code extension |
| `docker/` | the container's entrypoint |
| `Dockerfile` | builds the UI and the server and runs it |

## Status

**Done**
- **Server:** auth (first run, setup, login, refresh with reuse detection, logout, password change, throttling), security headers and origin checks, projects (list, create empty or from git, trash, hide, trust), files (tree, read, write with etag, create, rename, delete to trash, raw, upload), zip download, import and extraction with limits against zip bombs, Git panel and access tokens.
- **Chat** over WebSocket, with the real protocol of the page: conversations saved like the TypeScript server, search, settings, provider test and model list, stop.
- **Agent:** streaming with retries; tools `read_file`, `write_file`, `edit_file`, `multi_replace_string_in_file`, `glob`, `grep`, `list_directory`, `run_terminal`, `shell_output`, `kill_shell`, `delete_file`, `memory`, `session_search`, `todo_write`, `ask_user`, `task`, `web_fetch`, `web_search`, `browser`; modes agent, ask and plan; approval cards with diff; repeat and failure guards; context compaction; guidance while it works; undo of a change.
- **Providers:** OpenAI-compatible, Google Gemini (through its OpenAI-compatible endpoint) and Anthropic (streamed, tools, prompt caching).
- **Message actions:** delete, fork and rewind.

**Also done**
- **The pages' own tools:** the live browser view (the agent's cursor, clicks and typing are animated in it), picking an element in it, opening it from the chat, a shell tab (`ARZENO_DISABLE_SHELL=1` turns it off), the context circle and viewer (what the model really receives, refreshed while it works), the goal and marathon mode, "Enhance prompt", attaching files from the device or the project (images, text, PDF, Word, Excel, PowerPoint, OpenDocument), and search, delete and open of conversations from the projects page.
- **Too-long requests:** when the model server refuses a request as longer than its context window, the conversation is compacted, then the biggest messages are cut, and the request is sent again (up to four rounds, each tighter).
- **Safety and suggestions:** secrets are masked before a request leaves for the model (Settings), agent commands can be confined with `bubblewrap` (Linux; in Docker add `--security-opt seccomp=unconfined` to `docker run`, or bubblewrap cannot start) and have secrets removed from their environment, and the next requests are suggested after a run.

**Not yet**
- A file watcher (the file tree refreshes when you ask), telling the agent which file is open in the editor, per-model cost tracking, reading or writing outside the project with approval.
- The extension does not yet open files or diffs in the editor.

## License

Arzeno is **source-available, not open source**. It is free for **personal use only**: you may install and run it on your own devices for your own private purposes.

Copying the Software or its source code, forking or mirroring it, modifying it, redistributing it, or using it for work, for an organization, or for any commercial purpose is not allowed without a separate written license. The Software may not be used to train machine-learning models.

The Software is provided "AS IS", without warranties of any kind. See the [LICENSE](LICENSE) file for the complete terms (Arzeno Free Personal Use License).

**Third parties.** [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) lists the crates the server is built from (all permissive: MIT, Apache-2.0, ISC, BSD, Unicode); regenerate it after a dependency change with `scripts/third-party-notices.js`. The web bundle's npm licences are in `web/assets/web.js.LICENSE.txt`; the file icons are the [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme) (MIT), with its licence in `web/assets/icons/LICENSE.txt`. The licence files ship in the Docker image (`/app`).
