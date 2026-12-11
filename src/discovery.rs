//! Finds the local splash server the way splashmenubar and splash-top.sh
//! do, in priority order: an explicit port, $SPLASH_PORT, splash's
//! `serve-<port>.json` records under its runtime directory, ports named by
//! running splash server processes, then a list of common ports. Every
//! candidate is probed with /status until one answers as splash.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::procutil;
use crate::status::StatusDoc;

/// A splash server found on this machine, with the /status it answered
/// with.
#[derive(Debug)]
pub struct Discovered {
    pub port: u16,
    /// How the port was found: "--port", "SPLASH_PORT", "serve record",
    /// "process scan", or "port list" — shown on the not-found screen.
    pub source: String,
    pub doc: StatusDoc,
}

/// One discovery candidate that did not pan out, for the not-found screen.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub target: String,
    pub outcome: String,
}

pub const FALLBACK_PORTS: [u16; 9] = [8000, 8001, 8005, 8008, 8080, 8088, 8888, 9000, 9005];

/// ~/Library/Application Support/Splash/runtime — where splash keeps its
/// serve-<port>.json records and locks (splashmenubar's
/// SplashProcess.serveRecordDir).
pub fn runtime_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("Splash/runtime"))
}

/// `serve-<port>.json` records: {"pid": N, "phase": "ready"}. Stale records
/// (a server that is no longer running) come back as-is; the probe decides
/// whether a server is really there.
pub fn serve_records(dir: &Path) -> Vec<(u16, Option<i64>, Option<String>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name
            .strip_prefix("serve-")
            .and_then(|s| s.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(port) = stem.parse::<u16>() else {
            continue;
        };
        let mut pid = None;
        let mut phase = None;
        if let Ok(text) = std::fs::read_to_string(entry.path()) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                pid = value.get("pid").and_then(serde_json::Value::as_i64);
                phase = value
                    .get("phase")
                    .and_then(serde_json::Value::as_str)
                    .map(String::from);
            }
        }
        out.push((port, pid, phase));
    }
    out.sort_by_key(|(port, _, _)| *port);
    out
}

/// Ports named by running splash server processes: the `server.server`
/// supervisor and the `serve-native` engine both carry `--port N` or a
/// `serve-<N>.json` record path on their command lines.
pub fn ports_from_processes() -> Vec<u16> {
    let Some(ps) = procutil::capture(
        "/bin/ps",
        &["-axo", "command="],
        std::time::Duration::from_secs(5),
    ) else {
        return Vec::new();
    };
    ports_from_ps_output(&ps)
}

/// The matching half of `ports_from_processes`, separated so the parsing
/// is testable without spawning anything. `--port` handles `--port N`,
/// `--port=N`, and runs of spaces; unparseable values are skipped.
fn ports_from_ps_output(ps: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = Vec::new();
    for line in ps.lines() {
        if !line.contains("server.server") && !line.contains("serve-native") {
            continue;
        }
        let mut search_from = 0;
        while let Some(rel) = line[search_from..].find("--port") {
            let pos = search_from + rel;
            search_from = pos + 6;
            let rest = &line[pos + 6..];
            let rest = rest.strip_prefix('=').unwrap_or(rest);
            if let Some(token) = rest.split_whitespace().next() {
                if let Ok(port) = token.parse::<u16>() {
                    if !ports.contains(&port) {
                        ports.push(port);
                    }
                }
            }
        }
        // serve-<N>.json record paths on the command line.
        let mut from = 0;
        while let Some(rel) = line[from..].find("serve-") {
            let start = from + rel;
            let Some(json_rel) = line[start..].find(".json") else {
                break;
            };
            let digits: String = line[start + 6..start + json_rel]
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(port) = digits.parse::<u16>() {
                if !ports.contains(&port) {
                    ports.push(port);
                }
            }
            from = start + json_rel + 5;
        }
    }
    ports
}

/// Walks the candidate list in priority order, probing each until one
/// answers with a splash /status. `probe` is injectable for tests. An
/// explicit port forces that port: no fallback wandering. `budget`
/// bounds the probing: once it has elapsed, remaining candidates are not
/// attempted (enumeration above is cheap and still runs).
pub fn resolve(
    explicit_port: Option<u16>,
    env_port: Option<u16>,
    runtime: Option<&Path>,
    process_ports: Option<Vec<u16>>,
    mut probe: impl FnMut(u16) -> Result<StatusDoc, String>,
    budget: Duration,
) -> Result<Discovered, Vec<Attempt>> {
    let mut candidates: Vec<(u16, String)> = Vec::new();
    let add = |port: u16, source: &str, candidates: &mut Vec<(u16, String)>| {
        if port > 0 && !candidates.iter().any(|(p, _)| *p == port) {
            candidates.push((port, source.to_string()));
        }
    };

    if let Some(port) = explicit_port {
        add(port, "--port", &mut candidates);
    } else {
        if let Some(port) = env_port {
            add(port, "SPLASH_PORT", &mut candidates);
        }
        let dir = runtime.map(|p| p.to_path_buf()).or_else(runtime_dir);
        if let Some(dir) = dir {
            for (port, _pid, phase) in serve_records(&dir) {
                let source = match phase.as_deref() {
                    Some(p) if p != "ready" => format!("serve record ({p})"),
                    _ => "serve record".to_string(),
                };
                add(port, &source, &mut candidates);
            }
        }
        for port in process_ports.unwrap_or_else(ports_from_processes) {
            add(port, "process scan", &mut candidates);
        }
        for port in FALLBACK_PORTS {
            add(port, "port list", &mut candidates);
        }
    }

    let mut attempts: Vec<Attempt> = Vec::new();
    // Budget the probing only: a probe started just inside the budget
    // still runs, so the worst case is budget + one fetch deadline.
    let start = Instant::now();
    for (port, source) in candidates {
        if start.elapsed() >= budget {
            break;
        }
        match probe(port) {
            Ok(doc) => {
                return Ok(Discovered { port, source, doc });
            }
            Err(reason) => attempts.push(Attempt {
                target: format!("127.0.0.1:{port} ({source})"),
                outcome: reason,
            }),
        }
    }
    Err(attempts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok_doc(port: u16) -> StatusDoc {
        StatusDoc::parse(
            &json!({"instance": {"pid": 1, "port": port}})
                .to_string()
                .into_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn test_serve_records() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("serve-8123.json"),
            r#"{"pid": 42, "phase": "ready"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("serve-9.json"), "garbage").unwrap();
        std::fs::write(dir.path().join("notaserve.txt"), "{}").unwrap();
        std::fs::write(dir.path().join("serve.lock"), "").unwrap();

        let records = serve_records(dir.path());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], (9, None, None));
        assert_eq!(records[1], (8123, Some(42), Some("ready".to_string())));
    }

    #[test]
    fn test_explicit_port_forces_no_fallback() {
        let mut probed = Vec::new();
        let result = resolve(
            Some(8123),
            None,
            None,
            Some(vec![]),
            |port| {
                probed.push(port);
                Err("refused".to_string())
            },
            Duration::from_secs(30),
        );
        assert!(result.is_err());
        assert_eq!(probed, vec![8123]); // only the forced port, no wandering
        let attempts = result.unwrap_err();
        assert_eq!(attempts.len(), 1);
        assert!(attempts[0].target.contains("8123"));
        assert!(attempts[0].target.contains("--port"));
    }

    #[test]
    fn test_priority_order() {
        // env → records → process ports → fallbacks; the probe succeeds on
        // the process-scan port and nothing before it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("serve-8000.json"), r#"{"pid":1}"#).unwrap();

        let mut probed = Vec::new();
        let result = resolve(
            None,
            Some(7000),
            Some(dir.path()),
            Some(vec![7777]),
            |port| {
                probed.push(port);
                if port == 7777 {
                    Ok(ok_doc(port))
                } else {
                    Err("refused".to_string())
                }
            },
            Duration::from_secs(30),
        );
        let found = result.unwrap();
        assert_eq!(found.port, 7777);
        assert_eq!(found.source, "process scan");
        assert_eq!(probed, vec![7000, 8000, 7777]);
    }

    #[test]
    fn test_fallback_when_nothing_else() {
        let result = resolve(
            None,
            None,
            None,
            Some(vec![]),
            |port| {
                if port == 8001 {
                    Ok(ok_doc(port))
                } else {
                    Err("refused".to_string())
                }
            },
            Duration::from_secs(30),
        );
        let found = result.unwrap();
        assert_eq!(found.port, 8001);
        assert_eq!(found.source, "port list");
    }

    #[test]
    fn test_zero_budget_probes_nothing() {
        let mut probed = Vec::new();
        let result = resolve(
            None,
            Some(7000),
            None,
            Some(vec![7777]),
            |port| {
                probed.push(port);
                Ok(ok_doc(port))
            },
            Duration::ZERO,
        );
        assert!(probed.is_empty());
        assert!(result.unwrap_err().is_empty());
    }

    #[test]
    fn test_ports_from_ps_output() {
        let ps = "\
server.server --port 8001
serve-native --port=8002
server.server --port  8003
serve-native --port
server.server --port abc
python server.py --port 9999
";
        assert_eq!(ports_from_ps_output(ps), vec![8001, 8002, 8003]);
    }
}
