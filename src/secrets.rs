//! Provider API keys, encrypted at rest. Same format as the TypeScript server (`secrets.enc.json`): every value is
//! `iv.tag.ciphertext` (base64url), AES-256-GCM, with the secret's name as additional authenticated data, so a value
//! cannot be moved to another key. The key is `<data>/secrets/master.key` (base64, 32 bytes), or the SHA-256 of
//! the file named by `ARZENO_SECRET_KEY_FILE`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::storage::{read_json, write_json};

pub struct Secrets {
    path: PathBuf,
    key: [u8; 32],
    values: Mutex<serde_json::Map<String, serde_json::Value>>,
}

impl Secrets {
    pub fn open(data_dir: &Path, secret_key_file: Option<&Path>) -> Result<Self> {
        let path = data_dir.join("secrets.enc.json");
        Ok(Self { values: Mutex::new(read_json(&path, serde_json::Map::new())), key: load_key(data_dir, secret_key_file)?, path })
    }

    /// A value that does not decrypt (wrong key, edited file) counts as missing.
    pub fn get(&self, name: &str) -> Option<String> {
        let values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        decrypt(&self.key, values.get(name)?.as_str()?, name)
    }

    pub fn store(&self, name: &str, value: &str) -> Result<()> {
        let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        values.insert(name.to_string(), serde_json::Value::String(encrypt(&self.key, value, name)?));
        write_json(&self.path, &*values)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        if values.remove(name).is_some() {
            write_json(&self.path, &*values)?;
        }
        Ok(())
    }
}

fn load_key(data_dir: &Path, secret_key_file: Option<&Path>) -> Result<[u8; 32]> {
    if let Some(file) = secret_key_file {
        let content = std::fs::read_to_string(file)?;
        let content = content.trim();
        if content.len() < 16 {
            bail!("{} is too short: use at least 32 random bytes (openssl rand -base64 32).", file.display());
        }
        return Ok(Sha256::digest(content.as_bytes()).into());
    }
    let path = data_dir.join("secrets").join("master.key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(bytes) = STANDARD.decode(text.trim()) {
            if let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice()) {
                return Ok(key);
            }
        }
    }
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    std::fs::create_dir_all(path.parent().unwrap())?;
    write_private(&path, STANDARD.encode(key).as_bytes())?;
    Ok(key)
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(path)?;
        file.write_all(data)?;
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        Ok(())
    }
}

fn encrypt(key: &[u8; 32], value: &str, name: &str) -> Result<String> {
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let cipher = Aes256Gcm::new(key.into());
    let sealed = cipher.encrypt(Nonce::from_slice(&iv), Payload { msg: value.as_bytes(), aad: name.as_bytes() }).map_err(|_| anyhow::anyhow!("encryption failed"))?;
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    Ok([&iv[..], tag, ciphertext].iter().map(|part| URL_SAFE_NO_PAD.encode(part)).collect::<Vec<_>>().join("."))
}

fn decrypt(key: &[u8; 32], stored: &str, name: &str) -> Option<String> {
    let parts: Vec<Vec<u8>> = stored.split('.').map(|p| URL_SAFE_NO_PAD.decode(p)).collect::<Result<_, _>>().ok()?;
    let [iv, tag, ciphertext] = <[Vec<u8>; 3]>::try_from(parts).ok()?;
    if iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    let mut sealed = ciphertext;
    sealed.extend_from_slice(&tag);
    let plain = Aes256Gcm::new(key.into()).decrypt(Nonce::from_slice(&iv), Payload { msg: &sealed, aad: name.as_bytes() }).ok()?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_value_encrypted_by_the_typescript_server() {
        // Made by Node: aes-256-gcm, key = 32 bytes of 7, iv = 12 bytes of 3, aad = the secret's name.
        let stored = "AwMDAwMDAwMDAwMD.ji6HQzaw1qVNfjfNcR98Og.VpWOcD9LLCcObYDghZRQ";
        let key = [7u8; 32];
        assert_eq!(decrypt(&key, stored, "arzeno.provider-api-key.p1").as_deref(), Some("sk-secret-ünï"));
        assert_eq!(decrypt(&key, stored, "arzeno.provider-api-key.other"), None, "a value cannot move to another key");
        assert_eq!(decrypt(&[8u8; 32], stored, "arzeno.provider-api-key.p1"), None, "the wrong key counts as missing");
    }

    #[test]
    fn stores_and_reopens_encrypted_values() {
        let dir = std::env::temp_dir().join(format!("arzeno-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let secrets = Secrets::open(&dir, None).unwrap();
        secrets.store("k", "value one").unwrap();
        let on_disk = std::fs::read_to_string(dir.join("secrets.enc.json")).unwrap();
        assert!(!on_disk.contains("value one"), "never written in plain text");
        assert_eq!(Secrets::open(&dir, None).unwrap().get("k").as_deref(), Some("value one"));
        secrets.delete("k").unwrap();
        assert_eq!(Secrets::open(&dir, None).unwrap().get("k"), None);
        assert!(Secrets::open(&dir, Some(&dir.join("missing.key"))).is_err());
    }
}
