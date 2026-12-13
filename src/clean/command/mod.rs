//! Declared commands: a tool's own pruning the engine runs when it is due.
//!
//! A command is due `every` after its last completed run, and under low disk also once a day
//! ([`schedule::command_next`]); its runs in the cleanup ledger are its history. A due command
//! waits while a process named in its `unless_running` runs. Only `mode = "delete"` commands
//! run, in a real pass, each after a fresh `unless_running` check ([`runner`]); the rest are
//! shown with the argv that would run.

mod processes;
mod runner;

use std::collections::{BTreeMap, HashMap};

use jiff::Timestamp;
use serde::Serialize;

use super::quarantine::{self, Quarantine};
use crate::config::{Config, DeclaredCommand, Mode};
use crate::disk;
use crate::locations::Locations;
use crate::schedule::{self, CommandHistory};
use crate::state::{CommandRecord, StateDir};
use processes::{Running, blocked};
pub use runner::{RunResult, stop_if_asked};

/// One declared command in a plan.
#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub command: String,
    pub mode: Mode,
    pub argv: Vec<String>,
    pub verdict: RunVerdict,
    /// When a `not-due` command is next due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_due: Option<Timestamp>,
    /// What blocked it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The engine's verdict on a command, as if it were in delete mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunVerdict {
    WouldRun,
    NotDue,
    /// A process named in `unless_running` runs (or cannot be ruled out).
    Blocked,
    /// Its history in the ledger could not be read.
    Unknown,
}

impl RunVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::WouldRun => "would-run",
            Self::NotDue => "not-due",
            Self::Blocked => "blocked:G3",
            Self::Unknown => "unknown",
        }
    }
}

impl Serialize for RunVerdict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

/// One declared command a pass ran.
#[derive(Debug, Clone, Serialize)]
pub struct Ran {
    /// Ledger id; absent when the start could not be recorded, so it did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub command: String,
    pub argv: Vec<String>,
    pub result: RunResult,
    pub exit: Option<i32>,
    /// Change in free bytes around the run: approximate, anything else writing counts too.
    pub freed_about: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Every declared command with its verdict at `now`.
pub(super) fn plan(
    config: &Config,
    locations: &Locations,
    low_disk: bool,
    now: Timestamp,
) -> Vec<Run> {
    if config.commands.is_empty() {
        return Vec::new();
    }
    let histories = quarantine::command_histories(&ledger(locations));
    let mut running = None;
    config
        .commands
        .iter()
        .map(|command| {
            let mut run = Run {
                command: command.name.clone(),
                mode: command.mode,
                argv: command.resolved_argv(),
                verdict: RunVerdict::WouldRun,
                next_due: None,
                detail: None,
            };
            let history = match &histories {
                Ok(histories) => histories.get(&command.name).cloned().unwrap_or_default(),
                Err(e) => {
                    run.verdict = RunVerdict::Unknown;
                    run.detail = Some(format!("{e:#}"));
                    return run;
                }
            };
            let next = schedule::command_next(&history, command.every, low_disk);
            if !schedule::is_due(next, now) {
                run.verdict = RunVerdict::NotDue;
                run.next_due = next;
            } else if let Some(why) = blocked(
                &command.unless_running,
                running.get_or_insert_with(Running::snapshot),
            ) {
                run.verdict = RunVerdict::Blocked;
                run.detail = Some(why);
            }
            run
        })
        .collect()
}

/// Runs the delete-mode `would-run` commands in `runs`, each after a fresh `unless_running`
/// check, and records each in the ledger.
pub(super) fn run_due(
    config: &Config,
    locations: &Locations,
    quarantine: &mut Quarantine,
    runs: &mut [Run],
    progress: &mut dyn FnMut(),
) -> Vec<Ran> {
    let mut ran = Vec::new();
    for run in runs
        .iter_mut()
        .filter(|r| r.mode == Mode::Delete && r.verdict == RunVerdict::WouldRun)
    {
        progress();
        stop_if_asked();
        let Some(declared) = config.commands.iter().find(|c| c.name == run.command) else {
            continue;
        };
        if let Some(why) = blocked(&declared.unless_running, &Running::snapshot()) {
            run.verdict = RunVerdict::Blocked;
            run.detail = Some(format!("at action time: {why}"));
            continue;
        }
        ran.push(match quarantine.command_start(&run.command, &run.argv) {
            Ok(id) => execute(declared, id, locations, quarantine, progress),
            Err(e) => Ran {
                id: None,
                command: declared.name.clone(),
                argv: run.argv.clone(),
                result: RunResult::Failed,
                exit: None,
                freed_about: None,
                detail: Some(format!("not run: cannot write the ledger: {e:#}")),
            },
        });
        // Told to stop: the run is recorded and its group killed, so stop now.
        stop_if_asked();
    }
    ran
}

fn execute(
    declared: &DeclaredCommand,
    id: String,
    locations: &Locations,
    quarantine: &Quarantine,
    progress: &mut dyn FnMut(),
) -> Ran {
    let before = disk::free_bytes(&locations.home);
    let outcome = runner::execute(declared, &locations.home, progress);
    let after = disk::free_bytes(&locations.home);
    let freed_about = before
        .zip(after)
        .map(|(b, a)| i64::try_from(i128::from(a) - i128::from(b)).unwrap_or_default());
    let mut detail = outcome.detail;
    let mut result = outcome.result;
    if let Err(e) = quarantine.command_end(&id, result, outcome.exit, freed_about, detail.clone()) {
        result = RunResult::Failed;
        detail = Some(format!("cannot write the ledger: {e:#}"));
    }
    Ran {
        id: Some(id),
        command: declared.name.clone(),
        argv: declared.resolved_argv(),
        result,
        exit: outcome.exit,
        freed_about,
        detail,
    }
}

/// Every declared command's state after a pass, for status: read back from the ledger, so it
/// includes the runs of this pass.
pub(super) fn records(
    config: &Config,
    locations: &Locations,
    low_disk: bool,
) -> BTreeMap<String, CommandRecord> {
    let histories: HashMap<String, CommandHistory> =
        quarantine::command_histories(&ledger(locations)).unwrap_or_default();
    config
        .commands
        .iter()
        .map(|command| {
            let history = histories.get(&command.name).cloned().unwrap_or_default();
            let record = CommandRecord {
                mode: command.mode,
                last_done: history.last_done,
                next_due: schedule::command_next(&history, command.every, low_disk),
                failures: history.retry.failures,
                error: history.last_error,
            };
            (command.name.clone(), record)
        })
        .collect()
}

fn ledger(locations: &Locations) -> std::path::PathBuf {
    StateDir::new(locations.state_dir.clone()).ledger_file()
}
