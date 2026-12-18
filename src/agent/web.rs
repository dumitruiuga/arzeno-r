//! The web tools: `web_fetch` (a page as readable text) and `web_search`. Port of the fetch in `ArzenoToolExecutor.ts` and of
//! `agent/arzeno/WebSearch.ts`.
//!
//! The agent runs on a server, so a fetch must not reach the server's own network. The TypeScript version refuses
//! private host names and IP prefixes; here the address is also checked after DNS, the connection is pinned to the
//! addresses that passed, and every redirect is checked again (a public page that redirects to 169.254.169.254, or a
//! name that resolves to 127.0.0.1, gets nowhere).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub const WEB_FETCH_MAX_CHARS: usize = 40_000;
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_RESULTS: usize = 8;
const SEARCH_USER_AGENT: &str = "Mozilla/5.0 (compatible; Arzeno)";

#[derive(Debug, Clone, Default)]
pub struct WebOptions {
    /// Hosts that skip the private-address check. Only tests use it (their server is on 127.0.0.1).
    pub allow_hosts: Vec<String>,
    /// Replaces the address of the search services (tests point it at a local server).
    pub search_base: Option<String>,
}

// ===== HTML to text =====

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Readable text of an HTML page: headings as `#`, list items as `-`, links as `label (url)`.
pub fn html_to_text(html: &str) -> String {
    let mut text = html.to_string();
    for tag in ["script", "style", "noscript", "svg"] {
        text = regex(&format!(r"(?is)<{tag}(?:\s[^>]*)?>.*?</{tag}\s*>")).replace_all(&text, "").into_owned();
    }
    text = regex(r"(?is)<head(?:\s[^>]*)?>.*?</head\s*>").replace_all(&text, "").into_owned();
    text = regex(r"(?s)<!--.*?-->").replace_all(&text, "").into_owned();
    text = regex(r"(?i)<h([1-6])[^>]*>").replace_all(&text, |c: &regex::Captures| format!("\n\n{} ", "#".repeat(c[1].parse().unwrap_or(1)))).into_owned();
    text = regex(r"(?i)</(h[1-6]|p|div|section|article|header|footer|tr|table|ul|ol|pre|blockquote)>").replace_all(&text, "\n").into_owned();
    text = regex(r"(?i)<li[^>]*>").replace_all(&text, "\n- ").into_owned();
    text = regex(r"(?i)<br\s*/?>").replace_all(&text, "\n").into_owned();
    text = regex(r#"(?is)<a [^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).replace_all(&text, |c: &regex::Captures| format!("{} ({})", regex(r"<[^>]+>").replace_all(&c[2], "").trim(), &c[1])).into_owned();
    text = regex(r"<[^>]+>").replace_all(&text, "").into_owned();
    text = text.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'");
    text = regex(r"&#(\d+);").replace_all(&text, |c: &regex::Captures| c[1].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default()).into_owned();
    text = regex(r"[ \t]+\n").replace_all(&text, "\n").into_owned();
    text = regex(r"\n{3,}").replace_all(&text, "\n\n").into_owned();
    text = regex(r"[ \t]{2,}").replace_all(&text, " ").into_owned();
    // Source indentation is not content: a line does not start with the spaces of the markup around it.
    text = regex(r"\n[ \t]+").replace_all(&text, "\n").into_owned();
    text.trim().to_string()
}

// ===== Which addresses may be fetched =====

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return blocked_v4(mapped);
            }
            let first = v6.segments()[0];
            v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || (first & 0xfe00) == 0xfc00 /* unique local */ || (first & 0xffc0) == 0xfe80 /* link-local */ || v6 == Ipv6Addr::LOCALHOST
        }
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback() || ip.is_unspecified() || ip.is_private() || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast()
        || a >= 240 // reserved
        || (a == 100 && (64..=127).contains(&b)) // carrier-grade NAT
        || a == 0
}

/// The URL and the addresses to connect to, or why it may not be fetched.
async fn vet_url(raw: &str, opts: &WebOptions) -> Result<(reqwest::Url, Vec<SocketAddr>), String> {
    let invalid = || "url must be a fully-formed http(s) URL.".to_string();
    if !raw.trim().to_lowercase().starts_with("http://") && !raw.trim().to_lowercase().starts_with("https://") {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?.trim_matches(|c| c == '[' || c == ']').to_lowercase();
    let port = url.port_or_known_default().unwrap_or(80);
    let not_allowed = || format!("fetching {host} is not allowed (SSRF protection).");
    let exempt = opts.allow_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
    if !exempt && matches!(host.as_str(), "localhost" | "localhost.localdomain" | "localdomain") || (!exempt && host.ends_with(".localhost")) {
        return Err(not_allowed());
    }
    let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((host.as_str(), port)).await.map_err(|e| format!("could not resolve {host}: {e}"))?.collect(),
    };
    if addresses.is_empty() {
        return Err(format!("could not resolve {host}."));
    }
    // One private address among the answers is enough to refuse: the connection could pick it.
    if !exempt && addresses.iter().any(|a| is_blocked_ip(a.ip())) {
        return Err(not_allowed());
    }
    Ok((url, addresses))
}

#[derive(Debug)]
pub struct Page {
    pub final_url: String,
    pub text: String,
}

/// Fetches a page and returns its readable text, following up to five redirects (each checked like the first request).
pub async fn fetch_page(raw: &str, opts: &WebOptions, cancel: &CancellationToken) -> Result<Page, String> {
    let mut current = raw.trim().to_string();
    for _ in 0..=MAX_REDIRECTS {
        let (url, addresses) = vet_url(&current, opts).await?;
        let host = url.host_str().unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_string();
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(30)).user_agent("Arzeno/1.0 (+web_fetch)");
        if host.parse::<IpAddr>().is_err() {
            // The connection goes to the addresses that passed the check, not to whatever the name resolves to later.
            builder = builder.resolve_to_addrs(&host, &addresses);
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        let sent = client.get(url.clone()).header("Accept", "text/html,text/plain,application/json;q=0.9,*/*;q=0.5").send();
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err("The fetch was interrupted by the user.".into()),
            sent = sent => sent.map_err(|e| if e.is_timeout() { format!("{url} did not answer within 30 s.") } else { format!("could not fetch {url}: {e}") })?,
        };
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get("location").and_then(|v| v.to_str().ok()) else { return Err(format!("HTTP {} fetching {url} (a redirect without a Location)", status.as_u16())) };
            current = url.join(location).map_err(|_| format!("a redirect to an invalid address: {location}"))?.to_string();
            continue;
        }
        if status.as_u16() >= 400 {
            return Err(format!("HTTP {} fetching {url}", status.as_u16()));
        }
        let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let mut body: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        loop {
            use futures::StreamExt;
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err("The fetch was interrupted by the user.".into()),
                next = stream.next() => next,
            };
            match next {
                None => break,
                Some(Err(e)) => return Err(format!("the connection broke while reading {url}: {e}")),
                Some(Ok(chunk)) => {
                    body.extend_from_slice(&chunk);
                    if body.len() > MAX_PAGE_BYTES {
                        return Err(format!("{url} is larger than {} MB.", MAX_PAGE_BYTES / 1_048_576));
                    }
                }
            }
        }
        let raw_text = String::from_utf8_lossy(&body).into_owned();
        let text = if content_type.to_lowercase().contains("html") || raw_text.trim_start().starts_with('<') { html_to_text(&raw_text) } else { raw_text };
        let final_url = url.to_string();
        return Ok(Page { final_url, text });
    }
    Err(format!("too many redirects fetching {raw}."))
}

// ===== Search =====

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn decode_entities(value: &str) -> String {
    value.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#x27;", "'").replace("&#39;", "'").replace("&nbsp;", " ")
}

fn strip_tags(value: &str) -> String {
    let plain = decode_entities(&regex(r"<[^>]*>").replace_all(value, ""));
    regex(r"\s+").replace_all(&plain, " ").trim().to_string()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// DuckDuckGo's HTML page: each result is a link (`result__a`, through its redirect) followed by a snippet.
pub fn parse_duckduckgo(html: &str) -> Vec<SearchHit> {
    let anchor = regex(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#);
    let snippet = regex(r#"(?is)class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</(?:a|td|div)>"#);
    let anchors: Vec<regex::Captures> = anchor.captures_iter(html).collect();
    let mut hits = Vec::new();
    for (index, found) in anchors.iter().enumerate() {
        if hits.len() >= MAX_RESULTS {
            break;
        }
        let mut url = decode_entities(&found[1]);
        if let Some(redirect) = regex(r"[?&]uddg=([^&]+)").captures(&url).map(|c| c[1].to_string()) {
            url = percent_decode(&redirect);
        } else if url.starts_with("//") {
            url = format!("https:{url}");
        }
        if !url.to_lowercase().starts_with("http://") && !url.to_lowercase().starts_with("https://") {
            continue;
        }
        let end = anchors.get(index + 1).map(|n| n.get(0).unwrap().start()).unwrap_or(html.len());
        let after = &html[found.get(0).unwrap().end()..end];
        hits.push(SearchHit { title: strip_tags(&found[2]), url, snippet: snippet.captures(after).map(|c| strip_tags(&c[1])).unwrap_or_default() });
    }
    hits
}

pub fn format_hits(query: &str, hits: &[SearchHit]) -> String {
    if hits.is_empty() {
        return format!("No results for \"{query}\". Try other words.");
    }
    let list: Vec<String> = hits.iter().enumerate().map(|(i, h)| format!("{}. {}\n   {}{}", i + 1, h.title, h.url, if h.snippet.is_empty() { String::new() } else { format!("\n   {}", h.snippet) })).collect();
    format!("{}\n\nRead a page with web_fetch (use the URL as given); the snippets above are not enough to rely on.", list.join("\n\n"))
}

fn api_key(config: &Value, fallback_env: &str) -> Result<String, String> {
    let name = config["apiKeyEnv"].as_str().filter(|n| !n.is_empty()).unwrap_or(fallback_env);
    std::env::var(name).ok().filter(|k| !k.is_empty()).ok_or_else(|| format!("The {} search needs an API key in the environment variable {name}.", config["provider"].as_str().unwrap_or("web")))
}

fn failed(error: reqwest::Error) -> String {
    match error.status() {
        Some(status) => format!("HTTP {}", status.as_u16()),
        None => error.to_string(),
    }
}

/// Searches with the engine in `webSearch` settings (DuckDuckGo when none is set).
pub async fn search_web(query: &str, config: &Value, opts: &WebOptions, cancel: &CancellationToken) -> Result<String, String> {
    let provider = config["provider"].as_str().unwrap_or("duckduckgo");
    let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent(SEARCH_USER_AGENT).build().map_err(|e| e.to_string())?;
    let base = |default: &str| opts.search_base.clone().unwrap_or_else(|| default.to_string());
    let request = match provider {
        "searxng" => {
            let url = config["url"].as_str().filter(|u| !u.is_empty()).ok_or("webSearch.url (the SearXNG address) is not set in settings.json.")?;
            client.get(format!("{}/search", url.trim_end_matches('/'))).query(&[("q", query), ("format", "json")])
        }
        "brave" => client
            .get(format!("{}/res/v1/web/search", base("https://api.search.brave.com")))
            .query(&[("q", query), ("count", &MAX_RESULTS.to_string())])
            .header("X-Subscription-Token", api_key(config, "BRAVE_API_KEY")?)
            .header("Accept", "application/json"),
        "tavily" => client.post(format!("{}/search", base("https://api.tavily.com"))).bearer_auth(api_key(config, "TAVILY_API_KEY")?).json(&serde_json::json!({ "query": query, "max_results": MAX_RESULTS })),
        _ => client.post(format!("{}/html/", base("https://html.duckduckgo.com"))).form(&[("q", query)]),
    };
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err("interrupted by the user".into()),
        sent = request.send() => sent.and_then(|r| r.error_for_status()).map_err(failed)?,
    };
    let text_of = |item: &Value, key: &str| item[key].as_str().unwrap_or("").to_string();
    let hits: Vec<SearchHit> = match provider {
        "searxng" => response.json::<Value>().await.map_err(failed)?["results"].as_array().into_iter().flatten().take(MAX_RESULTS).map(|i| SearchHit { title: if text_of(i, "title").is_empty() { text_of(i, "url") } else { text_of(i, "title") }, url: text_of(i, "url"), snippet: text_of(i, "content") }).collect(),
        "brave" => response.json::<Value>().await.map_err(failed)?["web"]["results"].as_array().into_iter().flatten().take(MAX_RESULTS).map(|i| SearchHit { title: strip_tags(&text_of(i, "title")), url: text_of(i, "url"), snippet: strip_tags(&text_of(i, "description")) }).collect(),
        "tavily" => response.json::<Value>().await.map_err(failed)?["results"].as_array().into_iter().flatten().take(MAX_RESULTS).map(|i| SearchHit { title: if text_of(i, "title").is_empty() { text_of(i, "url") } else { text_of(i, "title") }, url: text_of(i, "url"), snippet: text_of(i, "content").chars().take(300).collect() }).collect(),
        _ => parse_duckduckgo(&response.text().await.map_err(failed)?),
    };
    Ok(format_hits(query, &hits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, http::HeaderMap, response::IntoResponse, routing::{get, post}, Form, Json, Router};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn html_becomes_readable_text() {
        let html = r#"<!doctype html><html><head><title>T</title><style>p{color:red}</style></head><body>
            <header><h1>Docs &amp; guides</h1></header><script>var x = '<p>hidden</p>';</script>
            <p>Install with <a href="https://x.dev/install" class="b">the <b>installer</b></a>.</p>
            <ul><li>one</li><li>two &lt;3</li></ul><!-- gone --><h2 id="a">Usage</h2><pre>run   it</pre><br>end&#33;&nbsp;</body></html>"#;
        let text = html_to_text(html);
        assert_eq!(text, "# Docs & guides\n\nInstall with the installer (https://x.dev/install).\n\n- one\n- two <3\n\n## Usage\nrun it\n\nend!");
        assert!(!text.contains("hidden") && !text.contains("color:red") && !text.contains("gone") && !text.contains("<title"));
    }

    #[test]
    fn private_and_special_addresses_are_blocked() {
        for blocked in ["127.0.0.1", "127.8.8.8", "10.0.0.5", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.169.254", "0.0.0.0", "224.0.0.1", "240.0.0.1", "100.64.0.1", "255.255.255.255", "::1", "::", "fe80::1", "fc00::1", "fd12:3456::1", "ff02::1", "::ffff:127.0.0.1", "::ffff:10.1.2.3"] {
            assert!(is_blocked_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for open in ["8.8.8.8", "1.1.1.1", "172.15.0.1", "172.32.0.1", "100.63.0.1", "93.184.216.34", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!is_blocked_ip(open.parse().unwrap()), "{open}");
        }
    }

    #[tokio::test]
    async fn urls_are_vetted_before_any_connection() {
        let opts = WebOptions::default();
        for bad in ["ftp://example.com/a", "example.com", "http://", "file:///etc/passwd", "javascript:alert(1)"] {
            assert_eq!(vet_url(bad, &opts).await.unwrap_err(), "url must be a fully-formed http(s) URL.", "{bad}");
        }
        for blocked in ["http://localhost:8765/api", "http://LOCALHOST/", "http://localhost.localdomain/", "http://app.localhost/", "http://127.0.0.1:8765/", "http://[::1]:80/", "http://169.254.169.254/latest/meta-data", "http://10.0.0.5/", "http://192.168.0.1/admin", "http://[::ffff:127.0.0.1]/", "http://0.0.0.0:22/", "http://2130706433/"] {
            let error = vet_url(blocked, &opts).await.unwrap_err();
            assert!(error.contains("not allowed (SSRF protection)"), "{blocked}: {error}");
        }
        let (url, addresses) = vet_url("http://8.8.8.8:8080/x", &opts).await.unwrap();
        assert_eq!((url.path(), addresses[0].to_string()), ("/x", "8.8.8.8:8080".to_string()));
    }

    async fn site() -> String {
        async fn page() -> impl IntoResponse {
            ([("content-type", "text/html; charset=utf-8")], "<html><body><h1>Hello</h1><p>World &amp; more</p></body></html>")
        }
        let app = Router::new()
            .route("/page", get(page))
            .route("/data.json", get(|| async { Json(json!({ "version": "1.2.3" })) }))
            .route("/text", get(|| async { "plain text, with <angle> brackets? no: just text" }))
            .route("/old", get(|| async { (axum::http::StatusCode::MOVED_PERMANENTLY, [("location", "/page")]) }))
            .route("/loop", get(|| async { (axum::http::StatusCode::FOUND, [("location", "/loop")]) }))
            .route("/to-metadata", get(|| async { (axum::http::StatusCode::FOUND, [("location", "http://169.254.169.254/latest/meta-data/")]) }))
            .route("/missing", get(|| async { axum::http::StatusCode::NOT_FOUND }))
            .route("/big", get(|| async { vec![b'a'; 6 * 1024 * 1024] }))
            .route("/slow", get(|| async { tokio::time::sleep(Duration::from_secs(30)).await; "late" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    fn open_to_localhost() -> WebOptions {
        WebOptions { allow_hosts: vec!["127.0.0.1".into()], search_base: None }
    }

    #[tokio::test]
    async fn pages_are_fetched_as_text_with_redirects_and_limits() {
        let base = site().await;
        let (opts, cancel) = (open_to_localhost(), CancellationToken::new());
        let page = fetch_page(&format!("{base}/page"), &opts, &cancel).await.unwrap();
        assert_eq!(page.text, "# Hello\nWorld & more");
        assert_eq!(fetch_page(&format!("{base}/data.json"), &opts, &cancel).await.unwrap().text, "{\"version\":\"1.2.3\"}");
        assert!(fetch_page(&format!("{base}/text"), &opts, &cancel).await.unwrap().text.starts_with("plain text"));
        let moved = fetch_page(&format!("{base}/old"), &opts, &cancel).await.unwrap();
        assert_eq!((moved.text.as_str(), moved.final_url.as_str()), ("# Hello\nWorld & more", format!("{base}/page").as_str()));
        assert_eq!(fetch_page(&format!("{base}/missing"), &opts, &cancel).await.unwrap_err(), format!("HTTP 404 fetching {base}/missing"));
        assert!(fetch_page(&format!("{base}/loop"), &opts, &cancel).await.unwrap_err().starts_with("too many redirects"));
        assert!(fetch_page(&format!("{base}/big"), &opts, &cancel).await.unwrap_err().contains("is larger than 5 MB"));
    }

    #[tokio::test]
    async fn a_redirect_into_the_private_network_is_refused() {
        let base = site().await;
        let error = fetch_page(&format!("{base}/to-metadata"), &open_to_localhost(), &CancellationToken::new()).await.unwrap_err();
        assert_eq!(error, "fetching 169.254.169.254 is not allowed (SSRF protection).");
        // Without the test exemption the server itself is out of reach.
        let own = fetch_page(&format!("{base}/page"), &WebOptions::default(), &CancellationToken::new()).await.unwrap_err();
        assert!(own.contains("not allowed (SSRF protection)"), "{own}");
    }

    #[tokio::test]
    async fn a_fetch_can_be_stopped() {
        let base = site().await;
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stopper.cancel();
        });
        let started = std::time::Instant::now();
        let error = fetch_page(&format!("{base}/slow"), &open_to_localhost(), &cancel).await.unwrap_err();
        assert!(error.contains("interrupted by the user") && started.elapsed() < Duration::from_secs(5));
    }

    const DUCK: &str = r#"<div class="result"><h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Faxum%2Flatest%2F&amp;rut=abc">axum - <b>Rust</b></a></h2>
        <a class="result__snippet" href="x">Ergonomic and modular web framework &amp; more</a></div>
        <div class="result"><a class="result__a" href="https://tokio.rs/">Tokio</a><a class="result__snippet">An async runtime</a></div>
        <a class="result__a" href="javascript:void(0)">ad</a>"#;

    #[test]
    fn duckduckgo_results_are_parsed_with_their_redirects_undone() {
        let hits = parse_duckduckgo(DUCK);
        assert_eq!(hits.len(), 2, "a non-http link is dropped");
        assert_eq!(hits[0], SearchHit { title: "axum - Rust".into(), url: "https://docs.rs/axum/latest/".into(), snippet: "Ergonomic and modular web framework & more".into() });
        assert_eq!((hits[1].url.as_str(), hits[1].snippet.as_str()), ("https://tokio.rs/", "An async runtime"));
        let text = format_hits("axum", &hits);
        assert!(text.starts_with("1. axum - Rust\n   https://docs.rs/axum/latest/\n   Ergonomic") && text.contains("\n\n2. Tokio") && text.ends_with("not enough to rely on."));
        assert_eq!(format_hits("zzz", &[]), "No results for \"zzz\". Try other words.");
        assert_eq!(percent_decode("a%20b%2Fc+d%zz"), "a b/c d%zz");
    }

    async fn search_site() -> String {
        let app = Router::new()
            .route("/html/", post(|Form(form): Form<HashMap<String, String>>| async move { assert_eq!(form["q"], "rust axum"); ([("content-type", "text/html")], DUCK) }))
            .route("/search", get(|Query(q): Query<HashMap<String, String>>| async move { assert_eq!((q["q"].as_str(), q["format"].as_str()), ("rust axum", "json")); Json(json!({ "results": [{ "title": "Axum", "url": "https://docs.rs/axum", "content": "web framework" }, { "url": "https://x.test", "content": "" }] })) }))
            .route("/res/v1/web/search", get(|headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!((headers["x-subscription-token"].to_str().unwrap(), q["count"].as_str()), ("brave-key", "8"));
                Json(json!({ "web": { "results": [{ "title": "<b>Axum</b>", "url": "https://docs.rs/axum", "description": "A <strong>web</strong> framework" }] } }))
            }))
            .route("/search-tavily", get(|| async { "" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn every_search_engine_is_asked_in_its_own_way() {
        let base = search_site().await;
        let cancel = CancellationToken::new();
        let opts = WebOptions { allow_hosts: vec![], search_base: Some(base.clone()) };
        let duck = search_web("rust axum", &json!({}), &opts, &cancel).await.unwrap();
        assert!(duck.contains("1. axum - Rust\n   https://docs.rs/axum/latest/"));
        let searx = search_web("rust axum", &json!({ "provider": "searxng", "url": format!("{base}/") }), &WebOptions::default(), &cancel).await.unwrap();
        assert!(searx.contains("1. Axum\n   https://docs.rs/axum\n   web framework") && searx.contains("2. https://x.test\n   https://x.test"), "{searx}");
        std::env::set_var("ARZENO_TEST_BRAVE_KEY", "brave-key");
        let brave = search_web("rust axum", &json!({ "provider": "brave", "apiKeyEnv": "ARZENO_TEST_BRAVE_KEY" }), &opts, &cancel).await.unwrap();
        assert!(brave.contains("1. Axum\n   https://docs.rs/axum\n   A web framework"), "{brave}");
        let missing = search_web("q", &json!({ "provider": "brave", "apiKeyEnv": "ARZENO_TEST_NO_SUCH_KEY" }), &opts, &cancel).await.unwrap_err();
        assert_eq!(missing, "The brave search needs an API key in the environment variable ARZENO_TEST_NO_SUCH_KEY.");
        assert!(search_web("q", &json!({ "provider": "searxng" }), &opts, &cancel).await.unwrap_err().contains("webSearch.url"));
        let down = search_web("q", &json!({ "provider": "searxng", "url": "http://127.0.0.1:9" }), &opts, &cancel).await.unwrap_err();
        assert!(!down.is_empty());
        let not_found = search_web("q", &json!({ "provider": "tavily", "apiKeyEnv": "ARZENO_TEST_BRAVE_KEY" }), &opts, &cancel).await.unwrap_err();
        assert_eq!(not_found, "HTTP 405", "an HTTP error says its status (the test server answers a POST on a GET-only route)");
    }
}
