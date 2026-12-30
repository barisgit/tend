//! G5: the quarantine and its ledger. Every deletion is an intent line, a rename into the
//! tend-owned quarantine on the same volume, a fresh look for open files, then removal or a
//! rename back, and a completion line. [`Quarantine::recover`] finishes, at every cleanup
//! start, intents a crash left without a completion.
//!
//! The ledger (`clean/ledger.jsonl`) is append-only JSON lines, a stable on-disk contract:
//! `{"at", "id", "event": "intent", "rule", "path"}`, then one of `removed` (`freed`),
//! `restored` (`why`) or `failed` (`why`, nothing was moved), with `partial` (`freed`,
//! `errors`) when entries could not be removed and the rest stays for the next start, or `held`
//! (`why`) when it must go back but its name is taken: from then on it is only ever put back.
//! Quarantine entries are named by their ledger id. A declared command's run is
//! `{"event": "command-start", "command", "argv", "low_disk"}`, then `command-end` (`result`:
//! `done`, `failed`, `timed-out` or `interrupted`; `exit`; `freed_about`, the change in free
//! bytes; `detail`, its last output line or why it failed). Commands leave nothing to recover;
//! their runs are what their `due` sees as `ctx.last_run`, and what failure backoff counts.

mod removal;
mod rename;

pub(crate) use removal::remove_object;
use removal::remove_tree;
pub(crate) use rename::{into_quarantine as hold, restore as publish, restore_to};

/// Archive holds are never retried by artifact recovery: a new verification is required.
pub(crate) fn remove_verified(path: &Path) -> anyhow::Result<()> {
    let result = remove_tree(path);
    anyhow::ensure!(result.errors.is_empty(), "{}", result.errors.join("; "));
    Ok(())
}

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::command::RunResult;
use super::guards::OpenFiles;
use crate::schedule::{CommandHistory, RunEnd};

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
    Held {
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
    /// Open, and its name was taken again: stays in the quarantine until it can go back.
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
    /// Why it must go back: set once that was decided and its name was taken.
    put_back: Option<String>,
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
        if let Err(e) = rename::into_quarantine(path, &held) {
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
            put_back: None,
        })
    }

    /// Removes `moved`, or renames it back when `open` shows it in use (or cannot tell), or when
    /// an earlier look did.
    pub fn finish(&self, moved: &Moved, open: &Result<OpenFiles, String>) -> Action {
        let in_use = || match open {
            Err(e) => Some(format!("cannot check open files: {e}")),
            Ok(open) => open
                .under(&moved.held)
                .map(|file| format!("{} was open", file.display())),
        };
        let busy = moved.put_back.clone().or_else(in_use);
        let (result, freed, detail, event) = if let Some(why) = busy {
            match rename::restore(&moved.held, &moved.path) {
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
                    Some(Event::Held { why }),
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
        // A retry that changed nothing leaves the ledger as it is.
        let event = event.filter(|e| match e {
            Event::Partial { freed: 0, .. } => !moved.retried,
            Event::Held { .. } => moved.put_back.is_none(),
            _ => true,
        });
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
    /// unless something has it open, or had when it was held: then it goes back once its name is
    /// free.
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

    /// Intents without a completion.
    fn pending(&self) -> anyhow::Result<Vec<Moved>> {
        let mut pending = BTreeMap::new();
        for line in read_lines(&self.ledger)? {
            // Ids name entries in the quarantine; anything else (a hand edit) is ignored.
            if !valid_id(&line.id) {
                continue;
            }
            match line.event {
                Event::Intent { rule, path } => {
                    let moved = Moved {
                        held: self.dir.join(&line.id),
                        id: line.id.clone(),
                        rule,
                        path,
                        retried: true,
                        put_back: None,
                    };
                    pending.insert(line.id, moved);
                }
                Event::Held { why } => {
                    if let Some(moved) = pending.get_mut(&line.id) {
                        moved.put_back = Some(why);
                    }
                }
                Event::Removed { .. } | Event::Restored { .. } | Event::Failed { .. } => {
                    pending.remove(&line.id);
                }
                Event::Partial { .. } | Event::CommandStart { .. } | Event::CommandEnd { .. } => {}
            }
        }
        Ok(pending.into_values().collect())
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
