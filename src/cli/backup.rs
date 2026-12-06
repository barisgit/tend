//! `tend backup` and `tend init`.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context as _, bail};

use super::output;
use crate::backup::{self, Activity, Control, PairResult};
use crate::config::{BackupSet, Config, Destination};
use crate::locations::Locations;
use crate::restic::{Outcome, Repository, Restic, TaskResult};
use crate::state::{LockError, StateDir};

/// Exit code when a destination was skipped because another tend process held it.
pub const BUSY: u8 = 75;
/// Problems printed per incomplete attempt; the rest are counted.
const PROBLEMS_SHOWN: usize = 5;

pub fn init(config: &Config, locations: &Locations, name: &str) -> anyhow::Result<ExitCode> {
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
    if path.join("config").exists() {
        println!("{name}: already initialised at {}", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    Restic::new(destination, locations).init()?;
    println!("{name}: initialised {}", path.display());
    Ok(ExitCode::SUCCESS)
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    set: Option<&str>,
    dest: Option<&str>,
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
    let mut ran = false;
    let mut busy = false;
    'sets: for set in sets {
        let destinations: Vec<&Destination> = set
            .to
            .iter()
            .filter(|name| dest.is_none_or(|d| d == name.as_str()))
            .filter_map(|name| config.destination(name))
            .collect();
        if destinations.is_empty() {
            eprintln!(
                "{}: skipped, it does not back up to {}",
                set.name,
                dest.unwrap_or("?")
            );
            continue;
        }
        for destination in destinations {
            let lock = match state.lock_destination(&destination.name) {
                Ok(lock) => lock,
                Err(error @ LockError::Busy(_)) => {
                    eprintln!("{} -> {}: skipped, {error}", set.name, destination.name);
                    busy = true;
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
            print_result(set, &destination.name, &result);
            ran = true;
            worst = worse(worst, result.attempt.outcome);
            if worst == Outcome::Interrupted {
                break 'sets;
            }
        }
    }
    signal_hook::low_level::unregister(signal);
    if !ran && !busy {
        bail!("nothing was backed up: no selected set backs up to the selected destination");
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
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[K");
    }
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
        eprintln!("  warning: {error}");
    }
    let attempt = &result.attempt;
    let seconds = (attempt.finished.as_millisecond() - attempt.started.as_millisecond()) / 1000;
    let mut line = format!(
        "{} -> {destination}: {}",
        set.name,
        attempt.outcome.as_str()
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
    match &result.forget {
        Some(TaskResult::Done { removed }) => {
            println!("  forget: removed {removed} snapshot(s) beyond the retention policy");
        }
        Some(TaskResult::Failed { cause, .. }) => println!("  forget failed: {cause}"),
        Some(TaskResult::Interrupted) => println!("  forget interrupted"),
        None if attempt.outcome == Outcome::Complete => {
            println!("  forget: paused while {destination} is damaged (tend status)");
        }
        None => {}
    }
}
