//! Tails a splash server log when one exists. The Splash desktop app
//! writes ~/Library/Logs/Splash/server.log; a server started by hand logs
//! to its terminal instead, and then this panel rests on /status alone.
//! The Started/Done line grammar is splashmenubar's SplashParser, reduced
//! to the events the TUI shows.

use std::collections::BTreeMap;
use std::fs::{File, metadata};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::discovery;
use crate::procutil;

/// One request parsed from a splash server log.
#[derive(Debug, Clone)]
pub struct LogRequest {
    pub request_id: Option<i64>,
    pub is_started: bool,
    /// The line's "HH:MM:SS" prefix, when it carried one (the log has no
    /// date of its own).
    pub clock: Option<String>,
    pub input: Option<i64>,
    pub cached: Option<i64>,
    pub deduplicated: Option<i64>,
    pub output: Option<i64>,
    pub ttft_seconds: Option<f64>,
    pub tokens_per_second: Option<f64>,
    pub tokens_per_cycle: Option<f64>,
    pub retried: bool,
}

impl LogRequest {
    /// Wall-clock seconds, estimated from a Done line the way
    /// splashmenubar's RequestMetrics does: TTFT plus output ÷ speed.
    pub fn estimated_seconds(&self) -> Option<f64> {
        let decode = match (self.output, self.tokens_per_second) {
            (Some(output), Some(tps)) if tps > 0.0 => Some(output as f64 / tps),
            _ => None,
        };
        match self.ttft_seconds {
            Some(ttft) => Some(ttft + decode.unwrap_or(0.0)),
            None => decode,
        }
    }
}

/// A notable server event line: thermal change, Ready, weights loaded.
#[derive(Debug, Clone)]
pub struct LogEvent {
    pub kind: String, // "thermal" | "ready" | "loading" | "weights"
    pub text: String,
    pub clock: Option<String>,
}

const FINISHED_CAP: usize = 100;
const EVENT_CAP: usize = 6;
const OPEN_CAP: usize = 32;
const FIRST_READ_BYTES: u64 = 256 * 1024;
const POLL_READ_CAP: u64 = 1024 * 1024;

pub struct RequestLog {
    finished: Vec<LogRequest>, // newest first
    open: BTreeMap<i64, LogRequest>,
    events: Vec<LogEvent>, // newest first
    source_path: Option<PathBuf>,
    handle: Option<File>,
    inode: Option<u64>,
    offset: u64,
    partial: Vec<u8>,
    synthetic_id: i64,
}

impl Default for RequestLog {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestLog {
    pub fn new() -> Self {
        RequestLog {
            finished: Vec::new(),
            open: BTreeMap::new(),
            events: Vec::new(),
            source_path: None,
            handle: None,
            inode: None,
            offset: 0,
            partial: Vec::new(),
            synthetic_id: -1,
        }
    }

    /// Logs worth trying, in order.
    pub fn candidate_paths() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(home) = procutil::home() {
            out.push(home.join("Library/Logs/Splash/server.log"));
        }
        if let Some(runtime) = discovery::runtime_dir() {
            out.push(runtime.join("server.log"));
        }
        out
    }

    /// Points the tail at an explicit log file (--log).
    pub fn use_log(&mut self, path: PathBuf) {
        self.handle = None;
        self.source_path = Some(path.clone());  // remembered even before it exists
        self.open_log(&path, false);
    }

    /// Reads whatever the log grew since the last poll.
    pub fn poll(&mut self) {
        if self.handle.is_none() {
            if let Some(path) = self.source_path.clone() {
                // Retry the explicit --log file until it exists.
                self.open_log(&path, false);
            } else {
                for path in Self::candidate_paths() {
                    if path.exists() {
                        self.open_log(&path, true);
                        break;
                    }
                }
            }
        }
        let Some(url) = self.source_path.clone() else {
            return;
        };

        // Rotation: a new file at the same path starts fresh (its recent
        // tail is read so the panel is not empty after a restart).
        if let Ok(attrs) = metadata(&url) {
            let inode = attrs.ino();
            if let Some(opened) = self.inode {
                if inode != opened {
                    self.handle = None;
                    self.finished.clear();
                    self.open.clear();
                    self.partial.clear();
                    self.open_log(&url, false);
                }
            }
        }
        let Some(current) = self.handle.as_mut() else {
            return;
        };

        let size = metadata(&url).map(|m| m.size()).unwrap_or(0);
        if size <= self.offset {
            if size < self.offset {
                self.offset = 0; // truncated
                self.partial.clear();
            }
            return;
        }
        if size - self.offset > POLL_READ_CAP {
            self.offset = size; // a flood: skip ahead rather than stall the tick
            return;
        }
        if current.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = vec![0u8; (size - self.offset) as usize];
        match current.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                buf.truncate(n);
                self.offset += n as u64;
                self.ingest(&buf);
            }
            Err(_) => {}
        }
    }

    pub fn finished(&self) -> &[LogRequest] {
        &self.finished
    }

    /// Open (started, not yet done) requests, highest id first.
    pub fn open(&self) -> Vec<LogRequest> {
        let mut out: Vec<LogRequest> = self.open.values().cloned().collect();
        out.sort_by(|a, b| b.request_id.unwrap_or(0).cmp(&a.request_id.unwrap_or(0)));
        out
    }

    pub fn events(&self) -> &[LogEvent] {
        &self.events
    }

    pub fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    fn open_log(&mut self, path: &Path, from_end: bool) {
        let Ok(file) = File::open(path) else { return };
        let Ok(attrs) = metadata(path) else { return };
        self.source_path = Some(path.to_path_buf());
        self.inode = Some(attrs.ino());
        self.partial.clear();
        let size = attrs.size();
        if from_end && size > FIRST_READ_BYTES {
            self.offset = size - FIRST_READ_BYTES;
            if let Ok(mut f) = file.try_clone() {
                if f.seek(SeekFrom::Start(self.offset)).is_ok() {
                    let mut buf = vec![0u8; FIRST_READ_BYTES as usize];
                    if let Ok(n) = f.read(&mut buf) {
                        buf.truncate(n);
                        self.ingest(&buf);
                    }
                }
            }
            self.offset = size;
        } else {
            self.offset = 0;
            if let Ok(mut f) = file.try_clone() {
                if f.seek(SeekFrom::Start(0)).is_ok() {
                    let take = (size).min(FIRST_READ_BYTES) as usize;
                    let mut buf = vec![0u8; take];
                    if let Ok(n) = f.read(&mut buf) {
                        buf.truncate(n);
                        self.ingest(&buf);
                    }
                }
            }
            self.offset = size.min(FIRST_READ_BYTES);
        }
        self.handle = Some(file);
    }

    fn ingest(&mut self, data: &[u8]) {
        self.partial.extend_from_slice(data);
        // Split on newlines; the last piece is the incomplete tail, kept
        // for the next poll.
        let mut start = 0;
        for i in 0..self.partial.len() {
            if self.partial[i] == b'\n' {
                if let Ok(text) = std::str::from_utf8(&self.partial[start..i]) {
                    let text = text.to_string();
                    self.apply_line(&text);
                }
                start = i + 1;
            }
        }
        self.partial.drain(..start);
    }

    fn apply_line(&mut self, line: &str) {
        match parse_line(line) {
            Parsed::None => {}
            Parsed::Event(event) => {
                self.events.insert(0, event);
                self.events.truncate(EVENT_CAP);
            }
            Parsed::Request(request) => self.apply_request(request),
        }
    }

    fn apply_request(&mut self, request: LogRequest) {
        if request.retried {
            if let Some(id) = request.request_id {
                if let Some(entry) = self.open.get_mut(&id) {
                    entry.retried = true;
                }
            }
            return;
        }
        if request.is_started {
            let id = request.request_id.unwrap_or_else(|| {
                self.synthetic_id -= 1;
                self.synthetic_id
            });
            let mut copy = request;
            copy.request_id = Some(id);
            self.open.insert(id, copy);
            if self.open.len() > OPEN_CAP {
                if let Some((&victim, _)) = self.open.iter().next() {
                    self.open.remove(&victim);
                }
            }
            return;
        }
        // Done: close the matching open request when there is one.
        let merged = if let Some(id) = request.request_id {
            if let Some(started) = self.open.remove(&id) {
                let mut merged = started;
                merged.is_started = false;
                merged.clock = request.clock.clone().or(merged.clock);
                merged.input = request.input.or(merged.input);
                merged.cached = request.cached.or(merged.cached);
                merged.deduplicated = request.deduplicated.or(merged.deduplicated);
                merged.output = request.output.or(merged.output);
                merged.ttft_seconds = request.ttft_seconds.or(merged.ttft_seconds);
                merged.tokens_per_second = request.tokens_per_second.or(merged.tokens_per_second);
                merged.tokens_per_cycle = request.tokens_per_cycle.or(merged.tokens_per_cycle);
                merged.retried = merged.retried || request.retried;
                Some(merged)
            } else {
                None
            }
        } else {
            None
        };
        let done = match merged {
            Some(m) => m,
            None => {
                let mut done = request;
                done.is_started = false;
                done
            }
        };
        self.finished.insert(0, done);
        self.finished.truncate(FINISHED_CAP);
    }
}

/// One parsed line of splash server output. Ported from splashmenubar's
/// SplashParser, limited to the events the TUI shows: request Started/Done
/// lines, retries, thermal changes, Ready, and weight loading. Download
/// progress and fetch chatter come back as None.
#[derive(Debug)]
pub enum Parsed {
    Request(LogRequest),
    Event(LogEvent),
    None,
}

pub fn parse_line(line: &str) -> Parsed {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Parsed::None;
    }

    // Strip a leading "HH:MM:SS " timestamp for prefix-based matches.
    let mut body = trimmed;
    let mut clock: Option<String> = None;
    if trimmed.len() > 9
        && trimmed.as_bytes()[8] == b' '
        && trimmed[..8].chars().enumerate().all(|(i, c)| {
            (i % 3 == 2 && c == ':') || c.is_ascii_digit()
        })
    {
        clock = Some(trimmed[..8].to_string());
        body = &trimmed[9..];
    }

    // Thermal state: nominal → fair
    if let Some(rest) = body.strip_prefix("Thermal state:") {
        if let Some(arrow) = rest.find('→') {
            let from = rest[..arrow].trim();
            let to = rest[arrow + '→'.len_utf8()..].trim();
            return Parsed::Event(LogEvent {
                kind: "thermal".into(),
                text: format!("thermal {from} → {to}"),
                clock,
            });
        }
    }

    // Weights loaded in 3.08 s.
    if body.starts_with("Weights loaded in") {
        return Parsed::Event(LogEvent {
            kind: "weights".into(),
            text: body.trim().to_string(),
            clock,
        });
    }

    let segments: Vec<&str> = body.split('·').map(|s| s.trim()).collect();

    // Ready · model · context 256K · http://127.0.0.1:8081
    if let Some(head) = segments.first() {
        if head.split(' ').any(|t| t == "Ready") {
            return Parsed::Event(LogEvent {
                kind: "ready".into(),
                text: body.trim().to_string(),
                clock,
            });
        }
    }

    // Loading · <model>
    if let Some(rest) = body.strip_prefix("Loading ·") {
        return Parsed::Event(LogEvent {
            kind: "loading".into(),
            text: rest.trim().to_string(),
            clock,
        });
    }

    // Retry · request 7 · after the engine restart
    if segments.first() == Some(&"Retry") {
        if let Some(id) = request_id(&segments[1..]) {
            return Parsed::Request(LogRequest {
                request_id: Some(id),
                is_started: false,
                clock,
                retried: true,
                ..Default::default()
            });
        }
    }

    // Started / Done: a bare kind, or "… request N Started|Done".
    let head_tokens: Vec<&str> = segments
        .first()
        .map(|h| h.split(' ').collect())
        .unwrap_or_default();
    let kind = match head_tokens.last() {
        Some(k) if *k == "Started" || *k == "Done" => *k,
        _ => return Parsed::None,
    };

    let mut input = None;
    let mut cached = None;
    let mut deduplicated = None;
    let mut output = None;
    let mut ttft = None;
    let mut tps = None;
    let mut tpc = None;
    for segment in segments.iter().skip(1) {
        let mut kv = segment.splitn(2, ' ');
        let (Some(first), Some(second)) = (kv.next(), kv.next()) else {
            continue;
        };
        match second {
            "tok/s" => tps = first.parse().ok(),
            "tok/cycle" => tpc = first.parse().ok(),
            _ => match first {
                "input" => input = second.parse().ok(),
                "cached" => cached = second.parse().ok(),
                "deduplicated" => deduplicated = second.parse().ok(),
                "output" => output = second.parse().ok(),
                "TTFT" => ttft = second.trim_end_matches('s').parse().ok(),
                _ => {} // "tools 12·7e0019d3", "effort absent", …
            },
        }
    }

    Parsed::Request(LogRequest {
        request_id: request_id(&segments[1..]),
        is_started: kind == "Started",
        clock,
        input,
        cached,
        deduplicated,
        output,
        ttft_seconds: ttft,
        tokens_per_second: tps,
        tokens_per_cycle: tpc,
        retried: false,
    })
}

/// `<N>` from a "request <N>" segment.
fn request_id(segments: &[&str]) -> Option<i64> {
    for segment in segments {
        let parts: Vec<&str> = segment.split(' ').collect();
        if parts.len() == 2 && parts[0] == "request" {
            if let Ok(n) = parts[1].parse::<i64>() {
                if n >= 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

// LogRequest needs Default for the retry shortcut above.
impl Default for LogRequest {
    fn default() -> Self {
        LogRequest {
            request_id: None,
            is_started: false,
            clock: None,
            input: None,
            cached: None,
            deduplicated: None,
            output: None,
            ttft_seconds: None,
            tokens_per_second: None,
            tokens_per_cycle: None,
            retried: false,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_parses_started_and_done() {
        match parse_line("09:46:56 Started · request 7 · input 1204 · cached 1100") {
            Parsed::Request(r) => {
                assert!(r.is_started);
                assert_eq!(r.request_id, Some(7));
                assert_eq!(r.input, Some(1204));
                assert_eq!(r.cached, Some(1100));
                assert_eq!(r.clock.as_deref(), Some("09:46:56"));
            }
            other => panic!("expected a request, got {other:?}"),
        }

        match parse_line(
            "09:47:01 Done · request 7 · input 1204 · output 312 · TTFT 1.2s · 298 tok/s",
        ) {
            Parsed::Request(r) => {
                assert!(!r.is_started);
                assert_eq!(r.request_id, Some(7));
                assert_eq!(r.output, Some(312));
                assert_eq!(r.ttft_seconds, Some(1.2));
                assert_eq!(r.tokens_per_second, Some(298.0));
            }
            other => panic!("expected a request, got {other:?}"),
        }
    }

    #[test]
    fn test_parses_retry_and_events() {
        match parse_line("Retry · request 7 · after the engine restart") {
            Parsed::Request(r) => {
                assert!(r.retried);
                assert_eq!(r.request_id, Some(7));
            }
            other => panic!("expected a request, got {other:?}"),
        }

        match parse_line("Thermal state: nominal → fair") {
            Parsed::Event(e) => {
                assert_eq!(e.kind, "thermal");
                assert!(e.text.contains("fair"));
            }
            other => panic!("expected an event, got {other:?}"),
        }

        match parse_line(
            "Ready · unsloth/Qwen3.8-27B-GGUF:UD-Q4_K_M · context 256K · http://127.0.0.1:8081",
        ) {
            Parsed::Event(e) => assert_eq!(e.kind, "ready"),
            other => panic!("expected an event, got {other:?}"),
        }

        match parse_line("Weights loaded in 3.08 s.") {
            Parsed::Event(e) => assert_eq!(e.kind, "weights"),
            other => panic!("expected an event, got {other:?}"),
        }
    }

    #[test]
    fn test_ignores_chatter() {
        for line in [
            "",
            "   ",
            "model.gguf: 42%|████ | 6.9G/16.5G [02:10<03:00, 52MB/s]",
            "Fetching 3 files: 33%|██ | 1/3",
            "some random log line",
        ] {
            assert!(
                matches!(parse_line(line), Parsed::None),
                "expected None for: {line}"
            );
        }
    }

    #[test]
    fn test_tail_merges_open_and_finished() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server.log");
        let mut tail = RequestLog::new();
        tail.use_log(log.clone());

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log)
            .unwrap();
        writeln!(file, "09:00:00 Started · request 5 · input 100").unwrap();
        tail.poll();
        assert_eq!(tail.open().len(), 1);
        assert!(tail.finished().is_empty());

        writeln!(
            file,
            "09:00:05 Done · request 5 · input 100 · output 50 · TTFT 0.5s · 200 tok/s"
        )
        .unwrap();
        tail.poll();
        assert!(tail.open().is_empty());
        assert_eq!(tail.finished().len(), 1);
        assert_eq!(tail.finished()[0].output, Some(50));
        assert_eq!(tail.finished()[0].tokens_per_second, Some(200.0));
        assert!((tail.finished()[0].estimated_seconds().unwrap() - 0.75).abs() < 0.01);
    }
}
