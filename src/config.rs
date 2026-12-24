use std::{fs, path::PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

pub const DEFAULT_SERVER_URL: &str = "http://121.36.250.174:8090";

fn default_chat_font_size() -> f32 {
    15.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalConfig {
    pub server_url: String,
    #[serde(default)]
    pub server_access_key: String,
    pub nickname: String,
    #[serde(default = "default_chat_font_size")]
    pub chat_font_size: f32,
    #[serde(default)]
    pub chat_dnd: bool,
    #[serde(default)]
    pub allow_multi_instance: bool,
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            server_access_key: String::new(),
            nickname: "玩家".to_string(),
            chat_font_size: default_chat_font_size(),
            chat_dnd: false,
            allow_multi_instance: false,
            window_pos: None,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("io", "onetable", "oneTable")?;
    Some(dirs.config_dir().join("config.json"))
}

impl LocalConfig {
    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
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
