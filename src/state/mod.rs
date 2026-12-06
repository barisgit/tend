//! tend's state directory (`~/.local/state/tend/`): one writer per file, atomic writes.
//!
//! | File | Writer (lock held) |
//! |---|---|
//! | `sets/<set>.json`, `sets/<set>.exclude` | the walk of that set (`sets/<set>.lock`) |
//! | `pairs/<set>@<dest>.json` | the backup of that set to that destination (`pairs/<set>@<dest>.lock`) |
//!
//! Every write is temp file, fsync, rename; readers take no lock.

mod records;

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use records::{Attempt, PairRecord, SetRecord, SnapshotRef};

/// The state directory.
#[derive(Debug, Clone)]
pub struct StateDir {
    root: PathBuf,
}

/// An exclusive lock held until dropped.
pub struct Lock {
    _file: File,
}

impl StateDir {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn exclude_file(&self, set: &str) -> PathBuf {
        self.root.join("sets").join(format!("{set}.exclude"))
    }

    /// Locks a set's walk records; fails at once when another tend holds it.
    pub fn lock_set(&self, set: &str) -> anyhow::Result<Lock> {
        Self::lock(&self.root.join("sets").join(format!("{set}.lock")), set)
    }

    /// Locks one (set, destination) backup; fails at once when another tend holds it.
    pub fn lock_pair(&self, set: &str, destination: &str) -> anyhow::Result<Lock> {
        let name = format!("{set}@{destination}");
        Self::lock(&self.root.join("pairs").join(format!("{name}.lock")), &name)
    }

    /// Writes a set's exclude file and record. Requires the set's lock.
    pub fn write_set(
        &self,
        _lock: &Lock,
        set: &str,
        exclude_file: &str,
        record: &SetRecord,
    ) -> anyhow::Result<()> {
        write_atomic(&self.exclude_file(set), exclude_file.as_bytes())?;
        write_json(&self.set_path(set), record)
    }

    pub fn read_set(&self, set: &str) -> anyhow::Result<Option<SetRecord>> {
        read_json(&self.set_path(set))
    }

    /// Writes a pair's record. Requires the pair's lock.
    pub fn write_pair(&self, _lock: &Lock, record: &PairRecord) -> anyhow::Result<()> {
        write_json(&self.pair_path(&record.set, &record.destination), record)
    }

    pub fn read_pair(&self, set: &str, destination: &str) -> anyhow::Result<Option<PairRecord>> {
        read_json(&self.pair_path(set, destination))
    }

    fn set_path(&self, set: &str) -> PathBuf {
        self.root.join("sets").join(format!("{set}.json"))
    }

    fn pair_path(&self, set: &str, destination: &str) -> PathBuf {
        self.root
            .join("pairs")
            .join(format!("{set}@{destination}.json"))
    }

    fn lock(path: &Path, what: &str) -> anyhow::Result<Lock> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        if file.try_lock().is_err() {
            bail!(
                "another tend process is working on {what} ({})",
                path.display()
            );
        }
        Ok(Lock { _file: file })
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
    let mut file =
        File::create(&temp).with_context(|| format!("cannot write {}", temp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path).with_context(|| format!("cannot replace {}", path.display()))
}
