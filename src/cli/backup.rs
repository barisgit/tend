//! `tend backup` and `tend init`.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context as _, bail};
use serde::Serialize;

use super::output::{self, BAD, GOOD, WARN, paint};
use crate::backup::{self, Activity, Control, PairResult};
use crate::config::{BackupSet, Config, Destination};
use crate::diagnostic::{Code, Diagnostic};
use crate::locations::Locations;
use crate::loss::Comparison;
use crate::restic::{Outcome, Repository, Restic, TaskResult};
use crate::state::{Attempt, LockError, Shrunk, StateDir};

/// Exit code when a destination was skipped because another tend process held it.
pub const BUSY: u8 = 75;

/// The `--json` diagnostic beside [`BUSY`].
pub fn busy(reason: impl Into<String>) -> Diagnostic {
    Diagnostic::error(Code::Busy, reason).hint("try again when it is done")
}
/// Problems printed per incomplete attempt; the rest are counted.
const PROBLEMS_SHOWN: usize = 5;

#[derive(Serialize)]
struct Initialised<'a> {
    destination: &'a str,
    repository: &'a std::path::Path,
    /// False when the repository already existed.
    created: bool,
}

pub fn init(
    config: &Config,
    locations: &Locations,
    name: &str,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let destination = config
        .destination(name)
        .with_context(|| format!("no destination named {name}"))?;
    let Repository::Local(path) = Repository::parse(&destination.repo, locations) else {
        bail!(
            "tend init supports local-path repositories only; for {} run `restic init -r {}` yourself",
            destination.name,
            destination.repo
        );
    };
    let created = !path.join("config").exists();
    if created {
        Restic::new(destination, locations).init()?;
    }
    if json {
        let data = Initialised {
            destination: name,
            repository: &path,
            created,
        };
        output::print_json("init", true, &[], data);
    } else if created {
        println!("{name}: {} {}", paint(GOOD, "initialised"), path.display());
    } else {
        println!("{name}: already initialised at {}", path.display());
    }
    Ok(ExitCode::SUCCESS)
}

/// `tend backup --json`: what each (set, destination) did, and what was skipped.
#[derive(Serialize, Default)]
struct Report<'a> {
    results: Vec<PairReport<'a>>,
    skipped: Vec<Skipped<'a>>,
    /// One `busy` diagnostic per pair skipped because another tend process held it.
    #[serde(skip)]
    busy: Vec<Diagnostic>,
}

#[derive(Serialize)]
struct PairReport<'a> {
    set: &'a str,
    destination: &'a str,
    walk: WalkSummary,
    attempt: Attempt,
    /// What a rule change took out of the backup, if anything.
    lost: Option<Shrunk>,
    /// Why the comparison with the last backup was left to the next one.
    #[serde(skip_serializing_if = "Option::is_none")]
    comparison_postponed: Option<String>,
    /// `None` when forget did not run because the backup was not complete.
    forget: Option<ForgetReport>,
}

#[derive(Serialize)]
struct WalkSummary {
    entries: u64,
    seconds: f64,
    repositories: usize,
    excluded_count: usize,
    excluded_bytes: u64,
    errors: Vec<String>,
}

#[derive(Serialize)]
struct ForgetReport {
    /// `done`, `failed`, `interrupted`, or `paused` while the destination is damaged.
    result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<usize>,
    /// Snapshots kept beyond the policy: the last to hold a root no longer backed up.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_for_removed_roots: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
}

#[derive(Serialize)]
struct Skipped<'a> {
    set: &'a str,
    destination: &'a str,
    reason: String,
}

impl<'a> Report<'a> {
    /// Records a skipped pair and says so on stderr.
    fn skip(&mut self, set: &'a str, destination: &'a str, reason: String) {
        eprintln!("{set} -> {destination}: skipped, {reason}");
        self.skipped.push(Skipped {
            set,
            destination,
            reason,
        });
    }

    /// [`Self::skip`] for a destination another tend process holds.
    fn skip_busy(&mut self, set: &'a str, destination: &'a str, error: &LockError) {
        let reason = error.to_string();
        self.busy
            .push(busy(format!("{set} -> {destination}: {reason}")));
        self.skip(set, destination, reason);
    }
}

impl<'a> PairReport<'a> {
    fn new(set: &'a str, destination: &'a str, result: PairResult) -> Self {
        let walk = &result.walk;
        let forget = match result.forget {
            Some(TaskResult::Done {
                removed,
                kept_for_roots,
            }) => Some(ForgetReport {
                result: "done",
                removed: Some(removed),
                kept_for_removed_roots: Some(kept_for_roots),
                cause: None,
            }),
            Some(TaskResult::Failed { cause, .. }) => Some(ForgetReport {
                result: "failed",
                removed: None,
                kept_for_removed_roots: None,
                cause: Some(cause),
            }),
            Some(TaskResult::Interrupted) => Some(ForgetReport {
                result: "interrupted",
                removed: None,
                kept_for_removed_roots: None,
                cause: None,
            }),
            None if result.attempt.outcome == Outcome::Complete => Some(ForgetReport {
                result: "paused",
                removed: None,
                kept_for_removed_roots: None,
                cause: None,
            }),
            None => None,
        };
        let (lost, comparison_postponed) = match result.comparison {
            Some(Comparison::Answered(lost)) => (lost, None),
            Some(Comparison::Postponed(halt)) => (None, Some(halt.to_string())),
            None => (None, None),
        };
        Self {
            set,
            destination,
            walk: WalkSummary {
                entries: walk.entries,
                seconds: walk.duration.as_secs_f64(),
                repositories: walk.repositories,
                excluded_count: walk.excluded.len(),
                excluded_bytes: walk.excluded_bytes(),
                errors: walk.errors.clone(),
            },
            attempt: result.attempt,
            lost,
            comparison_postponed,
            forget,
        }
    }
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    set: Option<&str>,
    dest: Option<&str>,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let sets = select_sets(config, set)?;
    if let Some(dest) = dest
        && config.destination(dest).is_none()
    {
        bail!("no destination named {dest}");
    }
    // Ctrl-C reaches restic through the terminal. A registered handler keeps tend alive to
    // record the attempt; restic's own exit says whether it was interrupted.
    let caught = Arc::new(AtomicBool::new(false));
    let signal = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&caught))
        .context("cannot install the Ctrl-C handler")?;
    let mut worst = Outcome::Complete;
    let mut report = Report::default();
    'sets: for set in sets {
        let destinations: Vec<&Destination> = set
            .to
            .iter()
            .filter(|name| dest.is_none_or(|d| d == name.as_str()))
            .filter_map(|name| config.destination(name))
            .collect();
        if destinations.is_empty() {
            let dest = dest.unwrap_or("?");
            report.skip(&set.name, dest, format!("it does not back up to {dest}"));
            continue;
        }
        for destination in destinations {
            let lock = match state.lock_destination(&destination.name) {
                Ok(lock) => lock,
                Err(error @ LockError::Busy(_)) => {
                    report.skip_busy(&set.name, &destination.name, &error);
                    continue;
                }
                Err(LockError::Io(e)) => return Err(e),
            };
            eprintln!(
                "{} -> {}: walking {} root(s)",
                set.name,
                destination.name,
                set.roots.len()
            );
            let mut progress = progress_printer(&destination.name);
            let control = Control {
                stop: &caught,
                on_activity: &mut progress,
            };
            let result = backup::run(config, locations, state, &lock, set, destination, control)?;
            if std::io::stderr().is_terminal() {
                // Clears the progress line.
                eprint!("\r\x1b[K");
            }
            if !json {
                print_result(set, &destination.name, &result);
            }
            worst = worse(worst, result.attempt.outcome);
            report
                .results
                .push(PairReport::new(&set.name, &destination.name, result));
            if worst == Outcome::Interrupted {
                break 'sets;
            }
        }
    }
    signal_hook::low_level::unregister(signal);
    let busy = !report.busy.is_empty();
    if report.results.is_empty() && !busy {
        bail!("nothing was backed up: no selected set backs up to the selected destination");
    }
    if json {
        let ok = worst == Outcome::Complete && !busy;
        output::print_json("backup", ok, &report.busy, &report);
    }
    Ok(match worst {
        Outcome::Complete if busy => ExitCode::from(BUSY),
        Outcome::Complete => ExitCode::SUCCESS,
        Outcome::Incomplete => ExitCode::from(3),
        Outcome::Failed => ExitCode::FAILURE,
        Outcome::Interrupted => ExitCode::from(130),
    })
}

fn select_sets<'c>(config: &'c Config, name: Option<&str>) -> anyhow::Result<Vec<&'c BackupSet>> {
    match name {
        None if config.sets.is_empty() => bail!("config.star declares no backup_set"),
        None => Ok(config.sets.iter().collect()),
        Some(name) => {
            if let Some(set) = config.set(name) {
                return Ok(vec![set]);
            }
            let known: Vec<&str> = config.sets.iter().map(|s| s.name.as_str()).collect();
            bail!("no backup set named {name}; known: {}", known.join(", "))
        }
    }
}

fn worse(a: Outcome, b: Outcome) -> Outcome {
    let rank = |o| match o {
        Outcome::Complete => 0,
        Outcome::Incomplete => 1,
        Outcome::Failed => 2,
        Outcome::Interrupted => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// Prints restic's progress on one stderr line when stderr is a terminal.
fn progress_printer(dest: &str) -> impl FnMut(Activity) {
    let tty = std::io::stderr().is_terminal();
    move |activity| {
        if let (true, Activity::Backup(p)) = (tty, activity) {
            let mut err = std::io::stderr();
            let _ = write!(
                err,
                "\r  -> {dest}: {:>3.0}%  {} of {}   ",
                p.percent_done * 100.0,
                output::bytes(p.bytes_done),
                output::bytes(p.total_bytes)
            );
            let _ = err.flush();
        }
    }
}

fn print_result(set: &BackupSet, destination: &str, result: &PairResult) {
    let walk = &result.walk;
    println!(
        "{}: walked {} entries in {:.1}s ({} repositories); excluded {} paths, {}",
        set.name,
        walk.entries,
        walk.duration.as_secs_f64(),
        walk.repositories,
        walk.excluded.len(),
        output::bytes(walk.excluded_bytes())
    );
    for error in &walk.errors {
        eprintln!("  {}: {error}", output::paint_err(WARN, "warning"));
    }
    let attempt = &result.attempt;
    let seconds = (attempt.finished.as_millisecond() - attempt.started.as_millisecond()) / 1000;
    let style = match attempt.outcome {
        Outcome::Complete => GOOD,
        Outcome::Incomplete | Outcome::Interrupted => WARN,
        Outcome::Failed => BAD,
    };
    let mut line = format!(
        "{} -> {destination}: {}",
        set.name,
        paint(style, attempt.outcome.as_str())
    );
    if let Some(summary) = &attempt.summary {
        let _ = write!(
            line,
            ", snapshot {}, {} files ({} new, {} changed), added {}",
            summary
                .snapshot_id
                .as_deref()
                .map_or("-", |id| &id[..id.len().min(8)]),
            summary.total_files_processed,
            summary.files_new,
            summary.files_changed,
            output::bytes(summary.data_added)
        );
    }
    let _ = write!(line, ", {seconds}s");
    println!("{line}");
    if let Some(cause) = attempt
        .cause
        .as_deref()
        .filter(|_| attempt.outcome != Outcome::Complete)
    {
        println!("  cause: {cause}");
    }
    for problem in attempt.problems.iter().take(PROBLEMS_SHOWN) {
        println!("  skipped {}: {}", problem.path, problem.message);
    }
    if attempt.problems_total > PROBLEMS_SHOWN {
        println!("  ... and {} more", attempt.problems_total - PROBLEMS_SHOWN);
    }
    match &result.comparison {
        Some(Comparison::Answered(Some(lost))) => {
            println!("  {}: {}", paint(WARN, "dropped"), lost.describe());
        }
        Some(Comparison::Postponed(cause)) => {
            println!("  comparison with the last backup postponed: {cause}");
        }
        Some(Comparison::Answered(None)) | None => {}
    }
    match &result.forget {
        Some(TaskResult::Done {
            removed,
            kept_for_roots,
        }) => {
            let kept = output::kept_for_roots(*kept_for_roots);
            println!("  forget: removed {removed} snapshot(s) beyond the retention policy{kept}");
        }
        Some(TaskResult::Failed { cause, .. }) => {
            println!("  forget {}: {cause}", paint(BAD, "failed"));
        }
        Some(TaskResult::Interrupted) => println!("  forget interrupted"),
        None if attempt.outcome == Outcome::Complete => {
            println!("  forget: paused while {destination} is damaged (tend status)");
        }
        None => {}
    }
}
