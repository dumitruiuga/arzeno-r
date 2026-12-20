//! Settings of the app (`AppSettings` in the TypeScript code). They travel to the page as they are stored, so they
//! are kept as JSON: unknown keys survive a round trip and a newer UI never loses a field.

use serde_json::{json, Map, Value};

use crate::secrets::Secrets;
use crate::storage::StateStore;

const SETTINGS_KEY: &str = "arzeno.settings";

pub fn default_settings() -> Value {
    let mut settings = json!({});
    let map = settings.as_object_mut().unwrap();
    map.insert("activeProviderId".into(), json!("ollama-local"));
    map.insert("providers".into(), json!([{ "id": "ollama-local", "name": "Ollama (local)", "type": "OpenAICompatible", "baseUrl": "http://localhost:11434/v1", "model": "llama3.1:8b", "apiKey": "" }]));
    map.insert("maxIterations".into(), json!(160));
    map.insert("marathonMode".into(), json!(false));
    map.insert("maxContextK".into(), json!(120));
    map.insert("contextCompactionEnabled".into(), json!(true));
    map.insert("contextCompactionStrategy".into(), json!("clear"));
    map.insert("keepRecentMessages".into(), json!(8));
    map.insert("contextCompactionThreshold".into(), json!(0.75));
    map.insert("autoApplyEdits".into(), json!(false));
    map.insert("timeoutSeconds".into(), json!(180));
    map.insert("streamResponses".into(), json!(true));
    map.insert("temperature".into(), json!(0.2));
    map.insert("repeatPenalty".into(), json!(1.1));
    map.insert("reasoning".into(), json!("auto"));
    map.insert("autoApproveTools".into(), json!(false));
    map.insert("mcpServers".into(), json!([]));
    map.insert("permissionRules".into(), json!([]));
    map.insert("hooks".into(), json!({}));
    map.insert("webSearch".into(), json!({ "provider": "duckduckgo" }));
    map.insert("lspServers".into(), json!({}));
    map.insert("sandbox".into(), json!("off"));
    map.insert("toolTimeoutSeconds".into(), json!(600));
    map.insert("spillThresholdChars".into(), json!(30000));
    map.insert("compactToolOutput".into(), json!(true));
    map.insert("deferRareTools".into(), json!(true));
    map.insert("capToolRound".into(), json!(true));
    map.insert("turnSnapshots".into(), json!(true));
    map.insert("scrubShellEnvironment".into(), json!(false));
    map.insert("redaction".into(), json!({
        "enabled": true, "externalOnly": true,
        "categories": { "apiKeys": true, "privateKeys": true, "connectionStrings": true, "envValues": true, "email": false, "phone": false, "iban": false, "cnp": false, "card": false, "entropy": true },
        "customPatterns": []
    }));
    settings
}

/// Defaults for what is missing; only known settings are kept (options of removed engines are dropped on load).
pub fn merge_with_defaults(raw: Option<&Value>) -> Value {
    let mut settings = default_settings();
    let defaults = settings.as_object().cloned().unwrap_or_default();
    if let (Some(Value::Object(raw)), Some(target)) = (raw, settings.as_object_mut()) {
        for (key, value) in raw {
            if defaults.contains_key(key) {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    settings
}

fn number(settings: &Value, key: &str, fallback: f64) -> f64 {
    settings.get(key).and_then(Value::as_f64).unwrap_or(fallback)
}

/// Clamps the numeric limits, gives every provider an id and makes `activeProviderId` point at one of them.
pub fn normalize(mut settings: Value) -> Value {
    let marathon = settings["marathonMode"] == json!(true);
    let iterations = number(&settings, "maxIterations", if marathon { 1000.0 } else { 160.0 });
    let cap = if marathon { 1000.0 } else { 160.0 };
    let threshold = number(&settings, "contextCompactionThreshold", 0.75).clamp(0.5, 0.95);
    let timeout = number(&settings, "timeoutSeconds", 30.0).clamp(1.0, 600.0);
    let keep = number(&settings, "keepRecentMessages", 8.0).clamp(2.0, 64.0) as u64;
    let strategy = settings["contextCompactionStrategy"].as_str().unwrap_or("clear").to_string();
    if let Some(map) = settings.as_object_mut() {
        map.insert("maxIterations".into(), json!(iterations.clamp(1.0, cap) as u64));
        map.insert("contextCompactionThreshold".into(), json!(threshold));
        map.insert("timeoutSeconds".into(), json!(timeout as u64));
        map.insert("keepRecentMessages".into(), json!(keep));
        map.insert("contextCompactionStrategy".into(), json!(if strategy == "drop" { "drop" } else { "clear" }));
        let mut counter = 0u32;
        if let Some(Value::Array(providers)) = map.get_mut("providers") {
            for provider in providers.iter_mut() {
                if provider.get("id").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) {
                    counter += 1;
                    provider["id"] = json!(format!("provider-{}-{counter}", crate::server::auth::now_ms()));
                }
            }
        }
    }
    let ids: Vec<String> = settings["providers"].as_array().map(|p| p.iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    let active = settings["activeProviderId"].as_str().unwrap_or("").to_string();
    settings["activeProviderId"] = json!(if ids.is_empty() { String::new() } else if ids.contains(&active) { active } else { ids[0].clone() });
    settings
}

/// The provider the next request goes to.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

pub fn active_provider(settings: &Value) -> Option<ProviderConfig> {
    let providers = settings["providers"].as_array()?;
    let active = settings["activeProviderId"].as_str().unwrap_or("");
    let provider = providers.iter().find(|p| p["id"] == active).or_else(|| providers.first())?;
    let text = |key: &str| provider[key].as_str().unwrap_or("").to_string();
    Some(ProviderConfig { id: text("id"), name: text("name"), kind: text("type"), base_url: text("baseUrl"), model: text("model"), api_key: text("apiKey") })
}

/// The context window of a run: the active model's own size when known, else the fallback (in tokens).
pub fn context_window(settings: &Value) -> u64 {
    let provider = settings["providers"].as_array().and_then(|p| p.iter().find(|p| p["id"] == settings["activeProviderId"]).or_else(|| p.first()));
    if let Some(provider) = provider {
        if let Some(size) = provider["modelContexts"][provider["model"].as_str().unwrap_or("")].as_u64().filter(|s| *s > 0) {
            return size;
        }
    }
    let k = number(settings, "maxContextK", 120.0);
    (if k > 0.0 { k } else { 120.0 }) as u64 * 1000
}

/// Families known to accept images, for servers that do not report it.
pub fn guess_vision_from_name(model: &str) -> bool {
    static NAMES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| regex::Regex::new(r"(?i)gpt-4o|gpt-4\.1|gpt-4-turbo|gpt-5|\bo[134](?:-|$)|claude-(?:3|sonnet|opus|haiku|fable)|gemini|gemma-?3|llava|vision|[-_.]vl\b|-vl-|qwen[\d.]*-?vl|qvq|pixtral|mistral-small-3|minicpm-v|moondream|internvl|idefics|smolvlm|llama-?4|kimi-vl").unwrap()).is_match(model)
}

/// Whether the active model accepts images: what the server reported or the user set, else a guess from its name.
pub fn model_accepts_images(settings: &Value) -> bool {
    let provider = settings["providers"].as_array().and_then(|p| p.iter().find(|p| p["id"] == settings["activeProviderId"]).or_else(|| p.first()));
    let Some(provider) = provider else { return false };
    let model = provider["model"].as_str().unwrap_or("");
    provider["modelVision"][model].as_bool().unwrap_or_else(|| guess_vision_from_name(model))
}

/// Output budget for one reply: a quarter of the context window, between 2K and 32K tokens.
pub fn output_token_budget(context_tokens: u64) -> u64 {
    (context_tokens / 4).clamp(2048, 32768)
}

/// Whether compaction runs during a request (default on; `false` keeps the whole history until it overflows).
pub fn compaction_enabled(settings: &Value) -> bool {
    settings["contextCompactionEnabled"] != json!(false)
}

/// What compaction does when the context fills up: "clear" only clears old tool results, "drop" also removes older
/// messages (the default). An unknown value behaves as "clear".
pub fn compaction_strategy(settings: &Value) -> &'static str {
    match settings["contextCompactionStrategy"].as_str() {
        Some("drop") => "drop",
        _ => "clear",
    }
}

/// How many of the newest messages stay untouched while older ones are compacted (default 8).
pub fn keep_recent_messages(settings: &Value) -> usize {
    settings["keepRecentMessages"].as_u64().unwrap_or(8).clamp(2, 64) as usize
}

/// A tool result longer than this many characters is saved to a file and replaced by its start, end and the file's
/// path (default 30000; 0 = never spill).
pub fn spill_threshold_chars(settings: &Value) -> i64 {
    settings["spillThresholdChars"].as_i64().unwrap_or(30_000).clamp(0, 1_000_000) as i64
}

/// Whether one round of tool results is kept within what is left of the context window (default on): results that no
/// longer fit are deferred (the model asks again), never cut.
pub fn cap_tool_round(settings: &Value) -> bool {
    settings["capToolRound"] != json!(false)
}

/// Whether terminal noise (colour codes, progress redraws, repeated lines) is stripped from tool output before it
/// enters the conversation (default on).
pub fn compact_tool_output(settings: &Value) -> bool {
    settings["compactToolOutput"] != json!(false)
}

/// The most lines asked for in one write_file part: about 40% of the output budget at ~10 tokens a line, rounded to 50.
pub fn file_part_lines(output_tokens: u64) -> u64 {
    (((output_tokens as f64 * 0.4) / 10.0 / 50.0).round() as u64 * 50).clamp(150, 1000)
}

/// Settings and their API keys: the settings in `state.json` without keys, the keys encrypted in `secrets.enc.json`.
pub struct SettingsStore {
    state: StateStore,
    secrets: Secrets,
}

fn key_name(provider_id: &str) -> String {
    format!("arzeno.provider-api-key.{provider_id}")
}

impl SettingsStore {
    pub fn new(state: StateStore, secrets: Secrets) -> Self {
        Self { state, secrets }
    }

    pub fn read(&self) -> Value {
        let raw: Option<Value> = self.state.get(SETTINGS_KEY);
        let mut settings = merge_with_defaults(raw.as_ref());
        if let Some(Value::Array(providers)) = settings.as_object_mut().and_then(|m| m.get_mut("providers")) {
            for provider in providers.iter_mut() {
                let id = provider["id"].as_str().unwrap_or("").to_string();
                provider["apiKey"] = json!(self.secrets.get(&key_name(&id)).unwrap_or_default());
            }
        }
        settings
    }

    pub fn write(&self, settings: &Value) -> anyhow::Result<()> {
        let previous: Option<Value> = self.state.get(SETTINGS_KEY);
        let mut safe = settings.clone();
        let mut kept = Vec::new();
        if let Some(Value::Array(providers)) = safe.as_object_mut().and_then(|m| m.get_mut("providers")) {
            for provider in providers.iter_mut() {
                let id = provider["id"].as_str().unwrap_or("").to_string();
                match provider["apiKey"].as_str().filter(|k| !k.is_empty()) {
                    Some(key) => self.secrets.store(&key_name(&id), key)?,
                    None => self.secrets.delete(&key_name(&id))?,
                }
                provider["apiKey"] = json!("");
                kept.push(id);
            }
        }
        // Keys of providers that were removed go too.
        for provider in previous.as_ref().and_then(|p| p["providers"].as_array()).into_iter().flatten() {
            let id = provider["id"].as_str().unwrap_or("");
            if !kept.iter().any(|k| k == id) {
                self.secrets.delete(&key_name(id))?;
            }
        }
        self.state.update(SETTINGS_KEY, safe);
        Ok(())
    }
}

/// An object holding only the keys of `settings` that are strings, for logging without leaking anything.
pub fn redacted(settings: &Value) -> Value {
    let mut copy = settings.clone();
    if let Some(Value::Array(providers)) = copy.as_object_mut().and_then(|m| m.get_mut("providers")) {
        for provider in providers {
            if let Some(map) = provider.as_object_mut() {
                map.insert("apiKey".into(), json!(if map.get("apiKey").and_then(Value::as_str).unwrap_or("").is_empty() { "" } else { "***" }));
            }
        }
    }
    let _: Map<String, Value> = Map::new();
    copy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (SettingsStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("arzeno-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (SettingsStore::new(StateStore::open(&dir), Secrets::open(&dir, None).unwrap()), dir)
    }

    #[test]
    fn defaults_fill_what_is_missing_and_unknown_keys_are_dropped() {
        let merged = merge_with_defaults(Some(&json!({ "temperature": 0.7, "removedEngine": true })));
        assert_eq!(merged["temperature"], 0.7);
        assert_eq!(merged["maxIterations"], 160);
        assert!(merged.get("removedEngine").is_none());
        assert_eq!(merge_with_defaults(None), default_settings());
    }

    #[test]
    fn normalize_clamps_limits_and_repairs_the_active_provider() {
        let mut settings = default_settings();
        settings["maxIterations"] = json!(5000);
        settings["timeoutSeconds"] = json!(0);
        settings["contextCompactionThreshold"] = json!(2);
        settings["activeProviderId"] = json!("gone");
        settings["providers"] = json!([{ "id": "", "name": "A", "type": "OpenAICompatible", "baseUrl": "", "model": "m", "apiKey": "" }]);
        let n = normalize(settings.clone());
        assert_eq!((n["maxIterations"].clone(), n["timeoutSeconds"].clone(), n["contextCompactionThreshold"].clone()), (json!(160), json!(1), json!(0.95)));
        assert_eq!(n["activeProviderId"], n["providers"][0]["id"]);
        assert!(!n["activeProviderId"].as_str().unwrap().is_empty());
        settings["marathonMode"] = json!(true);
        assert_eq!(normalize(settings.clone())["maxIterations"], 1000);
        settings["providers"] = json!([]);
        assert_eq!(normalize(settings)["activeProviderId"], "");
    }

    #[test]
    fn context_window_and_budgets() {
        let mut settings = default_settings();
        assert_eq!(context_window(&settings), 120_000);
        settings["providers"][0]["modelContexts"] = json!({ "llama3.1:8b": 64000 });
        assert_eq!(context_window(&settings), 64_000);
        assert_eq!(output_token_budget(64_000), 16_000);
        assert_eq!(output_token_budget(4_000), 2_048);
        assert_eq!(output_token_budget(1_000_000), 32_768);
        assert_eq!(file_part_lines(16_000), 650);
    }

    #[test]
    fn compaction_settings_are_configurable_and_clamped() {
        let mut settings = default_settings();
        assert!(compaction_enabled(&settings));
        assert_eq!(compaction_strategy(&settings), "clear");
        assert_eq!(keep_recent_messages(&settings), 8);

        settings["contextCompactionEnabled"] = json!(false);
        assert!(!compaction_enabled(&settings));
        settings["contextCompactionStrategy"] = json!("drop");
        assert_eq!(compaction_strategy(&settings), "drop");
        settings["contextCompactionStrategy"] = json!("weird");
        assert_eq!(compaction_strategy(&settings), "clear", "an unknown strategy behaves as clear");

        let n = normalize(json!({ "keepRecentMessages": 0, "contextCompactionStrategy": "drop" }));
        assert_eq!(n["keepRecentMessages"], 2);
        assert_eq!(n["contextCompactionStrategy"], "drop");
        let big = normalize(json!({ "keepRecentMessages": 500 }));
        assert_eq!(big["keepRecentMessages"], 64);
    }

    #[test]
    fn api_keys_are_kept_apart_from_the_settings() {
        let (store, dir) = store("keys");
        let mut settings = default_settings();
        settings["providers"][0]["apiKey"] = json!("sk-live-123");
        store.write(&settings).unwrap();
        let on_disk = std::fs::read_to_string(dir.join("state.json")).unwrap() + &std::fs::read_to_string(dir.join("secrets.enc.json")).unwrap();
        assert!(!on_disk.contains("sk-live-123"));
        assert_eq!(store.read()["providers"][0]["apiKey"], "sk-live-123");
        // Removing the provider removes its key.
        settings["providers"] = json!([{ "id": "other", "name": "O", "type": "OpenAI", "baseUrl": "x", "model": "m", "apiKey": "" }]);
        store.write(&settings).unwrap();
        assert_eq!(store.secrets.get(&key_name("ollama-local")), None);
        assert_eq!(active_provider(&store.read()).unwrap().id, "other");
    }
}
