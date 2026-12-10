//! Discovers running coding-agent sessions the way abtop does — from local
//! process state, read-only — and marks the ones connected to a splash
//! server. splash's own launchers (install/clients.py) leave the connection
//! in the environment (claude: ANTHROPIC_BASE_URL; codex: SPLASH_API_KEY
//! plus -c model_providers.splash… overrides; opencode:
//! OPENCODE_CONFIG_CONTENT) or on the command line (hermes/pi:
//! --provider splash…). Searching the whole `ps eww` line for a base-URL,
//! provider-name, or model-id marker catches all of them without parsing
//! environment pairs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::procutil;
use crate::sysmon::SysMon;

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
    Harness { id: "claude", name: "Claude Code", binary: "claude" },
    Harness { id: "codex", name: "Codex", binary: "codex" },
    Harness { id: "pi", name: "pi", binary: "pi" },
    Harness { id: "omp", name: "omp", binary: "omp" },
    Harness { id: "hermes", name: "Hermes", binary: "hermes" },
    Harness { id: "opencode", name: "OpenCode", binary: "opencode" },
    Harness { id: "copilot", name: "Copilot CLI", binary: "copilot" },
    Harness { id: "droid", name: "Droid", binary: "droid" },
    Harness { id: "grok", name: "Grok Build", binary: "grok" },
    Harness { id: "kilo", name: "Kilo", binary: "kilo" },
    Harness { id: "kimi", name: "Kimi Code", binary: "kimi" },
    Harness { id: "mastracode", name: "Mastra Code", binary: "mastracode" },
    Harness { id: "qwen", name: "Qwen Code", binary: "qwen" },
];

/// The harness a command line runs, by the base name of its first three
/// tokens (a wrapper like `node …/claude` still names the binary).
pub fn match_harness(command: &str) -> Option<&'static Harness> {
    for token in command.split_whitespace().take(3) {
        let base = token.rsplit('/').next().unwrap_or(token);
        if let Some(harness) = HARNESS_CATALOG.iter().find(|h| h.binary == base) {
            return Some(harness);
        }
    }
    None
}

/// One running harness process, and how (or whether) it points at splash.
#[derive(Debug, Clone)]
pub struct Session {
    pub harness: &'static Harness,
    pub pid: i64,
    pub ppid: i64,
    pub elapsed: String,
    pub command: String,
    /// The splash-connection marker found in the command line or
    /// environment, and the port it names; None when nothing matches.
    pub marker: Option<String>,
    pub port: Option<u16>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    /// CPU% and resident bytes from the tick's process refresh.
    pub cpu: Option<f64>,
    pub mem: Option<u64>,
}

impl Session {
    pub fn connected(&self) -> bool {
        self.marker.is_some()
    }
}

/// Splits a `ps` line into its first `n` whitespace-separated fields plus
/// the remainder (the command, with its inner spacing intact).
fn split_n_fields(line: &str, n: usize) -> Vec<&str> {
    let mut out = Vec::with_capacity(n + 1);
    let mut rest = line.trim_start();
    for _ in 0..n {
        let Some(idx) = rest.find(char::is_whitespace) else {
            if !rest.is_empty() {
                out.push(rest);
            }
            return out;
        };
        out.push(&rest[..idx]);
        rest = rest[idx..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// The first splash-connection marker found in `text`, with the port it
/// names when it carries one. Priority: a base URL on the watched port,
/// then a splash-<port> provider name for that port, then splash's
/// provider flags, then a Hermes profile path, then the served model's id,
/// then SPLASH_API_KEY. Markers come back in canonical display form —
/// `127.0.0.1:8000`, `splash-8000`, `provider splash`, `model`,
/// `SPLASH_API_KEY` — so the table shows one consistent vocabulary; the
/// raw command line stays in the expanded session view.
///
/// Base URLs count only on the watched server's port: another local
/// service (Ollama on 11434, say) is not a splash connection. With no
/// server watched, only splash's own markers count.
pub fn find_marker(
    text: &str,
    target_port: Option<u16>,
    target_model: Option<&str>,
) -> Option<(String, Option<u16>)> {
    if let Some((marker, port)) = scan_base_url(text, target_port) {
        return Some((marker, Some(port)));
    }
    if let Some((marker, port)) = scan_provider_name(text, target_port) {
        return Some((marker, port));
    }
    for flag in [
        "--provider splash",
        "--provider=splash",
        "model_provider=\"splash\"",
        "model_provider=splash",
        "model_providers.splash",
    ] {
        let mut from = 0;
        while let Some(rel) = text[from..].find(flag) {
            let start = from + rel;
            let after = start + flag.len();
            // "--provider splash-8081" names another server's provider;
            // only the bare "--provider splash" (or =splash) is this
            // server's. scan_provider_name already handled splash-<port>.
            let boundary_ok = !flag.starts_with("--provider")
                || !text[after..].starts_with(|c: char| c.is_ascii_digit() || c == '-');
            if boundary_ok {
                return Some(("provider splash".to_string(), target_port));
            }
            from = after;
        }
    }
    // A Hermes profile lives under <root>/profiles/<server name>, and the
    // launcher points HERMES_HOME at it.
    if text.contains("/profiles/splash") {
        return Some(("hermes profile".to_string(), target_port));
    }
    if let Some(model) = target_model {
        if text.contains(model) {
            return Some(("model".to_string(), target_port));
        }
    }
    if text.contains("SPLASH_API_KEY=") {
        return Some(("SPLASH_API_KEY".to_string(), target_port));
    }
    None
}

/// A loopback base URL (127.0.0.1 / localhost / [::1] / ::1) on the
/// watched port.
fn scan_base_url(text: &str, target_port: Option<u16>) -> Option<(String, u16)> {
    for host in ["127.0.0.1", "localhost", "::1"] {
        let mut from = 0;
        while let Some(rel) = text[from..].find(host) {
            let start = from + rel;
            let after = start + host.len();
            let mut j = after;
            if text[after..].starts_with(']') {
                j = after + 1; // [::1]:port
            }
            if text[j..].starts_with(':') {
                let digits: String = text[j + 1..]
                    .chars()
                    .take(5)
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(port) = digits.parse::<u16>() {
                    if Some(port) == target_port {
                        let end = j + 1 + digits.len();
                        return Some((text[start..end].to_string(), port));
                    }
                }
            }
            from = after;
        }
    }
    None
}

/// splash's provider name for a server: "splash" on the default port,
/// "splash-<port>" on another (install/clients.py's _Server.name).
fn scan_provider_name(text: &str, target_port: Option<u16>) -> Option<(String, Option<u16>)> {
    let mut from = 0;
    while let Some(rel) = text[from..].find("splash-") {
        let start = from + rel;
        let digits: String = text[start + 7..]
            .chars()
            .take(5)
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.len() >= 2 {
            if let Ok(port) = digits.parse::<u16>() {
                if target_port.map(|p| p == port).unwrap_or(true) {
                    return Some((format!("splash-{port}"), Some(port)));
                }
            }
        }
        from = start + 1;
    }
    None
}

/// Scans for running harness processes and marks the ones whose command
/// line or environment points at a splash server.
pub fn scan(
    sys: &SysMon,
    target_port: Option<u16>,
    target_model: Option<&str>,
    config_links: &HashMap<String, (String, u16)>,
) -> Vec<Session> {
    let Some(ps) = procutil::capture(
        "/bin/ps",
        &["-axo", "pid=,ppid=,etime=,command="],
        Duration::from_secs(5),
    ) else {
        return Vec::new();
    };
    let my_pid = std::process::id() as i64;

    struct Raw {
        pid: i64,
        ppid: i64,
        elapsed: String,
        command: String,
        harness: &'static Harness,
    }
    let mut candidates: Vec<Raw> = Vec::new();
    for line in ps.lines() {
        let fields = split_n_fields(line, 3);
        if fields.len() < 4 {
            continue;
        }
        let Ok(pid) = fields[0].parse::<i64>() else { continue };
        let Ok(ppid) = fields[1].parse::<i64>() else { continue };
        if pid == my_pid {
            continue;
        }
        let Some(harness) = match_harness(fields[3]) else { continue };
        candidates.push(Raw {
            pid,
            ppid,
            elapsed: fields[2].to_string(),
            command: fields[3].to_string(),
            harness,
        });
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    // The candidates' environments, in one ps call. Markers are searched
    // for as substrings, so no env-pair parsing is needed; values with
    // spaces are harmless.
    let pid_list = candidates
        .iter()
        .map(|c| c.pid.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut env_lines: HashMap<i64, String> = HashMap::new();
    if let Some(env_ps) = procutil::capture(
        "/bin/ps",
        &["eww", "-p", &pid_list, "-o", "pid=,command="],
        Duration::from_secs(5),
    ) {
        for line in env_ps.lines() {
            let Some(space) = line.find(' ') else { continue };
            let Ok(pid) = line[..space].parse::<i64>() else { continue };
            env_lines.insert(pid, line[space + 1..].to_string());
        }
    }

    let mut sessions: Vec<Session> = candidates
        .iter()
        .map(|c| {
            let env = env_lines.get(&c.pid).map(String::as_str);
            // The command line first (it survives even when the
            // environment is hidden), then the full ps eww line.
            let marker = find_marker(&c.command, target_port, target_model)
                .or_else(|| {
                    env.and_then(|e| find_marker(e, target_port, target_model))
                })
                // Harnesses whose splash connection lives in a config
                // file (omp's models.yml, pi's models.json, …) leave no
                // trace in the process env; the tick's config states say
                // so per harness.
                .or_else(|| {
                    config_links
                        .get(c.harness.id)
                        .map(|(m, p)| (m.clone(), Some(*p)))
                });
            Session {
                harness: c.harness,
                pid: c.pid,
                ppid: c.ppid,
                elapsed: c.elapsed.clone(),
                command: c.command.clone(),
                marker: marker.as_ref().map(|(m, _)| m.clone()),
                port: marker.and_then(|(_, p)| p),
                cwd: None,
                branch: None,
                cpu: None,
                mem: None,
            }
        })
        .collect();

    // Working directories and git branches, best-effort.
    let pids: Vec<i64> = sessions.iter().map(|s| s.pid).collect();
    let cwd_map = working_directories(&pids);
    for session in &mut sessions {
        if let Some(cwd) = cwd_map.get(&session.pid) {
            session.branch = git_branch(session.pid, cwd);
            session.cwd = Some(cwd.clone());
        }
        if let Some((cpu, mem)) = sys.proc_usage(session.pid) {
            session.cpu = Some(cpu);
            session.mem = Some(mem);
        }
    }

    // Only sessions pointed at a splash server: this tool watches one
    // instance, and agents on cloud models are noise.
    sessions.retain(|s| s.connected());
    // Catalog order, then pid.
    sessions.sort_by(|a, b| {
        let oa = HARNESS_CATALOG
            .iter()
            .position(|x| x.id == a.harness.id)
            .unwrap_or(99);
        let ob = HARNESS_CATALOG
            .iter()
            .position(|x| x.id == b.harness.id)
            .unwrap_or(99);
        oa.cmp(&ob).then(a.pid.cmp(&b.pid))
    });
    sessions
}

/// Each candidate's cwd, from one lsof call (`-Fn` machine output).
pub fn working_directories(pids: &[i64]) -> HashMap<i64, String> {
    let mut map = HashMap::new();
    if pids.is_empty() {
        return map;
    }
    let list = pids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Some(out) = procutil::capture(
        "/usr/sbin/lsof",
        &["-a", "-d", "cwd", "-p", &list, "-Fn"],
        Duration::from_secs(5),
    ) else {
        return map;
    };
    let mut current: Option<i64> = None;
    for line in out.lines() {
        if let Some(pid_s) = line.strip_prefix('p') {
            if let Ok(pid) = pid_s.parse::<i64>() {
                current = Some(pid);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix('n') {
            if let Some(pid) = current {
                map.insert(pid, path.to_string());
            }
        }
    }
    map
}

// The branch of a session's working directory, cached per (pid, cwd) for
// 30 s — git is a subprocess and sessions outlive one tick. A detached
// HEAD shows as "<short>@". Failures cache empty for the same window, so
// non-repo cwds are not retried every tick.
thread_local! {
    static BRANCH_CACHE: RefCell<HashMap<String, (String, Instant)>> =
        RefCell::new(HashMap::new());
}

fn git_branch(pid: i64, cwd: &str) -> Option<String> {
    let key = format!("{pid}|{cwd}");
    if let Some(hit) = BRANCH_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        if hit.1.elapsed() < Duration::from_secs(30) {
            return if hit.0.is_empty() { None } else { Some(hit.0) };
        }
    }
    let mut result = String::new();
    if let Some(ref_out) = procutil::capture(
        "/usr/bin/git",
        &["-C", cwd, "symbolic-ref", "--short", "HEAD"],
        Duration::from_secs(2),
    ) {
        let trimmed = ref_out.trim();
        if !trimmed.is_empty() {
            result = trimmed.to_string();
        }
    }
    if result.is_empty() {
        if let Some(short) = procutil::capture(
            "/usr/bin/git",
            &["-C", cwd, "rev-parse", "--short", "HEAD"],
            Duration::from_secs(2),
        ) {
            let trimmed = short.trim();
            if !trimmed.is_empty() {
                result = format!("{trimmed}@");
            }
        }
    }
    BRANCH_CACHE.with(|c| {
        c.borrow_mut().insert(key, (result.clone(), Instant::now()));
    });
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_match_harness() {
        assert_eq!(match_harness("claude --foo").unwrap().id, "claude");
        assert_eq!(
            match_harness("node /usr/local/bin/claude --foo").unwrap().id,
            "claude"
        );
        assert_eq!(
            match_harness("opencode serve --service").unwrap().id,
            "opencode"
        );
        assert!(match_harness("/bin/zsh").is_none());
        // A harness name buried deeper than the third token does not count.
        assert!(match_harness("git -C /tmp claude status").is_none());
    }

    #[test]
    fn test_split_n_fields() {
        let fields = split_n_fields("  1234   567 01:23 cmd --flag x", 3);
        assert_eq!(fields, vec!["1234", "567", "01:23", "cmd --flag x"]);
        assert_eq!(split_n_fields("solo", 3), vec!["solo"]);
    }

    #[test]
    fn test_find_marker_base_url() {
        // The watched port's base URL is a connection.
        let (marker, port) =
            find_marker("ANTHROPIC_BASE_URL=http://127.0.0.1:8000", Some(8000), None).unwrap();
        assert_eq!(marker, "127.0.0.1:8000");
        assert_eq!(port, Some(8000));

        let (marker, _) =
            find_marker("base=http://localhost:8000/v1", Some(8000), None).unwrap();
        assert_eq!(marker, "localhost:8000");

        // Another local service is not a splash connection.
        assert!(find_marker("OLLAMA_HOST=http://localhost:11434", Some(8000), None).is_none());
        // With no server watched, base URLs alone do not count.
        assert!(find_marker("http://localhost:8000", None, None).is_none());
    }

    #[test]
    fn test_find_marker_provider_and_flags() {
        let (marker, port) = find_marker("--provider splash-8081", Some(8081), None).unwrap();
        assert_eq!(marker, "splash-8081");
        assert_eq!(port, Some(8081));
        assert!(find_marker("--provider splash-8081", Some(8000), None).is_none());

        let (marker, _) =
            find_marker("-c model_providers.splash.base_url=http://127.0.0.1:8000/v1", Some(8000), None)
                .unwrap();
        assert_eq!(marker, "127.0.0.1:8000"); // the URL marker wins

        let (marker, port) = find_marker("hermes --provider splash --model x", Some(8000), None).unwrap();
        assert_eq!(marker, "provider splash");
        assert_eq!(port, Some(8000));

        let (marker, _) = find_marker("HERMES_HOME=/Users/x/.hermes/profiles/splash-8081", Some(8081), None).unwrap();
        assert_eq!(marker, "splash-8081");
    }

    #[test]
    fn test_find_marker_model_and_key() {
        let model = "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M";
        let (marker, port) =
            find_marker(&format!("hermes --provider custom --model {model}"), Some(8000), Some(model))
                .unwrap();
        assert_eq!(marker, "model");
        assert_eq!(port, Some(8000));

        let (marker, _) = find_marker("SPLASH_API_KEY=local codex", Some(8000), None).unwrap();
        assert_eq!(marker, "SPLASH_API_KEY");

        assert!(find_marker("nothing here", Some(8000), None).is_none());
    }
}
