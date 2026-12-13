//! G5: the quarantine and its ledger. Every deletion is an intent line, a rename into the
//! tend-owned quarantine on the same volume, a fresh look for open files, then removal or a
//! rename back, and a completion line. [`Quarantine::recover`] finishes, at every cleanup
//! start, intents a crash left without a completion.
//!
//! The ledger (`clean/ledger.jsonl`) is append-only JSON lines, a stable on-disk contract:
//! `{"at", "id", "event": "intent", "rule", "path"}`, then one of `removed` (`freed`),
//! `restored` (`why`) or `failed` (`why`, nothing was moved), with `partial` (`freed`,
//! `errors`) when entries could not be removed and the rest stays for the next start.
//! Quarantine entries are named by their ledger id. A declared command's run is
//! `{"event": "command-start", "command", "argv", "low_disk"}`, then `command-end` (`result`:
//! `done`, `failed`, `timed-out` or `interrupted`; `exit`; `freed_about`, the change in free
//! bytes; `detail`, its last output line or why it failed). Commands leave nothing to recover;
//! their runs are what their `due` sees as `ctx.last_run`, and what failure backoff counts.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use jiff::Timestamp;
use rustix::fs::{
    AtFlags, CWD, Dev, Dir, FileType, Mode, OFlags, RenameFlags, fstat, openat, renameat_with,
    statat, unlinkat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::command::RunResult;
use super::guards::OpenFiles;
use crate::schedule::{CommandHistory, RunEnd};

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
    Intent {
        rule: String,
        path: PathBuf,
    },
    Removed {
        freed: u64,
    },
    Partial {
        freed: u64,
        errors: Vec<String>,
    },
    Restored {
        why: String,
    },
    Failed {
        why: String,
    },
    CommandStart {
        command: String,
        argv: Vec<String>,
        /// Free space was below the low-disk level.
        #[serde(default)]
        low_disk: bool,
    },
    CommandEnd {
        result: RunResult,
        exit: Option<i32>,
        freed_about: Option<i64>,
        detail: Option<String>,
    },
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
    /// Found pending in the ledger by recovery, rather than moved by this pass.
    retried: bool,
}

/// The quarantine directory and its ledger, under the cleanup lock.
pub struct Quarantine {
    dir: PathBuf,
    ledger: PathBuf,
    next: u32,
}

impl Quarantine {
    /// Opens the quarantine `dir` (created with mode 0700) and its `ledger` file.
    pub fn open(dir: &Path, ledger: PathBuf) -> anyhow::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        // lsof reports real paths: held paths must be spelled the same way to match.
        let dir =
            fs::canonicalize(dir).with_context(|| format!("cannot resolve {}", dir.display()))?;
        Ok(Self {
            dir,
            ledger,
            next: 0,
        })
    }

    /// Records that a declared command starts; returns its ledger id.
    pub fn command_start(
        &mut self,
        command: &str,
        argv: &[String],
        low_disk: bool,
    ) -> anyhow::Result<String> {
        let id = self.next_id();
        let event = Event::CommandStart {
            command: command.to_owned(),
            argv: argv.to_vec(),
            low_disk,
        };
        self.append(&id, event)?;
        Ok(id)
    }

    /// Records how the command started as `id` ended.
    pub fn command_end(
        &self,
        id: &str,
        result: RunResult,
        exit: Option<i32>,
        freed_about: Option<i64>,
        detail: Option<String>,
    ) -> anyhow::Result<()> {
        let event = Event::CommandEnd {
            result,
            exit,
            freed_about,
            detail,
        };
        self.append(id, event)
    }

    fn next_id(&mut self) -> String {
        self.next += 1;
        format!(
            "{}-{}-{}",
            Timestamp::now().as_millisecond(),
            std::process::id(),
            self.next
        )
    }

    /// Writes the intent, then renames `path` into the quarantine. `Err` means nothing moved
    /// (and the ledger says so when the intent was written).
    pub fn move_in(&mut self, rule: &str, path: &Path) -> Result<Moved, String> {
        let id = self.next_id();
        let intent = Event::Intent {
            rule: rule.to_owned(),
            path: path.to_path_buf(),
        };
        self.append(&id, intent)
            .map_err(|e| format!("cannot write the ledger: {e:#}"))?;
        let held = self.dir.join(&id);
        if let Err(e) = rename_checked(path, &held) {
            let why = format!("cannot move into the quarantine: {e}");
            let _ = self.append(&id, Event::Failed { why: why.clone() });
            return Err(why);
        }
        Ok(Moved {
            id,
            rule: rule.to_owned(),
            path: path.to_path_buf(),
            held,
            retried: false,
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
        // A retry that removed nothing new leaves the intent pending without another line.
        let event =
            event.filter(|e| !(moved.retried && matches!(e, Event::Partial { freed: 0, .. })));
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
        fs::read_dir(&self.dir).map_or_default(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
    }

    /// Intents whose last event is the intent itself or a partial removal.
    fn pending(&self) -> anyhow::Result<Vec<Moved>> {
        let mut state: BTreeMap<String, (Option<(String, PathBuf)>, bool)> = BTreeMap::new();
        for line in read_lines(&self.ledger)? {
            // Ids name entries in the quarantine; anything else (a hand edit) is ignored.
            if !valid_id(&line.id) {
                continue;
            }
            let entry = state.entry(line.id).or_default();
            match line.event {
                Event::Intent { rule, path } => *entry = (Some((rule, path)), true),
                Event::Partial { .. } => entry.1 = true,
                Event::Removed { .. } | Event::Restored { .. } | Event::Failed { .. } => {
                    entry.1 = false;
                }
                Event::CommandStart { .. } | Event::CommandEnd { .. } => {}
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
                    retried: true,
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

/// Every command's runs in `ledger`, replayed in order. A start without an end (tend was
/// killed outright) is not a run.
pub fn command_histories(ledger: &Path) -> anyhow::Result<HashMap<String, CommandHistory>> {
    let mut started: HashMap<String, (String, bool)> = HashMap::new();
    let mut histories: HashMap<String, CommandHistory> = HashMap::new();
    for line in read_lines(ledger)? {
        match line.event {
            Event::CommandStart {
                command, low_disk, ..
            } => {
                started.insert(line.id, (command, low_disk));
            }
            Event::CommandEnd { result, detail, .. } => {
                let Some((command, low_disk)) = started.remove(&line.id) else {
                    continue;
                };
                let end = match result {
                    RunResult::Done => RunEnd::Done,
                    RunResult::Failed | RunResult::TimedOut => RunEnd::Failed,
                    RunResult::Interrupted => RunEnd::Interrupted,
                };
                let error = detail.map(|d| format!("{}: {d}", result.label()));
                histories
                    .entry(command)
                    .or_default()
                    .record(line.at, low_disk, end, error);
            }
            _ => {}
        }
    }
    Ok(histories)
}

/// The ledger's lines; none when it does not exist yet. A torn line (a crash mid-write) is
/// skipped: its intent never moved anything.
fn read_lines(ledger: &Path) -> anyhow::Result<Vec<Line>> {
    let file = match File::open(ledger) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", ledger.display())),
    };
    let mut lines = Vec::new();
    for line in BufReader::new(file).lines() {
        if let Ok(line) = serde_json::from_str::<Line>(&line?) {
            lines.push(line);
        }
    }
    Ok(lines)
}

/// `<unix ms>-<pid>-<n>`, as `move_in` writes them.
fn valid_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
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

/// Renames `from` into the quarantine at `to`, refusing when any component of `from`'s parent
/// is a symlink (`O_NOFOLLOW_ANY`): the path the checks judged is the one that moves.
fn rename_checked(from: &Path, to: &Path) -> std::io::Result<()> {
    let (Some(parent), Some(name)) = (from.parent(), from.file_name()) else {
        return Err(std::io::Error::other("no parent directory"));
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW_ANY | OFlags::CLOEXEC;
    let parent = openat(CWD, parent, flags, Mode::empty())?;
    renameat_with(&parent, name, CWD, to, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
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

/// Removes a tree without following symlinks or leaving its filesystem: every directory is
/// opened with `O_NOFOLLOW` and checked against what `lstat` saw, and entries go by name
/// relative to it (`unlinkat`), so a directory swapped for a symlink mid-removal is refused
/// instead of followed. A vanished entry is fine; every other error is recorded with its path
/// and the rest is still removed.
fn remove_tree(path: &Path) -> Removal {
    let mut removal = Removal::default();
    remove_at(CWD, path.as_os_str(), path, None, &mut removal);
    if removal.more > 0 {
        removal.errors.push(format!("and {} more", removal.more));
    }
    removal
}

/// Removes entry `name` of directory `dir` (shown as `path`). `dev` is the tree's device,
/// `None` for the root.
fn remove_at(dir: BorrowedFd, name: &OsStr, path: &Path, dev: Option<Dev>, removal: &mut Removal) {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return,
        Err(e) => return removal.error(path, &e),
    };
    let blocks = u64::try_from(stat.st_blocks).unwrap_or(0) * 512;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return settle(unlinkat(dir, name, AtFlags::empty()), path, blocks, removal);
    }
    let tree_dev = dev.unwrap_or(stat.st_dev);
    if stat.st_dev != tree_dev {
        return removal.error(path, &"another filesystem; left in place");
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let child = match openat(dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return,
        Err(e) => return removal.error(path, &e),
    };
    match fstat(&child) {
        Ok(now) if now.st_dev == stat.st_dev && now.st_ino == stat.st_ino => {}
        Ok(_) => return removal.error(path, &"changed while being removed; left in place"),
        Err(e) => return removal.error(path, &e),
    }
    let errors_before = removal.errors.len() + removal.more;
    for entry in entries(&child, path, removal) {
        remove_at(
            child.as_fd(),
            &entry,
            &path.join(&entry),
            Some(tree_dev),
            removal,
        );
    }
    // A directory something inside could not leave is not empty; its error says enough.
    if removal.errors.len() + removal.more == errors_before {
        settle(
            unlinkat(dir, name, AtFlags::REMOVEDIR),
            path,
            blocks,
            removal,
        );
    }
}

/// The names in directory `dir`, read before any is removed.
fn entries(dir: &OwnedFd, path: &Path, removal: &mut Removal) -> Vec<OsString> {
    let listing = match Dir::read_from(dir) {
        Ok(listing) => listing,
        Err(e) => {
            removal.error(path, &e);
            return Vec::new();
        }
    };
    let mut names = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => {
                let name = entry.file_name().to_bytes();
                if name != b"." && name != b".." {
                    names.push(OsStr::from_bytes(name).to_owned());
                }
            }
            Err(e) => {
                removal.error(path, &e);
                break;
            }
        }
    }
    names
}

fn settle(result: rustix::io::Result<()>, path: &Path, blocks: u64, removal: &mut Removal) {
    match result {
        Ok(()) => removal.freed += blocks,
        Err(Errno::NOENT) => {}
        Err(e) => removal.error(path, &e),
    }
}
