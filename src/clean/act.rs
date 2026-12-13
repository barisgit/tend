//! A real cleanup pass: recover the quarantine, plan, recheck each delete-mode `would-delete`
//! finding, rename the survivors into the quarantine, take a fresh `lsof`, rename back what is
//! now open, remove the rest, run delete-mode `would-run` commands whose `unless_running`
//! still holds, and record the pass for status and alerts.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::time::SystemTime;

use jiff::Timestamp;
use serde::Serialize;

use super::command::{self, RunResult, Running};
use super::guards::{self, OpenFiles, Protected};
use super::quarantine::{Action, ActionResult, Quarantine};
use super::scan::{self, Candidate};
use super::{Finding, Guard, Plan, RuleError, RunVerdict, Verdict, plan, protected};
use crate::config::{Config, Mode};
use crate::disk;
use crate::locations::Locations;
use crate::state::{CleanRecord, LockError, RuleFailure, StateDir};
use crate::walk;

/// Another tend process (the daemon's cleanup worker or `tend clean`) holds the cleanup lock.
#[derive(Debug)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("another tend process is cleaning")
    }
}

impl std::error::Error for Busy {}

/// What one real pass did.
pub struct Report {
    pub plan: Plan,
    /// Intents an interrupted pass left, resolved first.
    pub recovered: Vec<Action>,
    pub actions: Vec<Action>,
    /// Commands that ran.
    pub ran: Vec<Ran>,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
}

/// One declared command a pass ran.
#[derive(Debug, Clone, Serialize)]
pub struct Ran {
    /// Ledger id.
    pub id: String,
    pub rule: String,
    pub command: String,
    pub argv: Vec<String>,
    pub result: RunResult,
    pub exit: Option<i32>,
    /// Change in free bytes around the run: approximate, anything else writing counts too.
    pub freed_about: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One real pass. `trigger` is recorded (`manual`, `hourly`, `low-disk`); `progress` is
/// called between steps for the daemon's watchdog. Fails with [`Busy`] when another pass runs.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    only_rule: Option<&str>,
    trigger: &str,
    progress: &mut dyn FnMut(),
) -> anyhow::Result<Report> {
    let lock = state.lock_clean().map_err(|e| match e {
        LockError::Busy(_) => anyhow::Error::new(Busy),
        LockError::Io(e) => e,
    })?;
    let started = Timestamp::now();
    let mut quarantine = Quarantine::open(&locations.quarantine_dir(), state.ledger_file())?;
    let recovered = quarantine.recover()?;
    progress();
    let free_before = disk::free_bytes(&locations.home);
    let mut plan = plan(config, locations, only_rule, free_before);
    progress();
    let protected = protected(config, locations);
    // `unless_running` again on fresh facts: a named process may have started since the plan.
    let running = if plan
        .findings
        .iter()
        .any(|f| f.verdict == Verdict::WouldDelete)
    {
        Running::snapshot()
    } else {
        Err("no process listing".to_owned())
    };
    let mut moved = Vec::new();
    let mut actions = Vec::new();
    for finding in plan
        .findings
        .iter_mut()
        .filter(|f| f.mode == Mode::Delete && f.verdict == Verdict::WouldDelete)
    {
        progress();
        if let Some(verdict) = recheck(config, locations, &protected, &running, finding) {
            finding.detail = match &verdict {
                Verdict::Blocked { detail, .. } => Some(format!("at action time: {detail}")),
                _ => Some("at action time".to_owned()),
            };
            finding.covered |= verdict == Verdict::SuggestCovered;
            finding.verdict = verdict;
            continue;
        }
        match quarantine.move_in(&finding.rule, &finding.path) {
            Ok(m) => moved.push(m),
            Err(why) => actions.push(Action {
                id: String::new(),
                rule: finding.rule.clone(),
                path: finding.path.clone(),
                result: ActionResult::Failed,
                freed: 0,
                detail: Some(why),
            }),
        }
    }
    if !moved.is_empty() {
        // One fresh look per batch: anything opened since the plan's lsof goes back.
        let open = OpenFiles::snapshot();
        for m in &moved {
            progress();
            actions.push(quarantine.finish(m, &open));
        }
    }
    let ran = run_commands(config, locations, &mut quarantine, &mut plan, progress);
    let report = Report {
        free_after: disk::free_bytes(&locations.home),
        plan,
        recovered,
        actions,
        ran,
        free_before,
    };
    let previous = state.read_clean()?;
    let mut record = record(&report, previous.as_ref(), started, trigger, &quarantine);
    // A pass limited to one rule says nothing about the others' failures.
    if only_rule.is_some()
        && let Some(previous) = previous
    {
        for (rule, failure) in previous.rule_failures {
            if Some(rule.as_str()) != only_rule {
                record.rule_failures.entry(rule).or_insert(failure);
            }
        }
    }
    state.write_clean(&lock, &record)?;
    Ok(report)
}

/// Runs the delete-mode `would-run` commands, each after a fresh `unless_running` check.
/// A run that does not finish is recorded as its rule's error.
fn run_commands(
    config: &Config,
    locations: &Locations,
    quarantine: &mut Quarantine,
    plan: &mut Plan,
    progress: &mut dyn FnMut(),
) -> Vec<Ran> {
    let mut ran = Vec::new();
    let mut errors = Vec::new();
    for run in plan
        .runs
        .iter_mut()
        .filter(|r| r.mode == Mode::Delete && r.verdict == RunVerdict::WouldRun)
    {
        progress();
        command::stop_if_asked();
        let (Some(rule), Some(declared)) = (
            config.rules.iter().find(|r| r.name == run.rule),
            config.command(&run.command),
        ) else {
            continue;
        };
        let running = Running::snapshot();
        if let Some(why) = command::blocked(&rule.unless_running, &running) {
            run.verdict = RunVerdict::Blocked;
            run.detail = Some(format!("at action time: {why}"));
            continue;
        }
        let id = match quarantine.command_start(&run.rule, &run.command, &run.argv) {
            Ok(id) => id,
            Err(e) => {
                errors.push(command_error(
                    run,
                    &format!("cannot write the ledger: {e:#}"),
                ));
                continue;
            }
        };
        let before = disk::free_bytes(&locations.home);
        let outcome = command::execute(declared, &locations.home, progress);
        let after = disk::free_bytes(&locations.home);
        let freed_about = before
            .zip(after)
            .map(|(b, a)| i64::try_from(i128::from(a) - i128::from(b)).unwrap_or_default());
        let mut detail = outcome.detail;
        let recorded = quarantine.command_end(
            &id,
            outcome.result,
            outcome.exit,
            freed_about,
            detail.clone(),
        );
        if let Err(e) = &recorded {
            detail = Some(format!("cannot write the ledger: {e:#}"));
        }
        // Told to stop: the run is recorded and its group killed, so stop now.
        command::stop_if_asked();
        if outcome.result != RunResult::Done || recorded.is_err() {
            let why = detail.clone().unwrap_or_default();
            errors.push(command_error(
                run,
                &format!("{}: {why}", outcome.result.label()),
            ));
        }
        ran.push(Ran {
            id,
            rule: run.rule.clone(),
            command: run.command.clone(),
            argv: run.argv.clone(),
            result: outcome.result,
            exit: outcome.exit,
            freed_about,
            detail,
        });
    }
    command::stop_if_asked();
    plan.rule_errors.extend(errors);
    ran
}

fn command_error(run: &super::Run, why: &str) -> RuleError {
    RuleError {
        rule: run.rule.clone(),
        mode: run.mode,
        error: format!("command {} {why}", run.command),
    }
}

/// The checks repeated at action time on fresh facts: G1 on a fresh measure, coverage
/// recomputed for this path (failing closed), the signature, `unless_running`, G4. `Some` is
/// the new verdict.
fn recheck(
    config: &Config,
    locations: &Locations,
    protected: &Protected,
    running: &Result<Running, String>,
    finding: &Finding,
) -> Option<Verdict> {
    let blocked = |guard, detail| Some(Verdict::Blocked { guard, detail });
    let candidate = Candidate {
        path: finding.path.clone(),
        project: finding.project.clone(),
        artifact: finding.artifact.clone(),
        signature: finding.signature.clone(),
        measure: scan::measure(&finding.path),
    };
    // Coverage and G1 judge this spelling of the path: it must be where the files really are.
    if fs::canonicalize(&finding.path).ok().as_deref() != Some(finding.path.as_path()) {
        let detail = "its path now leads elsewhere (a symlink or a move)".to_owned();
        return blocked(Guard::G1, detail);
    }
    if let Err(detail) = guards::g1(&candidate, protected) {
        return blocked(Guard::G1, detail);
    }
    if walk::covered_now(&config.sets, &locations.state_dir, &finding.path) {
        return Some(Verdict::SuggestCovered);
    }
    let signatures: Vec<String> = finding.signature.iter().cloned().collect();
    if scan::signature(&finding.path, &signatures).is_none() {
        return Some(Verdict::SuggestNoSignature);
    }
    let names = config
        .rules
        .iter()
        .find(|r| r.name == finding.rule)
        .map_or(&[][..], |r| r.unless_running.as_slice());
    if let Some(detail) = command::blocked(names, running) {
        return blocked(Guard::G3, detail);
    }
    if let Err(detail) = guards::g4(&candidate, SystemTime::now()) {
        return blocked(Guard::G4, detail);
    }
    None
}

fn record(
    report: &Report,
    previous: Option<&CleanRecord>,
    started: Timestamp,
    trigger: &str,
    quarantine: &Quarantine,
) -> CleanRecord {
    let all = || report.recovered.iter().chain(&report.actions);
    let count = |result| all().filter(|a| a.result == result).count();
    let rule_failures: BTreeMap<String, RuleFailure> = report
        .plan
        .rule_errors
        .iter()
        .map(|e| {
            let before = previous
                .and_then(|p| p.rule_failures.get(&e.rule))
                .map_or(0, |f| f.passes);
            let failure = RuleFailure {
                mode: e.mode,
                error: e.error.clone(),
                passes: before + 1,
            };
            (e.rule.clone(), failure)
        })
        .collect();
    let findings = &report.plan.findings;
    CleanRecord {
        started,
        finished: Timestamp::now(),
        trigger: trigger.to_owned(),
        low_disk: report.plan.low_disk,
        free_before: report.free_before,
        free_after: report.free_after,
        removed: count(ActionResult::Removed)
            + all()
                .filter(|a| a.result == ActionResult::Partial && a.freed > 0)
                .count(),
        freed_bytes: all().map(|a| a.freed).sum(),
        restored: count(ActionResult::Restored),
        failed: count(ActionResult::Failed),
        suggested_bytes: findings
            .iter()
            .filter(|f| {
                matches!(
                    f.verdict,
                    Verdict::SuggestCovered | Verdict::SuggestNoSignature
                )
            })
            .map(|f| f.bytes)
            .sum(),
        refused: findings
            .iter()
            .filter(|f| {
                matches!(
                    f.verdict,
                    Verdict::Blocked {
                        guard: Guard::G1,
                        ..
                    }
                )
            })
            .count(),
        rule_failures,
        commands_ran: report
            .ran
            .iter()
            .filter(|r| r.result == RunResult::Done)
            .count(),
        commands_freed_about: report.ran.iter().map(|r| r.freed_about).sum(),
        quarantine: quarantine.entries(),
    }
}
