//! When each task is due, and how an attempt's end moves its retry state.

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::config::Destination;
use crate::restic::{Failure, Outcome};
use crate::state::{PairRecord, Retry, TaskRecord, UpkeepRecord};

/// Prune cadence; fixed.
pub const PRUNE_EVERY: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Rotating check cadence; fixed.
pub const CHECK_EVERY: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Restore drill cadence; fixed, the same as the check's, so the drill follows it.
pub const DRILL_EVERY: SignedDuration = CHECK_EVERY;
/// Waits after the 1st, 2nd and 3rd-or-later consecutive real failure.
const BACKOFF: [SignedDuration; 3] = [
    SignedDuration::from_mins(15),
    SignedDuration::from_hours(1),
    SignedDuration::from_hours(6),
];
/// Wait after a network or lock failure; these never escalate.
const RETRY_WAIT: SignedDuration = SignedDuration::from_mins(15);
/// A pair is overdue when its last complete backup is older than this many intervals.
const OVERDUE_INTERVALS: i32 = 2;

/// How an attempt ended, as far as scheduling cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Success,
    Failed(Failure),
    /// Stopped by the user or the daemon shutting down: retried at the next pass.
    Interrupted,
}

impl End {
    /// Only a complete backup succeeds for scheduling. An incomplete one (restic skipped
    /// paths it could not read) is a real failure: retried after the backoff and alerted as
    /// failing when it repeats, so a skipped file never waits a whole interval unnoticed.
    pub fn of_backup(outcome: Outcome, failure: Option<Failure>) -> Self {
        match outcome {
            Outcome::Complete => Self::Success,
            Outcome::Incomplete => Self::Failed(Failure::Other),
            Outcome::Interrupted => Self::Interrupted,
            Outcome::Failed => Self::Failed(failure.unwrap_or(Failure::Other)),
        }
    }
}

/// Records the end of an attempt that finished at `finished`.
pub fn after_attempt(retry: &mut Retry, finished: Timestamp, end: End) {
    match end {
        End::Success => *retry = Retry::default(),
        End::Failed(failure) if failure.escalates() => {
            retry.failures += 1;
            let step = usize::try_from(retry.failures - 1)
                .unwrap_or(usize::MAX)
                .min(BACKOFF.len() - 1);
            retry.not_before = Some(finished + BACKOFF[step]);
        }
        End::Failed(_) => retry.not_before = Some(finished + RETRY_WAIT),
        End::Interrupted => retry.not_before = None,
    }
}

/// When a task with this basis (its last success) and interval may next start. `None` means
/// now: it never succeeded and is not backing off.
pub fn next_due(
    basis: Option<Timestamp>,
    interval: SignedDuration,
    retry: &Retry,
) -> Option<Timestamp> {
    let by_age = basis.map(|at| at + interval);
    match (by_age, retry.not_before) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

pub fn is_due(next: Option<Timestamp>, now: Timestamp) -> bool {
    next.is_none_or(|at| now >= at)
}

/// A backup is due by the age of the pair's last complete snapshot, or earlier when an
/// incomplete or failed attempt's backoff ends.
pub fn backup_next(pair: &PairRecord, every: SignedDuration) -> Option<Timestamp> {
    next_due(
        pair.last_complete.as_ref().map(|s| s.at),
        every,
        &pair.retry,
    )
}

/// Prune is weekly, unless [`holds`] holds it.
pub fn prune_next(upkeep: &UpkeepRecord) -> Option<Timestamp> {
    task_next(&upkeep.prune, PRUNE_EVERY)
}

/// The rotating check is weekly, unless [`holds`] holds it; after it finds damage, the next one waits a week too unless
/// the user runs `tend check` after repairing.
pub fn check_next(upkeep: &UpkeepRecord) -> Option<Timestamp> {
    task_next(&upkeep.check, CHECK_EVERY)
}

/// The restore drill is weekly and runs after the check; [`holds`] holds it as it holds the
/// check.
pub fn drill_next(upkeep: &UpkeepRecord) -> Option<Timestamp> {
    task_next(&upkeep.drill, DRILL_EVERY)
}

fn task_next(task: &TaskRecord, interval: SignedDuration) -> Option<Timestamp> {
    next_due(task.last_complete, interval, &task.retry)
}

/// Age of the pair's last complete backup (or, before one exists, of its first attempt) when
/// it exceeds two intervals.
pub fn overdue(pair: &PairRecord, every: SignedDuration, now: Timestamp) -> Option<SignedDuration> {
    let basis = pair
        .last_complete
        .as_ref()
        .map(|c| c.at)
        .or(pair.first_seen)?;
    let age = now.duration_since(basis);
    (age > every * OVERDUE_INTERVALS).then_some(age)
}

/// What one destination should do now.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Sets whose backup here is due.
    pub backups: Vec<String>,
    pub prune: bool,
    pub check: bool,
    pub drill: bool,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.backups.is_empty() && !self.prune && !self.check && !self.drill
    }
}

/// Why prune or check waits whatever its age.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Hold {
    /// A backup here has never written a snapshot, or its last attempt wrote none.
    Backups,
    /// A check or drill found damage: prune pauses until the user repairs.
    Damaged,
}

impl Hold {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Backups => "waits for backups",
            Self::Damaged => "paused: damaged",
        }
    }
}

/// What holds a destination's prune and check (and the drill, held like the check); `None`
/// lets them run when due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holds {
    pub prune: Option<Hold>,
    pub check: Option<Hold>,
}

/// Prune and check wait while any backup here (`pairs` holds one record per set that backs
/// up here) has never written a snapshot or its last attempt wrote none: they would fail for
/// the same cause, and they take exclusive locks. An incomplete backup does not hold them: an
/// unreadable local file says nothing about the repository. Prune also waits while damaged.
pub fn holds(pairs: &[PairRecord], upkeep: &UpkeepRecord) -> Holds {
    let backups = !pairs.iter().all(|pair| {
        pair.last_snapshot.is_some()
            && pair
                .last_attempt
                .as_ref()
                .is_some_and(|a| a.outcome != Outcome::Failed)
    });
    let check = backups.then_some(Hold::Backups);
    Holds {
        prune: upkeep.damaged.as_ref().map(|_| Hold::Damaged).or(check),
        check,
    }
}

/// Decides a destination's due work from its records and [`holds`].
pub fn plan(
    destination: &Destination,
    pairs: &[PairRecord],
    upkeep: &UpkeepRecord,
    now: Timestamp,
) -> Plan {
    let backups = pairs
        .iter()
        .filter(|pair| is_due(backup_next(pair, destination.every), now))
        .map(|pair| pair.set.clone())
        .collect();
    let held = holds(pairs, upkeep);
    Plan {
        backups,
        prune: held.prune.is_none() && is_due(prune_next(upkeep), now),
        check: held.check.is_none() && is_due(check_next(upkeep), now),
        drill: held.check.is_none() && is_due(drill_next(upkeep), now),
    }
}
