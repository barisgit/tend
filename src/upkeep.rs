//! Repository upkeep for one destination, recorded in its state (D11, D21): forget after a
//! complete backup, weekly prune, the rotating check and `damaged`.
//!
//! Every function here needs the destination's lock: restic's `prune` and `check` take
//! exclusive repository locks, so they never overlap a backup of the same destination.

use jiff::Timestamp;

use crate::config::{Config, Destination};
use crate::locations::Locations;
use crate::restic::{CheckResult, Failure, Outcome, Restic, TaskResult};
use crate::schedule::{End, Task, after_attempt};
use crate::state::{Attempt, Damaged, Lock, PairRecord, StateDir, TaskError, TaskRecord};

/// Runs `restic forget` for a set after its complete backup and records it in the pair.
/// Skipped (returns `None`) while the destination is damaged (D21).
pub fn forget(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    lock: &Lock,
    destination: &Destination,
    pair: &mut PairRecord,
    on_activity: &mut dyn FnMut(),
) -> anyhow::Result<Option<TaskResult>> {
    if state.upkeep(&destination.name)?.damaged.is_some() {
        return Ok(None);
    }
    let started = Timestamp::now();
    let result = settled(Restic::new(destination, locations).forget(
        &config.machine,
        &pair.set,
        &destination.keep,
        on_activity,
    ));
    record_task(&mut pair.forget, started, &result);
    state.write_pair(lock, pair)?;
    Ok(Some(result))
}

/// Runs `restic prune` and records it. Callers check that it is due and not damaged.
pub fn prune(
    locations: &Locations,
    state: &StateDir,
    lock: &Lock,
    destination: &Destination,
    on_activity: &mut dyn FnMut(),
) -> anyhow::Result<TaskResult> {
    let started = Timestamp::now();
    let result = settled(Restic::new(destination, locations).prune(on_activity));
    let mut upkeep = state.upkeep(&destination.name)?;
    record_task(&mut upkeep.prune, started, &result);
    state.write_upkeep(lock, &upkeep)?;
    Ok(result)
}

/// Checks the cursor's bucket and records the verdict. A pass advances the cursor and clears
/// `damaged`; found errors set `damaged` and keep the cursor, so the check that clears it
/// re-reads the same data (D21). Returns the bucket read and the result.
pub fn check(
    locations: &Locations,
    state: &StateDir,
    lock: &Lock,
    destination: &Destination,
    on_activity: &mut dyn FnMut(),
) -> anyhow::Result<(u32, CheckResult)> {
    let started = Timestamp::now();
    let bucket = state.upkeep(&destination.name)?.cursor.bucket;
    let result = Restic::new(destination, locations)
        .check(bucket, on_activity)
        .unwrap_or_else(|e| CheckResult::Failed {
            failure: Failure::Other,
            cause: format!("{e:#}"),
        });
    let mut upkeep = state.upkeep(&destination.name)?;
    let task = &mut upkeep.check;
    task.last_attempt = Some(started);
    let now = Timestamp::now();
    match &result {
        CheckResult::Passed => {
            succeed(task, now);
            upkeep.damaged = None;
            let cursor = &mut upkeep.cursor;
            if cursor.bucket >= crate::restic::CHECK_BUCKETS {
                cursor.bucket = 1;
                cursor.cycle += 1;
            } else {
                cursor.bucket += 1;
            }
        }
        CheckResult::Damaged { cause } => {
            // The check itself ran to a verdict; the repository is what failed.
            succeed(task, now);
            let since = upkeep.damaged.as_ref().map_or(now, |d| d.since);
            upkeep.damaged = Some(Damaged {
                since,
                cause: cause.clone(),
            });
        }
        CheckResult::Failed { failure, cause } => fail(task, now, *failure, cause),
        CheckResult::Interrupted => after_attempt(&mut task.retry, now, End::Interrupted),
    }
    state.write_upkeep(lock, &upkeep)?;
    Ok((bucket, result))
}

/// Records a task the daemon's watchdog killed: its worker could not record it. Counts as a
/// real failure, so repeated hangs alert.
pub fn record_hung(
    state: &StateDir,
    lock: &Lock,
    destination: &str,
    task: &Task,
    started: Timestamp,
    cause: &str,
) -> anyhow::Result<()> {
    let now = Timestamp::now();
    match task {
        Task::Backup(set) | Task::Forget(set) => {
            let mut pair = state.pair(set, destination)?;
            if matches!(task, Task::Forget(_)) {
                pair.forget.last_attempt = Some(started);
                fail(&mut pair.forget, now, Failure::Hung, cause);
            } else {
                pair.first_seen.get_or_insert(started);
                pair.last_attempt = Some(Attempt {
                    started,
                    finished: now,
                    outcome: Outcome::Failed,
                    failure: Some(Failure::Hung),
                    exit_code: None,
                    cause: Some(cause.to_owned()),
                    problems: Vec::new(),
                    problems_total: 0,
                    summary: None,
                });
                after_attempt(&mut pair.retry, now, End::Failed(Failure::Hung));
            }
            state.write_pair(lock, &pair)
        }
        Task::Prune | Task::Check => {
            let mut upkeep = state.upkeep(destination)?;
            let record = if *task == Task::Prune {
                &mut upkeep.prune
            } else {
                &mut upkeep.check
            };
            record.last_attempt = Some(started);
            fail(record, now, Failure::Hung, cause);
            state.write_upkeep(lock, &upkeep)
        }
    }
}

/// A restic that cannot start is a recorded failure, not an error that skips recording.
fn settled(result: anyhow::Result<TaskResult>) -> TaskResult {
    result.unwrap_or_else(|e| TaskResult::Failed {
        failure: Failure::Other,
        cause: format!("{e:#}"),
    })
}

fn record_task(task: &mut TaskRecord, started: Timestamp, result: &TaskResult) {
    task.last_attempt = Some(started);
    let now = Timestamp::now();
    match result {
        TaskResult::Done { .. } => succeed(task, now),
        TaskResult::Failed { failure, cause } => fail(task, now, *failure, cause),
        TaskResult::Interrupted => after_attempt(&mut task.retry, now, End::Interrupted),
    }
}

fn succeed(task: &mut TaskRecord, now: Timestamp) {
    task.last_complete = Some(now);
    task.error = None;
    after_attempt(&mut task.retry, now, End::Success);
}

fn fail(task: &mut TaskRecord, now: Timestamp, failure: Failure, cause: &str) {
    task.error = Some(TaskError {
        failure,
        cause: cause.to_owned(),
    });
    after_attempt(&mut task.retry, now, End::Failed(failure));
}
