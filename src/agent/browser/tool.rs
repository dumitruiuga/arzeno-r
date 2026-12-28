//! The browser tool: what a call may do, how it is described for approval, and the dispatch that runs it.

use std::sync::{Arc, OnceLock};

use serde_json::{json, Value};

use super::session::{BrowserOptions, BrowserSession, Target, normalize_url};

pub const READ_ACTIONS: &[&str] = &["tabs", "snapshot", "text", "find", "screenshot", "zoom", "console", "network", "response_body", "wait", "scroll", "scroll_at", "hover"];
pub const NAVIGATION_ACTIONS: &[&str] = &["open", "switch_tab", "close_tab", "back", "forward", "reload", "viewport"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Read,
    Navigate,
    Interact,
}

/// What a browser call may do: a batch needs the approval of its strongest step.
pub fn action_kind(parameters: &Value) -> Kind {
    let action = parameters["action"].as_str().unwrap_or("");
    if action == "batch" {
        return parameters["steps"].as_array().into_iter().flatten().map(action_kind).max().unwrap_or(Kind::Read);
    }
    if READ_ACTIONS.contains(&action) {
        Kind::Read
    } else if NAVIGATION_ACTIONS.contains(&action) {
        Kind::Navigate
    } else {
        Kind::Interact
    }
}

/// The site a call is about, for approval scopes: the URL being opened, else the active tab.
pub fn action_host(parameters: &Value, active_host: &str) -> String {
    let open = if parameters["action"] == "batch" { parameters["steps"].as_array().into_iter().flatten().find(|s| s["action"] == "open" && s["url"].is_string()) } else if parameters["action"] == "open" { Some(parameters) } else { None };
    match open.and_then(|o| o["url"].as_str()) {
        Some(url) => reqwest::Url::parse(&normalize_url(url)).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default(),
        None => active_host.to_string(),
    }
}

pub fn describe_call(parameters: &Value, active_host: &str) -> String {
    if parameters["action"] == "batch" {
        let steps = parameters["steps"].as_array().cloned().unwrap_or_default();
        let lines: Vec<String> = steps.iter().enumerate().map(|(i, s)| format!("{}. {}", i + 1, describe_call(s, active_host).trim_start_matches("Browser: "))).collect();
        return format!("Browser: {} steps\n{}", steps.len(), lines.join("\n"));
    }
    let text = |k: &str| parameters[k].as_str().unwrap_or("").to_string();
    let target = if parameters["ref"].is_number() { format!(" [{}]", parameters["ref"]) } else if !text("selector").is_empty() { format!(" {}", text("selector")) } else if !text("text").is_empty() && text("action") == "click" { format!(" \"{}\"", text("text")) } else { String::new() };
    let host = if active_host.is_empty() { "the page".to_string() } else { active_host.to_string() };
    match text("action").as_str() {
        "open" => format!("Browser: open {}{}", text("url"), if parameters["new_tab"] == json!(true) { " in a new tab" } else { "" }),
        "click" => format!("Browser: click{target} on {host}"),
        "click_at" => format!("Browser: click at ({}, {}) on {host}", parameters["x"], parameters["y"]),
        "drag" => format!("Browser: drag ({}, {}) → ({}, {}) on {host}", parameters["x"], parameters["y"], parameters["to_x"], parameters["to_y"]),
        "type" => format!("Browser: type \"{}\"{target}{} on {host}", text("text").chars().take(120).collect::<String>(), if parameters["submit"] == json!(true) { " and press Enter" } else { "" }),
        "press" => format!("Browser: press {}", text("key")),
        "select" => format!("Browser: select \"{}\"{target}", text("option")),
        "viewport" => format!("Browser: viewport {}", if text("preset").is_empty() { format!("{}×{}", parameters["width"], parameters["height"]) } else { text("preset") }),
        "evaluate" => format!("Browser: run JavaScript on {host}\n{}", text("script").chars().take(600).collect::<String>()),
        other => format!("Browser: {other}{target}"),
    }
}

/// The reserved port a URL points at on this machine, if any: the app's own server, which a model sometimes opens by mistake.
pub fn reserved_port_of(url: &str, reserved: &[u16]) -> Option<u16> {
    if reserved.is_empty() {
        return None;
    }
    let lower = url.trim().to_lowercase();
    let full = if lower.contains("://") { url.trim().to_string() } else { format!("http://{}", url.trim()) };
    let parsed = reqwest::Url::parse(&full).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") || !matches!(parsed.host_str()?.to_lowercase().as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]" | "::1") {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    reserved.contains(&port).then_some(port)
}

pub struct BrowserResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
    /// (data URL, caption) for models that accept images.
    pub images: Vec<(String, String)>,
}

fn ok(output: String) -> BrowserResult {
    BrowserResult { success: true, output, error: None, images: Vec::new() }
}

fn fail(error: String) -> BrowserResult {
    BrowserResult { success: false, output: String::new(), error: Some(error), images: Vec::new() }
}

fn element_target(p: &Value, allow_text: bool) -> Option<Target> {
    if let Some(r) = p["ref"].as_u64().filter(|r| *r > 0) {
        return Some(Target { reference: Some(r), ..Default::default() });
    }
    if let Some(s) = p["selector"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(Target { selector: Some(s.to_string()), ..Default::default() });
    }
    if allow_text {
        if let Some(t) = p["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
            return Some(Target { text: Some(t.to_string()), ..Default::default() });
        }
    }
    None
}

fn number(p: &Value, key: &str) -> Option<f64> {
    p[key].as_f64().or_else(|| p[key].as_str().and_then(|s| s.parse().ok()))
}

fn has_point(p: &Value) -> bool {
    number(p, "x").is_some() && number(p, "y").is_some()
}

/// Runs one action (or a batch of up to 25 steps, stopping at the first failure).
pub async fn run_action(session: &Arc<BrowserSession>, parameters: &Value, reserved_ports: &[u16]) -> BrowserResult {
    let result = perform(session, parameters, reserved_ports).await;
    // The idle countdown starts when the action ends, however long it took.
    session.touch();
    result
}

async fn perform(session: &Arc<BrowserSession>, parameters: &Value, reserved_ports: &[u16]) -> BrowserResult {
    if parameters["action"] == "batch" {
        let steps = parameters["steps"].as_array().cloned().unwrap_or_default();
        if steps.is_empty() {
            return fail("batch needs steps: [{action, ...}, ...].".into());
        }
        if steps.iter().any(|s| s["action"] == "batch") {
            return fail("A batch cannot contain another batch.".into());
        }
        let (mut parts, mut images) = (Vec::new(), Vec::new());
        for (index, step) in steps.iter().take(25).enumerate() {
            let result = Box::pin(run_action(session, step, reserved_ports)).await;
            images.extend(result.images);
            if !result.success {
                parts.push(format!("{}. {}: FAILED — {}", index + 1, step["action"].as_str().unwrap_or(""), result.error.clone().unwrap_or_default()));
                let keep = images.len().saturating_sub(2);
                return BrowserResult { success: false, output: String::new(), error: Some(format!("Batch stopped at step {} of {}.\n\n{}", index + 1, steps.len(), parts.join("\n\n"))), images: images.split_off(keep) };
            }
            // Intermediate page outlines are long; keep each step short and the last one complete.
            let text = if index == steps.len() - 1 { result.output } else { result.output.lines().take(3).collect::<Vec<_>>().join("\n") };
            parts.push(format!("{}. {}: {text}", index + 1, step["action"].as_str().unwrap_or("")));
        }
        let keep = images.len().saturating_sub(2);
        return BrowserResult { success: true, output: parts.join("\n\n"), error: None, images: images.split_off(keep) };
    }
    if parameters["action"] == "open" {
        if let Some(port) = parameters["url"].as_str().and_then(|u| reserved_port_of(u, reserved_ports)) {
            return fail(format!("Not opened: port {port} on this machine is the Arzeno server you run in, not a server you started, so it would show Arzeno's own sign-in page. Instead, serve the page on another port (for example `python -m http.server 8080` or `npx serve -l 8080`) and open that."));
        }
    }
    let mut result = run_one(session, parameters).await;
    if result.success && parameters["screenshot"] == json!(true) && !matches!(parameters["action"].as_str(), Some("screenshot" | "zoom")) {
        if let Ok((url, description)) = session.screenshot(false, None, false, None).await {
            result.images.push((url, format!("{description}:")));
        }
    }
    result
}

async fn run_one(session: &Arc<BrowserSession>, p: &Value) -> BrowserResult {
    let action = p["action"].as_str().unwrap_or("").to_string();
    let reply = |result: Result<String, String>| match result {
        Ok(text) => ok(text),
        Err(error) => fail(format!("browser {action}: {error}")),
    };
    let bad = |message: &str| fail(message.to_string());
    let direction = || p["direction"].as_str().filter(|d| ["up", "down", "left", "right"].contains(d)).unwrap_or("down").to_string();
    let button = || if p["right"] == json!(true) { "right" } else { "left" };
    match action.as_str() {
        "open" => match p["url"].as_str().filter(|u| !u.is_empty()) {
            Some(url) => reply(session.open(url, p["new_tab"] == json!(true)).await),
            None => bad("open needs a url."),
        },
        "tabs" => reply(session.list_tabs().await),
        "switch_tab" => reply(session.switch_tab(number(p, "tab").unwrap_or(0.0) as usize).await),
        "close_tab" => reply(session.close_tab(number(p, "tab").filter(|t| *t > 0.0).map(|t| t as usize)).await),
        "back" | "forward" | "reload" => reply(session.history(&action).await),
        "viewport" => reply(session.set_viewport(p["preset"].as_str(), number(p, "width").map(|w| w as u32), number(p, "height").map(|h| h as u32)).await),
        "snapshot" => reply(session.snapshot(14_000).await),
        "text" => reply(session.page_text(20_000).await),
        "find" => match p["query"].as_str().or_else(|| p["text"].as_str()).filter(|q| !q.is_empty()) {
            Some(query) => reply(session.find(query).await),
            None => bad("find needs a query."),
        },
        "screenshot" | "zoom" => {
            let region = p["region"].as_array().filter(|r| r.len() == 4).map(|r| [r[0].as_f64().unwrap_or(0.0), r[1].as_f64().unwrap_or(0.0), r[2].as_f64().unwrap_or(0.0), r[3].as_f64().unwrap_or(0.0)]);
            if action == "zoom" && region.is_none() {
                return bad("zoom needs region: [x0, y0, x1, y1].");
            }
            match session.screenshot(p["full_page"] == json!(true), element_target(p, false).as_ref(), p["marks"] == json!(true), if action == "zoom" { region } else { None }).await {
                Ok((url, description)) => BrowserResult { success: true, output: format!("{description}\nThe image is attached below when the model accepts images; otherwise use snapshot to read the page."), error: None, images: vec![(url, format!("{}:", description.lines().next().unwrap_or("")))] },
                Err(error) => fail(format!("browser {action}: {error}")),
            }
        }
        "click" => match element_target(p, true) {
            Some(target) => reply(session.click(&target, p["double"] == json!(true), button()).await),
            None if has_point(p) => reply(session.click_at(number(p, "x").unwrap(), number(p, "y").unwrap(), p["double"] == json!(true), button()).await),
            None => bad("click needs ref, selector or text (or x,y with click_at)."),
        },
        "click_at" => match (number(p, "x"), number(p, "y")) {
            (Some(x), Some(y)) => reply(session.click_at(x, y, p["double"] == json!(true), button()).await),
            _ => bad("click_at needs x and y from the last screenshot."),
        },
        "hover" => {
            let target = element_target(p, true);
            if target.is_none() && !has_point(p) {
                return bad("hover needs ref, selector, text, or x and y.");
            }
            reply(session.hover(target.as_ref(), number(p, "x").unwrap_or(0.0), number(p, "y").unwrap_or(0.0)).await)
        }
        "drag" => match (number(p, "x"), number(p, "y"), number(p, "to_x"), number(p, "to_y")) {
            (Some(x), Some(y), Some(tx), Some(ty)) => reply(session.drag((x, y), (tx, ty)).await),
            _ => bad("drag needs x, y, to_x and to_y from the last screenshot."),
        },
        "type" => match p["text"].as_str() {
            Some(text) => reply(session.type_text(element_target(p, false).as_ref(), text, p["clear"] == json!(true), p["submit"] == json!(true)).await),
            None => bad("type needs text."),
        },
        "press" => match p["key"].as_str().filter(|k| !k.is_empty()) {
            Some(key) => reply(session.press(key).await),
            None => bad("press needs key."),
        },
        "select" => match (element_target(p, false), p["option"].as_str().filter(|o| !o.is_empty())) {
            (Some(target), Some(option)) => reply(session.select(&target, option).await),
            _ => bad("select needs ref or selector, and option."),
        },
        "scroll" => reply(session.scroll(if p["direction"] == "up" { "up" } else { "down" }, number(p, "amount"), element_target(p, false).as_ref()).await),
        "scroll_at" => match (number(p, "x"), number(p, "y")) {
            (Some(x), Some(y)) => reply(session.scroll_at(x, y, &direction(), number(p, "amount").unwrap_or(400.0)).await),
            _ => bad("scroll_at needs x and y."),
        },
        "wait" => reply(session.wait_for(p["text"].as_str(), p["selector"].as_str(), number(p, "ms").map(|m| m as u64)).await),
        "console" => reply(session.console_log(p["level"].as_str(), p["pattern"].as_str()).await),
        "network" => reply(session.network_log(p["failed_only"] == json!(true), p["filter"].as_str()).await),
        "response_body" => match p["request_id"].as_str().filter(|r| !r.is_empty()) {
            Some(id) => reply(session.response_body(id).await),
            None => bad("response_body needs request_id from the network action."),
        },
        "evaluate" => match p["script"].as_str().filter(|s| !s.is_empty()) {
            Some(script) => reply(session.run_script(script).await),
            None => bad("evaluate needs script."),
        },
        other => fail(format!("Unknown browser action \"{other}\".")),
    }
}

static SESSION: OnceLock<Arc<BrowserSession>> = OnceLock::new();

/// The browser of this process: one window for every conversation, started on first use.
pub fn shared(env: Vec<(String, String)>) -> Arc<BrowserSession> {
    SESSION.get_or_init(|| BrowserSession::new(BrowserOptions::from_environment(env))).clone()
}

/// The host of the active tab when the browser has been started (nothing is started to find out).
pub fn active_host_now() -> String {
    SESSION.get().map(|s| s.active_host()).unwrap_or_default()
}