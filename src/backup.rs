//! One backup of a set to one destination: a fresh walk, the exact exclude file, one
//! `restic backup`, the record, then after a complete run the comparison with the last one
//! (`loss`) and `restic forget`.
//!
//! Each destination walks afresh because its backup may start long after another
//! destination's: a walk made before a six-hour upload would miss what changed meanwhile.

use std::sync::atomic::{AtomicBool, Ordering};

use jiff::Timestamp;

use crate::config::{BackupSet, Config, Destination};
use crate::locations::Locations;
use crate::loss::{Comparer, Comparison};
use crate::restic::{
    BackupRequest, BackupRun, Classified, Failure, Outcome, Progress, Restic, TaskResult,
};
use crate::schedule::{End, after_attempt};
use crate::state::{Attempt, Lock, SetRecord, SnapshotRef, StateDir};
use crate::upkeep;
use crate::walk::{self, WalkReport};

/// Excluded paths kept in the set record for `tend status --excluded`.
const LARGEST_KEPT: usize = 50;
/// Skipped paths kept per attempt.
const PROBLEMS_KEPT: usize = 20;

/// What a running backup reports, for progress display and the daemon's watchdog.
#[derive(Debug, Clone, Copy)]
pub enum Activity {
    Walking,
    Backup(Progress),
    /// The comparison with the last backup is starting (once), then any progress of it.
    Comparing,
    /// Forget is starting (once), then any progress of it.
    Upkeep,
}

/// How a caller follows and stops a backup.
pub struct Control<'a> {
    /// Set by a signal handler: no restic command starts once it is set.
    pub stop: &'a AtomicBool,
    pub on_activity: &'a mut dyn FnMut(Activity),
}

/// What one backup of a set to a destination did.
pub struct PairResult {
    pub walk: WalkReport,
    pub attempt: Attempt,
    /// Whether a rule change dropped backed-up paths; `None` when the backup was not complete.
    pub comparison: Option<Comparison>,
    /// `None` when forget did not run: the backup was not complete, its comparison was
    /// postponed or the destination is damaged.
    pub forget: Option<TaskResult>,
}

/// Backs `set` up to `destination`. `lock` is the destination's lock.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    lock: &Lock,
    set: &BackupSet,
    destination: &Destination,
    control: Control,
) -> anyhow::Result<PairResult> {
    let Control { stop, on_activity } = control;
    on_activity(Activity::Walking);
    let walk = walk_and_record(set, locations, state)?;
    state.write_exclude(lock, &destination.name, &set.name, &walk.exclude_file())?;
    let exclude_file = state.exclude_file(&destination.name, &set.name);
    let started = Timestamp::now();
    let request = BackupRequest {
        machine: &config.machine,
        set: &set.name,
        roots: &set.roots,
        exclude_file: &exclude_file,
    };
    let run = if stop.load(Ordering::Relaxed) {
        not_run(
            Outcome::Interrupted,
            "interrupted before restic started",
            None,
        )
    } else {
        // A restic that cannot even start is a failed attempt like any other, so it backs off
        // and alerts instead of failing the worker before anything is recorded.
        Restic::new(destination, locations)
            .backup(&request, &mut |p| on_activity(Activity::Backup(p)))
            .unwrap_or_else(|e| not_run(Outcome::Failed, &format!("{e:#}"), Some(Failure::Other)))
    };
    let attempt = attempt(started, run);
    let mut pair = state.pair(&set.name, &destination.name)?;
    record(&mut pair, &attempt);
    state.write_pair(lock, &pair)?;
    let going_on = || attempt.outcome == Outcome::Complete && !stop.load(Ordering::Relaxed);
    let comparison = attempt
        .summary
        .as_ref()
        .and_then(|summary| summary.snapshot_id.as_deref())
        .filter(|_| going_on())
        .map(|snapshot| {
            let comparer = Comparer {
                restic: Restic::new(destination, locations).until(stop),
                state,
                lock,
                machine: &config.machine,
                home: &locations.home,
            };
            // The backup is complete and recorded: nothing here may fail it. Announced before
            // anything is read, so a stall is the comparison's.
            on_activity(Activity::Comparing);
            comparer.compare(&walk, snapshot, &mut pair, &mut || {
                on_activity(Activity::Comparing);
            })
        });
    // A postponed comparison still needs its baseline's snapshot, which forget may remove.
    let postponed = matches!(comparison, Some(Comparison::Postponed(_)));
    let forget = if going_on() && !postponed {
        // Announced before restic starts: `forget --json` prints nothing until it ends.
        on_activity(Activity::Upkeep);
        upkeep::forget(
            config,
            locations,
            state,
            lock,
            destination,
            &mut pair,
            &mut || on_activity(Activity::Upkeep),
        )?
    } else {
        None
    };
    Ok(PairResult {
        walk,
        attempt,
        comparison,
        forget,
    })
}

fn attempt(started: Timestamp, run: BackupRun) -> Attempt {
    let Classified {
        outcome,
        cause,
        failure,
        mut problems,
    } = run.classified;
    let problems_total = problems.len();
    problems.truncate(PROBLEMS_KEPT);
    Attempt {
        started,
        finished: Timestamp::now(),
        outcome,
        failure,
        exit_code: run.exit_code,
        cause,
        problems,
        problems_total,
        summary: run.summary,
    }
}

/// A backup that never reached restic.
fn not_run(outcome: Outcome, cause: &str, failure: Option<Failure>) -> BackupRun {
    BackupRun {
        exit_code: None,
        classified: Classified {
            outcome,
            cause: Some(cause.to_owned()),
            failure,
            problems: Vec::new(),
        },
        summary: None,
    }
}

/// Walks a set and stores its walk record (under the set's lock: another destination may be
/// walking the same set).
fn walk_and_record(
    set: &BackupSet,
    locations: &Locations,
    state: &StateDir,
) -> anyhow::Result<WalkReport> {
    let report = walk::walk_measured(set, &locations.state_dir);
    let mut largest = report.excluded.clone();
    largest.sort_unstable_by_key(|e| std::cmp::Reverse(e.bytes));
    largest.truncate(LARGEST_KEPT);
    let record = SetRecord {
        walked_at: Timestamp::now(),
        duration_ms: u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
        entries: report.entries,
        repositories: report.repositories,
        excluded_count: report.excluded.len(),
        excluded_bytes: report.excluded_bytes(),
        exclude_file_bytes: report.exclude_file().len(),
        largest,
        errors: report.errors.clone(),
        unnameable: report.unnameable.clone(),
        included_bytes: Some(report.included_bytes),
        largest_included: report.included.iter().take(LARGEST_KEPT).cloned().collect(),
    };
    let lock = state.lock_set(&set.name)?;
    state.write_set(&lock, &set.name, &record)?;
    Ok(report)
}

/// Updates the pair record: the attempt always, snapshots when one was written, retry state.
fn record(pair: &mut crate::state::PairRecord, attempt: &Attempt) {
    pair.first_seen.get_or_insert(attempt.started);
    let snapshot = attempt
        .summary
        .as_ref()
        .and_then(|s| s.snapshot_id.clone())
        .map(|id| SnapshotRef {
            at: attempt.started,
            id,
        });
    if let Some(snapshot) = snapshot {
        if attempt.outcome == Outcome::Complete {
            pair.last_complete = Some(snapshot.clone());
        }
        pair.last_snapshot = Some(snapshot);
    }
    after_attempt(
        &mut pair.retry,
        attempt.finished,
        End::of_backup(attempt.outcome, attempt.failure),
    );
    pair.last_attempt = Some(attempt.clone());
}
