//! tend's state directory (`~/.local/state/tend/`): one writer per file, atomic writes.
//!
//! | File | Writer (lock held) |
//! |---|---|
//! | `sets/<set>.json` | a walk of that set (`sets/<set>.lock`, waited for) |
//! | `dests/<dest>/sets/<set>.json`, `.exclude`, `.selection` | work on that destination (`dests/<dest>/lock`) |
//! | `dests/<dest>/upkeep.json` | work on that destination (`dests/<dest>/lock`) |
//! | `dests/<dest>/drill/` (scratch, removed after each drill) | the restore drill (`dests/<dest>/lock`) |
//! | `archive-error.json` | archive pass or watchdog (`clean/lock`) |
//! | `daemon.json` | the daemon (`daemon.lock`) |
//! | `usage.json` | a disk usage measurement (`usage.lock`) |
//! | `clean/last.json`, `clean/ledger.jsonl`, `clean/quarantine/` (`Locations::quarantine_dir`) | a real cleanup pass (`clean/lock`) |
//! | `removed/<id>/` (`Locations::removed_dir`) | a removal by hand, its restore or purge (`clean/lock`) |
//!
//! Every destination's backups and upkeep run under its one lock, so restic's exclusive
//! `prune` and `check` never overlap a backup there, while destinations never wait for each
//! other. Every write is temp file, fsync, rename; readers take no lock.

mod records;
mod selection;
mod usage;

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use records::{
    Attempt, CheckCursor, CleanRecord, CommandRecord, CommandRun, DaemonRecord, Damaged,
    DrillRecord, DrillVerdict, PairRecord, Retry, RuleFailure, SetDrill, SetRecord, SnapshotRef,
    TaskError, TaskRecord, UpkeepRecord, Verifier, WorkerPid,
};
pub use selection::{Baseline, Change, LostPath, Shrunk};
pub use usage::{UsageRecord, UsageSample, UsageVolume};

/// Use the same clock as the watchdog, not the filesystem's coarse modification time.
#[derive(Serialize, serde::Deserialize)]
struct ArchiveOutcome {
    recorded: SystemTime,
    error: Option<String>,
}

/// The state directory.
#[derive(Debug, Clone)]
pub struct StateDir {
    root: PathBuf,
}

/// An exclusive lock held until dropped.
pub struct Lock {
    _file: File,
}

/// Why a lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process holds it.
    Busy(String),
    Io(anyhow::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(what) => write!(f, "another tend process is working on {what}"),
            Self::Io(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for LockError {}

impl StateDir {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The exclude file a destination's backup of `set` hands restic.
    pub fn exclude_file(&self, destination: &str, set: &str) -> PathBuf {
        self.dest_dir(destination)
            .join("sets")
            .join(format!("{set}.exclude"))
    }

    /// The restore drill's scratch directory for a destination. Under the state directory,
    /// which every walk excludes and no backup root may hold (`root-holds-quarantine`).
    pub fn drill_dir(&self, destination: &str) -> PathBuf {
        self.dest_dir(destination).join("drill")
    }

    /// Locks a set's walk record, waiting for another walk of it to finish.
    pub fn lock_set(&self, set: &str) -> anyhow::Result<Lock> {
        let file = open_lock(&self.root.join("sets").join(format!("{set}.lock")))?;
        file.lock()
            .with_context(|| format!("cannot lock the walk record of set {set}"))?;
        Ok(Lock { _file: file })
    }

    /// Locks a destination for backups and upkeep; fails at once when another tend holds it.
    pub fn lock_destination(&self, destination: &str) -> Result<Lock, LockError> {
        try_lock(
            &self.dest_dir(destination).join("lock"),
            &format!("destination {destination}"),
        )
    }

    /// Locks the daemon's record; held for the daemon's lifetime (single instance).
    pub fn lock_daemon(&self) -> Result<Lock, LockError> {
        try_lock(&self.root.join("daemon.lock"), "the daemon")
    }

    /// Whether a daemon holds its lock right now.
    pub fn daemon_running(&self) -> bool {
        matches!(self.lock_daemon(), Err(LockError::Busy(_)))
    }

    /// Writes a set's walk record. Requires the set's lock.
    pub fn write_set(&self, _lock: &Lock, set: &str, record: &SetRecord) -> anyhow::Result<()> {
        write_json(&self.set_path(set), record)
    }

    pub fn read_set(&self, set: &str) -> anyhow::Result<Option<SetRecord>> {
        read_json(&self.set_path(set))
    }

    /// Writes the exclude file for a destination's backup of a set. Requires the destination's
    /// lock.
    pub fn write_exclude(
        &self,
        _lock: &Lock,
        destination: &str,
        set: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        write_atomic(&self.exclude_file(destination, set), text.as_bytes())
    }

    /// Writes a pair's record. Requires the destination's lock.
    pub fn write_pair(&self, _lock: &Lock, record: &PairRecord) -> anyhow::Result<()> {
        write_json(&self.pair_path(&record.set, &record.destination), record)
    }

    pub fn read_pair(&self, set: &str, destination: &str) -> anyhow::Result<Option<PairRecord>> {
        read_json(&self.pair_path(set, destination))
    }

    /// A pair's record, or a fresh one when it has never run.
    pub fn pair(&self, set: &str, destination: &str) -> anyhow::Result<PairRecord> {
        Ok(self
            .read_pair(set, destination)?
            .unwrap_or_else(|| PairRecord::new(set, destination)))
    }

    /// Writes what a pair's last compared backup selected. Requires the destination's lock.
    pub fn write_baseline(
        &self,
        _lock: &Lock,
        destination: &str,
        set: &str,
        baseline: &Baseline,
    ) -> anyhow::Result<()> {
        write_json(&self.baseline_path(destination, set), baseline)
    }

    /// A baseline that does not parse counts as none, so the next comparison replaces it:
    /// failing on it would repeat at every backup. One that cannot be read is an error.
    pub fn read_baseline(&self, destination: &str, set: &str) -> anyhow::Result<Option<Baseline>> {
        read_json(&self.baseline_path(destination, set)).or_else(|e| {
            if e.is::<serde_json::Error>() {
                Ok(None)
            } else {
                Err(e)
            }
        })
    }

    /// Writes a destination's upkeep record. Requires the destination's lock.
    pub fn write_upkeep(&self, _lock: &Lock, record: &UpkeepRecord) -> anyhow::Result<()> {
        write_json(
            &self.dest_dir(&record.destination).join("upkeep.json"),
            record,
        )
    }

    /// A destination's upkeep record, or a fresh one when nothing has run.
    pub fn upkeep(&self, destination: &str) -> anyhow::Result<UpkeepRecord> {
        Ok(read_json(&self.dest_dir(destination).join("upkeep.json"))?
            .unwrap_or_else(|| UpkeepRecord::new(destination)))
    }

    /// Writes the daemon's record. Requires the daemon's lock.
    pub fn write_daemon(&self, _lock: &Lock, record: &DaemonRecord) -> anyhow::Result<()> {
        write_json(&self.root.join("daemon.json"), record)
    }

    pub fn read_daemon(&self) -> anyhow::Result<Option<DaemonRecord>> {
        read_json(&self.root.join("daemon.json"))
    }

    /// Cleanup's append-only ledger of deletions (`clean::quarantine`).
    pub fn ledger_file(&self) -> PathBuf {
        self.clean_dir().join("ledger.jsonl")
    }

    fn clean_dir(&self) -> PathBuf {
        self.root.join("clean")
    }

    /// Failed archive attempts remain visible until the next successful pass.
    pub fn archive_error(&self, enabled: bool) -> anyhow::Result<Option<String>> {
        if !enabled {
            return Ok(None);
        }
        Ok(
            read_json::<ArchiveOutcome>(&self.root.join("archive-error.json"))?
                .and_then(|r| r.error),
        )
    }

    pub fn record_archive(&self, _lock: &Lock, error: Option<&str>) -> anyhow::Result<()> {
        write_json(
            &self.root.join("archive-error.json"),
            &ArchiveOutcome {
                recorded: SystemTime::now(),
                error: error.map(str::to_owned),
            },
        )
    }

    /// Records the failure of an archive pass that ended at `ended` without recording its
    /// own result, unless a pass recorded after that: a late report never hides a newer one.
    /// Returns whether it was recorded.
    pub fn record_archive_ended(
        &self,
        lock: &Lock,
        error: &str,
        ended: SystemTime,
    ) -> anyhow::Result<bool> {
        let path = self.root.join("archive-error.json");
        if read_json::<ArchiveOutcome>(&path)?.is_some_and(|r| r.recorded >= ended) {
            return Ok(false);
        }
        self.record_archive(lock, Some(error))?;
        Ok(true)
    }

    /// Locks cleanup; fails at once when another tend process is cleaning.
    pub fn lock_clean(&self) -> Result<Lock, LockError> {
        try_lock(&self.clean_dir().join("lock"), "cleanup")
    }

    /// Writes the last cleanup pass's record. Requires the cleanup lock.
    pub fn write_clean(&self, _lock: &Lock, record: &CleanRecord) -> anyhow::Result<()> {
        write_json(&self.clean_dir().join("last.json"), record)
    }

    pub fn read_clean(&self) -> anyhow::Result<Option<CleanRecord>> {
        read_json(&self.clean_dir().join("last.json"))
    }

    /// Locks the disk usage measurement; fails at once when another tend process measures.
    pub fn lock_usage(&self) -> Result<Lock, LockError> {
        try_lock(&self.root.join("usage.lock"), "the disk usage measurement")
    }

    /// Whether a disk usage measurement runs right now.
    pub fn measuring(&self) -> bool {
        matches!(self.lock_usage(), Err(LockError::Busy(_)))
    }

    /// Writes the disk usage record. Requires its lock.
    pub fn write_usage(&self, _lock: &Lock, record: &UsageRecord) -> anyhow::Result<()> {
        write_json(&self.root.join("usage.json"), record)
    }

    /// The disk usage record. One that is missing or cannot be read counts as empty, so the
    /// next measurement replaces it: it holds nothing that measuring does not bring back.
    pub fn read_usage(&self) -> UsageRecord {
        read_json(&self.root.join("usage.json"))
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    fn set_path(&self, set: &str) -> PathBuf {
        self.root.join("sets").join(format!("{set}.json"))
    }

    fn dest_dir(&self, destination: &str) -> PathBuf {
        self.root.join("dests").join(destination)
    }

    fn baseline_path(&self, destination: &str, set: &str) -> PathBuf {
        self.dest_dir(destination)
            .join("sets")
            .join(format!("{set}.selection"))
    }

    fn pair_path(&self, set: &str, destination: &str) -> PathBuf {
        self.dest_dir(destination)
            .join("sets")
            .join(format!("{set}.json"))
    }
}

fn open_lock(path: &Path) -> anyhow::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

fn try_lock(path: &Path, what: &str) -> Result<Lock, LockError> {
    let file = open_lock(path).map_err(LockError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { _file: file }),
        Err(fs::TryLockError::WouldBlock) => Err(LockError::Busy(what.to_owned())),
        Err(fs::TryLockError::Error(e)) => Err(LockError::Io(
            anyhow::Error::new(e).context(format!("cannot lock {}", path.display())),
        )),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("cannot parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Temp file in the same directory, fsync, rename: readers see the old or the new file.
fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("state path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let name = path.file_name().context("state path has no file name")?;
    let temp = dir.join(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let write = || {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    };
    write().map_err(|e| {
        // On a full disk, what was written of it takes the space cleanup needs for its ledger.
        let _ = fs::remove_file(&temp);
        anyhow::Error::new(e).context(format!("cannot write {}", path.display()))
    })
}
