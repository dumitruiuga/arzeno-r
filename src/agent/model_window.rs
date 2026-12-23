//! The context window of each listed model, as `enrichContextLengths` in `OpenAICompatibleProvider.ts` finds it.
//!
//! A server knows three different numbers: the window the model is loaded with (what a request really gets), the one
//! it declares for the model, and the maximum the model was trained with. They are preferred in that order.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Default, Clone, Copy)]
struct Window {
    active: Option<u64>,
    declared: Option<u64>,
    trained: Option<u64>,
}

impl Window {
    fn merge(&mut self, active: Option<u64>, declared: Option<u64>, trained: Option<u64>) {
        self.active = self.active.or(active);
        self.declared = self.declared.or(declared);
        self.trained = self.trained.or(trained);
    }
}

/// The first of the values that is a positive number (some servers send them as text).
fn number(values: &[&Value]) -> Option<u64> {
    values.iter().find_map(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).filter(|n| *n > 0))
}

fn id_of(model: &Value) -> Option<&str> {
    model["id"].as_str().or_else(|| model["model"].as_str()).or_else(|| model["name"].as_str()).map(str::trim).filter(|id| !id.is_empty())
}

fn listed(model: &Value) -> Window {
    let meta = ["meta", "metadata", "details"].iter().map(|k| &model[*k]).find(|v| v.is_object()).unwrap_or(&Value::Null);
    Window {
        active: number(&[&model["loaded_context_length"], &meta["n_ctx"]]),
        declared: number(&[&model["context_length"], &model["contextLength"], &model["context_window"], &model["max_model_len"], &model["input_token_limit"], &model["max_input_tokens"], &meta["context_length"], &meta["contextLength"]]),
        trained: number(&[&model["max_context_length"], &meta["n_ctx_train"]]),
    }
}

/// `{ id, contextLength }` for each model of a listing. With `probe_url` (an OpenAI-compatible server) the server's own
/// endpoints are asked too, since most leave the loaded window out of the listing.
pub async fn with_context_lengths(listing: &[Value], probe_url: Option<&str>, api_key: &str) -> Vec<Value> {
    let mut ids: Vec<String> = Vec::new();
    let mut windows: HashMap<String, Window> = HashMap::new();
    for model in listing {
        let Some(id) = id_of(model) else { continue };
        if !windows.contains_key(id) {
            ids.push(id.to_string());
        }
        let found = listed(model);
        windows.entry(id.to_string()).or_default().merge(found.active, found.declared, found.trained);
    }
    if let Some(base_url) = probe_url {
        if windows.values().any(|w| w.active.is_none()) {
            probe(base_url, api_key, &ids, &mut windows).await;
        }
    }
    ids.into_iter()
        .map(|id| {
            let window = windows[&id];
            json!({ "id": id, "contextLength": window.active.or(window.declared).or(window.trained) })
        })
        .collect()
}

/// Each probe is short and best effort: a server without the endpoint is simply skipped.
async fn probe(base_url: &str, api_key: &str, ids: &[String], windows: &mut HashMap<String, Window>) {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = ["/openai/v1", "/api/v1", "/v1"].iter().find_map(|suffix| trimmed.strip_suffix(suffix)).unwrap_or(trimmed);
    let client = reqwest::Client::new();
    let send = |request: reqwest::RequestBuilder| async move {
        let request = request.timeout(Duration::from_secs(4));
        let request = if api_key.is_empty() { request } else { request.bearer_auth(api_key) };
        let response = request.send().await.ok().filter(|r| r.status().is_success())?;
        response.json::<Value>().await.ok()
    };
    let get = |path: &str| send(client.get(format!("{root}{path}")));
    let (studio, proxy, llama, tgi) = tokio::join!(get("/api/v0/models"), get("/model/info"), get("/props"), get("/info"));
    let entries = |body: &Option<Value>, key: &str| body.as_ref().and_then(|b| b[key].as_array()).cloned().unwrap_or_default();

    // LM Studio: what it has loaded, and the model's maximum.
    for entry in entries(&studio, "data") {
        if let Some(window) = id_of(&entry).and_then(|id| windows.get_mut(id)) {
            window.merge(number(&[&entry["loaded_context_length"]]), None, number(&[&entry["max_context_length"]]));
        }
    }
    // LiteLLM proxy.
    for entry in entries(&proxy, "data") {
        if let Some(window) = entry["model_name"].as_str().and_then(|id| windows.get_mut(id)) {
            window.merge(None, number(&[&entry["model_info"]["max_input_tokens"], &entry["model_info"]["max_tokens"]]), None);
        }
    }
    // llama.cpp and Text Generation Inference serve one model.
    if let [only] = ids {
        if let Some(window) = windows.get_mut(only) {
            // The slot's window: the -c it was started with, divided between its parallel requests.
            if let Some(body) = &llama {
                window.merge(number(&[&body["default_generation_settings"]["n_ctx"], &body["n_ctx"]]), None, None);
            }
            if let Some(body) = &tgi {
                window.merge(None, number(&[&body["max_input_tokens"], &body["max_input_length"], &body["max_total_tokens"]]), None);
            }
        }
    }

    // Ollama: the loaded models, then for the others the configured num_ctx before the trained maximum.
    if windows.values().all(|w| w.active.is_some()) || !get("/api/version").await.is_some_and(|v| v["version"].is_string()) {
        return;
    }
    let running = get("/api/ps").await;
    for entry in entries(&running, "models") {
        if let Some(window) = id_of(&entry).and_then(|id| windows.get_mut(id)) {
            window.merge(number(&[&entry["context_length"]]), None, None);
        }
    }
    for id in ids.iter().filter(|id| windows[*id].active.is_none()).take(40).cloned().collect::<Vec<_>>() {
        let Some(body) = send(client.post(format!("{root}/api/show")).json(&json!({ "model": id }))).await else { continue };
        let configured = body["parameters"].as_str().and_then(|p| p.lines().find_map(|l| l.trim().strip_prefix("num_ctx")?.trim().parse::<u64>().ok()));
        let trained = body["model_info"].as_object().and_then(|info| info.iter().find(|(key, _)| key.ends_with(".context_length"))).and_then(|(_, v)| number(&[v]));
        if let Some(window) = windows.get_mut(&id) {
            window.merge(configured, None, trained);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        base
    }

    #[tokio::test]
    async fn the_loaded_window_wins_over_the_maximum_the_model_was_trained_with() {
        // llama.cpp: the listing says what the model was trained with, /props what the server runs it with.
        let base = serve(Router::new().route("/props", get(|| async { Json(json!({ "default_generation_settings": { "n_ctx": 32768 } })) }))).await;
        let listing = [json!({ "id": "qwen", "meta": { "n_ctx_train": 262144 } })];
        assert_eq!(with_context_lengths(&listing, Some(&base), "").await, vec![json!({ "id": "qwen", "contextLength": 32768 })]);
        assert_eq!(with_context_lengths(&[json!({ "id": "a", "meta": { "n_ctx": 4096, "n_ctx_train": 8192 } })], None, "").await[0]["contextLength"], 4096);
        assert_eq!(with_context_lengths(&[json!({ "id": "a", "meta": { "n_ctx_train": 8192 } })], None, "").await[0]["contextLength"], 8192);
        // LM Studio.
        let base = serve(Router::new().route("/api/v0/models", get(|| async { Json(json!({ "data": [{ "id": "m", "loaded_context_length": 16000, "max_context_length": 128000 }] })) }))).await;
        assert_eq!(with_context_lengths(&[json!({ "id": "m" })], Some(&base), "").await[0]["contextLength"], 16000);
    }
}
