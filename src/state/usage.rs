//! The disk usage measurements (`usage.json`). Field names are a stable on-disk contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::TaskRecord;

/// The measurement task's history and the samples it kept, oldest first.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageRecord {
    pub task: TaskRecord,
    pub samples: Vec<UsageSample>,
}

/// One measurement of the usage roots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSample {
    pub at: Timestamp,
    pub duration_ms: u64,
    /// The roots as config.star names them.
    pub declared: Vec<PathBuf>,
    /// The roots measured: resolved, without those inside another.
    pub roots: Vec<PathBuf>,
    /// Declared roots that are missing, not a directory or not readable.
    pub unavailable: Vec<PathBuf>,
    /// Allocated bytes of all roots, each hard-linked file once.
    pub bytes: u64,
    pub entries: u64,
    /// Directories and entries that could not be read.
    pub unreadable: u64,
    /// The directories those were in; just the roots when there are too many to keep.
    pub unreadable_dirs: BTreeSet<PathBuf>,
    /// Folders passed over because macOS guards them with a privacy prompt.
    pub skipped: Vec<PathBuf>,
    pub volume: Option<UsageVolume>,
    /// The roots and every directory of at least `usage::THRESHOLD`, with all it holds.
    pub dirs: BTreeMap<PathBuf, u64>,
    /// Directories an earlier sample holds that are still there but too small for `dirs`.
    pub shrunk: BTreeSet<PathBuf>,
}

/// The volume holding the home folder, in bytes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct UsageVolume {
    pub used: u64,
    pub free: u64,
    /// How much of `used` the sample's roots account for.
    pub measured: u64,
}
