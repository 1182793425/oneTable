use std::{fs, path::PathBuf};

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Key, Nonce,
};
use directories::ProjectDirs;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default signaling server URL is intentionally blank so no private server address is bundled.
pub const DEFAULT_SERVER_URL: &str = "";

fn default_chat_font_size() -> f32 {
    15.0
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalConfig {
    #[serde(default)]
    pub server_url: String,
    /// Legacy plaintext field (never serialized; auto-migrated into `server_access_key_enc` on load).
    #[serde(default, skip_serializing)]
    server_access_key: String,
    /// Machine-bound ChaCha20-Poly1305 encrypted server access key (write-only in UI).
    #[serde(default)]
    server_access_key_enc: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default = "default_chat_font_size")]
    pub chat_font_size: f32,
    #[serde(default)]
    pub chat_dnd: bool,
    #[serde(default)]
    pub allow_multi_instance: bool,
    #[serde(default = "default_true")]
    pub share_logs: bool,
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            server_access_key: String::new(),
            server_access_key_enc: String::new(),
            nickname: "玩家".to_string(),
            chat_font_size: default_chat_font_size(),
            chat_dnd: false,
            allow_multi_instance: false,
            share_logs: true,
            window_pos: None,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "onetable", "oneTable")?;
    Some(dirs.config_dir().join("config.json"))
}

fn local_machine_key() -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"oneTable-local-secret-v1:");
    for var in ["COMPUTERNAME", "USERNAME", "USERDOMAIN", "HOME"] {
        if let Ok(v) = std::env::var(var) {
            h.update(v.as_bytes());
        }
        h.update(b"|");
    }
    h.finalize().into()
}

fn encrypt_local_secret(plain: &str) -> String {
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let key = local_machine_key();
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let Ok(ct) = cipher.encrypt(Nonce::from_slice(&nonce_bytes), trimmed.as_bytes()) else {
        return String::new();
    };
    let mut raw = Vec::with_capacity(12 + ct.len());
    raw.extend_from_slice(&nonce_bytes);
    raw.extend_from_slice(&ct);
    to_hex(&raw)
}

fn decrypt_local_secret(hex_str: &str) -> Option<String> {
    let raw = from_hex(hex_str.trim())?;
    if raw.len() < 12 + 16 {
        return None;
    }
    let key = local_machine_key();
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let pt = cipher
        .decrypt(Nonce::from_slice(&raw[..12]), &raw[12..])
        .ok()?;
    String::from_utf8(pt).ok()
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 || b.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for i in (0..b.len()).step_by(2) {
        let hi = match b[i] {
            b'0'..=b'9' => b[i] - b'0',
            b'a'..=b'f' => b[i] - b'a' + 10,
            b'A'..=b'F' => b[i] - b'A' + 10,
            _ => return None,
        };
        let lo = match b[i + 1] {
            b'0'..=b'9' => b[i + 1] - b'0',
            b'a'..=b'f' => b[i + 1] - b'a' + 10,
            b'A'..=b'F' => b[i + 1] - b'A' + 10,
            _ => return None,
        };
        out.push((hi << 4) | lo);
    }
    Some(out)
}

impl LocalConfig {
    pub fn has_access_key(&self) -> bool {
        !self.server_access_key_enc.is_empty()
    }

    /// Decrypts the stored access key strictly in-memory for network requests (never displayed in UI).
    pub fn get_access_key(&self) -> String {
        if self.server_access_key_enc.is_empty() {
            return String::new();
        }
        decrypt_local_secret(&self.server_access_key_enc).unwrap_or_default()
    }

    /// Encrypts and saves a new access key locally (write-only).
    pub fn set_access_key(&mut self, plain: &str) {
        self.server_access_key.clear();
        self.server_access_key_enc = encrypt_local_secret(plain);
    }

    pub fn clear_access_key(&mut self) {
        self.server_access_key.clear();
        self.server_access_key_enc.clear();
    }

    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        if cfg.nickname.trim().is_empty() {
            cfg.nickname = "玩家".to_string();
        }
        // Migrate any legacy plaintext key to encrypted storage immediately.
        if !cfg.server_access_key.trim().is_empty() && cfg.server_access_key_enc.is_empty() {
            let legacy = cfg.server_access_key.clone();
            cfg.set_access_key(&legacy);
            cfg.save();
        } else {
            cfg.server_access_key.clear();
        }
        cfg
    }

    pub fn save(&self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_encrypts_and_decrypts_locally() {
        let mut cfg = LocalConfig::default();
        assert!(!cfg.has_access_key());
        cfg.set_access_key("super-secret-token-123");
        assert!(cfg.has_access_key());
        assert!(!cfg.server_access_key_enc.contains("super-secret"));
        assert_eq!(cfg.get_access_key(), "super-secret-token-123");
        cfg.clear_access_key();
        assert!(!cfg.has_access_key());
        assert_eq!(cfg.get_access_key(), "");
    }
}
