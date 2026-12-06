//! `tend backup` and `tend init`.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;

use anyhow::{Context as _, bail};

use super::output;
use crate::backup::{self, SetResult};
use crate::config::{BackupSet, Config, Destination};
use crate::locations::Locations;
use crate::restic::{Outcome, Progress, Repository, Restic};
use crate::state::StateDir;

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
    let mut worst = Outcome::Complete;
    let mut ran = false;
    for set in sets {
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
        eprintln!("{}: walking {} root(s)", set.name, set.roots.len());
        let mut progress = progress_printer();
        let result = backup::run(config, locations, state, set, &destinations, &mut progress)?;
        print_result(set, &result);
        ran = true;
        for pair in &result.pairs {
            worst = worse(worst, pair.attempt.outcome);
        }
        if worst == Outcome::Interrupted {
            break;
        }
    }
    if !ran {
        bail!("nothing was backed up: no selected set backs up to the selected destination");
    }
    Ok(match worst {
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
fn progress_printer() -> impl FnMut(&str, Progress) {
    let tty = std::io::stderr().is_terminal();
    move |dest: &str, p: Progress| {
        if tty {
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

fn print_result(set: &BackupSet, result: &SetResult) {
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
    for pair in &result.pairs {
        let attempt = &pair.attempt;
        let seconds = (attempt.finished.as_millisecond() - attempt.started.as_millisecond()) / 1000;
        let mut line = format!(
            "{} -> {}: {}",
            set.name,
            pair.destination,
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
    }
}
