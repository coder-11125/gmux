//! Terminal output: tagged lines, tables, colors, and prompts.

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::OnceLock;

fn color_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Red,
    Green,
    Yellow,
    Blue,
    Dim,
    Bold,
}

pub fn paint(color: Color, s: &str) -> String {
    if !color_enabled() {
        return s.to_string();
    }
    let code = match color {
        Color::Red => "31",
        Color::Green => "32",
        Color::Yellow => "33",
        Color::Blue => "34",
        Color::Dim => "2",
        Color::Bold => "1",
    };
    format!("\x1b[{code}m{s}\x1b[0m")
}

/// `  tag     message` — the line format used for progress output.
pub fn tag(tag: &str, msg: impl AsRef<str>) {
    println!("  {:<8} {}", paint(Color::Blue, tag), msg.as_ref());
}

pub fn ok(msg: impl AsRef<str>) {
    println!("  {:<8} {}", paint(Color::Green, "ok"), msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    eprintln!("  {:<8} {}", paint(Color::Yellow, "warn"), msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    eprintln!("  {:<8} {}", paint(Color::Red, "error"), msg.as_ref());
}

/// A table cell: plain text plus an optional color applied after padding.
pub struct Cell(pub String, pub Option<Color>);

impl Cell {
    pub fn plain(s: impl Into<String>) -> Self {
        Cell(s.into(), None)
    }
    pub fn colored(s: impl Into<String>, c: Color) -> Self {
        Cell(s.into(), Some(c))
    }
}

/// Render rows as an aligned table. Padding uses the uncolored width so ANSI
/// codes never break alignment.
pub fn table(header: &[&str], rows: &[Vec<Cell>]) -> String {
    let cols = header.len();
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(cols) {
            widths[i] = widths[i].max(c.0.chars().count());
        }
    }
    let mut out = String::new();
    let head: Vec<String> = header
        .iter()
        .enumerate()
        .map(|(i, h)| format!("{:<w$}", h, w = widths[i]))
        .collect();
    out.push_str(&paint(Color::Dim, head.join("  ").trim_end()));
    out.push('\n');
    for r in rows {
        let mut line = String::new();
        for (i, c) in r.iter().enumerate().take(cols) {
            let last = i + 1 == cols;
            let padded = if last {
                c.0.clone()
            } else {
                format!("{:<w$}", c.0, w = widths[i])
            };
            match c.1 {
                Some(col) => line.push_str(&paint(col, &padded)),
                None => line.push_str(&padded),
            }
            if !last {
                line.push_str("  ");
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

pub fn ago(t: DateTime<Utc>) -> String {
    ago_from(t, Utc::now())
}

pub fn ago_from(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - t).num_seconds().max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Ask a yes/no question. With `assume_yes` the answer is `true` without
/// asking. Without a terminal and without `assume_yes`, fail loudly instead of
/// silently choosing — destructive actions must never default non-interactively.
pub fn confirm(question: &str, default_yes: bool, assume_yes: bool) -> Result<bool> {
    if assume_yes {
        return Ok(true);
    }
    if !is_interactive() {
        bail!("'{question}' needs confirmation but no terminal is attached; pass --yes");
    }
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let answer = prompt(&format!(
        "  {} {question} {hint} ",
        paint(Color::Yellow, "prompt")
    ))?;
    Ok(parse_yes_no(&answer, default_yes))
}

pub fn parse_yes_no(answer: &str, default_yes: bool) -> bool {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => true,
        "n" | "no" => false,
        _ => default_yes,
    }
}

/// Read one line from stdin after printing `message`.
pub fn prompt(message: &str) -> Result<String> {
    print!("{message}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn yes_no() {
        assert!(parse_yes_no("Y", false));
        assert!(parse_yes_no("yes", false));
        assert!(!parse_yes_no("n", true));
        assert!(!parse_yes_no("", false));
        assert!(parse_yes_no("", true));
        assert!(parse_yes_no("what", true));
    }

    #[test]
    fn ago_buckets() {
        let now = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
        let f = |s: i64| ago_from(now - chrono::Duration::seconds(s), now);
        assert_eq!(f(5), "5s");
        assert_eq!(f(120), "2m");
        assert_eq!(f(7200), "2h");
        assert_eq!(f(172800), "2d");
        assert_eq!(f(-10), "0s");
    }

    #[test]
    fn table_aligns() {
        let t = table(
            &["A", "BB"],
            &[
                vec![Cell::plain("xxxx"), Cell::plain("1")],
                vec![Cell::plain("y"), Cell::plain("22")],
            ],
        );
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with("xxxx  1"));
        assert!(lines[2].starts_with("y     22"));
    }
}
