//! ~/.config/splash-btop/config.json — the little that persists between
//! runs: the theme choice (`t` cycles it at runtime) and optional defaults.
//! Flags always win over it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::procutil;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub port: Option<u16>,
    pub interval: Option<f64>,
    pub theme: Option<String>,
}

pub fn path() -> Option<PathBuf> {
    procutil::home().map(|h| h.join(".config/splash-btop/config.json"))
}

pub fn load() -> AppConfig {
    let Some(path) = path() else {
        return AppConfig::default();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return AppConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Best-effort atomic save; a monitor never dies over a config write.
pub fn save(config: &AppConfig) {
    let Some(path) = path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(text) = serde_json::to_string_pretty(config) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
