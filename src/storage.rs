//! JSON files and the server's state file.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Writes JSON through a temporary file next to it, so a crash never leaves half a file.
pub fn write_json<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
    }
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(serde_json::to_string_pretty(value)?.as_bytes())?;
        file.flush()?;
    }
    std::fs::rename(&temporary, path).or_else(|_| {
        // Windows refuses to rename over an open file in rare cases: fall back to a plain write.
        let result = std::fs::write(path, serde_json::to_string_pretty(value)?);
        let _ = std::fs::remove_file(&temporary);
        result.map_err(anyhow::Error::from)
    })
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path, default: T) -> T {
    std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()).unwrap_or(default)
}

/// The id a project's conversations are stored under: the first 16 hex characters of the SHA-256 of its folder path.
pub fn workspace_id(project_root: &Path) -> String {
    hex::encode(&Sha256::digest(project_root.to_string_lossy().as_bytes())[..8])
}

/// The server's state file, `<data>/state.json`: one JSON object of keys to values, as the TypeScript server keeps it
/// (`web.hiddenProjects`, `arzeno.settings`, ...). Without a path it lives in memory only (tests).
#[derive(Clone, Default)]
pub struct StateStore {
    path: Option<PathBuf>,
    map: std::sync::Arc<std::sync::Mutex<serde_json::Map<String, serde_json::Value>>>,
}

impl StateStore {
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join("state.json");
        let map = read_json(&path, serde_json::Map::new());
        Self { path: Some(path), map: std::sync::Arc::new(std::sync::Mutex::new(map)) }
    }

    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn get<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(key).and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    pub fn update(&self, key: &str, value: serde_json::Value) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if value.is_null() {
            map.remove(key);
        } else {
            map.insert(key.to_string(), value);
        }
        if let Some(path) = &self.path {
            if let Err(error) = write_json(path, &*map) {
                tracing::error!("state: could not save {}: {error}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_survives_a_restart_and_reads_the_typescript_layout() {
        let dir = std::env::temp_dir().join(format!("arzeno-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"web.hiddenProjects":["old"],"other":{"a":1}}"#).unwrap();
        let state = StateStore::open(&dir);
        assert_eq!(state.get::<Vec<String>>("web.hiddenProjects"), Some(vec!["old".to_string()]));
        state.update("web.untrustedProjects", serde_json::json!(["x"]));
        let again = StateStore::open(&dir);
        assert_eq!(again.get::<Vec<String>>("web.untrustedProjects"), Some(vec!["x".to_string()]));
        assert_eq!(again.get::<serde_json::Value>("other").unwrap()["a"], 1, "unrelated keys are kept");
        again.update("web.untrustedProjects", serde_json::Value::Null);
        assert!(StateStore::open(&dir).get::<Vec<String>>("web.untrustedProjects").is_none());
    }

    #[test]
    fn workspace_ids_are_sixteen_hex_characters_of_the_path_hash() {
        // Node: crypto.createHash('sha256').update('/srv/projects/demo').digest('hex').slice(0, 16)
        assert_eq!(workspace_id(Path::new("/srv/projects/demo")), "9fe2fb7fa4f9089d");
        let id = workspace_id(Path::new("/srv/projects/demo"));
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(id, workspace_id(Path::new("/srv/projects/other")));
    }
}
