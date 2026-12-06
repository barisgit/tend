//! The records stored in the state directory. Field names are a stable on-disk contract.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::restic::{Outcome, Problem, Summary};
use crate::walk::Excluded;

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
}

/// Backup history of one (set, destination) pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairRecord {
    pub set: String,
    pub destination: String,
    pub last_attempt: Option<Attempt>,
    /// The newest snapshot written, complete or not.
    pub last_snapshot: Option<SnapshotRef>,
    /// The newest snapshot of a complete run.
    pub last_complete: Option<SnapshotRef>,
}

/// One backup attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub started: Timestamp,
    pub finished: Timestamp,
    pub outcome: Outcome,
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
