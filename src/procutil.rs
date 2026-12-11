//! Small subprocess helpers. Monitoring degrades, it never crashes: every
//! call returns `None` instead of panicking when a command is missing,
//! fails, or runs past its deadline. Output goes to a temp file, not a
//! pipe: a child that fills the 64 KiB pipe buffer before exiting would
//! otherwise deadlock the wait.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Runs a command and captures stdout. Returns None on a spawn failure, a
/// non-zero exit, or a timeout (the process is killed first).
pub fn capture(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let path = std::env::temp_dir().join(format!(
        "splash-btop-{}-{}.out",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(_) => return None,
    };
    let mut child = match Command::new(program)
        .args(args)
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            // The temp file outlives a failed spawn; do not leak it.
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break None,
        }
    };

    let mut out = Vec::new();
    let read = std::fs::File::open(&path)
        .and_then(|mut f| f.read_to_end(&mut out))
        .map(|_| ());
    let _ = std::fs::remove_file(&path);

    let status = status?;
    if !status.success() {
        return None;
    }
    read.ok()?;
    String::from_utf8(out).ok()
}

/// The current user's home directory.
pub fn home() -> Option<std::path::PathBuf> {
    dirs::home_dir()
}
