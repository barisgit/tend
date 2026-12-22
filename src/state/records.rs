//! The records stored in the state directory. Field names are a stable on-disk contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::Shrunk;
use crate::config::Mode;
use crate::restic::{Failure, Outcome, Problem, Summary};
use crate::walk::{Excluded, Included};

/// The latest walk of a set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetRecord {
    pub walked_at: Timestamp,
    pub duration_ms: u64,
    pub entries: u64,
    pub repositories: usize,
    pub excluded_count: usize,
    pub excluded_bytes: u64,
    pub exclude_file_bytes: usize,
    /// The largest excluded paths, largest first.
    pub largest: Vec<Excluded>,
    pub errors: Vec<String>,
    pub unnameable: Vec<PathBuf>,
    /// Allocated bytes backed up; `None` in records written before tend measured them.
    #[serde(default)]
    pub included_bytes: Option<u64>,
    /// The folders holding the most backed-up bytes, largest first.
    #[serde(default)]
    pub largest_included: Vec<Included>,
}

/// Backup and forget history of one (set, destination) pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairRecord {
    pub set: String,
    pub destination: String,
    /// When tend first attempted this pair; the overdue clock starts here until a backup
    /// completes.
    #[serde(default)]
    pub first_seen: Option<Timestamp>,
    pub last_attempt: Option<Attempt>,
    /// The newest snapshot written, complete or not.
    pub last_snapshot: Option<SnapshotRef>,
    /// The newest snapshot of a complete run.
    pub last_complete: Option<SnapshotRef>,
    /// Consecutive failed backups and when the next attempt may start.
    #[serde(default)]
    pub retry: Retry,
    /// `restic forget` for this set, run after each complete backup.
    #[serde(default)]
    pub forget: TaskRecord,
    /// Snapshots the last forget kept beyond the policy because they are the last to hold a
    /// root no longer backed up.
    #[serde(default, rename = "kept_for_removed_roots")]
    pub kept_for_roots: usize,
    /// Recent rule changes that took backed-up paths out of the backup, oldest first.
    #[serde(default)]
    pub shrunk: Vec<Shrunk>,
    /// Comparisons with the last compared backup put off since one was answered.
    #[serde(default)]
    pub comparison_postponed: Option<Postponed>,
}

impl PairRecord {
    pub fn new(set: &str, destination: &str) -> Self {
        Self {
            set: set.to_owned(),
            destination: destination.to_owned(),
            first_seen: None,
            last_attempt: None,
            last_snapshot: None,
            last_complete: None,
            retry: Retry::default(),
            forget: TaskRecord::default(),
            kept_for_roots: 0,
            shrunk: Vec::new(),
            comparison_postponed: None,
        }
    }

    /// Counts a comparison that got no answer. A network or lock failure counts toward no alert
    /// and hides no other cause.
    pub fn postpone_comparison(&mut self, at: Timestamp, failure: Failure, cause: &str) {
        let error = TaskError {
            failure,
            cause: cause.to_owned(),
        };
        let postponed = self.comparison_postponed.get_or_insert_with(|| Postponed {
            since: at,
            count: 0,
            failures: 0,
            error: error.clone(),
        });
        postponed.count += 1;
        if failure.escalates() {
            postponed.failures += 1;
        }
        if failure.escalates() || postponed.failures == 0 {
            postponed.error = error;
        }
    }
}

/// A run of comparisons without an answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Postponed {
    pub since: Timestamp,
    pub count: u32,
    /// Those of them that count toward an alert: not the network or a lock.
    pub failures: u32,
    pub error: TaskError,
}

/// One backup attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub started: Timestamp,
    pub finished: Timestamp,
    pub outcome: Outcome,
    /// Why a failed attempt failed; decides backoff and alerts.
    #[serde(default)]
    pub failure: Option<Failure>,
    pub exit_code: Option<i32>,
    pub cause: Option<String>,
    /// The first skipped paths that count against completeness.
    pub problems: Vec<Problem>,
    pub problems_total: usize,
    pub summary: Option<Summary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRef {
    pub at: Timestamp,
    pub id: String,
}

/// Failure bookkeeping shared by every scheduled task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry {
    /// Consecutive failures that count toward needs-you alerts (network and lock waits do not).
    pub failures: u32,
    /// The next attempt waits until then.
    pub not_before: Option<Timestamp>,
}

/// History of an upkeep task (forget, prune, check).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskRecord {
    pub last_attempt: Option<Timestamp>,
    pub last_complete: Option<Timestamp>,
    /// The last attempt's failure; `None` after a success.
    pub error: Option<TaskError>,
    pub retry: Retry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskError {
    pub failure: Failure,
    pub cause: String,
}

/// Destination-wide upkeep: prune, the rotating check, the restore drill and damage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpkeepRecord {
    pub destination: String,
    pub prune: TaskRecord,
    pub check: TaskRecord,
    pub cursor: CheckCursor,
    /// Set when a check or drill finds damage; forget and prune stop until each verifier
    /// that found it passes again.
    pub damaged: Option<Damaged>,
    #[serde(default)]
    pub drill: TaskRecord,
    /// The last drill that reached a verdict.
    #[serde(default)]
    pub last_drill: Option<DrillRecord>,
}

impl UpkeepRecord {
    pub fn new(destination: &str) -> Self {
        Self {
            destination: destination.to_owned(),
            prune: TaskRecord::default(),
            check: TaskRecord::default(),
            cursor: CheckCursor::default(),
            damaged: None,
            drill: TaskRecord::default(),
            last_drill: None,
        }
    }
}

/// Which `--read-data-subset=n/20` bucket the next check reads; advances only on a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCursor {
    /// 1..=20.
    pub bucket: u32,
    /// Completed passes over all buckets, plus one.
    pub cycle: u32,
}

impl Default for CheckCursor {
    fn default() -> Self {
        Self {
            bucket: 1,
            cycle: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Damaged {
    pub since: Timestamp,
    /// The latest finding.
    pub cause: String,
    /// Which verifiers found damage that has not passed since; `damaged` clears when this
    /// empties, so a check, blind to file contents, cannot clear what a drill found.
    #[serde(default = "found_by_check")]
    pub found_by: BTreeSet<Verifier>,
}

/// Records written before the drill existed were marked by a check.
fn found_by_check() -> BTreeSet<Verifier> {
    BTreeSet::from([Verifier::Check])
}

/// What can find damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verifier {
    Check,
    Drill,
}

/// A restore drill that reached a verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrillRecord {
    pub at: Timestamp,
    pub verdict: DrillVerdict,
    /// The first file that did not come back intact, and why.
    pub cause: Option<String>,
    /// One entry per set that had a snapshot to drill.
    pub sets: Vec<SetDrill>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DrillVerdict {
    /// Every unchanged sampled file came back byte for byte.
    Passed,
    /// Every sampled file changed since the snapshot or is gone: nothing was compared.
    Inconclusive,
    /// A file did not come back intact.
    Damaged,
}

/// One set's part of a drill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetDrill {
    pub set: String,
    /// The snapshot the sample was listed in; `None` when nothing was sampled.
    pub snapshot: Option<String>,
    /// Files sampled from the live tree; those not verified or damaged changed since the
    /// snapshot or are not in it.
    pub sampled: usize,
    /// Restored and byte-identical to the unchanged live file.
    pub verified: usize,
    /// Files that did not come back intact; the next drill samples them again.
    pub damaged: Vec<PathBuf>,
}

/// The daemon's own record: liveness, the last pass and which alerts it has sent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonRecord {
    pub pid: u32,
    pub started: Option<Timestamp>,
    pub last_pass: Option<Timestamp>,
    /// Why the last pass could not schedule anything (config errors), if it could not.
    pub blocked: Option<String>,
    /// Free bytes on the home volume at the last pass.
    pub free_bytes: Option<u64>,
    /// Alert key to when it was last delivered; keys of cleared alerts are removed.
    pub notified: BTreeMap<String, Timestamp>,
    /// Workers running at the last write, so a daemon that follows a killed one can stop them.
    #[serde(default)]
    pub workers: Vec<WorkerPid>,
}

/// A worker process the daemon started: what it works on (a destination's name) and its pid,
/// which is also its process group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerPid {
    pub label: String,
    pub pid: u32,
}

/// The last real cleanup pass (`clean/last.json`): what it removed, what failed, and how
/// often each failing rule has failed in a row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanRecord {
    pub started: Timestamp,
    pub finished: Timestamp,
    /// `manual`, `hourly` or `low-disk`.
    pub trigger: String,
    /// Free space was below the low-disk level when the pass planned.
    pub low_disk: bool,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub removed: usize,
    /// Allocated bytes removed, "up to": clones and hard links share blocks.
    pub freed_bytes: u64,
    pub restored: usize,
    pub failed: usize,
    /// Bytes only suggested (covered or without a signature): what the user could free.
    pub suggested_bytes: u64,
    /// Findings G1 refused.
    pub refused: usize,
    /// Rules that failed in this pass, by name.
    pub rule_failures: BTreeMap<String, RuleFailure>,
    /// Declared commands that ran to completion in this pass.
    #[serde(default)]
    pub commands_ran: usize,
    /// Change in free bytes around this pass's runs, finished or not: approximate; `None` when
    /// free space could not be read around one of them.
    #[serde(default)]
    pub commands_freed_about: Option<i64>,
    /// Every declared command's schedule after the pass, by name.
    #[serde(default)]
    pub commands: BTreeMap<String, CommandRecord>,
    /// Entries left in the quarantine after the pass.
    pub quarantine: Vec<String>,
}

/// A declared command's state after a cleanup pass: its runs in the cleanup ledger and its
/// `due` function's error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandRecord {
    pub mode: Mode,
    pub last_run: Option<CommandRun>,
    /// Failed or timed-out runs in a row; interrupted runs leave it as it was.
    pub failures: u32,
    /// Why the last run failed, while it keeps failing.
    pub error: Option<String>,
    /// Failures hold it back until then.
    pub not_before: Option<Timestamp>,
    /// Its `due` function failed in this pass, so it did not run.
    #[serde(default)]
    pub due_error: Option<String>,
    /// Passes in a row its `due` failed.
    #[serde(default)]
    pub due_failures: u32,
}

/// One finished run of a declared command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    pub finished: Timestamp,
    /// Free space was below the low-disk level when it started.
    pub low_disk: bool,
    /// It exited 0 within its timeout.
    pub ok: bool,
}

/// A rule's failure and how many passes in a row it has failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleFailure {
    pub mode: Mode,
    pub error: String,
    pub passes: u32,
}
