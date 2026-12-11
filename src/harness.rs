//! Reads and reports the persistent configuration of the harnesses splash
//! can launch. Ported from splashmenubar's AIHarnesses.swift (Apache-2.0),
//! status readers only — the writing half (Auto Connect) is deliberately
//! not ported: a monitor does not change your configuration.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::procutil;

/// Where one harness's persistent configuration points relative to the
/// splash server being watched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessConfigState {
    /// Points at this server's endpoint.
    Connected,
    /// Points at another URL, as the config spells it.
    Elsewhere(String),
    NotConfigured,
    /// The config file is present but unparseable; the reason, short.
    Unreadable(String),
}

/// The server harness configurations are compared against — splashmenubar's
/// HarnessConnection reduced to what status checking reads. The endpoint
/// shape matches what splash's own launchers (install/clients.py) write.
#[derive(Debug, Clone, Copy)]
pub struct HarnessTarget {
    pub port: u16,
}

impl HarnessTarget {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn endpoint(&self) -> String {
        format!("{}/v1", self.base_url())
    }
}

/// A coding harness that can be pointed at a splash server. The catalog is
/// splashmenubar's AIHarnesses.all: the binaries splash's launchers and the
/// menu bar app know how to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Harness {
    pub id: &'static str,
    pub name: &'static str,
    pub binary: &'static str,
}

pub const HARNESS_CATALOG: &[Harness] = &[
    Harness {
        id: "claude",
        name: "Claude Code",
        binary: "claude",
    },
    Harness {
        id: "codex",
        name: "Codex",
        binary: "codex",
    },
    Harness {
        id: "pi",
        name: "pi",
        binary: "pi",
    },
    Harness {
        id: "omp",
        name: "omp",
        binary: "omp",
    },
    Harness {
        id: "hermes",
        name: "Hermes",
        binary: "hermes",
    },
    Harness {
        id: "opencode",
        name: "OpenCode",
        binary: "opencode",
    },
    Harness {
        id: "copilot",
        name: "Copilot CLI",
        binary: "copilot",
    },
    Harness {
        id: "droid",
        name: "Droid",
        binary: "droid",
    },
    Harness {
        id: "grok",
        name: "Grok Build",
        binary: "grok",
    },
    Harness {
        id: "kilo",
        name: "Kilo",
        binary: "kilo",
    },
    Harness {
        id: "kimi",
        name: "Kimi Code",
        binary: "kimi",
    },
    Harness {
        id: "mastracode",
        name: "Mastra Code",
        binary: "mastracode",
    },
    Harness {
        id: "qwen",
        name: "Qwen Code",
        binary: "qwen",
    },
];

/// The harness ids with a portable reader, in panel order.
pub const READABLE: &[&str] = &["claude", "codex", "opencode", "pi", "hermes", "omp", "kilo"];

/// The status of one harness by id (HARNESS_CATALOG's ids).
/// Harnesses without a portable reader report NotConfigured.
pub fn status(id: &str, target: &HarnessTarget, home: Option<&Path>) -> HarnessConfigState {
    let home = home
        .map(|p| p.to_path_buf())
        .or_else(procutil::home)
        .unwrap_or_else(|| PathBuf::from("/"));
    match id {
        "claude" => claude_status(&home, target),
        "codex" => codex_status(&home, target),
        "pi" => pi_status(&home, target),
        "omp" => omp_status(&home, target),
        "hermes" => hermes_status(&home, target),
        "opencode" => opencode_family_status(&home, target, ".config/opencode", "opencode"),
        "kilo" => opencode_family_status(&home, target, ".config/kilo", "kilo"),
        _ => HarnessConfigState::NotConfigured,
    }
}

/// All readable harnesses' statuses, for the panel.
pub fn all_states(
    target: &HarnessTarget,
    home: Option<&Path>,
) -> Vec<(String, String, HarnessConfigState)> {
    let names: std::collections::HashMap<&str, &str> =
        HARNESS_CATALOG.iter().map(|h| (h.id, h.name)).collect();
    READABLE
        .iter()
        .map(|id| {
            (
                (*id).to_string(),
                names.get(id).copied().unwrap_or(id).to_string(),
                status(id, target, home),
            )
        })
        .collect()
}

// MARK: - Shared helpers

/// Normalizes a URL for the Connected comparison: trims, lowercases the
/// scheme and host, treats `localhost` as `127.0.0.1`, and strips
/// trailing `/`s. Only the comparison uses this — a configured URL is
/// still reported back as the config spells it.
fn normalize_url(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (format!("{}://", s.to_ascii_lowercase()), r),
        None => (String::new(), url),
    };
    // The authority ends at the first path, query, or fragment marker.
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(cut);
    // Host with an optional all-digit :port; anything else after the
    // last colon (a bare IPv6 literal, say) stays part of the host.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
        _ => (authority, None),
    };
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".to_string()
    } else {
        host.to_ascii_lowercase()
    };
    match port {
        Some(p) => format!("{scheme}{host}:{p}{}", tail.trim_end_matches('/')),
        None => format!("{scheme}{host}{}", tail.trim_end_matches('/')),
    }
}

/// True when `url` points at the same server as `expected`, ignoring
/// spelling differences (see `normalize_url`).
fn url_eq(url: &str, expected: &str) -> bool {
    normalize_url(url) == normalize_url(expected)
}

/// Reads a JSON file, tolerating `//` and `/* */` comments when `jsonc`.
/// Ok(None) when the file is absent; Err(why) when present but
/// unparseable, or unreadable for any reason but absence — a failure to
/// read must not masquerade as "not configured".
fn read_json(path: &Path, jsonc: bool) -> Result<Option<Value>, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{name} is unreadable: {e}")),
    };
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(Some(v));
    }
    if jsonc {
        if let Ok(v) = serde_json::from_str::<Value>(&strip_json_comments(&text)) {
            return Ok(Some(v));
        }
    }
    Err(format!("{name} is not valid JSON"))
}

/// Strips `//` and `/* */` comments outside string literals, so JSONC (pi's
/// and OpenCode's config files may carry them) parses as JSON. Ported from
/// splashmenubar's HarnessConnector.stripJSONComments.
pub fn strip_json_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i < chars.len() {
                if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Strips an optional `#` comment, leading whitespace, and surrounding
/// double quotes from a TOML/YAML scalar.
fn strip_scalar_value(raw: &str) -> String {
    let mut v = raw;
    if let Some(hash) = v.find('#') {
        v = &v[..hash];
    }
    v = v.trim_start_matches([' ', '\t']);
    if v.starts_with('"') {
        if let Some(close) = v[1..].find('"') {
            v = &v[1..1 + close];
        }
    }
    v.trim().to_string()
}

/// The scalar value of `key` in a `[table]` block's lines.
fn toml_value(key: &str, block: &[String]) -> Option<String> {
    let prefix_eq = format!("{key}=");
    let prefix_sp = format!("{key} ");
    for line in block {
        let t = line.trim();
        if t.starts_with(&prefix_eq) || t.starts_with(&prefix_sp) {
            if let Some(eq) = t.find('=') {
                return Some(strip_scalar_value(&t[eq + 1..]));
            }
        }
    }
    None
}

/// The scalar value of `key` in an indented mapping block of `lines`
/// starting at `start`.
fn yaml_value(key: &str, indent: usize, lines: &[String], start: usize) -> Option<String> {
    let prefix = format!("{}{}:", " ".repeat(indent), key);
    let prefix_space = format!("{prefix} ");
    let start = start.min(lines.len());
    let idx = lines[start..]
        .iter()
        .position(|l| l.starts_with(&prefix) || l.starts_with(&prefix_space))?;
    Some(strip_scalar_value(&lines[start + idx][prefix.len()..]))
}

// MARK: - claude

fn claude_status(home: &Path, target: &HarnessTarget) -> HarnessConfigState {
    let path = home.join(".claude/settings.json");
    let parsed = match read_json(&path, false) {
        Ok(Some(v)) => v,
        Ok(None) => return HarnessConfigState::NotConfigured,
        Err(why) => return HarnessConfigState::Unreadable(why),
    };
    let base_url = parsed
        .get("env")
        .and_then(|e| e.get("ANTHROPIC_BASE_URL"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if base_url.is_empty() {
        return HarnessConfigState::NotConfigured;
    }
    if url_eq(base_url, &target.base_url()) {
        HarnessConfigState::Connected
    } else {
        HarnessConfigState::Elsewhere(base_url.to_string())
    }
}

// MARK: - codex

fn codex_status(home: &Path, target: &HarnessTarget) -> HarnessConfigState {
    let path = home.join(".codex/config.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HarnessConfigState::NotConfigured;
    };
    let lines: Vec<String> = text.lines().map(String::from).collect();
    let top_end = lines
        .iter()
        .position(|l| l.starts_with('['))
        .unwrap_or(lines.len());

    // Follow the pointer: the harness points where model_provider points,
    // whichever splash* table that names.
    let selected = lines[..top_end].iter().find_map(|line| {
        let t = line.trim_start();
        if t.starts_with("model_provider ") || t.starts_with("model_provider=") {
            t.find('=').map(|eq| strip_scalar_value(&t[eq + 1..]))
        } else {
            None
        }
    });
    let Some(selected) = selected else {
        return HarnessConfigState::NotConfigured;
    };
    if !selected.starts_with("splash") {
        return HarnessConfigState::NotConfigured;
    }
    let header = format!("[model_providers.{selected}]");
    let Some(start) = lines.iter().position(|l| l == &header) else {
        return HarnessConfigState::NotConfigured;
    };
    let mut end;
    let mut i = start + 1;
    while i < lines.len() && !lines[i].starts_with('[') {
        i += 1;
    }
    end = i;
    while end > start + 1 && lines[end - 1].is_empty() {
        end -= 1;
    }
    let Some(base) = toml_value("base_url", &lines[start..end]) else {
        return HarnessConfigState::NotConfigured;
    };
    if url_eq(&base, &target.endpoint()) {
        HarnessConfigState::Connected
    } else {
        HarnessConfigState::Elsewhere(base)
    }
}

// MARK: - pi

fn pi_status(home: &Path, target: &HarnessTarget) -> HarnessConfigState {
    let path = home.join(".pi/agent/models.json");
    let parsed = match read_json(&path, true) {
        Ok(Some(v)) => v,
        Ok(None) => return HarnessConfigState::NotConfigured,
        Err(why) => return HarnessConfigState::Unreadable(why),
    };
    let mut fallback: Option<String> = None;
    if let Some(providers) = parsed.get("providers").and_then(Value::as_object) {
        for (name, value) in providers {
            if !name.starts_with("splash") {
                continue;
            }
            let Some(base) = value.get("baseUrl").and_then(Value::as_str) else {
                continue;
            };
            if url_eq(base, &target.endpoint()) {
                return HarnessConfigState::Connected;
            }
            if fallback.is_none() {
                fallback = Some(base.to_string());
            }
        }
    }
    fallback.map_or(
        HarnessConfigState::NotConfigured,
        HarnessConfigState::Elsewhere,
    )
}

// MARK: - omp

fn omp_status(home: &Path, target: &HarnessTarget) -> HarnessConfigState {
    let path = home.join(".omp/agent/models.yml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HarnessConfigState::NotConfigured;
    };
    let lines: Vec<String> = text.lines().map(String::from).collect();
    let Some(prov) = lines
        .iter()
        .position(|l| l == "providers:" || l.starts_with("providers:#"))
    else {
        return HarnessConfigState::NotConfigured;
    };
    let mut fallback: Option<String> = None;
    let mut i = prov + 1;
    while i < lines.len() {
        let line = &lines[i];
        let indent = line.len() - line.trim_start_matches(' ').len();
        if !line.is_empty() && indent < 2 {
            break;
        }
        if line.starts_with("  ") && !line.starts_with("    ") {
            let name = line[2..].trim().trim_end_matches(':');
            if name.starts_with("splash") {
                let mut j = i + 1;
                while j < lines.len() {
                    let u = &lines[j];
                    let u_indent = u.len() - u.trim_start_matches(' ').len();
                    if !u.is_empty() && u_indent < 4 {
                        break;
                    }
                    if u.starts_with("    baseUrl:") {
                        if let Some(v) = yaml_value("baseUrl", 4, &lines, j) {
                            if url_eq(&v, &target.endpoint()) {
                                return HarnessConfigState::Connected;
                            }
                            if fallback.is_none() {
                                fallback = Some(v);
                            }
                        }
                        break;
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }
    fallback.map_or(
        HarnessConfigState::NotConfigured,
        HarnessConfigState::Elsewhere,
    )
}

// MARK: - hermes

/// The `model:` block of a profile config.yaml: the range of its
/// 2-space-indented lines (to the next non-blank column-0 line).
fn hermes_model_block(lines: &[String]) -> Option<(usize, usize)> {
    let start = lines
        .iter()
        .position(|l| l == "model:" || l.starts_with("model:#"))?;
    let mut end = lines.len();
    let mut i = start + 1;
    while i < lines.len() {
        let t = &lines[i];
        let indent = t.len() - t.trim_start_matches(' ').len();
        if !t.is_empty() && indent < 2 {
            end = i;
            break;
        }
        i += 1;
    }
    while end > start + 1 && lines[end - 1].is_empty() {
        end -= 1;
    }
    Some((start + 1, end))
}

fn hermes_status(home: &Path, target: &HarnessTarget) -> HarnessConfigState {
    let profiles = home.join(".hermes/profiles");
    let Ok(names) = std::fs::read_dir(&profiles) else {
        return HarnessConfigState::NotConfigured;
    };
    let mut names: Vec<String> = names
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut fallback: Option<String> = None;
    for name in names {
        let cfg = profiles.join(&name).join("config.yaml");
        let Ok(text) = std::fs::read_to_string(&cfg) else {
            continue;
        };
        let lines: Vec<String> = text.lines().map(String::from).collect();
        let Some((start, _end)) = hermes_model_block(&lines) else {
            continue;
        };
        let provider = yaml_value("provider", 2, &lines, start).unwrap_or_default();
        if provider != "custom" {
            continue;
        }
        let Some(base) = yaml_value("base_url", 2, &lines, start) else {
            continue;
        };
        if url_eq(&base, &target.endpoint()) {
            return HarnessConfigState::Connected;
        }
        if fallback.is_none() {
            fallback = Some(base);
        }
    }
    fallback.map_or(
        HarnessConfigState::NotConfigured,
        HarnessConfigState::Elsewhere,
    )
}

// MARK: - opencode & kilo (one config shape, two files)

/// Kilo's config is OpenCode's (its schema is opencode's): its own file
/// under ~/.config/kilo/.
fn opencode_family_status(
    home: &Path,
    target: &HarnessTarget,
    dir: &str,
    base: &str,
) -> HarnessConfigState {
    let d = home.join(dir);
    let json = d.join(format!("{base}.json"));
    let jsonc = d.join(format!("{base}.jsonc"));
    let path = if json.exists() { json } else { jsonc };
    let parsed = match read_json(&path, true) {
        Ok(Some(v)) => v,
        Ok(None) => return HarnessConfigState::NotConfigured,
        Err(why) => return HarnessConfigState::Unreadable(why),
    };
    let mut fallback: Option<String> = None;
    if let Some(providers) = parsed.get("provider").and_then(Value::as_object) {
        for (name, value) in providers {
            if !name.starts_with("splash") {
                continue;
            }
            let Some(base_url) = value
                .get("options")
                .and_then(|o| o.get("baseURL"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if url_eq(base_url, &target.endpoint()) {
                return HarnessConfigState::Connected;
            }
            if fallback.is_none() {
                fallback = Some(base_url.to_string());
            }
        }
    }
    fallback.map_or(
        HarnessConfigState::NotConfigured,
        HarnessConfigState::Elsewhere,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> HarnessTarget {
        HarnessTarget { port: 8000 }
    }

    #[test]
    fn test_strip_json_comments() {
        let jsonc = r#"{
  // line comment
  "a": 1, /* block */
  "b": "// not a comment"
}"#;
        let value: Value = serde_json::from_str(&strip_json_comments(jsonc)).unwrap();
        assert_eq!(value["a"], 1);
        assert_eq!(value["b"], "// not a comment");
    }

    #[test]
    fn test_claude_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();

        // Absent → not configured.
        assert_eq!(
            claude_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let settings = home.path().join(".claude/settings.json");

        std::fs::write(
            &settings,
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8000"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_status(home.path(), &t),
            HarnessConfigState::Connected
        );

        std::fs::write(
            &settings,
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:8081"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_status(home.path(), &t),
            HarnessConfigState::Elsewhere("http://127.0.0.1:8081".into())
        );

        std::fs::write(&settings, r#"{"env":{}}"#).unwrap();
        assert_eq!(
            claude_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::write(&settings, "not json").unwrap();
        assert!(matches!(
            claude_status(home.path(), &t),
            HarnessConfigState::Unreadable(_)
        ));
    }

    #[test]
    fn test_codex_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        assert_eq!(
            codex_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let config = home.path().join(".codex/config.toml");

        std::fs::write(
            &config,
            r#"model_provider = "splash"
model = "x"

[model_providers.splash]
name = "Splash"
base_url = "http://127.0.0.1:8000/v1"
env_key = "SPLASH_API_KEY"
"#,
        )
        .unwrap();
        assert_eq!(codex_status(home.path(), &t), HarnessConfigState::Connected);

        std::fs::write(
            &config,
            r#"model_provider = "splash"

[model_providers.splash]
base_url = "http://127.0.0.1:8081/v1"
"#,
        )
        .unwrap();
        assert_eq!(
            codex_status(home.path(), &t),
            HarnessConfigState::Elsewhere("http://127.0.0.1:8081/v1".into())
        );

        // A different provider entirely.
        std::fs::write(&config, "model_provider = \"openai\"\n").unwrap();
        assert_eq!(
            codex_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );
    }

    #[test]
    fn test_pi_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        assert_eq!(
            pi_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".pi/agent")).unwrap();
        let models = home.path().join(".pi/agent/models.json");

        // JSONC with a comment.
        std::fs::write(
            &models,
            r#"{
  // providers
  "providers": {
    "splash": { "baseUrl": "http://127.0.0.1:8000/v1" }
  }
}"#,
        )
        .unwrap();
        assert_eq!(pi_status(home.path(), &t), HarnessConfigState::Connected);

        std::fs::write(
            &models,
            r#"{"providers": {"splash-old": {"baseUrl": "http://127.0.0.1:9/v1"}}}"#,
        )
        .unwrap();
        assert_eq!(
            pi_status(home.path(), &t),
            HarnessConfigState::Elsewhere("http://127.0.0.1:9/v1".into())
        );
    }

    #[test]
    fn test_opencode_family_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        assert_eq!(
            opencode_family_status(home.path(), &t, ".config/opencode", "opencode"),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".config/opencode")).unwrap();
        let config = home.path().join(".config/opencode/opencode.json");
        std::fs::write(
            &config,
            r#"{"provider": {"splash-local": {"options": {"baseURL": "http://127.0.0.1:8000/v1"}}}}"#,
        )
        .unwrap();
        assert_eq!(
            opencode_family_status(home.path(), &t, ".config/opencode", "opencode"),
            HarnessConfigState::Connected
        );
    }

    #[test]
    fn test_hermes_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        assert_eq!(
            hermes_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".hermes/profiles/splash")).unwrap();
        let config = home.path().join(".hermes/profiles/splash/config.yaml");
        std::fs::write(
            &config,
            "tools:\n  x: 1\nmodel:\n  provider: custom\n  base_url: http://127.0.0.1:8000/v1\n  model: y\nother: 2\n",
        )
        .unwrap();
        assert_eq!(
            hermes_status(home.path(), &t),
            HarnessConfigState::Connected
        );

        std::fs::write(
            &config,
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:8081/v1\n",
        )
        .unwrap();
        assert_eq!(
            hermes_status(home.path(), &t),
            HarnessConfigState::Elsewhere("http://127.0.0.1:8081/v1".into())
        );
    }

    #[test]
    fn test_omp_status() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        assert_eq!(
            omp_status(home.path(), &t),
            HarnessConfigState::NotConfigured
        );

        std::fs::create_dir_all(home.path().join(".omp/agent")).unwrap();
        let models = home.path().join(".omp/agent/models.yml");
        std::fs::write(
            &models,
            "providers:\n  splash:\n    baseUrl: http://127.0.0.1:8000/v1\n    models:\n      - x\n",
        )
        .unwrap();
        assert_eq!(omp_status(home.path(), &t), HarnessConfigState::Connected);
    }

    #[test]
    fn test_normalize_url() {
        let t = target();
        let expected = t.base_url();
        for variant in [
            "http://127.0.0.1:8000",
            "http://127.0.0.1:8000/",
            "http://localhost:8000",
            "http://LOCALHOST:8000",
            "HTTP://127.0.0.1:8000",
            "  http://127.0.0.1:8000  ",
        ] {
            assert!(url_eq(variant, &expected), "should match: {variant}");
        }
        for variant in [
            "http://127.0.0.1:8081",
            "http://127.0.0.1:8000/v1",
            "http://example.com:8000",
        ] {
            assert!(!url_eq(variant, &expected), "should not match: {variant}");
        }
        // Endpoint comparisons keep their /v1 path.
        assert!(url_eq("http://localhost:8000/v1/", &t.endpoint()));
        assert!(!url_eq("http://localhost:8000", &t.endpoint()));
    }

    #[test]
    fn test_status_ignores_url_spelling() {
        let home = tempfile::tempdir().unwrap();
        let t = target();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude/settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://localhost:8000/"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_status(home.path(), &t),
            HarnessConfigState::Connected
        );
    }

    #[test]
    fn test_read_json_error_kinds() {
        let dir = tempfile::tempdir().unwrap();
        // Absent → Ok(None): the harness is simply not configured.
        assert!(read_json(&dir.path().join("absent.json"), false)
            .unwrap()
            .is_none());
        // Present but unparseable → Err.
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "not json").unwrap();
        assert!(read_json(&bad, false).is_err());
        // Present but not readable as a file (a directory here) → Err,
        // not Ok(None): a real failure must not read as NotConfigured.
        assert!(read_json(dir.path(), false).is_err());
    }
}
