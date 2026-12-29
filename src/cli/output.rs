//! Human tables, sizes, ages and colours, and the `--json` envelope shared by every command.
//!
//! Colour only repeats what the words say. [`paint`] adds it only when stdout takes it: a
//! terminal without `NO_COLOR`, or `--color always`.

use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};

use anstyle::{AnsiColor, Style};
use jiff::Timestamp;
use serde::Serialize;

use crate::diagnostic::Diagnostic;

/// The `--json` contract: the same envelope for every command, payload under `data`.
#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'a str,
    ok: bool,
    diagnostics: &'a [Diagnostic],
    data: T,
}

/// Prints the envelope to stdout; nothing else goes to stdout in JSON mode.
pub fn print_json(command: &str, ok: bool, diagnostics: &[Diagnostic], data: impl Serialize) {
    let envelope = Envelope {
        tool: "tend",
        version: env!("CARGO_PKG_VERSION"),
        command,
        ok,
        diagnostics,
        data,
    };
    match serde_json::to_string_pretty(&envelope) {
        Ok(text) => println!("{text}"),
        Err(e) => eprintln!("error: cannot encode JSON output: {e}"),
    }
}

/// Done and healthy: ok, removed, passed.
pub const GOOD: Style = AnsiColor::Green.on_default();
/// Needs a look or acts next: overdue, would-delete, incomplete.
pub const WARN: Style = AnsiColor::Yellow.on_default();
/// Failing, damaged, blocked.
pub const BAD: Style = AnsiColor::Red.on_default();
/// Secondary: suggestions and hints.
pub const MUTED: Style = Style::new().dimmed();
pub const HEADING: Style = Style::new().bold();

static STDOUT_COLOR: AtomicBool = AtomicBool::new(false);
static STDERR_COLOR: AtomicBool = AtomicBool::new(false);

/// Decides colour for stdout, stderr and clap's help from `--color` and the environment.
pub fn set_color(choice: anstream::ColorChoice) {
    choice.write_global();
    let takes = |choice| choice != anstream::ColorChoice::Never;
    let stdout = anstream::AutoStream::choice(&std::io::stdout());
    let stderr = anstream::AutoStream::choice(&std::io::stderr());
    STDOUT_COLOR.store(takes(stdout), Ordering::Relaxed);
    STDERR_COLOR.store(takes(stderr), Ordering::Relaxed);
}

/// `text` in `style` for stdout; plain when stdout takes no colour.
pub fn paint(style: Style, text: impl Display) -> String {
    styled(STDOUT_COLOR.load(Ordering::Relaxed), style, text)
}

/// [`paint`] for text written to stderr, coloured by stderr's own setting.
pub fn paint_err(style: Style, text: impl Display) -> String {
    styled(STDERR_COLOR.load(Ordering::Relaxed), style, text)
}

fn styled(color: bool, style: Style, text: impl Display) -> String {
    if color {
        format!("{style}{text}{style:#}")
    } else {
        text.to_string()
    }
}

/// `error: <message>` on stderr.
pub fn error(message: impl Display) {
    let color = STDERR_COLOR.load(Ordering::Relaxed);
    eprintln!("{}: {message}", styled(color, BAD.bold(), "error"));
}

/// `text`, which may hold file names, with control characters escaped: a name must not start a row
/// or steer the terminal.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Terminal columns `text` takes, without escape codes.
fn width(text: &str) -> usize {
    anstream::adapter::strip_str(text)
        .to_string()
        .chars()
        .count()
}

/// Binary-prefixed size: `512 B`, `1.5 KiB`, `3.2 GiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n;
    let mut unit = 0;
    while value >= 1024 * 1024 && unit < UNITS.len() - 2 {
        value /= 1024;
        unit += 1;
    }
    if value < 1024 {
        return format!("{value} {}", UNITS[unit]);
    }
    // One decimal from integers: value is below 1024 * 1024 here.
    let tenths = value * 10 / 1024;
    format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit + 1])
}

/// `, kept 1 for removed roots`, or nothing when a forget kept none.
pub fn kept_for_roots(kept: usize) -> String {
    match kept {
        0 => String::new(),
        kept => format!(", kept {kept} for removed roots"),
    }
}

/// The line of a multi-line error that says what failed: Starlark's `error:` line after its
/// traceback, else the first.
pub fn headline(error: &str) -> &str {
    error
        .lines()
        .find(|l| l.starts_with("error:"))
        .or_else(|| error.lines().next())
        .unwrap_or_default()
}

/// Age of `at` relative to `now`: `40s ago`, `12m ago`, `5h ago`, `3d ago`.
pub fn age(at: Timestamp, now: Timestamp) -> String {
    let secs = now.as_second().saturating_sub(at.as_second()).max(0);
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// A left-aligned text table with a bold header; columns listed in `right` are right-aligned.
/// Cells may be painted.
pub struct Table {
    headers: Vec<&'static str>,
    right: Vec<usize>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(headers: Vec<&'static str>, right: Vec<usize>) -> Self {
        Self {
            headers,
            right,
            rows: Vec::new(),
        }
    }

    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }

    pub fn render(&self) -> String {
        let header: Vec<String> = self.headers.iter().map(|h| paint(HEADING, h)).collect();
        let widths: Vec<usize> = (0..self.headers.len())
            .map(|i| {
                std::iter::once(&header)
                    .chain(&self.rows)
                    .map(|r| r.get(i).map_or(0, |c| width(c)))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let mut out = String::new();
        for row in std::iter::once(&header).chain(&self.rows) {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, cell)| {
                    let pad = " ".repeat(widths[i] - width(cell));
                    if self.right.contains(&i) {
                        format!("{pad}{cell}")
                    } else {
                        format!("{cell}{pad}")
                    }
                })
                .collect();
            out.push_str(cells.join("  ").trim_end());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_binary_units_with_one_decimal() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024 + 200 * 1024 * 1024), "3.1 GiB");
    }

    #[test]
    fn painted_cells_align_by_their_text() {
        let mut table = Table::new(vec!["A", "B"], vec![]);
        table.row(vec![styled(true, BAD, "red"), "x".to_owned()]);
        table.row(vec!["plain".to_owned(), "y".to_owned()]);
        let plain = anstream::adapter::strip_str(&table.render()).to_string();
        assert_eq!(plain, "A      B\nred    x\nplain  y\n");
    }
}
