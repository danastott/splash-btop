//! ~/.config/splash-btop/config.json — the little that persists between
//! runs: the theme choice (`t` cycles it at runtime) and optional defaults.
//! Flags always win over it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::alerts::AlertConfig;
use crate::procutil;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub port: Option<u16>,
    pub interval: Option<f64>,
    pub theme: Option<String>,
    /// Alert thresholds and toggles; `#[serde(default)]` keeps configs
    /// written before alerts existed loading unchanged.
    #[serde(default)]
    pub alerts: AlertConfig,
}

pub fn path() -> Option<PathBuf> {
    procutil::home().map(|h| h.join(".config/splash-btop/config.json"))
}

pub fn load() -> AppConfig {
    let Some(path) = path() else {
        return AppConfig::default();
    };
    load_from(&path)
}

/// Reads a config file; a missing or unreadable file — or corrupt JSON —
/// loads as the default rather than failing.
pub fn load_from(path: &std::path::Path) -> AppConfig {
    let Ok(text) = std::fs::read_to_string(path) else {
        return AppConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Best-effort atomic save; a monitor never dies over a config write.
pub fn save(config: &AppConfig) {
    if let Some(path) = path() {
        save_to(config, &path);
    }
}

pub fn save_to(config: &AppConfig, path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(text) = serde_json::to_string_pretty(config) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// save_to/load_from round-trip through an explicit path — the seam
    /// the real config path delegates to.
    #[test]
    fn test_config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let saved = AppConfig {
            port: Some(8090),
            interval: Some(0.5),
            theme: Some("dracula".into()),
            ..Default::default()
        };
        save_to(&saved, &path);
        let loaded = load_from(&path);
        assert_eq!(loaded.port, Some(8090));
        assert_eq!(loaded.interval, Some(0.5));
        assert_eq!(loaded.theme.as_deref(), Some("dracula"));
        assert_eq!(loaded.alerts, saved.alerts);
    }

    /// A partial alerts block loads with the rest at their defaults, and
    /// a config written before alerts existed still loads.
    #[test]
    fn test_config_alerts_partial_and_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"alerts":{"bell":true}}"#).unwrap();
        let loaded = load_from(&path);
        assert!(loaded.alerts.bell);
        assert_eq!(
            loaded.alerts,
            AlertConfig {
                bell: true,
                ..Default::default()
            }
        );

        std::fs::write(&path, r#"{"port":8090}"#).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.port, Some(8090));
        assert_eq!(loaded.alerts, AlertConfig::default());
    }

    /// Missing or corrupt configs fall back to the default, never panic.
    #[test]
    fn test_config_missing_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.json");
        assert_eq!(load_from(&missing), AppConfig::default());
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        assert_eq!(load_from(&corrupt), AppConfig::default());
    }
}
