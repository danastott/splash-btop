//! Color themes: the built-in palettes, user themes loaded from
//! `~/.config/splash-btop/themes/*.json`, and btop `.theme` files
//! (imported from `~/.config/btop/themes` and btop's system theme
//! directories, or named directly by `--theme PATH`).
//!
//! A palette is a handful of roles the layout paints with; every loader
//! maps its source format onto them. The registry loads once, lazily;
//! callers get owned palettes (clones) to keep.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use ratatui::style::Color;
use serde::Deserialize;

use crate::procutil;

#[derive(Clone, Debug)]
pub struct Palette {
    pub name: Cow<'static, str>,
    /// Headline, selected tab, key hints.
    pub accent: Color,
    /// Healthy / connected / nominal.
    pub ok: Color,
    pub warn: Color,
    pub crit: Color,
    /// Secondary text and idle values.
    pub muted: Color,
    /// Section titles and ordinary values.
    pub label: Color,
    /// Pane outlines.
    pub border: Color,
    /// The gauge and chart gradient: low load, middle band, high load.
    pub gauge_low: Color,
    pub gauge_mid: Color,
    pub gauge_high: Color,
    /// The chart overlay markers.
    pub graph: Color,
    /// What the theme paints under the whole screen and as the default
    /// text color; None leaves the terminal's own colors (and any
    /// transparency) alone. Light themes need these to read on a dark
    /// terminal.
    pub bg: Option<Color>,
    pub fg: Option<Color>,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// A built-in palette from hex colors, in role order: accent, ok, warn,
/// crit, muted, label, border, gauge mid band, graph, then the optional
/// (background, foreground) the theme paints. The gauge ends are ok and crit.
#[allow(clippy::too_many_arguments)]
const fn pal(
    name: &'static str,
    accent: u32,
    ok: u32,
    warn: u32,
    crit: u32,
    muted: u32,
    label: u32,
    border: u32,
    mid: u32,
    graph: u32,
    paint: Option<(u32, u32)>,
) -> Palette {
    let (bg, fg) = match paint {
        Some((bg, fg)) => (Some(rgb(bg)), Some(rgb(fg))),
        None => (None, None),
    };
    Palette {
        name: Cow::Borrowed(name),
        accent: rgb(accent),
        ok: rgb(ok),
        warn: rgb(warn),
        crit: rgb(crit),
        muted: rgb(muted),
        label: rgb(label),
        border: rgb(border),
        gauge_low: rgb(ok),
        gauge_mid: rgb(mid),
        gauge_high: rgb(crit),
        graph: rgb(graph),
        bg,
        fg,
    }
}

/// The built-ins, in picker order. `default` is first — the fallback
/// for everything unknown.
pub static THEMES: &[Palette] = &[
    pal(
        "default", 0x7DCFFF, 0x9ECE6A, 0xE0AF68, 0xF7768E, 0x8A93B8, 0x7AA2F7, 0x8A93B8, 0xE0AF68,
        0x7DCFFF, None,
    ),
    pal(
        "dracula",
        0xBD93F9,
        0x50FA7B,
        0xF1FA8C,
        0xFF5555,
        0x6272A4,
        0x8BE9FD,
        0x6272A4,
        0xF1FA8C,
        0xFF79C6,
        Some((0x282A36, 0xF8F8F2)),
    ),
    pal(
        "light",
        0x0969DA,
        0x1A7F37,
        0x9A6700,
        0xCF222E,
        0x57606A,
        0x0550AE,
        0x57606A,
        0x9A6700,
        0x0969DA,
        Some((0xFFFFFF, 0x1F2328)),
    ),
    pal(
        "nord",
        0x88C0D0,
        0xA3BE8C,
        0xEBCB8B,
        0xBF616A,
        0x7B88A1,
        0x81A1C1,
        0x4C566A,
        0xD08770,
        0x8FBCBB,
        Some((0x2E3440, 0xD8DEE9)),
    ),
    pal(
        "gruvbox-dark",
        0x83A598,
        0xB8BB26,
        0xFABD2F,
        0xFB4934,
        0x928374,
        0x8EC07C,
        0x665C54,
        0xFE8019,
        0xD3869B,
        Some((0x282828, 0xEBDBB2)),
    ),
    pal(
        "gruvbox-light",
        0x076678,
        0x79740E,
        0xB57614,
        0x9D0006,
        0x7C6F64,
        0x427B58,
        0xBDAE93,
        0xAF3A03,
        0x8F3F71,
        Some((0xFBF1C7, 0x3C3836)),
    ),
    pal(
        "solarized-dark",
        0x268BD2,
        0x859900,
        0xB58900,
        0xDC322F,
        0x657B83,
        0x2AA198,
        0x586E75,
        0xCB4B16,
        0x6C71C4,
        Some((0x002B36, 0x839496)),
    ),
    pal(
        "solarized-light",
        0x268BD2,
        0x859900,
        0xB58900,
        0xDC322F,
        0x657B83,
        0x2AA198,
        0x93A1A1,
        0xCB4B16,
        0x6C71C4,
        Some((0xFDF6E3, 0x657B83)),
    ),
    pal(
        "tokyo-night",
        0x7AA2F7,
        0x9ECE6A,
        0xE0AF68,
        0xF7768E,
        0x565F89,
        0x7DCFFF,
        0x3B4261,
        0xFF9E64,
        0xBB9AF7,
        Some((0x1A1B26, 0xC0CAF5)),
    ),
    pal(
        "onedark",
        0x61AFEF,
        0x98C379,
        0xE5C07B,
        0xE06C75,
        0x7F848E,
        0x56B6C2,
        0x3E4451,
        0xD19A66,
        0xC678DD,
        Some((0x282C34, 0xABB2BF)),
    ),
    pal(
        "catppuccin-mocha",
        0x89B4FA,
        0xA6E3A1,
        0xF9E2AF,
        0xF38BA8,
        0x7F849C,
        0x94E2D5,
        0x45475A,
        0xFAB387,
        0xCBA6F7,
        Some((0x1E1E2E, 0xCDD6F4)),
    ),
    pal(
        "catppuccin-latte",
        0x1E66F5,
        0x40A02B,
        0xDF8E1D,
        0xD20F39,
        0x6C6F85,
        0x179299,
        0xBCC0CC,
        0xFE640B,
        0x8839EF,
        Some((0xEFF1F5, 0x4C4F69)),
    ),
    pal(
        "monokai",
        0x66D9EF,
        0xA6E22E,
        0xE6DB74,
        0xF92672,
        0x90908A,
        0xAE81FF,
        0x49483E,
        0xFD971F,
        0x78DCE8,
        Some((0x272822, 0xF8F8F2)),
    ),
    // The 16 ANSI colors only: it follows the terminal's own palette.
    Palette {
        name: Cow::Borrowed("tty"),
        accent: Color::Cyan,
        ok: Color::Green,
        warn: Color::Yellow,
        crit: Color::Red,
        muted: Color::DarkGray,
        label: Color::LightBlue,
        border: Color::DarkGray,
        gauge_low: Color::Green,
        gauge_mid: Color::Yellow,
        gauge_high: Color::Red,
        graph: Color::Magenta,
        bg: None,
        fg: None,
    },
];

// MARK: - Parsing

/// `#rrggbb`, `#rgb`, `#rr` (btop's gray), `r g b` decimals (btop), or a
/// terminal color name / 0-255 index.
pub fn parse_color(s: &str) -> Result<Color, String> {
    let s = s.trim();
    let bad = || format!("bad color '{s}'");
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| bad());
        return match hex.len() {
            6 => Ok(Color::Rgb(byte(0)?, byte(2)?, byte(4)?)),
            3 => {
                let nib = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).map_err(|_| bad());
                Ok(Color::Rgb(nib(0)? * 17, nib(1)? * 17, nib(2)? * 17))
            }
            2 => {
                let g = byte(0)?;
                Ok(Color::Rgb(g, g, g))
            }
            _ => Err(bad()),
        };
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 3 {
        let n = |p: &str| p.parse::<u8>().map_err(|_| bad());
        return Ok(Color::Rgb(n(parts[0])?, n(parts[1])?, n(parts[2])?));
    }
    Color::from_str(s).map_err(|_| bad())
}

/// Halfway (or `t` of the way) from `a` to `b`; non-RGB colors cannot
/// blend and stay `a`.
fn mix(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
            Color::Rgb(l(r1, r2), l(g1, g2), l(b1, b2))
        }
        _ => a,
    }
}

/// Names compare case-insensitively with `_` and spaces as `-`, so
/// btop's `gruvbox_dark` and ours `gruvbox-dark` are the same theme.
fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace(['_', ' '], "-")
}

/// The user theme format: the six core roles are required, the rest
/// derive from them when absent (`border` ← muted, gauge ends ← ok and
/// crit, gauge mid ← warn, `graph` ← accent; `bg` and `fg` stay unset,
/// leaving the terminal's colors).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    name: Option<String>,
    accent: String,
    ok: String,
    warn: String,
    crit: String,
    muted: String,
    label: String,
    border: Option<String>,
    gauge_low: Option<String>,
    gauge_mid: Option<String>,
    gauge_high: Option<String>,
    graph: Option<String>,
    bg: Option<String>,
    fg: Option<String>,
}

fn field(role: &str, v: &str) -> Result<Color, String> {
    parse_color(v).map_err(|e| format!("{role}: {e}"))
}

fn opt_field(role: &str, v: &Option<String>) -> Result<Option<Color>, String> {
    v.as_deref().map(|s| field(role, s)).transpose()
}

/// Parses a JSON theme; `fallback_name` (the file stem) names it when
/// the file has no `name`.
fn parse_json(text: &str, fallback_name: &str) -> Result<Palette, String> {
    let f: ThemeFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let accent = field("accent", &f.accent)?;
    let ok = field("ok", &f.ok)?;
    let warn = field("warn", &f.warn)?;
    let crit = field("crit", &f.crit)?;
    let muted = field("muted", &f.muted)?;
    let label = field("label", &f.label)?;
    Ok(Palette {
        name: Cow::Owned(normalize(f.name.as_deref().unwrap_or(fallback_name))),
        accent,
        ok,
        warn,
        crit,
        muted,
        label,
        border: opt_field("border", &f.border)?.unwrap_or(muted),
        gauge_low: opt_field("gauge_low", &f.gauge_low)?.unwrap_or(ok),
        gauge_mid: opt_field("gauge_mid", &f.gauge_mid)?.unwrap_or(warn),
        gauge_high: opt_field("gauge_high", &f.gauge_high)?.unwrap_or(crit),
        graph: opt_field("graph", &f.graph)?.unwrap_or(accent),
        bg: opt_field("bg", &f.bg)?,
        fg: opt_field("fg", &f.fg)?,
    })
}

/// Imports a btop `.theme` file (`theme[key]="value"` lines). btop's
/// gradients and per-box colors are far richer than ours, so each role
/// takes the first btop key that is set:
///
/// | role | btop keys |
/// |---|---|
/// | gauge low / high | `cpu_start`, `used_start`, `free_start` / `cpu_end`, `used_end` |
/// | gauge mid | `cpu_mid`, `used_mid`, else the midpoint of low and high |
/// | ok / warn / crit | gauge low / mid / high |
/// | accent | `cpu_box`, `hi_fg`, `proc_misc`, `title` |
/// | label | `title`, `main_fg` |
/// | muted | halfway between `inactive_fg` and `main_fg` (btop's inactive is too dim for text) |
/// | border | `div_line`, else muted |
/// | graph | `proc_misc`, `download_mid`, else accent |
/// | bg / fg | `main_bg` / `main_fg` (an empty `main_bg` keeps the terminal's) |
///
/// Roles the file leaves out keep the `default` theme's color.
fn parse_btop(text: &str, name: &str) -> Result<Palette, String> {
    let mut keys: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("theme[") else {
            continue;
        };
        let Some((key, rest)) = rest.split_once(']') else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(q) => q.split('"').next().unwrap_or(""),
            None => value,
        };
        keys.insert(key.trim(), value.trim());
    }
    if keys.is_empty() {
        return Err("no theme[...] entries".to_string());
    }
    let pick = |names: &[&str]| -> Result<Option<Color>, String> {
        for name in names {
            match keys.get(name) {
                Some(v) if !v.is_empty() => {
                    return parse_color(v)
                        .map(Some)
                        .map_err(|e| format!("theme[{name}]: {e}"));
                }
                _ => {}
            }
        }
        Ok(None)
    };
    let d = &THEMES[0];
    let low = pick(&["cpu_start", "used_start", "free_start"])?.unwrap_or(d.gauge_low);
    let high = pick(&["cpu_end", "used_end"])?.unwrap_or(d.gauge_high);
    let mid = pick(&["cpu_mid", "used_mid"])?.unwrap_or_else(|| mix(low, high, 0.5));
    let fg = pick(&["main_fg"])?;
    let dim = pick(&["inactive_fg"])?;
    let muted = match (dim, fg) {
        (Some(a), Some(b)) => mix(a, b, 0.5),
        (Some(c), None) | (None, Some(c)) => c,
        (None, None) => d.muted,
    };
    let title = pick(&["title"])?;
    let accent = pick(&["cpu_box", "hi_fg", "proc_misc"])?
        .or(title)
        .unwrap_or(d.accent);
    Ok(Palette {
        name: Cow::Owned(normalize(name)),
        accent,
        ok: low,
        warn: mid,
        crit: high,
        muted,
        label: title.or(fg).unwrap_or(d.label),
        border: pick(&["div_line"])?.unwrap_or(muted),
        gauge_low: low,
        gauge_mid: mid,
        gauge_high: high,
        graph: pick(&["proc_misc", "download_mid"])?.unwrap_or(accent),
        bg: pick(&["main_bg"])?,
        fg,
    })
}

/// Loads one `.json` user theme or `.theme` btop theme from disk.
fn load_file(path: &Path) -> Result<Palette, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("custom");
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("json") => parse_json(&text, stem),
        Some("theme") => parse_btop(&text, stem),
        _ => Err("not a .json or .theme file".to_string()),
    }
}

// MARK: - Registry

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Builtin,
    /// A `.json` theme from splash-btop's own themes directory.
    User(PathBuf),
    /// A btop `.theme` file.
    Btop(PathBuf),
}

impl Source {
    /// The short origin label the picker shows.
    pub fn tag(&self) -> &'static str {
        match self {
            Source::Builtin => "built-in",
            Source::User(_) => "user",
            Source::Btop(_) => "btop",
        }
    }
}

#[derive(Clone)]
pub struct Entry {
    pub palette: Palette,
    pub source: Source,
}

/// Where themes are looked for besides the built-ins.
pub struct Dirs {
    /// splash-btop's own themes; same-named ones replace a built-in.
    pub user: Option<PathBuf>,
    /// btop theme directories; they only add names not already taken.
    pub btop: Vec<PathBuf>,
}

impl Dirs {
    pub fn system() -> Dirs {
        let home = procutil::home();
        Dirs {
            user: home.as_ref().map(|h| h.join(".config/splash-btop/themes")),
            btop: home
                .map(|h| h.join(".config/btop/themes"))
                .into_iter()
                .chain(
                    [
                        "/opt/homebrew/share/btop/themes",
                        "/usr/local/share/btop/themes",
                        "/usr/share/btop/themes",
                    ]
                    .map(PathBuf::from),
                )
                .collect(),
        }
    }
}

/// The built-ins in cycle order, then user themes, then btop's.
pub struct Registry {
    entries: Vec<Entry>,
    /// Theme files that failed to load, one line each.
    pub warnings: Vec<String>,
}

/// The `.json` and `.theme` files in `dir`, sorted by name; a missing
/// directory has none.
fn theme_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "json" | "theme"))
        })
        .collect();
    files.sort();
    files
}

impl Registry {
    pub fn load(dirs: &Dirs) -> Registry {
        let mut r = Registry {
            entries: THEMES
                .iter()
                .map(|p| Entry {
                    palette: p.clone(),
                    source: Source::Builtin,
                })
                .collect(),
            warnings: Vec::new(),
        };
        if let Some(dir) = &dirs.user {
            r.add_dir(dir, true);
        }
        for dir in &dirs.btop {
            r.add_dir(dir, false);
        }
        r
    }

    /// `user` dirs replace same-named entries and tag them `User`; the
    /// rest only add new names and tag them `Btop`.
    fn add_dir(&mut self, dir: &Path, user: bool) {
        for path in theme_files(dir) {
            match load_file(&path) {
                Ok(palette) => {
                    let taken = self
                        .entries
                        .iter()
                        .position(|e| e.palette.name == palette.name);
                    let entry = Entry {
                        palette,
                        source: if user {
                            Source::User(path)
                        } else {
                            Source::Btop(path)
                        },
                    };
                    match taken {
                        Some(i) if user => self.entries[i] = entry,
                        Some(_) => {}
                        None => self.entries.push(entry),
                    }
                }
                Err(e) => self.warnings.push(format!("{}: {e}", path.display())),
            }
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn find(&self, name: &str) -> Option<&Palette> {
        let name = normalize(name);
        self.entries
            .iter()
            .find(|e| e.palette.name == name)
            .map(|e| &e.palette)
    }
}

static REGISTRY: LazyLock<Registry> = LazyLock::new(|| Registry::load(&Dirs::system()));

/// Every theme in cycle order: built-ins, user themes, btop themes.
pub fn all() -> &'static [Entry] {
    REGISTRY.entries()
}

/// The theme named `name` (case and `_`/`-` insensitive), if any.
pub fn find(name: &str) -> Option<Palette> {
    REGISTRY.find(name).cloned()
}

/// A `--theme` argument: a theme name, or the path of a `.json` /
/// `.theme` file.
pub fn resolve(spec: &str) -> Result<Palette, String> {
    if let Some(p) = find(spec) {
        return Ok(p);
    }
    let path = Path::new(spec);
    if path.is_file() {
        return load_file(path).map_err(|e| format!("theme file {spec}: {e}"));
    }
    Err(format!("unknown theme '{spec}' (see --theme list)"))
}

/// `--theme list`: one theme per line with its origin.
pub fn listing() -> String {
    let r = &*REGISTRY;
    let width = r
        .entries()
        .iter()
        .map(|e| e.palette.name.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for e in r.entries() {
        let origin = match &e.source {
            Source::Builtin => "built-in".to_string(),
            Source::User(p) | Source::Btop(p) => p.display().to_string(),
        };
        out.push_str(&format!("{:<width$}  {origin}\n", e.palette.name));
    }
    out
}

/// Theme files that failed to load, for `--theme list` to report.
pub fn warnings() -> &'static [String] {
    &REGISTRY.warnings
}

// MARK: - Picker

/// The state of the `t` theme picker: a filtered list with one theme
/// highlighted. The app previews the highlighted theme live and keeps
/// `original` so a cancel can restore it.
pub struct Picker {
    entries: Vec<Entry>,
    original: Palette,
    filter: String,
    filtering: bool,
    /// Index into [Picker::matches].
    selected: usize,
}

impl Picker {
    /// Opens on `current` when it is in the list, else on the first theme.
    pub fn new(entries: Vec<Entry>, current: &Palette) -> Picker {
        let selected = entries
            .iter()
            .position(|e| e.palette.name == current.name)
            .unwrap_or(0);
        Picker {
            entries,
            original: current.clone(),
            filter: String::new(),
            filtering: false,
            selected,
        }
    }

    /// The themes whose name contains the filter (case and `_`/`-`
    /// insensitive), in list order.
    pub fn matches(&self) -> Vec<&Entry> {
        let needle = normalize(&self.filter);
        self.entries
            .iter()
            .filter(|e| e.palette.name.contains(&needle))
            .collect()
    }

    /// The highlighted row's index within [Picker::matches].
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// The highlighted theme; None when the filter matches nothing.
    pub fn highlighted(&self) -> Option<&Palette> {
        self.matches().get(self.selected).map(|e| &e.palette)
    }

    /// The theme that was active when the picker opened.
    pub fn original(&self) -> &Palette {
        &self.original
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn is_filtering(&self) -> bool {
        self.filtering
    }

    /// Moves the highlight, clamped to the ends of the visible list.
    pub fn move_by(&mut self, delta: isize) {
        let last = self.matches().len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    pub fn first(&mut self) {
        self.selected = 0;
    }

    pub fn last(&mut self) {
        self.selected = self.matches().len().saturating_sub(1);
    }

    pub fn start_filter(&mut self) {
        self.filtering = true;
    }

    /// Leaves filter mode and drops the filter, keeping the highlighted
    /// theme highlighted.
    pub fn cancel_filter(&mut self) {
        self.edit_filter(|f| f.clear());
        self.filtering = false;
    }

    pub fn push_filter(&mut self, c: char) {
        self.edit_filter(|f| f.push(c));
    }

    pub fn pop_filter(&mut self) {
        self.edit_filter(|f| {
            f.pop();
        });
    }

    /// Applies a filter edit; the highlight stays on the same theme when
    /// it still matches, else goes to the first match.
    fn edit_filter(&mut self, edit: impl FnOnce(&mut String)) {
        let keep = self.highlighted().map(|p| p.name.to_string());
        edit(&mut self.filter);
        let at = keep.and_then(|k| self.matches().iter().position(|e| e.palette.name == k));
        self.selected = at.unwrap_or(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
    }

    const SIX_ROLES: &str = r##"{
        "accent": "#112233", "ok": "#00ff00", "warn": "#ffff00",
        "crit": "#ff0000", "muted": "#888", "label": "#0000ff"
    }"##;

    #[test]
    fn test_parse_color_forms() {
        assert_eq!(parse_color("#1e90ff"), Ok(Color::Rgb(0x1E, 0x90, 0xFF)));
        assert_eq!(parse_color("#f80"), Ok(Color::Rgb(0xFF, 0x88, 0x00)));
        // btop: "#rr" is a gray, "r g b" is decimal.
        assert_eq!(parse_color("#c0"), Ok(Color::Rgb(0xC0, 0xC0, 0xC0)));
        assert_eq!(parse_color("10 20 30"), Ok(Color::Rgb(10, 20, 30)));
        assert_eq!(parse_color("lightred"), Ok(Color::LightRed));
        assert_eq!(parse_color("208"), Ok(Color::Indexed(208)));
        for bad in ["", "#12", "#12345", "#gg0000", "10 20 300", "nope"] {
            if bad == "#12" {
                continue; // a valid gray
            }
            assert!(parse_color(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn test_json_derives_optional_roles() {
        let p = parse_json(SIX_ROLES, "mine").unwrap();
        assert_eq!(p.name, "mine");
        assert_eq!(p.border, p.muted);
        assert_eq!(p.gauge_low, p.ok);
        assert_eq!(p.gauge_mid, p.warn);
        assert_eq!(p.gauge_high, p.crit);
        assert_eq!(p.graph, p.accent);
        assert_eq!((p.bg, p.fg), (None, None));
    }

    #[test]
    fn test_json_explicit_roles_and_errors() {
        let text = r##"{"name": "Teal_Night", "accent": "cyan", "ok": "#0f0", "warn": "#ff0",
            "crit": "#f00", "muted": "#888", "label": "#00f",
            "border": "#101010", "gauge_mid": "#ff8800", "graph": "#abcdef",
            "bg": "#fdf6e3", "fg": "#657b83"}"##;
        let p = parse_json(text, "file").unwrap();
        assert_eq!(p.name, "teal-night");
        assert_eq!(p.accent, Color::Cyan);
        assert_eq!(p.border, Color::Rgb(0x10, 0x10, 0x10));
        assert_eq!(p.gauge_mid, Color::Rgb(0xFF, 0x88, 0x00));
        assert_eq!(p.graph, Color::Rgb(0xAB, 0xCD, 0xEF));
        assert_eq!(p.bg, Some(Color::Rgb(0xFD, 0xF6, 0xE3)));
        assert_eq!(p.fg, Some(Color::Rgb(0x65, 0x7B, 0x83)));

        // A typo'd role is an error, not a silently ignored key.
        let typo = SIX_ROLES.replace("\"label\"", "\"labell\"");
        assert!(parse_json(&typo, "x").is_err());
        // A bad color names its role.
        let bad = SIX_ROLES.replace("#112233", "#12345z");
        let err = parse_json(&bad, "x").unwrap_err();
        assert!(err.starts_with("accent:"), "{err}");
    }

    const BTOP: &str = r##"
# a btop theme
theme[main_bg]="#101010"
theme[main_fg]="#F0F0F0"
theme[title]="#E0E0E0"
theme[inactive_fg]="#10"
theme[div_line]="#303030"
theme[cpu_box]="#5E81AC"
theme[proc_misc]="#B48EAD"
theme[cpu_start]="#A3BE8C"
theme[cpu_mid]=""
theme[cpu_end]="#BF616A"
theme[used_mid]="#EBCB8B"
"##;

    #[test]
    fn test_btop_import_maps_roles() {
        let p = parse_btop(BTOP, "x").unwrap();
        assert_eq!(p.gauge_low, Color::Rgb(0xA3, 0xBE, 0x8C));
        assert_eq!(p.gauge_high, Color::Rgb(0xBF, 0x61, 0x6A));
        // cpu_mid is empty, so used_mid supplies the middle band.
        assert_eq!(p.gauge_mid, Color::Rgb(0xEB, 0xCB, 0x8B));
        assert_eq!(
            (p.ok, p.warn, p.crit),
            (p.gauge_low, p.gauge_mid, p.gauge_high)
        );
        assert_eq!(p.accent, Color::Rgb(0x5E, 0x81, 0xAC));
        assert_eq!(p.label, Color::Rgb(0xE0, 0xE0, 0xE0));
        // Halfway between inactive (#10) and main_fg (#F0F0F0).
        assert_eq!(p.muted, Color::Rgb(0x80, 0x80, 0x80));
        assert_eq!(p.border, Color::Rgb(0x30, 0x30, 0x30));
        assert_eq!(p.graph, Color::Rgb(0xB4, 0x8E, 0xAD));
        assert_eq!(p.bg, Some(Color::Rgb(0x10, 0x10, 0x10)));
        assert_eq!(p.fg, Some(Color::Rgb(0xF0, 0xF0, 0xF0)));
    }

    #[test]
    fn test_btop_import_midpoint_and_defaults() {
        let p = parse_btop(
            "theme[cpu_start]=\"#000000\"\ntheme[cpu_end]=\"#fefefe\"",
            "x",
        )
        .unwrap();
        assert_eq!(p.gauge_mid, Color::Rgb(0x7F, 0x7F, 0x7F));
        // Roles the file never mentions keep the default theme's colors.
        assert_eq!(p.label, THEMES[0].label);
        assert_eq!(p.muted, THEMES[0].muted);
        // No main_bg/main_fg: the terminal's own colors stay.
        assert_eq!((p.bg, p.fg), (None, None));
        assert!(parse_btop("nothing here", "x").is_err());
        let err = parse_btop("theme[cpu_start]=\"#zzz\"", "x").unwrap_err();
        assert!(err.contains("cpu_start"), "{err}");
    }

    #[test]
    fn test_registry_sources_and_precedence() {
        let user = tempfile::tempdir().unwrap();
        let btop = tempfile::tempdir().unwrap();
        write(user.path(), "mine.json", SIX_ROLES);
        // Replaces the built-in dracula in place.
        write(user.path(), "dracula.json", SIX_ROLES);
        write(user.path(), "broken.json", "{ nope");
        write(user.path(), "notes.txt", "ignored");
        write(btop.path(), "Gruvbox_Dark.theme", BTOP); // built-in name: skipped
        write(btop.path(), "Night_Owl.theme", BTOP);
        let r = Registry::load(&Dirs {
            user: Some(user.path().to_path_buf()),
            btop: vec![btop.path().to_path_buf(), PathBuf::from("/nonexistent")],
        });

        let names: Vec<&str> = r
            .entries()
            .iter()
            .map(|e| e.palette.name.as_ref())
            .collect();
        assert_eq!(
            &names[..THEMES.len()],
            THEMES.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>()
        );
        assert_eq!(&names[THEMES.len()..], ["mine", "night-owl"]);
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("broken.json"), "{:?}", r.warnings);

        let dracula = r.find("dracula").unwrap();
        assert_eq!(dracula.accent, Color::Rgb(0x11, 0x22, 0x33));
        assert!(matches!(
            r.entries()
                .iter()
                .find(|e| e.palette.name == "dracula")
                .unwrap()
                .source,
            Source::User(_)
        ));
        assert!(matches!(
            r.entries()
                .iter()
                .find(|e| e.palette.name == "night-owl")
                .unwrap()
                .source,
            Source::Btop(_)
        ));
        // The btop file did not displace the built-in.
        assert!(matches!(
            r.entries()
                .iter()
                .find(|e| e.palette.name == "gruvbox-dark")
                .unwrap()
                .source,
            Source::Builtin
        ));
        // Lookup ignores case and `_` vs `-`.
        assert_eq!(r.find("NIGHT_owl").unwrap().name, "night-owl");
        assert!(r.find("missing").is_none());
    }

    fn picker() -> Picker {
        let r = Registry::load(&Dirs {
            user: None,
            btop: vec![],
        });
        Picker::new(r.entries().to_vec(), &THEMES[0])
    }

    #[test]
    fn test_picker_opens_on_current_and_clamps() {
        let r = Registry::load(&Dirs {
            user: None,
            btop: vec![],
        });
        let nord = r.find("nord").unwrap().clone();
        let mut p = Picker::new(r.entries().to_vec(), &nord);
        assert_eq!(p.highlighted().unwrap().name, "nord");
        assert_eq!(p.original().name, "nord");

        p.move_by(-100);
        assert_eq!(p.highlighted().unwrap().name, "default");
        p.move_by(2);
        assert_eq!(p.highlighted().unwrap().name, "light");
        p.last();
        assert_eq!(p.highlighted().unwrap().name, "tty");
        p.move_by(5);
        assert_eq!(p.highlighted().unwrap().name, "tty");
        p.first();
        assert_eq!(p.highlighted().unwrap().name, "default");
    }

    #[test]
    fn test_picker_filter_keeps_highlight_when_it_still_matches() {
        let mut p = picker();
        p.start_filter();
        for c in "Gruvbox_".chars() {
            p.push_filter(c);
        }
        let names: Vec<String> = p
            .matches()
            .iter()
            .map(|e| e.palette.name.to_string())
            .collect();
        assert_eq!(names, ["gruvbox-dark", "gruvbox-light"]);
        assert_eq!(p.highlighted().unwrap().name, "gruvbox-dark");

        p.move_by(1);
        p.push_filter('l');
        // gruvbox-light still matches "gruv-l", so the highlight stays.
        assert_eq!(p.highlighted().unwrap().name, "gruvbox-light");

        // Backspacing widens the list; the highlight stays on the theme.
        p.pop_filter();
        p.pop_filter();
        assert_eq!(p.highlighted().unwrap().name, "gruvbox-light");
        assert_eq!(p.selected(), 1);

        p.cancel_filter();
        assert!(!p.is_filtering() && p.filter().is_empty());
        assert_eq!(p.highlighted().unwrap().name, "gruvbox-light");
        assert_eq!(p.matches().len(), THEMES.len());
    }

    #[test]
    fn test_picker_filter_with_no_match() {
        let mut p = picker();
        for c in "zzz".chars() {
            p.push_filter(c);
        }
        assert!(p.matches().is_empty());
        assert!(p.highlighted().is_none());
        p.move_by(3); // must not panic or go out of range
        p.last();
        assert_eq!(p.selected(), 0);
        p.cancel_filter();
        assert_eq!(p.highlighted().unwrap().name, "default");
    }

    #[test]
    fn test_resolve_accepts_a_theme_file_path() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "Side_Load.theme", BTOP);
        let path = dir.path().join("Side_Load.theme");
        let p = resolve(path.to_str().unwrap()).unwrap();
        assert_eq!(p.name, "side-load");
        assert_eq!(p.gauge_low, Color::Rgb(0xA3, 0xBE, 0x8C));
        let err = resolve("definitely-not-a-theme").unwrap_err();
        assert!(err.contains("--theme list"), "{err}");
    }

    /// Every built-in must be usable: unique normalized names, and the
    /// status colors tell healthy from failing apart.
    #[test]
    fn test_builtins_are_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for t in THEMES {
            assert_eq!(t.name, normalize(&t.name), "{} is not normalized", t.name);
            assert!(
                seen.insert(t.name.to_string()),
                "duplicate theme {}",
                t.name
            );
            assert!(
                t.ok != t.warn && t.warn != t.crit && t.ok != t.crit,
                "{}",
                t.name
            );
            assert!(t.gauge_low != t.gauge_high, "{}", t.name);
            assert!(t.muted != t.label && t.muted != t.accent, "{}", t.name);
            // A painted theme sets both ends, and text is not invisible.
            assert_eq!(t.bg.is_some(), t.fg.is_some(), "{}", t.name);
            if t.bg.is_some() {
                assert!(t.bg != t.fg && t.bg != Some(t.muted), "{}", t.name);
            }
        }
        assert_eq!(THEMES[0].name, "default");
    }
}
