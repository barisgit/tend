//! `tend usage`: what is big and what grew, from the last disk usage measurement or a new one.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use jiff::Timestamp;
use serde::Serialize;

use super::backup::{self, BUSY};
use super::output::{self, BAD, HEADING, Table, WARN, bytes, paint};
use super::status::until;
use crate::config::Config;
use crate::diagnostic::{Code, Diagnostic};
use crate::locations::Locations;
use crate::state::{StateDir, UsageRecord, UsageSample, UsageVolume};
use crate::usage::{self, Comparison, Grown, Outcome};
use crate::walk::Included;

/// Directories listed as big, and as grown.
const SHOWN: usize = 10;

/// Folders not entered that the text names; `--json` has all.
const NAMED: usize = 4;

/// The `--json` payload: short whatever the disk holds.
#[derive(Serialize)]
struct Data<'a> {
    /// The last measurement; `None` before the first.
    measured: Option<Measured<'a>>,
    /// The directories holding the most, each without the listed ones inside it.
    biggest: Vec<Included>,
    /// The earlier measurement `grown` compares with; `None` without one of the same roots.
    compared_with: Option<Timestamp>,
    /// What grew since then, each without the listed ones inside it.
    grown: Vec<Grown>,
    /// Whether a measurement runs right now.
    measuring: bool,
    /// Why the last attempt to measure failed; `None` while another one runs.
    failed: Option<Failed<'a>>,
}

#[derive(Serialize)]
struct Measured<'a> {
    at: Timestamp,
    duration_ms: u64,
    roots: &'a [PathBuf],
    /// Declared roots that are missing, not a directory or not readable.
    unavailable: &'a [PathBuf],
    bytes: u64,
    entries: u64,
    unreadable: u64,
    skipped: &'a [PathBuf],
    /// The home folder's volume.
    volume: Option<Volume>,
}

#[derive(Serialize)]
#[expect(clippy::struct_field_names, reason = "the JSON fields name their unit")]
struct Volume {
    used_bytes: u64,
    free_bytes: u64,
    /// In use but not measured; `None` when the measured files add up to more than is in use,
    /// as APFS clones can.
    unmeasured_bytes: Option<u64>,
}

#[derive(Serialize)]
struct Failed<'a> {
    cause: &'a str,
    in_a_row: u32,
    /// The daemon's next attempt.
    retry_at: Option<Timestamp>,
}

pub fn run(
    locations: &Locations,
    state: &StateDir,
    measure: bool,
    json: bool,
) -> anyhow::Result<ExitCode> {
    super::with_config(locations, "usage", json, |config| {
        show(config, locations, state, measure, json)
    })
}

fn show(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    measure: bool,
    json: bool,
) -> ExitCode {
    if config.usage_roots.is_empty() {
        let hint = "add to config.star, for example: usage(roots = [\"~\", \"/var/tmp\"])";
        let problem = Diagnostic::error(Code::UsageNotConfigured, "no usage(...) is declared");
        return report(config, locations, state, json, Some(problem.hint(hint)), 1);
    }
    if !measure {
        return report(config, locations, state, json, None, 0);
    }
    let (problem, code) = match measure_now(config, locations, state) {
        Ok(Outcome::Measured) => (None, 0),
        Ok(Outcome::Interrupted) => (
            Some(Diagnostic::error(Code::UsageFailed, "interrupted")),
            130,
        ),
        Ok(Outcome::Busy(what)) => {
            let reason = format!("another tend process is working on {what}");
            (Some(backup::busy(reason)), BUSY)
        }
        Err(e) => (
            Some(Diagnostic::error(Code::UsageFailed, format!("{e:#}"))),
            1,
        ),
    };
    report(config, locations, state, json, problem, code)
}

fn measure_now(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
) -> anyhow::Result<Outcome> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    let roots: Vec<String> = config
        .usage_roots
        .iter()
        .map(|root| locations.display(root))
        .collect();
    eprintln!("measuring {}; this can take minutes", roots.join(", "));
    usage::run(config, locations, state, &stop, &mut |_| {})
}

/// Prints the last measurement, or `problem` in its place, and returns the exit code. JSON
/// carries both.
fn report(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    json: bool,
    problem: Option<Diagnostic>,
    code: u8,
) -> ExitCode {
    let measuring = state.measuring();
    let mut record = usage::read(state, Timestamp::now());
    if measuring {
        // The one that runs is on record as failed until it ends.
        record.task.error = None;
    }
    let sample = usage::latest(&record.samples, &config.usage_roots).map(|(newest, _)| newest);
    let comparison = usage::compare(&record.samples, &config.usage_roots);
    if json {
        let diagnostics: Vec<Diagnostic> = problem.into_iter().collect();
        let data = data(&record, sample, comparison, measuring);
        output::print_json("usage", diagnostics.is_empty(), &diagnostics, data);
    } else if let Some(problem) = problem {
        eprintln!("{problem}");
    } else {
        print(&record, sample, comparison.as_ref(), locations, measuring);
    }
    ExitCode::from(code)
}

fn data<'a>(
    record: &'a UsageRecord,
    sample: Option<&'a UsageSample>,
    comparison: Option<Comparison>,
    measuring: bool,
) -> Data<'a> {
    Data {
        measured: sample.map(|s| Measured {
            at: s.at,
            duration_ms: s.duration_ms,
            roots: &s.roots,
            unavailable: &s.unavailable,
            bytes: s.bytes,
            entries: s.entries,
            unreadable: s.unreadable,
            skipped: &s.skipped,
            volume: s.volume.map(|v| Volume {
                used_bytes: v.used,
                free_bytes: v.free,
                unmeasured_bytes: unmeasured(v),
            }),
        }),
        biggest: sample.map_or_default(biggest),
        compared_with: comparison.as_ref().map(|c| c.since),
        grown: comparison.map_or_default(|c| c.grown.into_iter().take(SHOWN).collect()),
        measuring,
        failed: record.task.error.as_ref().map(|error| Failed {
            cause: &error.cause,
            in_a_row: record.task.retry.failures,
            retry_at: record.task.retry.not_before,
        }),
    }
}

fn biggest(sample: &UsageSample) -> Vec<Included> {
    let mut biggest = usage::biggest(sample);
    biggest.truncate(SHOWN);
    biggest
}

fn unmeasured(volume: UsageVolume) -> Option<u64> {
    volume.used.checked_sub(volume.measured)
}

fn print(
    record: &UsageRecord,
    sample: Option<&UsageSample>,
    comparison: Option<&Comparison>,
    locations: &Locations,
    measuring: bool,
) {
    let now = Timestamp::now();
    if measuring {
        println!("measuring now; this can take minutes");
    }
    if let Some(error) = &record.task.error {
        println!(
            "{} ({}x in a row): {}; the daemon tries again {}",
            paint(BAD, "the last measurement failed"),
            record.task.retry.failures,
            error.cause,
            until(record.task.retry.not_before, now)
        );
    }
    let Some(sample) = sample else {
        if measuring {
            return;
        }
        println!(
            "No measurement of these roots in the last 14 days. The daemon measures every 6 hours; now: tend usage --measure"
        );
        return;
    };
    print_sample(sample, locations, now);

    println!(
        "\n{}, each without its listed subfolders",
        paint(HEADING, "biggest")
    );
    let mut table = Table::new(vec!["SIZE", "PATH"], vec![0]);
    for folder in biggest(sample) {
        table.row(vec![bytes(folder.bytes), locations.display(&folder.path)]);
    }
    print!("{}", table.render());

    let Some(comparison) = comparison else {
        println!("\nGrowth shows from the second measurement of these roots.");
        return;
    };
    let since = format!(
        "since {} ({})",
        usage::day(comparison.since),
        output::age(comparison.since, now)
    );
    if comparison.grown.is_empty() {
        println!(
            "\nNothing grew by {} or more {since}.",
            bytes(usage::LISTED)
        );
        return;
    }
    println!("\n{} {since}", paint(HEADING, "grown"));
    let mut table = Table::new(vec!["GREW", "NOW", "PATH"], vec![0, 1]);
    for grown in comparison.grown.iter().take(SHOWN) {
        table.row(vec![
            paint(WARN, format!("+{}", bytes(grown.bytes))),
            bytes(grown.now_bytes),
            locations.display(&grown.path),
        ]);
    }
    print!("{}", table.render());
}

fn print_sample(sample: &UsageSample, locations: &Locations, now: Timestamp) {
    let roots: Vec<String> = sample.roots.iter().map(|r| locations.display(r)).collect();
    println!(
        "measured {}: {} in {}",
        output::age(sample.at, now),
        bytes(sample.bytes),
        roots.join(", ")
    );
    if let Some(volume) = sample.volume {
        let unmeasured = unmeasured(volume).map_or_else(String::new, |unmeasured| {
            format!(", {} of it not measured", bytes(unmeasured))
        });
        println!(
            "volume: {} free, {} used{unmeasured}",
            bytes(volume.free),
            bytes(volume.used)
        );
    }
    for root in &sample.unavailable {
        println!("{} is {}", locations.display(root), usage::UNAVAILABLE);
    }
    if !sample.skipped.is_empty() {
        let skipped: Vec<String> = sample
            .skipped
            .iter()
            .take(NAMED)
            .map(|path| locations.display(path))
            .collect();
        let more = match sample.skipped.len().saturating_sub(NAMED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        println!(
            "not entered, macOS guards them with a privacy prompt: {}{more}",
            skipped.join(", ")
        );
    }
    if sample.unreadable > 0 {
        println!("{} entries could not be read", sample.unreadable);
    }
}
