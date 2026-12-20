//! Number, byte, token and gauge formatting for the TUI. In spirit ported
//! from splashmenubar's `Fmt` (MetricsStore.swift) and splash-top.sh's
//! human-format helpers, with the same em-dash-for-missing convention.

/// Grouped integer from a JSON number; "—" when missing.
pub fn int(v: Option<f64>) -> String {
    match v {
        Some(v) => grouped(&format!("{:.0}", v.round())),
        None => "—".to_string(),
    }
}

/// Commas every three digits: "2854" → "2,854" (Rust's format strings
/// have no grouping specifier).
fn grouped(digits: &str) -> String {
    let (sign, body) = match digits.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", digits),
    };
    let chars: Vec<char> = body.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(n + n / 3 + 1);
    out.push_str(sign);
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && (n - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*c);
    }
    out
}

/// Fixed-decimal number; "—" when missing.
pub fn fixed(v: Option<f64>, digits: usize) -> String {
    match v {
        Some(v) => format!("{:.*}", digits, v),
        None => "—".to_string(),
    }
}

/// Bytes as GiB (the unit splashmenubar reports in); "—" when missing.
pub fn bytes(v: Option<f64>) -> String {
    match v {
        Some(v) => format!("{:.1} GiB", v / 1_073_741_824.0),
        None => "—".to_string(),
    }
}

/// Token counts, compact: 999, 1.5K, 2.50M. Units are picked against the
/// rounded value, so 999.5 reads "1.0K" (not "1000") and 999 999 reads
/// "1.00M" (not "1000.0K").
pub fn tokens(v: Option<f64>) -> String {
    let Some(v) = v else { return "—".to_string() };
    if v >= 999_950.0 {
        format!("{:.2}M", v / 1_000_000.0)
    } else if v >= 999.5 {
        let k = v / 1_000.0;
        if k.fract() == 0.0 {
            format!("{:.0}K", k)
        } else {
            format!("{:.1}K", k)
        }
    } else {
        format!("{:.0}", v)
    }
}

/// A context length in the binary units splash names it in: 4096 reads
/// "4K", 32768 "32K", 1048576 "1M"; other counts fall back to `tokens`.
pub fn context_k(n: i64) -> String {
    if n >= 1_048_576 && n % 1_048_576 == 0 {
        format!("{}M", n / 1_048_576)
    } else if n >= 1024 && n % 1024 == 0 {
        format!("{}K", n / 1024)
    } else {
        tokens(Some(n as f64))
    }
}

/// Milliseconds, human: "85.0 ms", "947 ms", "1.5 s", "2.0 m".
pub fn ms(v: Option<f64>) -> String {
    let Some(v) = v else { return "—".to_string() };
    if v < 100.0 {
        format!("{:.1} ms", v)
    } else if v < 1_000.0 {
        format!("{:.0} ms", v)
    } else if v < 60_000.0 {
        format!("{:.1} s", v / 1_000.0)
    } else {
        format!("{:.1} m", v / 60_000.0)
    }
}

/// Seconds with one decimal: "1.2s".
pub fn seconds(v: Option<f64>) -> String {
    match v {
        Some(v) => format!("{:.1}s", v),
        None => "—".to_string(),
    }
}

/// Wall-clock duration: "45s", "3m 20s", "20h 50m", "2d 7h".
pub fn duration(total_seconds: f64) -> String {
    let s = total_seconds.max(0.0) as u64;
    let d = s / 86_400;
    let h = (s % 86_400) / 3_600;
    let m = (s % 3_600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

/// A 0...1 fraction as a whole-percent string.
pub fn percent(fraction: Option<f64>) -> String {
    match fraction {
        Some(f) => format!("{:.0}%", f * 100.0),
        None => "—".to_string(),
    }
}

/// A 0...100 value as a string with optional decimals.
pub fn pct(v: Option<f64>, digits: usize) -> String {
    match v {
        Some(v) => format!("{:.*}%", digits, v),
        None => "—".to_string(),
    }
}

/// A filled/empty bar of `width` cells: "█████░░░░░". Clamped to 0...1;
/// None draws all empty.
pub fn bar(fraction: Option<f64>, width: usize) -> String {
    let f = fraction.unwrap_or(0.0).clamp(0.0, 1.0);
    let filled = (f * width as f64).round() as usize;
    let mut out = String::with_capacity(width * 3);
    for _ in 0..filled.min(width) {
        out.push('█');
    }
    for _ in 0..width.saturating_sub(filled) {
        out.push('░');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bytes() {
        assert_eq!(bytes(Some(1_073_741_824.0)), "1.0 GiB");
        assert_eq!(bytes(Some(29_108_306_944.0)), "27.1 GiB");
        assert_eq!(bytes(None), "—");
    }

    #[test]
    fn test_tokens() {
        assert_eq!(tokens(Some(999.0)), "999");
        assert_eq!(tokens(Some(999.4)), "999");
        assert_eq!(tokens(Some(999.5)), "1.0K");
        assert_eq!(tokens(Some(1_500.0)), "1.5K");
        assert_eq!(tokens(Some(2_000.0)), "2K");
        assert_eq!(tokens(Some(999_949.0)), "999.9K");
        assert_eq!(tokens(Some(999_950.0)), "1.00M");
        assert_eq!(tokens(Some(999_999.0)), "1.00M");
        assert_eq!(tokens(Some(2_500_000.0)), "2.50M");
        assert_eq!(tokens(None), "—");
    }

    #[test]
    fn test_duration() {
        assert_eq!(duration(45.0), "45s");
        assert_eq!(duration(200.0), "3m 20s");
        assert_eq!(duration(75_000.0), "20h 50m");
        assert_eq!(duration(200_000.0), "2d 7h");
    }

    #[test]
    fn test_ms() {
        assert_eq!(ms(Some(85.0)), "85.0 ms");
        assert_eq!(ms(Some(1_500.0)), "1.5 s");
        assert_eq!(ms(Some(120_000.0)), "2.0 m");
        assert_eq!(ms(None), "—");
    }

    #[test]
    fn test_bar() {
        assert_eq!(bar(Some(0.5), 10), "█████░░░░░");
        assert_eq!(bar(None, 4), "░░░░");
        assert_eq!(bar(Some(1.4), 3), "███");
        assert_eq!(bar(Some(-1.0), 3), "░░░");
        assert_eq!(bar(Some(0.5), 0), "");
    }

    #[test]
    fn test_percent() {
        assert_eq!(percent(Some(0.626)), "63%");
        assert_eq!(percent(None), "—");
        assert_eq!(pct(Some(61.53), 1), "61.5%");
        assert_eq!(pct(Some(61.53), 0), "62%");
    }

    #[test]
    fn test_context_k() {
        assert_eq!(context_k(4096), "4K");
        assert_eq!(context_k(32768), "32K");
        assert_eq!(context_k(1_048_576), "1M");
        assert_eq!(context_k(5000), "5K");
        assert_eq!(context_k(4608), "4.6K");
        assert_eq!(context_k(512), "512");
    }

    #[test]
    fn test_int_and_fixed() {
        assert_eq!(int(None), "—");
        assert_eq!(int(Some(2_854.0)), "2,854");
        assert_eq!(fixed(Some(1.0), 1), "1.0");
        assert_eq!(fixed(None, 1), "—");
    }
}
