//! Tails a splash server log when one exists. The Splash desktop app
//! writes ~/Library/Logs/Splash/server.log; a server started by hand logs
//! to its terminal instead, and then this panel rests on /status alone.
//! The Started/Done line grammar is splashmenubar's SplashParser, reduced
//! to the events the TUI shows.

use std::collections::BTreeMap;
use std::fs::{metadata, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::discovery;
use crate::procutil;

/// One request parsed from a splash server log.
#[derive(Debug, Clone, Default)]
pub struct LogRequest {
    pub request_id: Option<i64>,
    pub is_started: bool,
    /// The line's "HH:MM:SS" time, when it carried one. The date splash
    /// 1.9.3 puts before it is dropped: the timeline columns are time-only.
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
/// One line may not outgrow this: an unterminated line (a progress-bar \r
/// stream, binary noise) must not grow the partial buffer without bound.
const PARTIAL_LINE_CAP: usize = 1024 * 1024;

pub struct RequestLog {
    finished: Vec<LogRequest>, // newest first
    open: BTreeMap<i64, LogRequest>,
    events: Vec<LogEvent>, // newest first
    source_path: Option<PathBuf>,
    handle: Option<File>,
    inode: Option<u64>,
    offset: u64,
    partial: Vec<u8>,
    /// Set when an unterminated line outgrew PARTIAL_LINE_CAP: discard up
    /// to the next newline before parsing again.
    skip_until_newline: bool,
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
            skip_until_newline: false,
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
        self.source_path = Some(path.clone()); // remembered even before it exists
        self.open_log(&path, true);
    }

    /// Reads whatever the log grew since the last poll.
    pub fn poll(&mut self) {
        if self.handle.is_none() {
            if let Some(path) = self.source_path.clone() {
                // Retry the explicit --log file until it exists.
                self.open_log(&path, true);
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

        // Rotation: a new file at the same path starts fresh. Its head is
        // read, which is the recent content here because the file is new.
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
                // Truncated (copytruncate rotation): the open requests'
                // Done lines will never arrive, so start the panel over.
                self.offset = 0;
                self.partial.clear();
                self.skip_until_newline = false;
                self.open.clear();
                self.finished.clear();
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
            Ok(n) if n > 0 => {
                buf.truncate(n);
                self.offset += n as u64;
                self.ingest(&buf);
            }
            _ => {}
        }
    }

    pub fn finished(&self) -> &[LogRequest] {
        &self.finished
    }

    /// Open (started, not yet done) requests, highest id first.
    pub fn open(&self) -> Vec<LogRequest> {
        let mut out: Vec<LogRequest> = self.open.values().cloned().collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.request_id.unwrap_or(0)));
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
        self.skip_until_newline = false;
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
        // for the next poll. An unterminated line that outgrows the cap is
        // garbage: drop it and stay armed until the next newline, so the
        // buffer cannot grow without bound.
        let mut start = 0;
        if self.skip_until_newline {
            match self.partial.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    start = i + 1;
                    self.skip_until_newline = false;
                }
                None => {
                    if self.partial.len() > PARTIAL_LINE_CAP {
                        self.partial.clear();
                    }
                    return;
                }
            }
        }
        let len = self.partial.len();
        let mut i = start;
        while i < len {
            if self.partial[i] == b'\n' {
                if let Ok(text) = std::str::from_utf8(&self.partial[start..i]) {
                    let text = text.to_string();
                    self.apply_line(&text);
                }
                start = i + 1;
            }
            i += 1;
        }
        self.partial.drain(..start);
        if self.partial.len() > PARTIAL_LINE_CAP {
            self.partial.clear();
            self.skip_until_newline = true;
        }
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

/// Splits a log line's timestamp from its text: "HH:MM:SS " up to splash
/// 1.9.2, "YYYY-MM-DD HH:MM:SS " since 1.9.3. Yields the "HH:MM:SS" part
/// and the rest; a line with no timestamp (or a date without a time after
/// it) comes back whole.
fn split_timestamp(line: &str) -> (Option<&str>, &str) {
    let bytes = line.as_bytes();
    let after_date = if bytes.len() > 11 && bytes[10] == b' ' && is_date(&bytes[..10]) {
        &line[11..]
    } else {
        line
    };
    let b = after_date.as_bytes();
    if b.len() > 9 && b[8] == b' ' && is_clock(&b[..8]) {
        (Some(&after_date[..8]), &after_date[9..])
    } else {
        (None, line)
    }
}

/// "YYYY-MM-DD" as ASCII bytes.
fn is_date(b: &[u8]) -> bool {
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// "HH:MM:SS" as ASCII bytes.
fn is_clock(b: &[u8]) -> bool {
    b.len() == 8
        && b.iter().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                *c == b':'
            } else {
                c.is_ascii_digit()
            }
        })
}

pub fn parse_line(line: &str) -> Parsed {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Parsed::None;
    }

    // Strip the leading timestamp for prefix-based matches.
    let (clock, body) = split_timestamp(trimmed);
    let clock = clock.map(str::to_string);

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
    fn test_split_timestamp_both_formats() {
        assert_eq!(
            split_timestamp("09:46:56 Started · request 7"),
            (Some("09:46:56"), "Started · request 7")
        );
        assert_eq!(
            split_timestamp("2026-12-25 23:59:59 Started · request 7"),
            (Some("23:59:59"), "Started · request 7")
        );
        // No timestamp, a date with no time after it, or a malformed one:
        // the whole line back and no clock.
        for line in [
            "Started · request 7",
            "2026-12-25 Started · request 7",
            "2026-12-25 23:59 Ready",
            "20261225 23:59:59 Ready",
            "09:46:56",
            "2026-12-25 09:46:56",
            // Multibyte text where a timestamp would end must not panic.
            "09:46:5é Ready",
            "2026-12-2é 09:46:56 Ready",
        ] {
            assert_eq!(split_timestamp(line), (None, line));
        }
    }

    #[test]
    fn test_dated_lines_parse_like_bare_ones() {
        // splash 1.9.3 writes the date before the time: the grammar after
        // it, the clock and the event text are the same either way.
        for prefix in ["09:00:00 ", "2026-12-25 09:00:00 "] {
            let line = |rest: &str| format!("{prefix}{rest}");

            match parse_line(&line("Started · request 7 · input 1204 · cached 1100")) {
                Parsed::Request(r) => {
                    assert!(r.is_started);
                    assert_eq!(r.request_id, Some(7));
                    assert_eq!(r.input, Some(1204));
                    assert_eq!(r.cached, Some(1100));
                    assert_eq!(r.clock.as_deref(), Some("09:00:00"));
                }
                other => panic!("{prefix:?}: expected a request, got {other:?}"),
            }

            match parse_line(&line(
                "Done · request 7 · input 1204 · output 312 · TTFT 1.2s · 298 tok/s",
            )) {
                Parsed::Request(r) => {
                    assert!(!r.is_started);
                    assert_eq!(r.output, Some(312));
                    assert_eq!(r.tokens_per_second, Some(298.0));
                    assert_eq!(r.clock.as_deref(), Some("09:00:00"));
                }
                other => panic!("{prefix:?}: expected a request, got {other:?}"),
            }

            match parse_line(&line("Retry · request 7 · after the engine restart")) {
                Parsed::Request(r) => {
                    assert!(r.retried);
                    assert_eq!(r.request_id, Some(7));
                    assert_eq!(r.clock.as_deref(), Some("09:00:00"));
                }
                other => panic!("{prefix:?}: expected a request, got {other:?}"),
            }

            for (rest, kind, text) in [
                (
                    "Thermal state: nominal → fair",
                    "thermal",
                    "thermal nominal → fair",
                ),
                (
                    "Weights loaded in 3.08 s.",
                    "weights",
                    "Weights loaded in 3.08 s.",
                ),
                ("Loading · some-model", "loading", "some-model"),
                (
                    "Ready · some-model · context 256K",
                    "ready",
                    "Ready · some-model · context 256K",
                ),
            ] {
                match parse_line(&line(rest)) {
                    Parsed::Event(e) => {
                        assert_eq!(e.kind, kind, "{prefix:?}{rest}");
                        assert_eq!(e.text, text, "{prefix:?}{rest}");
                        assert_eq!(e.clock.as_deref(), Some("09:00:00"), "{prefix:?}{rest}");
                    }
                    other => panic!("{prefix:?}{rest}: expected an event, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn test_tail_reads_a_log_that_gains_dates_midway() {
        // One server.log across an upgrade to splash 1.9.3: bare-time lines,
        // then dated ones.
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
        writeln!(
            file,
            "09:00:05 Done · request 5 · input 100 · output 50 · TTFT 0.5s · 200 tok/s"
        )
        .unwrap();
        writeln!(file, "09:00:06 Thermal state: nominal → fair").unwrap();
        tail.poll();

        writeln!(file, "2026-12-25 09:10:00 Started · request 6 · input 100").unwrap();
        writeln!(
            file,
            "2026-12-25 09:10:04 Done · request 6 · input 100 · output 40 · TTFT 0.4s · 100 tok/s"
        )
        .unwrap();
        writeln!(file, "2026-12-25 09:10:05 Thermal state: fair → nominal").unwrap();
        tail.poll();

        assert!(tail.open().is_empty());
        let finished: Vec<_> = tail
            .finished()
            .iter()
            .map(|r| (r.request_id, r.clock.as_deref()))
            .collect();
        assert_eq!(
            finished,
            [(Some(6), Some("09:10:04")), (Some(5), Some("09:00:05"))]
        );
        let events: Vec<_> = tail
            .events()
            .iter()
            .map(|e| (e.text.as_str(), e.clock.as_deref()))
            .collect();
        assert_eq!(
            events,
            [
                ("thermal fair → nominal", Some("09:10:05")),
                ("thermal nominal → fair", Some("09:00:06")),
            ]
        );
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

    #[test]
    fn test_use_log_seeds_recent_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server.log");
        // Larger than FIRST_READ_BYTES, so only the recent tail is read.
        let mut file = std::fs::File::create(&log).unwrap();
        let filler = "filler line with no grammar\n";
        let mut written = 0u64;
        while written < FIRST_READ_BYTES + 1024 {
            written += file.write(filler.as_bytes()).unwrap() as u64;
        }
        writeln!(file, "09:00:00 Ready · model · context 256K").unwrap();
        let size = file.metadata().unwrap().len();

        let mut tail = RequestLog::new();
        tail.use_log(log);
        // Seeded from the end: the offset sits at the file's end and the
        // Ready line there parsed.
        assert_eq!(tail.offset, size);
        assert!(tail.events().iter().any(|e| e.kind == "ready"));
    }

    #[test]
    fn test_truncate_resets_state_and_resumes() {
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
        writeln!(
            file,
            "09:00:05 Done · request 5 · input 100 · output 50 · TTFT 0.5s · 200 tok/s"
        )
        .unwrap();
        // A second request that never completes: the truncate reset must
        // clear this open entry too, not just the finished list.
        writeln!(file, "09:00:06 Started · request 6 · input 100").unwrap();
        tail.poll();
        assert_eq!(tail.open().len(), 1);
        assert_eq!(tail.finished().len(), 1);

        // copytruncate: the file shrinks below the tail's offset.
        drop(file);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&log)
            .unwrap();
        tail.poll();
        assert!(tail.open().is_empty());
        assert!(tail.finished().is_empty());
        assert_eq!(tail.offset, 0);

        // Tailing resumes from the new head.
        writeln!(file, "09:00:00 Started · request 7 · input 100").unwrap();
        tail.poll();
        assert_eq!(tail.open().len(), 1);
    }

    #[test]
    fn test_partial_buffer_capped_on_unterminated_lines() {
        let mut tail = RequestLog::new();
        // A progress-bar style stream: more than the cap, no newline.
        tail.ingest(&"x".repeat(PARTIAL_LINE_CAP + 1024).into_bytes());
        assert!(tail.partial.len() <= PARTIAL_LINE_CAP);
        assert!(tail.skip_until_newline);
        assert!(tail.finished().is_empty());

        // Still armed and bounded while the garbage keeps coming.
        tail.ingest(&"y".repeat(PARTIAL_LINE_CAP + 10).into_bytes());
        assert!(tail.partial.len() <= PARTIAL_LINE_CAP);
        assert!(tail.skip_until_newline);

        // The next newline disarms the skip; the line after it parses.
        tail.ingest("\n09:00:00 Ready · model · context 256K\n".as_bytes());
        assert!(!tail.skip_until_newline);
        assert!(tail.partial.is_empty());
        assert!(tail.events().iter().any(|e| e.kind == "ready"));
    }
}
