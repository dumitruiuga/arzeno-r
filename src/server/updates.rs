//! Checks GitHub for a newer release of this server, as `update/Updates.ts` does for the TypeScript one. A request
//! carries no personal data: only the repository name and a generic user agent.

use serde_json::{json, Value};
use std::time::Duration;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
pub const RELEASES_PAGE: &str = "https://github.com/dumitruiuga/arzeno-r/releases";
const RELEASES_API: &str = "https://api.github.com/repos/dumitruiuga/arzeno-r/releases?per_page=30";
/// How long a successful check is reused before the next request to GitHub.
pub const CHECK_INTERVAL_MS: u64 = 12 * 60 * 60 * 1000;
const HINT: &str = "On a server, pull the new image and restart the container; otherwise download the new version from the release page.";

/// "v0.1.0", "0.1.0" and "1.2.3-beta.1" are versions. The last part orders a pre-release before its release.
fn parse(tag: &str) -> Option<([u64; 3], bool, String)> {
    let text = tag.trim().trim_start_matches('v');
    let (numbers, pre) = text.split_once('-').map_or((text, ""), |(n, p)| (n, p));
    let parts: Vec<u64> = numbers.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
    Some((parts.try_into().ok()?, pre.is_empty(), pre.to_string()))
}

/// The newest release that is newer than `current` or not. Drafts never count; pre-releases only while testing (0.x).
fn latest(releases: &[Value], current: &str) -> Option<Value> {
    let testing = parse(current).is_none_or(|(n, released, _)| n[0] == 0 || !released);
    let release = releases
        .iter()
        .filter(|r| r["draft"] != json!(true) && (testing || r["prerelease"] != json!(true)))
        .filter_map(|r| Some((parse(r["tag_name"].as_str()?)?, r)))
        .max_by(|a, b| a.0.cmp(&b.0))?
        .1;
    let tag = release["tag_name"].as_str()?;
    Some(json!({
        "version": tag.trim_start_matches('v'),
        "name": release["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(tag),
        "url": release["html_url"],
        "publishedAt": release["published_at"],
        "notes": release["body"].as_str().unwrap_or("").chars().take(4000).collect::<String>(),
        "prerelease": release["prerelease"] == json!(true),
    }))
}

/// A check's result, as kept between checks.
pub fn result(releases: &[Value], current: &str, now: u64) -> Value {
    let newest = latest(releases, current);
    let available = newest.as_ref().and_then(|l| parse(l["version"].as_str()?)).zip(parse(current)).is_some_and(|(new, old)| new > old);
    json!({ "latest": newest, "available": available, "checkedAt": now })
}

/// What the About section shows: the last check (if any) plus the given changes.
pub fn info(checked: Option<&Value>, extra: Value) -> Value {
    let mut info = json!({ "current": CURRENT, "available": false, "canInstall": false, "installHint": install_hint(), "releasesUrl": RELEASES_PAGE });
    for part in [checked, Some(&extra)].into_iter().flatten().filter_map(Value::as_object) {
        for (key, value) in part.iter().filter(|(_, v)| !v.is_null()) {
            info[key] = value.clone();
        }
    }
    // A cached check may be from before this version was installed.
    if let Some((new, old)) = info["latest"]["version"].as_str().and_then(parse).zip(parse(CURRENT)) {
        info["available"] = json!(new > old);
    }
    info
}

/// The desktop app, which updates itself, says so instead.
pub fn install_hint() -> String {
    std::env::var("ARZENO_UPDATE_HINT").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| HINT.to_string())
}

pub async fn fetch() -> Result<Vec<Value>, String> {
    let response = reqwest::Client::new()
        .get(RELEASES_API)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Arzeno-update-check")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    response.json().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_published_release_is_offered_when_it_is_newer() {
        let releases = [json!({ "tag_name": "v0.1.9", "html_url": "u9", "prerelease": true }), json!({ "tag_name": "v0.1.10", "html_url": "u10", "prerelease": true }), json!({ "tag_name": "v0.2.0", "draft": true })];
        let checked = result(&releases, "0.1.9", 1);
        assert_eq!((checked["available"].clone(), checked["latest"]["version"].clone()), (json!(true), json!("0.1.10")));
        assert_eq!(result(&releases, "0.1.10", 1)["available"], false);
        assert!(result(&releases, "1.0.0", 1)["latest"].is_null(), "pre-releases are only offered while testing");
        assert_eq!(info(Some(&json!({ "latest": { "version": CURRENT }, "available": true })), json!({}))["available"], false);
    }
}
