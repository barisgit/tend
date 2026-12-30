//! What tend's records say about a path's backup: whether a set selects all of it, and what is
//! newer than the last complete backup. They cannot say that a snapshot holds these bytes.

use std::collections::{BTreeSet, HashSet};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::bail;
use jiff::Timestamp;

use super::fact::{Fact, count};
use super::tree::Visitor;
use crate::clean;
use crate::cli::output::{age, bytes};
use crate::config::{Artifact, BackupSet, Config};
use crate::locations::Locations;
use crate::state::StateDir;
use crate::walk;

/// Files, and their allocated bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Sum {
    files: u64,
    bytes: u64,
}

impl Sum {
    fn add(&mut self, meta: &Metadata) {
        self.files += 1;
        self.bytes += meta.blocks() * 512;
    }

    fn text(self) -> String {
        format!("{} ({})", count(self.files, "file"), bytes(self.bytes))
    }
}

/// A destination's last complete backup of the set, and what changed since it began.
struct Destination {
    name: String,
    last: Option<Timestamp>,
    /// What that backup selected; `None` when it is not known.
    selected: Option<Recorded>,
    /// Selected now, but left out by that backup.
    left_out: Sum,
    changed: Sum,
}

/// The selection a backup recorded.
struct Recorded {
    roots: Vec<PathBuf>,
    excluded: HashSet<PathBuf>,
}

impl Recorded {
    /// What `snapshot` holds at, above and below `path`, by the baseline its backup left.
    fn read(
        state: &StateDir,
        set: &str,
        destination: &str,
        snapshot: &str,
        path: &Path,
    ) -> anyhow::Result<Self> {
        let baseline = state.read_baseline(destination, set)?;
        let Some(baseline) = baseline.filter(|b| b.snapshot == snapshot) else {
            bail!("what its last complete backup to {destination} left out is not known");
        };
        let near = |e: &PathBuf| e.starts_with(path) || path.starts_with(e);
        Ok(Self {
            roots: baseline.roots,
            excluded: baseline.excluded.into_iter().filter(near).collect(),
        })
    }

    fn leaves_out(&self, path: &Path) -> bool {
        !self.roots.iter().any(|root| path.starts_with(root))
            || !self.excluded.is_empty() && path.ancestors().any(|a| self.excluded.contains(a))
    }
}

/// What one set selects of the path.
struct Selection {
    set: String,
    /// Left out of the set.
    dropped: HashSet<PathBuf>,
    /// Left out too, but its tool makes it again.
    output: HashSet<PathBuf>,
    destinations: Vec<Destination>,
    /// When a directory above the path last moved.
    moved: i64,
    unselected: Sum,
    errors: Vec<String>,
}

/// The selections of every set that keeps the path, tallied while the tree is walked.
pub struct Backups {
    selections: Vec<Selection>,
    errors: Vec<Fact>,
    /// Files and bytes of the whole tree.
    all: Sum,
    /// Names of the build output found inside.
    output: BTreeSet<String>,
}

/// What holds of everything in one directory.
#[derive(Clone)]
pub struct Mark {
    /// When this directory or one above it last moved, in nanoseconds: its files are as new there
    /// as that, though they do not show it.
    moved: i64,
    /// Per selection, how it leaves the directory out.
    left_out: Vec<Option<LeftOut>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeftOut {
    Dropped,
    Output,
}

impl Backups {
    pub fn new(
        config: &Config,
        locations: &Locations,
        state: &StateDir,
        table: &[Artifact],
        path: &Path,
        is_dir: bool,
    ) -> Self {
        let mut backups = Self {
            selections: Vec::new(),
            errors: Vec::new(),
            all: Sum::default(),
            output: BTreeSet::new(),
        };
        for set in &config.sets {
            match walk::selection(set, &locations.state_dir, path, is_dir) {
                Ok(Some(report)) => {
                    let mut left_out = [HashSet::new(), HashSet::new()];
                    for excluded in report.excluded {
                        let made = clean::build_output(&excluded.path, table);
                        let made = made.filter(|made| made.proven);
                        left_out[usize::from(made.is_some())].insert(excluded.path);
                        backups.output.extend(made.map(|made| made.name));
                    }
                    let [dropped, output] = left_out;
                    let mut errors = report.errors;
                    let destinations = destinations(set, state, path, &mut errors);
                    backups.selections.push(Selection {
                        set: set.name.clone(),
                        dropped,
                        output,
                        destinations,
                        moved: moved_above(path, set),
                        unselected: Sum::default(),
                        errors,
                    });
                }
                Ok(None) => {}
                Err(e) => backups.errors.push(incomplete(&set.name, &[e])),
            }
        }
        backups
    }

    /// The mark of the directory holding the path.
    pub fn top(&self) -> Mark {
        Mark {
            moved: i64::MIN,
            left_out: vec![None; self.selections.len()],
        }
    }

    /// The facts: those of the set that keeps most of the path and has the newest backup.
    pub fn facts(mut self) -> Vec<Fact> {
        let mut facts = self.errors;
        let missing = |s: &Selection| {
            let missing = |d: &Destination| d.left_out.files + d.changed.files;
            s.destinations.iter().map(missing).max()
        };
        self.selections
            .sort_by_key(|s| (s.unselected, missing(s), s.errors.len()));
        let Some(best) = self.selections.into_iter().next() else {
            let text = format!("no backup set selects it: {}", self.all.text());
            facts.push(Fact::warn("not-selected", "", self.all.files.max(1), text));
            return facts;
        };
        let set = &best.set;
        if best.unselected.files > 0 {
            let text = format!("backup set {set} leaves out {}", best.unselected.text());
            facts.push(Fact::warn("not-selected", "", best.unselected.files, text));
        } else {
            facts.push(Fact::info(
                "selected",
                format!("backup set {set} selects it"),
            ));
        }
        if !self.output.is_empty() {
            let names: Vec<String> = self.output.into_iter().collect();
            let text = format!(
                "holds build output its tools make again: {}",
                names.join(", ")
            );
            facts.push(Fact::info("build-output", text));
        }
        if !best.errors.is_empty() {
            facts.push(incomplete(set, &best.errors));
        }
        for destination in &best.destinations {
            facts.extend(destination.facts(set, self.all));
        }
        facts
    }
}

impl Destination {
    fn facts(&self, set: &str, all: Sum) -> Vec<Fact> {
        let name = &self.name;
        let subject = format!("{set} {name}");
        let Some(last) = self.last else {
            let text = format!("backup set {set} has no complete backup to {name}");
            return vec![Fact::warn("changed", &subject, all.files.max(1), text)];
        };
        let when = age(last, Timestamp::now());
        let text =
            format!("the last complete backup of set {set} to {name} began {when} ({last:.0})");
        let mut facts = vec![Fact::info("last-backup", text)];
        if self.left_out.files > 0 {
            let what = self.left_out.text();
            let text = format!("the last complete backup to {name} left out {what} here");
            facts.push(Fact::warn("left-out", &subject, self.left_out.files, text));
        }
        if self.changed.files > 0 {
            let what = self.changed.text();
            let text = format!(
                "{what} changed or moved here after the last complete backup to {name} began"
            );
            facts.push(Fact::warn("changed", &subject, self.changed.files, text));
        }
        facts
    }
}

impl Visitor for Backups {
    type Mark = Mark;

    fn enter(&mut self, dir: &Path, meta: &Metadata, above: &Mark) -> Mark {
        let mut mark = above.clone();
        mark.moved = mark.moved.max(moved(meta));
        for (selection, left_out) in self.selections.iter().zip(&mut mark.left_out) {
            *left_out = left_out.or_else(|| selection.leaves_out(dir));
        }
        mark
    }

    fn file(&mut self, path: &Path, meta: &Metadata, mark: &Mark) {
        self.all.add(meta);
        let changed = nanos(meta.mtime(), meta.mtime_nsec())
            .max(nanos(meta.ctime(), meta.ctime_nsec()))
            .max(mark.moved);
        for (selection, left_out) in self.selections.iter_mut().zip(&mark.left_out) {
            match left_out.or_else(|| selection.leaves_out(path)) {
                Some(LeftOut::Output) => {}
                Some(LeftOut::Dropped) => selection.unselected.add(meta),
                None => {
                    let changed = changed.max(selection.moved);
                    for destination in &mut selection.destinations {
                        let last = destination.last.map_or(i64::MIN, instant);
                        let recorded = destination.selected.as_ref();
                        if recorded.is_some_and(|r| r.leaves_out(path)) {
                            destination.left_out.add(meta);
                        } else if changed > last {
                            destination.changed.add(meta);
                        }
                    }
                }
            }
        }
    }
}

impl Selection {
    fn leaves_out(&self, path: &Path) -> Option<LeftOut> {
        if self.dropped.contains(path) {
            Some(LeftOut::Dropped)
        } else {
            self.output.contains(path).then_some(LeftOut::Output)
        }
    }
}

fn destinations(
    set: &BackupSet,
    state: &StateDir,
    path: &Path,
    errors: &mut Vec<String>,
) -> Vec<Destination> {
    let mut destination = |name: &String| {
        let last = match state.read_pair(&set.name, name) {
            Ok(record) => record.and_then(|r| r.last_complete),
            Err(e) => {
                errors.push(format!("{e:#}"));
                None
            }
        };
        let recorded = last.as_ref().map(|last| {
            Recorded::read(state, &set.name, name, &last.id, path)
                .map_err(|e| errors.push(format!("{e:#}")))
        });
        Destination {
            name: name.clone(),
            last: last.map(|last| last.at),
            selected: recorded.and_then(Result::ok),
            left_out: Sum::default(),
            changed: Sum::default(),
        }
    };
    set.to.iter().map(&mut destination).collect()
}

fn incomplete(set: &str, errors: &[String]) -> Fact {
    let first = errors.first().map_or("", String::as_str);
    let n = errors.len() as u64;
    let text = format!("what backup set {set} selects is not certain: {first}");
    Fact::warn("check-incomplete", set, n, text)
}

/// A rename changes a directory's status time but not its modification time, and no time of what
/// it holds. Changed permissions look the same, which only warns more.
fn moved(meta: &Metadata) -> i64 {
    let changed = nanos(meta.ctime(), meta.ctime_nsec());
    if changed > nanos(meta.mtime(), meta.mtime_nsec()) {
        changed
    } else {
        i64::MIN
    }
}

/// [`moved`] for the directories between the set's root and `path`.
fn moved_above(path: &Path, set: &BackupSet) -> i64 {
    path.ancestors()
        .skip(1)
        .take_while(|dir| !set.roots.iter().any(|root| root == dir))
        .filter_map(|dir| dir.symlink_metadata().ok())
        .map(|meta| moved(&meta))
        .max()
        .unwrap_or(i64::MIN)
}

fn nanos(secs: i64, nanos: i64) -> i64 {
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

fn instant(at: Timestamp) -> i64 {
    i64::try_from(at.as_nanosecond()).unwrap_or(i64::MAX)
}
