//! A real cleanup pass: recover the quarantine, plan, recheck each delete-mode `would-delete`
//! finding, rename the survivors into the quarantine, take a fresh `lsof`, rename back what is
//! now open, remove the rest, run the due delete-mode commands, and record the pass for status
//! and alerts.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::time::SystemTime;

use jiff::Timestamp;

use super::command::{self, Ran, Run, RunResult, RunVerdict};
use super::guards::{self, OpenFiles, Protected};
use super::install::Lockfiles;
use super::quarantine::{Action, ActionResult, Quarantine};
use super::scan::{self, Candidate};
use super::{Finding, Guard, Only, Plan, Verdict, plan, protected};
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

/// One real pass. `trigger` is recorded (`manual`, `hourly`, `low-disk`); `progress` is
/// called between steps for the daemon's watchdog. Fails with [`Busy`] when another pass runs.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    only: Option<Only<'_>>,
    trigger: &str,
    progress: &mut dyn FnMut(),
) -> anyhow::Result<Report> {
    let lock = state.lock_clean().map_err(|e| match e {
        LockError::Busy(_) => anyhow::Error::new(Busy),
        LockError::Io(e) => e,
    })?;
    let started = Timestamp::now();
    let mut quarantine = Quarantine::open(&locations.quarantine_dir(), state.ledger_file())?;
    let requested = matches!(only, Some(Only::Command(_)));
    let recovered = if requested {
        Vec::new()
    } else {
        quarantine.recover()?
    };
    progress();
    let free_before = disk::free_bytes(&locations.home);
    let mut plan = plan(config, locations, only, free_before);
    progress();
    let actions = if requested {
        Vec::new()
    } else {
        remove_findings(config, locations, &mut plan, &mut quarantine, progress)
    };
    let ran = command::run_due(
        config,
        locations,
        &mut quarantine,
        &mut plan.runs,
        only,
        progress,
    );
    let report = Report {
        free_after: disk::free_bytes(&locations.home),
        plan,
        recovered,
        actions,
        ran,
        free_before,
    };
    let previous = state.read_clean()?;
    if let Some(Only::Command(name)) = only {
        // A command is not a pass. Never postpone the next pass or overwrite its totals.
        // Before the first pass, the ledger alone holds the run.
        if let Some(mut last) = previous
            && !report.ran.is_empty()
        {
            command::refresh(config, locations, name, &mut last.commands);
            state.write_clean(&lock, &last)?;
        }
    } else {
        let mut record = record(&report, previous.as_ref(), started, trigger, &quarantine);
        record.commands = command::records(config, locations, &report.plan.runs);
        count_due_failures(&mut record, previous.as_ref(), &report.plan.runs);
        if let (Some(previous), Some(Only::Rule(name))) = (previous, only) {
            carry_over(&mut record, previous, name);
        }
        state.write_clean(&lock, &record)?;
    }
    // A stop asked for after the last run, now that the pass is recorded.
    command::stop_if_asked();
    Ok(report)
}

fn remove_findings(
    config: &Config,
    locations: &Locations,
    plan: &mut Plan,
    quarantine: &mut Quarantine,
    progress: &mut dyn FnMut(),
) -> Vec<Action> {
    let protected = protected(config, locations);
    let mut moved = Vec::new();
    let mut actions = Vec::new();
    for finding in plan
        .findings
        .iter_mut()
        .filter(|f| f.mode == Mode::Delete && f.verdict == Verdict::WouldDelete)
    {
        progress();
        if let Some(verdict) = recheck(config, locations, &protected, finding) {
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
    actions
}

/// Passes in a row each command's `due` failed. A pass that did not evaluate it (limited to
/// one rule, failures holding it back, an unreadable ledger) keeps what the last pass recorded.
fn count_due_failures(record: &mut CleanRecord, previous: Option<&CleanRecord>, runs: &[Run]) {
    for (name, command) in &mut record.commands {
        let before = previous.and_then(|p| p.commands.get(name));
        let passes = before.map_or(0, |c| c.due_failures);
        let evaluated = runs.iter().any(|r| {
            r.command == *name
                && r.verdict != RunVerdict::Unknown
                && !(r.verdict == RunVerdict::NotDue && r.not_before.is_some())
        });
        if !evaluated {
            command.due_error = before.and_then(|c| c.due_error.clone());
            command.due_failures = passes;
        } else if command.due_error.is_some() {
            command.due_failures = passes + 1;
        }
    }
}

/// A pass limited to one rule says nothing about the other rules' failures: keep what the
/// last pass recorded.
fn carry_over(record: &mut CleanRecord, previous: CleanRecord, only: &str) {
    for (rule, failure) in previous.rule_failures {
        if rule != only {
            record.rule_failures.entry(rule).or_insert(failure);
        }
    }
}

/// The checks repeated at action time on fresh facts: the lockfile, G1 on a fresh measure,
/// coverage recomputed for this path (failing closed), the signature, G4. `Some` is the new
/// verdict.
fn recheck(
    config: &Config,
    locations: &Locations,
    protected: &Protected,
    finding: &Finding,
) -> Option<Verdict> {
    let blocked = |guard, detail| Some(Verdict::Blocked { guard, detail });
    // This proof reads the whole layout, so it comes before the measure: a file that arrives
    // meanwhile makes the candidate look fresh.
    let installed =
        finding.lockfile.is_some() && Lockfiles::default().prove(&finding.path).is_some();
    let candidate = Candidate {
        path: finding.path.clone(),
        project: finding.project.clone(),
        artifact: finding.artifact.clone(),
        signature: finding.signature.clone(),
        lockfile: finding.lockfile.clone(),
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
    let signed = |name| scan::signature(&finding.path, std::slice::from_ref(name)).is_some();
    if !finding.signature.as_ref().map_or(installed, signed) {
        return Some(Verdict::SuggestNoSignature);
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
        commands: BTreeMap::new(),
        quarantine: quarantine.entries(),
    }
}
