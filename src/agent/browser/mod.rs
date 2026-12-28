//! Port of `agent/browser/*`: the agent's browser. A Chromium-based browser (Chrome, Edge, Brave, Chromium) in its own
//! window with tabs and its own profile, driven through the DevTools protocol. One session serves the whole process; it
//! starts on first use and reconnects when the window was closed.
//!
//! Left out against the TypeScript version: the animated cursor and frame shown to someone watching, "pick an element"
//! and the live view (they belong to the web page's browser tab, which is not ported yet).

use std::path::{Path, PathBuf};

mod cdp;
mod session;
mod tool;

pub use cdp::{Cdp, FollowUp};
pub use session::{idle_time, BrowserOptions, BrowserSession, ConsoleEntry, NetworkEntry, Tab, Target, normalize_url, scripts, script, effects_on, click_word, shorten, key_definition, jpeg_size, on_event};
pub use tool::{BrowserResult, Kind, NAVIGATION_ACTIONS, READ_ACTIONS, action_host, action_kind, active_host_now, describe_call, reserved_port_of, run_action, shared};

// ===== Finding a browser =====

pub fn find_browser() -> Option<(String, PathBuf)> {
    if let Ok(path) = std::env::var("ARZENO_BROWSER") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Some((path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "browser".into()), path));
        }
    }
    let env = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let mut candidates: Vec<(&str, PathBuf)> = Vec::new();
    if cfg!(windows) {
        for root in [env("ProgramFiles"), env("ProgramFiles(x86)"), env("LOCALAPPDATA")].into_iter().flatten() {
            candidates.push(("Chrome", root.join("Google/Chrome/Application/chrome.exe")));
            candidates.push(("Edge", root.join("Microsoft/Edge/Application/msedge.exe")));
            candidates.push(("Brave", root.join("BraveSoftware/Brave-Browser/Application/brave.exe")));
            candidates.push(("Chromium", root.join("Chromium/Application/chrome.exe")));
        }
    } else if cfg!(target_os = "macos") {
        for root in ["/Applications".to_string(), format!("{}/Applications", std::env::var("HOME").unwrap_or_default())] {
            for (name, app, binary) in [("Chrome", "Google Chrome", "Google Chrome"), ("Edge", "Microsoft Edge", "Microsoft Edge"), ("Brave", "Brave Browser", "Brave Browser"), ("Chromium", "Chromium", "Chromium")] {
                candidates.push((name, PathBuf::from(format!("{root}/{app}.app/Contents/MacOS/{binary}"))));
            }
        }
    } else {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        dirs.extend(["/usr/bin", "/snap/bin", "/usr/local/bin"].iter().map(PathBuf::from));
        for (name, binary) in [("Chrome", "google-chrome"), ("Chrome", "google-chrome-stable"), ("Chromium", "chromium"), ("Chromium", "chromium-browser"), ("Edge", "microsoft-edge"), ("Edge", "microsoft-edge-stable"), ("Brave", "brave-browser")] {
            for dir in &dirs {
                candidates.push((name, dir.join(binary)));
            }
        }
    }
    candidates.into_iter().find(|(_, path)| path.exists()).map(|(name, path)| (name.to_string(), path))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn addresses_are_completed_like_a_user_would_type_them() {
        assert_eq!(normalize_url("example.com/a"), "https://example.com/a");
        assert_eq!(normalize_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_url("127.0.0.1/x"), "http://127.0.0.1/x");
        assert_eq!(normalize_url("[::1]:80"), "http://[::1]:80");
        assert_eq!(normalize_url("localhost.evil.com"), "https://localhost.evil.com", "only the host itself counts as local");
        for kept in ["http://a", "HTTPS://a", "file:///x", "about:blank", "data:text/html,hi", "chrome://version"] {
            assert_eq!(normalize_url(kept), kept);
        }
    }

    #[test]
    fn a_call_needs_the_approval_of_its_strongest_step() {
        let kind = |v: serde_json::Value| action_kind(&v);
        assert_eq!(kind(json!({ "action": "snapshot" })), Kind::Read);
        assert_eq!(kind(json!({ "action": "open", "url": "x" })), Kind::Navigate);
        assert_eq!(kind(json!({ "action": "click", "ref": 1 })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "evaluate", "script": "1" })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "batch", "steps": [{ "action": "snapshot" }, { "action": "open" }] })), Kind::Navigate);
        assert_eq!(kind(json!({ "action": "batch", "steps": [{ "action": "open" }, { "action": "type", "text": "a" }, { "action": "tabs" }] })), Kind::Interact);
        assert_eq!(kind(json!({ "action": "batch", "steps": [] })), Kind::Read);
        assert_eq!(action_host(&json!({ "action": "open", "url": "docs.rs/axum" }), "other"), "docs.rs");
        assert_eq!(action_host(&json!({ "action": "batch", "steps": [{ "action": "click" }, { "action": "open", "url": "localhost:3000" }] }), "other"), "localhost");
        assert_eq!(action_host(&json!({ "action": "click" }), "shop.test"), "shop.test");
        assert_eq!(describe_call(&json!({ "action": "click", "ref": 7 }), "shop.test"), "Browser: click [7] on shop.test");
        assert_eq!(describe_call(&json!({ "action": "batch", "steps": [{ "action": "open", "url": "a.test" }, { "action": "type", "text": "hi", "ref": 2, "submit": true }] }), "a.test"), "Browser: 2 steps\n1. open a.test\n2. type \"hi\" [2] and press Enter on a.test");
        assert_eq!(describe_call(&json!({ "action": "snapshot" }), ""), "Browser: snapshot");
    }

    #[test]
    fn the_apps_own_port_is_not_a_page_to_open() {
        let ports = [8765u16];
        for own in ["http://localhost:8765/", "127.0.0.1:8765", "http://0.0.0.0:8765/x", "http://[::1]:8765"] {
            assert_eq!(reserved_port_of(own, &ports), Some(8765), "{own}");
        }
        for other in ["http://localhost:3000", "https://example.com:8765", "http://localhost", "file:///x", "not a url at all"] {
            assert_eq!(reserved_port_of(other, &ports), None, "{other}");
        }
        assert_eq!(reserved_port_of("http://localhost:8765", &[]), None);
    }

    #[test]
    fn the_page_scripts_get_their_target_and_values() {
        let located = script("locate", Some(&Target { reference: Some(5), ..Default::default() }), &[]);
        assert!(located.contains("({\"ref\":5})") && !located.contains("__TARGET__"));
        let by_text = Target { text: Some("Sign \"in\"".into()), ..Default::default() };
        assert!(script("focus", Some(&by_text), &[("__CLEAR__", "true".into())]).contains("{\"text\":\"Sign \\\"in\\\"\"}") && script("focus", Some(&by_text), &[("__CLEAR__", "true".into())]).contains("if (true)"));
        assert!(script("snapshot", None, &[("__MAX__", "6000".into())]).contains("const MAX = 6000;"));
        assert!(script("find", None, &[("\"__QUERY__\"", json!("log\"in").to_string())]).contains("\"log\\\"in\".toLowerCase()"));
        assert_eq!(Target { reference: Some(2), ..Default::default() }.describe(), "ref 2");
        assert_eq!(shorten("  a   b  ", 10), "a b");
    }

    #[test]
    fn jpeg_sizes_are_read_from_the_header() {
        let mut data = vec![0xff, 0xd8, 0xff, 0xc0, 0, 17, 8, 0x01, 0x2c, 0x00, 0xc8];
        data.extend(std::iter::repeat(0).take(20));
        assert_eq!(jpeg_size(&data), Some((200, 300)));
        assert_eq!(jpeg_size(&[0, 1, 2]), None);
    }

    // ----- A real browser -----

    /// A page that exercises what the tool does: a form, a button, console output, a failing request and navigation.
    pub(crate) async fn test_site() -> String {
        use axum::{routing::get, Router};
        let app = Router::new()
            .route("/", get(|| async { axum::response::Html(r#"<!doctype html><html><head><title>Test shop</title></head><body>
                <h1>Test shop</h1>
                <label>Search <input id="q" name="q" placeholder="find a product"></label>
                <button id="go" onclick="document.getElementById('out').textContent='searched: ' + document.getElementById('q').value; console.log('search clicked'); fetch('/missing');">Search</button>
                <select id="size"><option value="s">Small</option><option value="l">Large</option></select>
                <p id="out">nothing yet</p>
                <a href="/second">Go to the second page</a>
                <script>console.error('boot problem'); window.addEventListener('keydown', e => { if (e.key === 'F2') document.getElementById('out').textContent = 'F2 pressed'; });</script>
                </body></html>"#) }))
            .route("/second", get(|| async { axum::response::Html("<!doctype html><title>Second</title><h2>Second page</h2><p>Hello from the second page.</p>") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    pub(crate) fn headless_session(name: &str) -> Option<Arc<BrowserSession>> {
        find_browser()?;
        let profile = std::env::temp_dir().join(format!("arzeno-browser-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        let mut env: Vec<(String, String)> = std::env::vars().collect();
        env.push(("ARZENO_TEST".into(), "1".into()));
        Some(BrowserSession::new(BrowserOptions { profile_dir: profile, headless: true, env, extra_args: vec!["--disable-gpu".into(), "--no-sandbox".into()], idle: None }))
    }

    #[tokio::test]
    async fn a_real_browser_opens_reads_clicks_types_and_reports_what_went_wrong() {
        let Some(browser) = headless_session("real") else { return };
        let site = test_site().await;
        let run = |p: serde_json::Value| {
            let browser = browser.clone();
            async move { run_action(&browser, &p, &[]).await }
        };
        let opened = run(json!({ "action": "open", "url": &site })).await;
        assert!(opened.success, "{:?}", opened.error);
        assert!(opened.output.contains("Page: Test shop") && opened.output.contains("# Test shop") && opened.output.contains("input \"find a product\"") && opened.output.contains("button \"Search\"") && opened.output.contains("link \"Go to the second page\""), "{}", opened.output);
        assert!(opened.output.contains("Note: ") && opened.output.contains("console error(s)"), "the boot error is noticed: {}", opened.output);
        let refs: Vec<(String, String)> = opened.output.lines().filter_map(|l| l.strip_prefix('[')).filter_map(|l| l.split_once("] ")).map(|(n, rest)| (n.to_string(), rest.to_string())).collect();
        let ref_of = |needle: &str| refs.iter().find(|(_, r)| r.contains(needle)).map(|(n, _)| n.parse::<u64>().unwrap()).unwrap_or_else(|| panic!("no ref for {needle} in {refs:?}"));

        // Type into the field by ref, choose an option, click the button.
        let typed = run(json!({ "action": "type", "ref": ref_of("input"), "text": "red shoes" })).await;
        assert!(typed.success, "{:?}", typed.error);
        let chosen = run(json!({ "action": "select", "selector": "#size", "option": "Large" })).await;
        assert_eq!(chosen.output, "Selected \"Large\".");
        let clicked = run(json!({ "action": "click", "ref": ref_of("button \"Search\"") })).await;
        assert!(clicked.success && clicked.output.contains("searched: red shoes"), "{:?} {}", clicked.error, clicked.output);
        // What happened in the page.
        let console = run(json!({ "action": "console" })).await;
        assert!(console.output.contains("[error] boot problem") && console.output.contains("[log] search clicked"), "{}", console.output);
        let errors = run(json!({ "action": "console", "level": "error" })).await;
        assert!(errors.output.contains("boot problem") && !errors.output.contains("search clicked"));
        let failed = run(json!({ "action": "network", "failed_only": true })).await;
        assert!(failed.output.contains("GET 404") && failed.output.contains("/missing"), "{}", failed.output);
        let value = run(json!({ "action": "evaluate", "script": "({ answer: 6 * 7, title: document.title, typed: document.getElementById('q').value, size: document.getElementById('size').value })" })).await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&value.output).unwrap(), json!({ "answer": 42, "title": "Test shop", "typed": "red shoes", "size": "l" }));
        assert_eq!(run(json!({ "action": "evaluate", "script": "const once = 1; once" })).await.output, "1");
        assert_eq!(run(json!({ "action": "evaluate", "script": "const once = 2; once" })).await.output, "2", "a const can be declared again, as in the DevTools console");
        let thrown = run(json!({ "action": "evaluate", "script": "nope.nothing" })).await;
        assert!(!thrown.success && thrown.error.unwrap().contains("nope is not defined"));
        // Keys, text search, finding elements.
        assert!(run(json!({ "action": "press", "key": "F2" })).await.success);
        assert_eq!(run(json!({ "action": "evaluate", "script": "document.getElementById('out').textContent" })).await.output, "F2 pressed");
        assert!(run(json!({ "action": "wait", "text": "f2 pressed", "ms": 2000 })).await.output.starts_with("Found text"));
        assert!(!run(json!({ "action": "wait", "selector": "#never", "ms": 400 })).await.success);
        let found = run(json!({ "action": "find", "query": "find product" })).await;
        assert!(found.output.starts_with("Elements matching \"find product\":") && found.output.contains("\"find a product\""), "{}", found.output);
        // Navigation: a link, tabs, back.
        let link = run(json!({ "action": "click", "text": "Go to the second page" })).await;
        assert!(link.success && link.output.contains("Page: Second"), "{:?} {}", link.error, link.output);
        assert!(run(json!({ "action": "text" })).await.output.contains("Hello from the second page."));
        let back = run(json!({ "action": "back" })).await;
        assert!(back.output.contains("Page: Test shop"), "{}", back.output);
        assert!(run(json!({ "action": "forward" })).await.output.contains("Page: Second"), "forward returns to the page we left");
        assert_eq!(run(json!({ "action": "forward" })).await.output, "There is no page to go forward to.");
        assert!(run(json!({ "action": "back" })).await.output.contains("Page: Test shop"));
        let second_tab = run(json!({ "action": "open", "url": format!("{site}/second"), "new_tab": true })).await;
        assert!(second_tab.output.contains("Page: Second"));
        let tabs = run(json!({ "action": "tabs" })).await;
        assert!(tabs.output.contains("[1] Test shop") && tabs.output.contains("*") && tabs.output.contains("/second"), "{}", tabs.output);
        assert!(run(json!({ "action": "switch_tab", "tab": 1 })).await.output.contains("Page: Test shop"));
        assert!(run(json!({ "action": "switch_tab", "tab": 9 })).await.error.unwrap().contains("There is no tab 9"));
        assert!(run(json!({ "action": "close_tab", "tab": 2 })).await.output.starts_with("Closed the tab."));
        // Pictures and coordinates.
        let shot = run(json!({ "action": "screenshot", "marks": true })).await;
        assert!(shot.success && shot.images.len() == 1 && shot.images[0].0.starts_with("data:image/jpeg;base64,"), "{:?}", shot.error);
        assert!(shot.output.contains("Marked elements (use ref=N):") && shot.output.contains("click_at/hover/drag/scroll coordinates"), "{}", shot.output);
        let image = base64::engine::general_purpose::STANDARD.decode(shot.images[0].0.trim_start_matches("data:image/jpeg;base64,")).unwrap();
        assert!(jpeg_size(&image).map(|(w, h)| w > 100 && h > 100).unwrap_or(false));
        let page = run(json!({ "action": "screenshot", "full_page": true })).await;
        assert!(page.output.starts_with("Screenshot of the whole page"));
        let zoom = run(json!({ "action": "zoom", "region": [0, 0, 200, 100] })).await;
        assert!(zoom.success && zoom.output.starts_with("Zoomed screenshot"), "{:?}", zoom.error);
        let at = run(json!({ "action": "click_at", "x": 20, "y": 20 })).await;
        assert!(at.success, "{:?}", at.error);
        // Responsive testing.
        let mobile = run(json!({ "action": "viewport", "preset": "mobile" })).await;
        assert!(mobile.success && mobile.output.starts_with("Viewport set to 390×844"), "{:?}", mobile.error);
        assert_eq!(run(json!({ "action": "evaluate", "script": "screen.width" })).await.output, "390");
        assert!(run(json!({ "action": "viewport", "preset": "desktop" })).await.output.contains("desktop"));
        // A batch runs in order and stops at the first failure.
        let batch = run(json!({ "action": "batch", "steps": [{ "action": "open", "url": &site }, { "action": "type", "selector": "#q", "text": "batch" }, { "action": "click", "selector": "#go" }] })).await;
        assert!(batch.success && batch.output.contains("1. open:") && batch.output.contains("3. click:") && batch.output.contains("searched: batch"), "{:?} {}", batch.error, batch.output);
        let stopped = run(json!({ "action": "batch", "steps": [{ "action": "click", "selector": "#nope" }, { "action": "tabs" }] })).await;
        assert!(!stopped.success && stopped.error.as_ref().unwrap().starts_with("Batch stopped at step 1 of 2.") && !stopped.error.as_ref().unwrap().contains("2. tabs"), "{:?}", stopped.error);
        // Mistakes are explained.
        assert!(run(json!({ "action": "click", "selector": "#nope" })).await.error.unwrap().contains("No element matches selector #nope"));
        assert!(run(json!({ "action": "click" })).await.error.unwrap().contains("click needs ref, selector or text"));
        assert!(run(json!({ "action": "type", "ref": 1 })).await.error.unwrap().contains("type needs text"));
        assert!(run(json!({ "action": "dance" })).await.error.unwrap().contains("Unknown browser action"));
        // A port nothing listens on (picked, not assumed: a developer machine may well run something on 8765).
        let free = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
        let url = format!("http://localhost:{free}/");
        let unreachable = run(json!({ "action": "open", "url": url })).await;
        assert!(unreachable.error.unwrap().contains(&format!("Could not open {url}")), "without a reserved port it is just a page that fails to load");
        let reserved = run_action(&browser, &json!({ "action": "open", "url": url }), &[free]).await;
        assert!(reserved.error.unwrap().starts_with(&format!("Not opened: port {free} on this machine is the Arzeno server")));
        browser.close().await;
    }

    #[test]
    fn only_a_headless_browser_is_closed_when_idle_unless_set_otherwise() {
        assert_eq!(idle_time(None, true), Some(Duration::from_secs(600)));
        assert_eq!(idle_time(None, false), None);
        assert_eq!(idle_time(Some("0"), true), None);
        assert_eq!(idle_time(Some("3"), false), Some(Duration::from_secs(180)));
        assert_eq!(idle_time(Some("soon"), true), None);
    }

    #[tokio::test]
    async fn an_idle_browser_is_closed_and_its_page_comes_back() {
        let Some(other) = headless_session("idle") else { return };
        let browser = BrowserSession::new(BrowserOptions { idle: Some(Duration::from_secs(10)), ..other.options.clone() });
        let site = test_site().await;
        assert!(run_action(&browser, &json!({ "action": "open", "url": format!("{site}/second") }), &[]).await.success);
        assert!(browser.view_state().0);
        let started = std::time::Instant::now();
        while browser.view_state().0 && started.elapsed() < Duration::from_secs(60) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        println!("closed after {:?}", started.elapsed());
        assert!(!browser.view_state().0, "closed for being idle");
        let again = run_action(&browser, &json!({ "action": "text" }), &[]).await;
        assert!(again.output.contains("Hello from the second page."), "{:?} {}", again.error, again.output);
        browser.close().await;
    }

    #[tokio::test]
    async fn dialogs_do_not_freeze_the_page() {
        let Some(browser) = headless_session("dialog") else { return };
        let page = "data:text/html,<button id=b onclick=\"alert('careful'); document.title = 'after alert'\">go</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let click = run_action(&browser, &json!({ "action": "click", "selector": "#b" }), &[]).await;
        assert!(click.success, "{:?}", click.error);
        assert_eq!(run_action(&browser, &json!({ "action": "evaluate", "script": "document.title" }), &[]).await.output, "after alert", "the alert was accepted and the script went on");
        assert!(run_action(&browser, &json!({ "action": "console" }), &[]).await.output.contains("[dialog] alert: careful"));
        browser.close().await;
    }

    #[tokio::test]
    async fn the_page_shows_that_the_agent_controls_it_and_what_it_does() {
        let Some(browser) = headless_session("fx") else { return };
        let page = "data:text/html,<input id=i><button id=b>go</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let probe = |expression: &'static str| {
            let browser = browser.clone();
            async move { run_action(&browser, &json!({ "action": "evaluate", "script": expression }), &[]).await.output }
        };
        // The frame and its badge are on the page the agent opened.
        assert_eq!(probe("document.getElementById('__arzeno_frame') ? document.getElementById('__arzeno_frame').innerText : 'none'").await, "Arzeno controls this tab");
        // A click moves the Arzeno cursor there and captions the action.
        assert!(run_action(&browser, &json!({ "action": "click", "selector": "#b" }), &[]).await.success);
        assert_eq!(probe("document.getElementById('__arzeno_cursor') ? 'cursor' : 'none'").await, "cursor");
        assert!(probe("document.getElementById('__arzeno_fx').innerText").await.contains("Click button \"go\""));
        assert!(run_action(&browser, &json!({ "action": "type", "selector": "#i", "text": "hola" }), &[]).await.success);
        assert!(probe("document.getElementById('__arzeno_fx').innerText").await.contains("Type \"hola\""));
        // A screenshot is taken without them (the model sees the page as it is) and they are back right after.
        let shot = run_action(&browser, &json!({ "action": "screenshot" }), &[]).await;
        assert!(shot.success, "{:?}", shot.error);
        assert_eq!(probe("document.getElementById('__arzeno_frame').style.visibility").await, "visible");
        browser.close().await;
    }

    #[tokio::test]
    async fn the_user_can_point_at_an_element_and_it_is_described_with_a_screenshot() {
        let Some(browser) = headless_session("pick") else { return };
        let page = "data:text/html,<h1>Titlu</h1><button id=buy class=primary data-x=1>Cumpara acum</button>";
        assert!(run_action(&browser, &json!({ "action": "open", "url": page }), &[]).await.success);
        let waiting = { let b = browser.clone(); tokio::spawn(async move { b.pick_element(&tokio_util::sync::CancellationToken::new(), Duration::from_secs(30)).await }) };
        tokio::time::sleep(Duration::from_millis(900)).await;
        // The user clicks on the button in the live view: the click reaches the page's picker.
        let click = run_action(&browser, &json!({ "action": "click", "selector": "#buy" }), &[]).await;
        assert!(click.success, "{:?}", click.error);
        let picked = waiting.await.unwrap().unwrap().expect("an element was picked");
        assert_eq!((picked["tag"].as_str(), picked["selector"].as_str(), picked["text"].as_str()), (Some("button"), Some("#buy"), Some("Cumpara acum")), "{picked}");
        assert_eq!(picked["attributes"]["data-x"], "1");
        assert!(picked["screenshot"].as_str().unwrap_or("").starts_with("data:image/"), "an image of the element");
        // Cancel: nothing is picked and the picker is gone.
        let token = tokio_util::sync::CancellationToken::new();
        let cancelled = { let (b, t) = (browser.clone(), token.clone()); tokio::spawn(async move { b.pick_element(&t, Duration::from_secs(30)).await }) };
        tokio::time::sleep(Duration::from_millis(600)).await;
        token.cancel();
        assert!(cancelled.await.unwrap().unwrap().is_none());
        assert_eq!(run_action(&browser, &json!({ "action": "evaluate", "script": "String(window.__arzenoPickerActive)" }), &[]).await.output, "false");
        browser.close().await;
    }
}