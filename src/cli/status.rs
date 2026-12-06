//! `tend status`: last attempt, last complete backup and exclusions per (set, destination).

use std::process::ExitCode;

use jiff::Timestamp;
use serde::Serialize;

use super::output::{self, Table};
use crate::config::Config;
use crate::locations::Locations;
use crate::state::{PairRecord, SetRecord, StateDir};

/// Largest excluded paths listed per set by `--excluded`.
const EXCLUDED_SHOWN: usize = 15;

#[derive(Serialize)]
struct Status {
    pairs: Vec<PairRecord>,
    sets: Vec<SetStatus>,
}

#[derive(Serialize)]
struct SetStatus {
    name: String,
    walk: Option<SetRecord>,
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    excluded: bool,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let mut status = Status {
        pairs: Vec::new(),
        sets: Vec::new(),
    };
    for set in &config.sets {
        status.sets.push(SetStatus {
            name: set.name.clone(),
            walk: state.read_set(&set.name)?,
        });
        for dest in &set.to {
            status
                .pairs
                .push(state.read_pair(&set.name, dest)?.unwrap_or(PairRecord {
                    set: set.name.clone(),
                    destination: dest.clone(),
                    last_attempt: None,
                    last_snapshot: None,
                    last_complete: None,
                }));
        }
    }
    if json {
        output::print_json("status", true, &[], &status);
    } else {
        print_pairs(&status);
        if excluded {
            print_excluded(&status, locations);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_pairs(status: &Status) {
    let now = Timestamp::now();
    let mut table = Table::new(
        vec![
            "SET",
            "DEST",
            "LAST ATTEMPT",
            "LAST COMPLETE",
            "SNAPSHOT",
            "EXCLUDED",
        ],
        vec![],
    );
    let mut causes = Vec::new();
    for pair in &status.pairs {
        let attempt = pair.last_attempt.as_ref().map_or_else(
            || "never".to_owned(),
            |a| format!("{} {}", a.outcome.as_str(), output::age(a.finished, now)),
        );
        if let Some(cause) = pair.last_attempt.as_ref().and_then(|a| a.cause.as_deref()) {
            causes.push(format!("{} -> {}: {cause}", pair.set, pair.destination));
        }
        let walk = status
            .sets
            .iter()
            .find(|s| s.name == pair.set)
            .and_then(|s| s.walk.as_ref());
        table.row(vec![
            pair.set.clone(),
            pair.destination.clone(),
            attempt,
            pair.last_complete
                .as_ref()
                .map_or_else(|| "never".to_owned(), |c| output::age(c.at, now)),
            pair.last_snapshot
                .as_ref()
                .map_or_else(|| "-".to_owned(), |s| s.id.chars().take(8).collect()),
            walk.map_or_else(
                || "not walked yet".to_owned(),
                |w| {
                    format!(
                        "{} paths, {}",
                        w.excluded_count,
                        output::bytes(w.excluded_bytes)
                    )
                },
            ),
        ]);
    }
    print!("{}", table.render());
    for cause in causes {
        println!("  {cause}");
    }
}

fn print_excluded(status: &Status, locations: &Locations) {
    for set in &status.sets {
        let Some(walk) = &set.walk else { continue };
        println!(
            "\n{}: largest of {} excluded paths ({}), walked {}",
            set.name,
            walk.excluded_count,
            output::bytes(walk.excluded_bytes),
            output::age(walk.walked_at, Timestamp::now())
        );
        let mut table = Table::new(vec!["SIZE", "PATH", "DECIDED BY"], vec![0]);
        for excluded in walk.largest.iter().take(EXCLUDED_SHOWN) {
            let mut path = display_path(&excluded.path, locations);
            if excluded.is_dir {
                path.push('/');
            }
            table.row(vec![
                output::bytes(excluded.bytes),
                path,
                excluded.reason.describe(&locations.home),
            ]);
        }
        print!("{}", table.render());
        for error in &walk.errors {
            println!("  warning: {error}");
        }
        if !walk.unnameable.is_empty() {
            println!(
                "  {} path(s) cannot be excluded by name and are backed up",
                walk.unnameable.len()
            );
        }
    }
}

fn display_path(path: &std::path::Path, locations: &Locations) -> String {
    path.strip_prefix(&locations.home).map_or_else(
        |_| path.display().to_string(),
        |p| format!("~/{}", p.display()),
    )
}
