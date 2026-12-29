//! The hold: `removed/<id>/` in the state directory, one folder per removal, with the moved
//! `object` and a receipt written before it moved.
//!
//! It is apart from cleanup's quarantine, whose recovery deletes what a pass left there: nothing
//! touches what is held here but the restore and the purge the user asks for. A purge first leaves
//! a `purging` file, so one that was interrupted shows as such, and only another purge goes on.

use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::fact::Fact;
use super::place::Identity;
use super::tree;
use crate::clean::{self, OpenFiles};
use crate::presence;
use crate::walk;

const OBJECT: &str = "object";
const RECEIPT: &str = "receipt.json";
const PURGING: &str = "purging";

/// What was removed. Its device is not part of it: the number may change when the machine starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Receipt {
    path: PathBuf,
    bytes: u64,
    removed_at: Timestamp,
    ino: u64,
    born: u64,
    facts: Vec<Fact>,
}

/// One removal in the hold.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: String,
    /// Where it was; empty when its receipt cannot be read.
    pub path: PathBuf,
    /// Allocated bytes at the removal.
    pub bytes: u64,
    /// Those still held; `None` when unknown.
    pub bytes_left: Option<u64>,
    /// Where they are now.
    pub held_path: PathBuf,
    pub removed_at: Option<Timestamp>,
    pub status: Status,
    /// What the user saw and accepted, then what is wrong with the item if anything.
    pub facts: Vec<Fact>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Held,
    /// A purge deleted some of it.
    Partial,
    NeedsInspection,
}

/// How a purge ended.
pub enum Purged {
    Gone,
    /// Why some of it is left.
    Partial(String),
}

/// What could not be moved in.
pub enum Refusal {
    /// Another object was at the path; it is back there.
    OtherObject,
    Failed(anyhow::Error),
}

pub struct Hold {
    dir: PathBuf,
}

impl Hold {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Moves `path` in and returns its id. The caller holds the cleanup lock and has checked that
    /// `object` is there and may go.
    pub fn take(
        &self,
        path: &Path,
        object: Identity,
        bytes: u64,
        facts: Vec<Fact>,
    ) -> Result<String, Refusal> {
        let removed_at = Timestamp::now();
        let receipt = Receipt {
            path: path.to_path_buf(),
            bytes,
            removed_at,
            ino: object.ino,
            born: object.born,
            facts,
        };
        let folder = self.folder(&receipt).map_err(Refusal::Failed)?;
        let object_path = folder.join(OBJECT);
        if let Err(e) = clean::hold(path, &object_path) {
            // The receipt names nothing yet.
            let _ = fs::remove_dir_all(&folder);
            return Err(Refusal::Failed(
                anyhow::Error::new(e).context(format!("cannot move {}", path.display())),
            ));
        }
        let moved = object_path.symlink_metadata().map(|m| Identity::of(&m));
        if moved.is_ok_and(|moved| moved == object) {
            // Without this a crash could lose the move, not the object.
            let _ = sync(&folder).and_then(|()| path.parent().map_or(Ok(()), sync));
            return Ok(folder
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned());
        }
        if let Err(e) = clean::restore_to(&object_path, path) {
            return Err(Refusal::Failed(anyhow::Error::new(e).context(format!(
                "another object than the one checked was moved to {} and cannot go back",
                object_path.display()
            ))));
        }
        let _ = fs::remove_dir_all(&folder);
        Err(Refusal::OtherObject)
    }

    /// A new folder in the hold with the receipt, both on disk before anything moves.
    fn folder(&self, receipt: &Receipt) -> anyhow::Result<PathBuf> {
        let make = || -> anyhow::Result<PathBuf> {
            fs::create_dir_all(&self.dir)?;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
            let folder = tempfile::Builder::new()
                .prefix(&receipt.removed_at.strftime("%Y%m%dT%H%M%S-").to_string())
                .tempdir_in(&self.dir)?;
            create(
                &folder.path().join(RECEIPT),
                &serde_json::to_vec_pretty(receipt)?,
            )?;
            sync(folder.path())?;
            sync(&self.dir)?;
            Ok(folder.keep())
        };
        make().with_context(|| format!("cannot write a receipt in {}", self.dir.display()))
    }

    /// Everything in the hold, the oldest first.
    pub fn items(&self) -> anyhow::Result<Vec<Item>> {
        let shown = || format!("cannot read {}", self.dir.display());
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(shown),
        };
        let mut items = Vec::new();
        for entry in entries {
            let entry = entry.with_context(shown)?;
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                items.extend(self.item(&entry.file_name().to_string_lossy()));
            }
        }
        items.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(items)
    }

    /// The item with this id; `None` when nothing is held under it.
    pub fn item(&self, id: &str) -> Option<Item> {
        // An id is one folder name, never a way out of the hold.
        if id.is_empty() || id.starts_with('.') || id.contains('/') {
            return None;
        }
        let folder = self.dir.join(id);
        folder
            .symlink_metadata()
            .ok()
            .filter(fs::Metadata::is_dir)?;
        let object = folder.join(OBJECT);
        let held = presence::look(&object);
        let receipt = match read(&folder) {
            Ok(Some(receipt)) => receipt,
            // Interrupted before a removal began or after a purge was done.
            Ok(None) if matches!(held, Ok(None)) => return None,
            other => {
                let why = other
                    .err()
                    .map_or_else(|| "is missing".to_owned(), |e| format!("{e:#}"));
                return Some(Item {
                    id: id.to_owned(),
                    path: PathBuf::new(),
                    bytes: 0,
                    bytes_left: None,
                    held_path: object,
                    removed_at: None,
                    status: Status::NeedsInspection,
                    facts: vec![inspect(format!("the receipt cannot be read: {why}"))],
                });
            }
        };
        let mut item = Item {
            id: id.to_owned(),
            path: receipt.path.clone(),
            bytes: receipt.bytes,
            bytes_left: Some(receipt.bytes),
            held_path: object.clone(),
            removed_at: Some(receipt.removed_at),
            status: Status::Held,
            facts: receipt.facts.clone(),
        };
        if folder.join(PURGING).symlink_metadata().is_ok() {
            item.status = Status::Partial;
            item.bytes_left = held.map(|_| walk::du(&object)).ok();
            return Some(item);
        }
        let problem = match held {
            Ok(Some(meta)) if receipt.names(&meta) => return Some(item),
            Ok(Some(_)) => {
                item.bytes_left = None;
                format!("{} is not what was removed", object.display())
            }
            Ok(None) => {
                item.bytes_left = Some(0);
                let back = receipt
                    .path
                    .symlink_metadata()
                    .is_ok_and(|m| receipt.names(&m));
                let back = if back { "; it is where it was" } else { "" };
                format!("nothing is held here{back}")
            }
            Err(e) => {
                item.bytes_left = None;
                e.to_string()
            }
        };
        item.status = Status::NeedsInspection;
        item.facts.push(inspect(problem));
        Some(item)
    }

    /// Moves a held item back to where it was. The caller holds the cleanup lock.
    pub fn restore(&self, item: &Item) -> anyhow::Result<()> {
        let folder = self.dir.join(&item.id);
        let object = folder.join(OBJECT);
        match item.status {
            Status::Held => {}
            Status::Partial => bail!(
                "some of it was already deleted; the rest is {}",
                object.display()
            ),
            Status::NeedsInspection => bail!("{}", item.problem()),
        }
        let parent = item.path.parent().context("it has no parent directory")?;
        if !presence::look(parent)?.is_some_and(|m| m.is_dir()) {
            let parent = parent.display();
            match self.holding(item)? {
                Some(above) => bail!(
                    "its folder {parent} was removed too: restore {} ({}) first",
                    above.id,
                    above.path.display()
                ),
                None => bail!("its folder {parent} is gone; create it to restore into it"),
            }
        }
        clean::restore_to(&object, &item.path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                anyhow::anyhow!("something is at its path again; it is not replaced")
            } else {
                anyhow::Error::new(e).context("cannot move it back")
            }
        })?;
        sync(parent)?;
        // Nothing is held any more; a leftover receipt only says so.
        let _ = fs::remove_dir_all(&folder);
        Ok(())
    }

    /// The other held item that `item` was in.
    fn holding(&self, item: &Item) -> anyhow::Result<Option<Item>> {
        let above = |other: &Item| {
            other.status == Status::Held
                && other.id != item.id
                && item.path.starts_with(&other.path)
        };
        Ok(self.items()?.into_iter().rfind(above))
    }

    /// Deletes a held item for good. The caller holds the cleanup lock.
    pub fn purge(&self, item: &Item, open: &Result<OpenFiles, String>) -> anyhow::Result<Purged> {
        let folder = self.dir.join(&item.id);
        let object = folder.join(OBJECT);
        if presence::look(&object)?.is_some() {
            ensure!(item.status != Status::NeedsInspection, "{}", item.problem());
            let open = open.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(file) = open.under(&object) {
                bail!("{} is open", file.display());
            }
            let locked = tree::locked(&object).map_err(anyhow::Error::msg)?;
            let intent = folder.join(PURGING);
            if !intent.try_exists()? {
                create(&intent, b"")?;
                sync(&folder)?;
            }
            for dir in locked {
                // Without it the deletion says what it could not do.
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
            let removal = clean::remove_tree(&object);
            if !removal.errors.is_empty() {
                return Ok(Purged::Partial(removal.errors.join("; ")));
            }
        } else {
            ensure!(item.removed_at.is_some(), "{}", item.problem());
        }
        fs::remove_dir_all(&folder)
            .with_context(|| format!("it is deleted, but not {}", folder.display()))?;
        sync(&self.dir)?;
        Ok(Purged::Gone)
    }
}

impl Receipt {
    fn names(&self, meta: &fs::Metadata) -> bool {
        let object = Identity::of(meta);
        (object.ino, object.born) == (self.ino, self.born)
    }
}

impl Item {
    /// What is wrong with an item that needs a look.
    pub fn problem(&self) -> &str {
        self.facts
            .last()
            .map_or("it needs a look", |fact| &fact.text)
    }
}

fn inspect(text: String) -> Fact {
    Fact::refuse("needs-inspection", text)
}

fn read(folder: &Path) -> anyhow::Result<Option<Receipt>> {
    match fs::read(folder.join(RECEIPT)) {
        Ok(text) => Ok(Some(serde_json::from_slice(&text)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn create(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn sync(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
