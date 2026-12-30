//! Declared commands: a tool's own pruning the engine runs when it is due.
//!
//! A command is due when its `due(ctx)` returns `True`, evaluated in a contained child like a
//! rule's `evaluate` ([`evaluate::due`]), with its last run from the cleanup ledger in
//! `ctx.last_run`. The engine holds it back after failures ([`CommandHistory::backoff`]) and
//! while a process named in its `unless_running` runs. Only named or `mode = "delete"` commands run, in
//! a real pass, each after a fresh `unless_running` check ([`runner`]); the rest are shown with
//! the argv that would run.

mod processes;
mod runner;

use std::collections::{BTreeMap, HashMap};

use jiff::Timestamp;
use serde::Serialize;

use super::quarantine::{self, Quarantine};
use super::{Only, evaluate};
use crate::config::{Config, DeclaredCommand, Mode};
use crate::disk;
use crate::locations::Locations;
use crate::schedule::CommandHistory;
use crate::scratch::Scratch;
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
    /// Until when failures hold a `not-due` command back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_before: Option<Timestamp>,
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
    /// Its `due` function failed.
    Error,
}

impl RunVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::WouldRun => "would-run",
            Self::NotDue => "not-due",
            Self::Blocked => "blocked:G3",
            Self::Unknown => "unknown",
            Self::Error => "error",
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

/// An explicit request bypasses the cadence function, not backoff or process checks.
pub(super) fn plan(
    config: &Config,
    locations: &Locations,
    ctx: &evaluate::Ctx,
    requested: Option<&str>,
) -> Vec<Run> {
    let now = Timestamp::now();
    if config.commands.is_empty() {
        return Vec::new();
    }
    let histories = quarantine::command_histories(&ledger(locations));
    let mut running = None;
    config
        .commands
        .iter()
        .filter(|command| requested.is_none_or(|name| name == command.name))
        .map(|command| {
            let mut run = Run {
                command: command.name.clone(),
                mode: command.mode,
                argv: command.resolved_argv(),
                verdict: RunVerdict::WouldRun,
                not_before: None,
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
            if let Some(until) = history.backoff(now) {
                run.verdict = RunVerdict::NotDue;
                run.not_before = Some(until);
                run.detail = Some(format!(
                    "backing off after {} failure(s)",
                    history.retry.failures
                ));
                return run;
            }
            let last_run = history.last_run.map(|r| evaluate::LastRun {
                finished: u64::try_from(r.finished.as_second()).unwrap_or_default(),
                low_disk: r.low_disk,
                ok: r.ok,
            });
            let due = if requested.is_some() {
                Ok(true)
            } else {
                evaluate::due(&locations.config_file, &command.name, ctx.clone(), last_run)
            };
            match due {
                Ok(true) => {
                    if let Some(why) = blocked(
                        &command.unless_running,
                        running.get_or_insert_with(Running::snapshot),
                    ) {
                        run.verdict = RunVerdict::Blocked;
                        run.detail = Some(why);
                    }
                }
                Ok(false) => run.verdict = RunVerdict::NotDue,
                Err(e) => {
                    run.verdict = RunVerdict::Error;
                    run.detail = Some(format!("{e:#}"));
                }
            }
            run
        })
        .collect()
}

/// Runs named or delete-mode `would-run` commands in `runs`, each after a fresh `unless_running`
/// check, and records each in the ledger.
pub(super) fn run_due(
    config: &Config,
    locations: &Locations,
    quarantine: &mut Quarantine,
    runs: &mut [Run],
    only: Option<Only<'_>>,
    progress: &mut dyn FnMut(),
) -> Vec<Ran> {
    let mut ran = Vec::new();
    for run in runs.iter_mut().filter(|r| {
        (r.mode == Mode::Delete || only == Some(Only::Command(&r.command)))
            && r.verdict == RunVerdict::WouldRun
    }) {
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
        // Measured now: removals and earlier commands may have ended low disk since the plan.
        let before = disk::free_bytes(&locations.home);
        ran.push(
            match quarantine.command_start(&run.command, &run.argv, disk::is_low(before)) {
                Ok(id) => execute(declared, id, before, locations, quarantine, progress),
                Err(e) => Ran {
                    id: None,
                    command: declared.name.clone(),
                    argv: run.argv.clone(),
                    result: RunResult::Failed,
                    exit: None,
                    freed_about: None,
                    detail: Some(format!("not run: cannot write the ledger: {e:#}")),
                },
            },
        );
        // Told to stop: the run is recorded and its group killed, so stop now.
        stop_if_asked();
    }
    ran
}

fn execute(
    declared: &DeclaredCommand,
    id: String,
    before: Option<u64>,
    locations: &Locations,
    quarantine: &Quarantine,
    progress: &mut dyn FnMut(),
) -> Ran {
    let outcome = match Scratch::command() {
        Ok(cwd) => runner::execute(declared, cwd.path(), &locations.home, progress),
        Err(e) => runner::Outcome {
            result: RunResult::Failed,
            exit: None,
            detail: Some(format!("cannot prepare command directory: {e}")),
        },
    };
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

/// Every declared command's state after a pass, for status and alerts: read back from the
/// ledger, so it includes the runs of this pass, with the `due` errors in `runs`.
pub(super) fn records(
    config: &Config,
    locations: &Locations,
    runs: &[Run],
) -> BTreeMap<String, CommandRecord> {
    let histories: HashMap<String, CommandHistory> =
        quarantine::command_histories(&ledger(locations)).unwrap_or_default();
    config
        .commands
        .iter()
        .map(|command| {
            let history = histories.get(&command.name).cloned().unwrap_or_default();
            let due_error = runs
                .iter()
                .find(|r| r.command == command.name && r.verdict == RunVerdict::Error)
                .and_then(|r| r.detail.clone());
            let record = CommandRecord {
                mode: command.mode,
                last_run: history.last_run,
                failures: history.retry.failures,
                error: history.last_error,
                not_before: history.retry.not_before,
                due_error,
                due_failures: 0,
            };
            (command.name.clone(), record)
        })
        .collect()
}

/// Refresh just the named command's ledger facts. Its `due` was not evaluated.
pub(super) fn refresh(
    config: &Config,
    locations: &Locations,
    name: &str,
    commands: &mut BTreeMap<String, CommandRecord>,
) {
    if let Some(mut current) = records(config, locations, &[]).remove(name) {
        if let Some(before) = commands.get_mut(name) {
            current.due_error = before.due_error.take();
            current.due_failures = before.due_failures;
        }
        commands.insert(name.to_owned(), current);
    }
}

fn ledger(locations: &Locations) -> std::path::PathBuf {
    StateDir::new(locations.state_dir.clone()).ledger_file()
}
