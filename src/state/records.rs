//! The records stored in the state directory. Field names are a stable on-disk contract.

use std::collections::BTreeMap;
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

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
        }
    }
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

/// Destination-wide upkeep: prune, the rotating check and damage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpkeepRecord {
    pub destination: String,
    pub prune: TaskRecord,
    pub check: TaskRecord,
    pub cursor: CheckCursor,
    /// Set by a failed check; forget and prune stop until a check passes.
    pub damaged: Option<Damaged>,
}

impl UpkeepRecord {
    pub fn new(destination: &str) -> Self {
        Self {
            destination: destination.to_owned(),
            prune: TaskRecord::default(),
            check: TaskRecord::default(),
            cursor: CheckCursor::default(),
            damaged: None,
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
    pub cause: String,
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
    /// Entries left in the quarantine after the pass.
    pub quarantine: Vec<String>,
}

/// A rule's failure and how many passes in a row it has failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleFailure {
    pub mode: Mode,
    pub error: String,
    pub passes: u32,
}
