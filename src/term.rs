//! Terminal setup and teardown for the live TUI: raw mode, the alternate
//! screen, and the cursor. Everything degrades gracefully when stdout is
//! not a TTY (the --once and --json paths never call into here).

use std::io::{stdout, Write};

use crossterm::{
    execute,
    cursor::{Hide, Show},
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    },
};

pub fn setup() -> std::io::Result<()> {
    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, Hide)?;
    out.flush()
}

pub fn teardown() {
    let _ = disable_raw_mode();
    let mut out = stdout();
    let _ = execute!(out, LeaveAlternateScreen, Show);
    let _ = out.flush();
}
