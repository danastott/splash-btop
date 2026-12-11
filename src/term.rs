//! Terminal setup and teardown for the live TUI: raw mode, the alternate
//! screen, and the cursor. Everything degrades gracefully when stdout is
//! not a TTY (the --once and --json paths never call into here), and a
//! panic anywhere in the TUI restores the terminal through a panic hook.

use std::io::{stdout, Write};
use std::panic;

use crossterm::{
    cursor::{Hide, Show},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};

pub fn setup() -> std::io::Result<()> {
    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, Hide)?;
    out.flush()?;
    install_panic_hook();
    Ok(())
}

/// Restore the terminal on panic, before the default hook prints: a panic
/// inside the event loop would otherwise strand the shell in raw mode on
/// the alternate screen. teardown() is idempotent, so a panic after a
/// normal teardown (rare) restores twice harmlessly.
fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        teardown();
        prev(info);
    }));
}

pub fn teardown() {
    let _ = disable_raw_mode();
    let mut out = stdout();
    let _ = execute!(out, LeaveAlternateScreen, Show);
    let _ = out.flush();
}
