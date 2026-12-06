//! G5: the quarantine and its ledger. Every deletion is an intent line, a rename into the
//! tend-owned quarantine on the same volume, a fresh look for open files, then removal or a
//! rename back, and a completion line. [`Quarantine::recover`] finishes, at every cleanup
//! start, intents a crash left without a completion.
//!
//! The ledger (`clean/ledger.jsonl`) is append-only JSON lines, a stable on-disk contract:
//! `{"at", "id", "event": "intent", "rule", "path"}`, then one of `removed` (`freed`),
//! `restored` (`why`) or `failed` (`why`, nothing was moved), with `partial` (`freed`,
//! `errors`) when entries could not be removed and the rest stays for the next start.
//! Quarantine entries are named by their ledger id.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use jiff::Timestamp;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};

use super::guards::OpenFiles;

/// Errors kept per removal; the rest are counted.
const ERRORS_KEPT: usize = 10;

/// One ledger line.
#[derive(Debug, Serialize, Deserialize)]
struct Line {
    at: Timestamp,
    id: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
enum Event {
    Intent { rule: String, path: PathBuf },
    Removed { freed: u64 },
    Partial { freed: u64, errors: Vec<String> },
    Restored { why: String },
    Failed { why: String },
}

/// What became of one quarantined candidate.
#[derive(Debug, Clone, Serialize)]
pub struct Action {
    pub id: String,
    pub rule: String,
    pub path: PathBuf,
    pub result: ActionResult,
    /// Allocated bytes removed: "up to", because APFS clones and hard links share blocks.
    pub freed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionResult {
    Removed,
    /// Some entries could not be removed; they stay in the quarantine for the next start.
    Partial,
    /// Something had it open after the rename: renamed back.
    Restored,
    /// Open, and its name was taken again: stays in the quarantine for the next start.
    Held,
    /// Never moved.
    Failed,
}

impl ActionResult {
    /// The result in words, for tables and the daemon log.
    pub fn label(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Partial => "partly removed",
            Self::Restored => "restored",
            Self::Held => "held in quarantine",
            Self::Failed => "failed",
        }
    }
}

/// A candidate renamed into the quarantine.
pub struct Moved {
    id: String,
    rule: String,
    path: PathBuf,
    held: PathBuf,
}

/// The quarantine directory and its ledger, under the cleanup lock.
pub struct Quarantine {
    dir: PathBuf,
    ledger: PathBuf,
    next: u32,
}

impl Quarantine {
    /// Opens the quarantine `dir` (created with mode 0700) and its `ledger` file.
    pub fn open(dir: PathBuf, ledger: PathBuf) -> anyhow::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self {
            dir,
            ledger,
            next: 0,
        })
    }

    /// Writes the intent, then renames `path` into the quarantine. `Err` means nothing moved
    /// (and the ledger says so when the intent was written).
    pub fn move_in(&mut self, rule: &str, path: &Path) -> Result<Moved, String> {
        self.next += 1;
        let id = format!(
            "{}-{}-{}",
            Timestamp::now().as_millisecond(),
            std::process::id(),
            self.next
        );
        let intent = Event::Intent {
            rule: rule.to_owned(),
            path: path.to_path_buf(),
        };
        self.append(&id, intent)
            .map_err(|e| format!("cannot write the ledger: {e:#}"))?;
        let held = self.dir.join(&id);
        if let Err(e) = rename_noreplace(path, &held) {
            let why = format!("cannot move into the quarantine: {e}");
            let _ = self.append(&id, Event::Failed { why: why.clone() });
            return Err(why);
        }
        Ok(Moved {
            id,
            rule: rule.to_owned(),
            path: path.to_path_buf(),
            held,
        })
    }

    /// Removes `moved`, or renames it back when `open` shows it in use (or cannot tell).
    pub fn finish(&self, moved: &Moved, open: &Result<OpenFiles, String>) -> Action {
        let busy = match open {
            Err(e) => Some(format!("cannot check open files: {e}")),
            Ok(open) => open
                .under(&moved.held)
                .map(|file| format!("{} was open", file.display())),
        };
        let (result, freed, detail, event) = if let Some(why) = busy {
            match rename_noreplace(&moved.held, &moved.path) {
                Ok(()) => (
                    ActionResult::Restored,
                    0,
                    Some(why.clone()),
                    Some(Event::Restored { why }),
                ),
                Err(e) => (
                    ActionResult::Held,
                    0,
                    Some(format!(
                        "{why}; cannot rename back ({e}); left in the quarantine"
                    )),
                    None,
                ),
            }
        } else {
            let removal = remove_tree(&moved.held);
            if removal.errors.is_empty() {
                let event = Event::Removed {
                    freed: removal.freed,
                };
                (ActionResult::Removed, removal.freed, None, Some(event))
            } else {
                let detail = removal.errors.join("; ");
                let event = Event::Partial {
                    freed: removal.freed,
                    errors: removal.errors,
                };
                (
                    ActionResult::Partial,
                    removal.freed,
                    Some(detail),
                    Some(event),
                )
            }
        };
        let mut detail = detail;
        if let Some(event) = event
            && let Err(e) = self.append(&moved.id, event)
        {
            detail = Some(format!("cannot write the ledger: {e:#}"));
        }
        Action {
            id: moved.id.clone(),
            rule: moved.rule.clone(),
            path: moved.path.clone(),
            result,
            freed,
            detail,
        }
    }

    /// Resolves every intent without a completion: removes what is still in the quarantine
    /// unless something has it open (then it goes back when its name is free).
    pub fn recover(&self) -> anyhow::Result<Vec<Action>> {
        let pending = self.pending()?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let open = OpenFiles::snapshot();
        let mut actions = Vec::new();
        for moved in pending {
            if moved.held.symlink_metadata().is_ok() {
                actions.push(self.finish(&moved, &open));
                continue;
            }
            // Nothing in the quarantine: the crash came before the rename or after removal.
            let (result, event) = if moved.path.symlink_metadata().is_ok() {
                let why = "not in the quarantine; never moved".to_owned();
                (ActionResult::Failed, Event::Failed { why })
            } else {
                (ActionResult::Removed, Event::Removed { freed: 0 })
            };
            self.append(&moved.id, event)?;
            actions.push(Action {
                id: moved.id,
                rule: moved.rule,
                path: moved.path,
                result,
                freed: 0,
                detail: Some("recovered after an interrupted pass".to_owned()),
            });
        }
        Ok(actions)
    }

    /// Entries in the quarantine directory, by name.
    pub fn entries(&self) -> Vec<String> {
        fs::read_dir(&self.dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Intents whose last event is the intent itself or a partial removal.
    fn pending(&self) -> anyhow::Result<Vec<Moved>> {
        let file = match File::open(&self.ledger) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read {}", self.ledger.display()));
            }
        };
        let mut state: BTreeMap<String, (Option<(String, PathBuf)>, bool)> = BTreeMap::new();
        for line in BufReader::new(file).lines() {
            // A torn last line (a crash mid-write) is skipped: its intent never moved anything.
            let Ok(line) = serde_json::from_str::<Line>(&line?) else {
                continue;
            };
            let entry = state.entry(line.id).or_default();
            match line.event {
                Event::Intent { rule, path } => *entry = (Some((rule, path)), true),
                Event::Partial { .. } => entry.1 = true,
                Event::Removed { .. } | Event::Restored { .. } | Event::Failed { .. } => {
                    entry.1 = false;
                }
            }
        }
        Ok(state
            .into_iter()
            .filter_map(|(id, (intent, pending))| {
                let (rule, path) = intent.filter(|_| pending)?;
                Some(Moved {
                    held: self.dir.join(&id),
                    id,
                    rule,
                    path,
                })
            })
            .collect())
    }

    fn append(&self, id: &str, event: Event) -> anyhow::Result<()> {
        let line = Line {
            at: Timestamp::now(),
            id: id.to_owned(),
            event,
        };
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.ledger)
            .with_context(|| format!("cannot open {}", self.ledger.display()))?;
        // A line torn by a crash must not swallow this one.
        let mut text = if ends_torn(&mut file)? {
            vec![b'\n']
        } else {
            Vec::new()
        };
        text.extend(serde_json::to_vec(&line)?);
        text.push(b'\n');
        file.write_all(&text)?;
        file.sync_data()?;
        Ok(())
    }
}

/// The file is not empty and does not end in a newline.
fn ends_torn(file: &mut File) -> std::io::Result<bool> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// Renames without replacing anything at `to` (`renameatx_np` with `RENAME_EXCL`).
fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
}

#[derive(Default)]
struct Removal {
    freed: u64,
    errors: Vec<String>,
    more: usize,
}

impl Removal {
    fn error(&mut self, path: &Path, error: &dyn std::fmt::Display) {
        if self.errors.len() < ERRORS_KEPT {
            self.errors.push(format!("{}: {error}", path.display()));
        } else {
            self.more += 1;
        }
    }
}

/// Removes a tree without following symlinks or leaving its filesystem. A vanished entry is
/// fine; every other error is recorded with its path and the rest is still removed.
fn remove_tree(path: &Path) -> Removal {
    let mut removal = Removal::default();
    match fs::symlink_metadata(path) {
        Ok(meta) => remove_entry(path, &meta, meta.dev(), &mut removal),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => removal.error(path, &e),
    }
    if removal.more > 0 {
        removal.errors.push(format!("and {} more", removal.more));
    }
    removal
}

fn remove_entry(path: &Path, meta: &fs::Metadata, dev: u64, removal: &mut Removal) {
    if !meta.is_dir() {
        settle(fs::remove_file(path), path, meta, removal);
        return;
    }
    if meta.dev() != dev {
        removal.error(path, &"another filesystem; left in place");
        return;
    }
    let errors_before = removal.errors.len() + removal.more;
    match fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries {
                let child = match entry {
                    Ok(entry) => entry.path(),
                    Err(e) => {
                        removal.error(path, &e);
                        continue;
                    }
                };
                match fs::symlink_metadata(&child) {
                    Ok(meta) => remove_entry(&child, &meta, dev, removal),
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => removal.error(&child, &e),
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) => removal.error(path, &e),
    }
    // A directory something inside could not leave is not empty; its error says enough.
    if removal.errors.len() + removal.more == errors_before {
        settle(fs::remove_dir(path), path, meta, removal);
    }
}

fn settle(result: std::io::Result<()>, path: &Path, meta: &fs::Metadata, removal: &mut Removal) {
    match result {
        Ok(()) => removal.freed += meta.blocks() * 512,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => removal.error(path, &e),
    }
}
