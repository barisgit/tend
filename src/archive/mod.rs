//! Retirement of whole repositories: inactive ones in sets that opt in, and any the user
//! names. Preview is offline and non-destructive;
//! apply independently proves the Git and restic copies before moving any source.
//! The archive holds the backup set's selection of the checkout. See [`selection`] for
//! exclusions that allow retirement.
mod git;
mod marker;
mod selection;
mod tree;

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde::Serialize;

use crate::clean::{self, OpenFiles, Protected};
use crate::config::{self, BackupSet, Config};
use crate::locations::Locations;
use crate::state::StateDir;
use crate::walk;

pub use marker::{is_marker, restore};
pub use selection::Item;
use selection::{Judge, Selection};

#[derive(Serialize)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub verdict: &'static str,
    pub reason: String,
    /// Excluded paths removed with the checkout.
    pub discards: Vec<Item>,
    /// Excluded paths that stop the archive until backed up or removed.
    pub blockers: Vec<Item>,
}

pub struct Session<'a> {
    pub config: &'a Config,
    pub locations: &'a Locations,
    pub state: &'a StateDir,
}

impl Entry {
    fn blocked(path: &Path, reason: String) -> Self {
        Self {
            path: path.to_owned(),
            bytes: 0,
            verdict: "blocked",
            reason,
            discards: Vec::new(),
            blockers: Vec::new(),
        }
    }
}

impl Session<'_> {
    /// One entry per project in `named`; with none, the inactive projects of opted-in sets.
    /// Naming a project is consent: neither `archive_after` nor its age counts then.
    pub fn run(
        &self,
        named: &[PathBuf],
        apply: bool,
        progress: &mut dyn FnMut(),
    ) -> Result<Vec<Entry>> {
        if named.is_empty() && !self.config.archiving_enabled() {
            return Ok(Vec::new());
        }
        let mut paths: Vec<PathBuf> = Vec::new();
        for path in named {
            let path = resolve(path)?;
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        if !apply {
            return self.scan(&paths, false, progress);
        }
        let lock = self.state.lock_clean()?;
        // Acquire each participating destination once, before any checkout moves.
        // Contention is a retryable command outcome, not a persistent archive error.
        let destinations = self
            .config
            .sets
            .iter()
            .filter(|set| {
                if paths.is_empty() {
                    set.archive_after.is_some()
                } else {
                    paths.iter().any(|path| holds(set, path))
                }
            })
            .flat_map(|set| &set.to)
            .collect::<std::collections::BTreeSet<_>>();
        let _locks = destinations
            .into_iter()
            .map(|name| self.state.lock_destination(name))
            .collect::<Result<Vec<_>, _>>()?;
        let result =
            marker::prepare(self.locations).and_then(|()| self.scan(&paths, true, progress));
        // The record is the scheduled pass's: whoever named the projects sees their outcome.
        if !paths.is_empty() {
            return result;
        }
        let error = match &result {
            Err(e) => Some(format!("{e:#}")),
            Ok(entries) => entries
                .iter()
                .find(|e| e.verdict == "failed")
                .map(|e| format!("{}: {}", e.path.display(), e.reason)),
        };
        self.state.record_archive(&lock, error.as_deref())?;
        result
    }

    fn scan(
        &self,
        named: &[PathBuf],
        apply: bool,
        progress: &mut dyn FnMut(),
    ) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        let protected = clean::protected(self.config, self.locations);
        let table = config::std_artifacts()?;
        let judge = Judge {
            table: &table,
            protected: &protected,
        };
        if !named.is_empty() {
            return Ok(named
                .iter()
                .map(|path| self.named(path, &judge, apply, progress))
                .collect());
        }
        for set in &self.config.sets {
            let Some(after) = set.archive_after else {
                continue;
            };
            let report = walk::walk_with_progress(set, &self.locations.state_dir, progress);
            if !report.work_trees.is_empty() {
                let open = OpenFiles::snapshot().map_err(anyhow::Error::msg)?;
                let scan = Scan {
                    set,
                    sets: &self.config.sets,
                    after,
                    judge: &judge,
                    report: &report,
                    state_dir: &self.locations.state_dir,
                    open,
                };
                for path in &report.work_trees {
                    entries.push(self.settle(&scan, path, apply, progress));
                    progress();
                }
            }
            if !report.errors.is_empty() {
                entries.push(Entry {
                    path: set.roots[0].clone(),
                    bytes: 0,
                    discards: Vec::new(),
                    blockers: Vec::new(),
                    verdict: "failed",
                    reason: format!(
                        "{} walk errors; cannot establish coverage",
                        report.errors.len()
                    ),
                });
            }
        }
        Ok(entries)
    }

    fn named(
        &self,
        path: &Path,
        judge: &Judge<'_>,
        apply: bool,
        progress: &mut dyn FnMut(),
    ) -> Entry {
        let set = match self.set_of(path) {
            Ok(set) => set,
            Err(e) => return Entry::blocked(path, format!("{e:#}")),
        };
        // An error of this project only: another one may be archived already.
        let open = match OpenFiles::snapshot() {
            Ok(open) => open,
            Err(e) => {
                let mut entry = Entry::blocked(path, e);
                entry.verdict = "failed";
                return entry;
            }
        };
        let state_dir = &self.locations.state_dir;
        let scan = Scan {
            set,
            sets: &self.config.sets,
            after: Duration::ZERO,
            judge,
            report: &walk::walk_under(set, state_dir, path, progress),
            state_dir,
            open,
        };
        let mut entry = self.settle(&scan, path, apply, progress);
        // A refusal can come before the measuring; its size is still what the user asked about.
        if entry.bytes == 0 {
            entry.bytes = walk::du(path);
        }
        entry
    }

    /// The set that backs up the repository at `path`, or why it cannot be archived.
    fn set_of(&self, path: &Path) -> Result<&BackupSet> {
        let meta = path
            .symlink_metadata()
            .map_err(|_| anyhow::anyhow!("no such directory"))?;
        ensure!(
            !meta.is_symlink(),
            "a symbolic link: name the checkout itself"
        );
        ensure!(meta.is_dir(), "not a directory");
        let mut sets = self.config.sets.iter();
        let set = sets
            .find(|set| holds(set, path))
            .context("not in a backup set")?;
        ensure!(
            path.join(".git").symlink_metadata().is_ok(),
            "not the root of a Git repository"
        );
        Ok(set)
    }

    fn settle(
        &self,
        scan: &Scan<'_>,
        path: &Path,
        apply: bool,
        progress: &mut dyn FnMut(),
    ) -> Entry {
        let mut entry = scan.inspect(path, progress);
        if apply && entry.verdict == "candidate" {
            match self.archive(
                scan.set,
                path,
                scan.after,
                &entry.discards,
                scan.judge,
                progress,
            ) {
                Ok(()) => {
                    entry.verdict = "archived";
                    entry.reason.clear();
                }
                Err(e) => {
                    entry.verdict = "failed";
                    entry.reason = format!("{e:#}");
                }
            }
        }
        entry
    }
}

fn holds(set: &BackupSet, path: &Path) -> bool {
    set.roots.iter().any(|root| path.starts_with(root))
}

/// `path` as the backup sets spell it. A link stays itself, also when written with a trailing
/// slash, so that it can be refused.
fn resolve(path: &Path) -> Result<PathBuf> {
    let path: PathBuf = std::path::absolute(path)?.components().collect();
    if path.is_symlink() {
        return Ok(path);
    }
    Ok(path.canonicalize().unwrap_or(path))
}

/// A complete walk of the checkout alone, for when the set's walk cannot be used.
fn walk_checkout(
    set: &BackupSet,
    state_dir: &Path,
    path: &Path,
    progress: &mut dyn FnMut(),
) -> Result<walk::WalkReport> {
    let report = walk::walk_under(set, state_dir, path, progress);
    ensure!(
        report.errors.is_empty(),
        "incomplete selection walk: {}",
        report.errors.join("; ")
    );
    Ok(report)
}

struct Scan<'a> {
    set: &'a BackupSet,
    sets: &'a [BackupSet],
    after: Duration,
    judge: &'a Judge<'a>,
    report: &'a walk::WalkReport,
    state_dir: &'a Path,
    open: OpenFiles,
}

impl Scan<'_> {
    fn inspect(&self, path: &Path, progress: &mut dyn FnMut()) -> Entry {
        let mut entry = Entry::blocked(path, String::new());
        if let Ok(marker) = marker::path_for(path)
            && marker.symlink_metadata().is_ok()
        {
            entry.verdict = "failed";
            entry.reason = format!(
                "both checkout and marker exist; inspect {} before retrying",
                marker.display()
            );
            return entry;
        }
        match self.eligible(path, &mut entry, progress) {
            Ok(()) => {
                entry.verdict = "candidate";
                entry.reason = "needs live remote and archive verification".into();
            }
            Err(e) => entry.reason = format!("{e:#}"),
        }
        entry
    }

    fn eligible(&self, path: &Path, entry: &mut Entry, progress: &mut dyn FnMut()) -> Result<()> {
        safe_path(self.set, self.judge.protected, path)?;
        ensure!(
            Some(path.symlink_metadata()?.dev()) == self.judge.protected.quarantine_dev,
            "different volume from state directory"
        );
        ensure!(
            path.join(".git").symlink_metadata()?.is_dir(),
            "linked worktree or submodule"
        );
        ensure!(
            !self.sets.iter().any(|other| other.name != self.set.name
                && other.roots.iter().any(|r| path.starts_with(r))),
            "covered by more than one backup set"
        );
        // A missing sibling root must not invalidate an independently complete walk.
        let scoped;
        let report = if self.report.errors.is_empty() {
            self.report
        } else {
            scoped = walk_checkout(self.set, self.state_dir, path, progress)?;
            &scoped
        };
        let selection = Selection::of(report, path, self.judge, &self.open);
        entry.discards = selection.discards;
        entry.blockers = selection.blockers;
        ensure!(
            entry.blockers.is_empty(),
            "{} excluded path(s) block archive: back them up or remove them",
            entry.blockers.len()
        );
        ensure!(self.open.under(path).is_none(), "in use");
        let omit = selection::omit(path, &entry.discards)?;
        let measure = tree::measure(path, false, &omit, progress)?;
        entry.bytes = measure.bytes;
        ensure!(measure.idle >= self.after, "recent activity");
        git::inspect(path, false)?;
        Ok(())
    }
}

/// Neither archive nor restore may replace a root, a nested checkout or tend's own data.
fn safe_path(set: &BackupSet, protected: &Protected, path: &Path) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    ensure!(
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| !s.starts_with('.') && !s.chars().any(char::is_control)),
        "hidden or invalid project name"
    );
    ensure!(
        parent.canonicalize()? == parent && set.roots.iter().any(|root| parent.starts_with(root)),
        "outside backup roots"
    );
    ensure!(
        !protected.home.starts_with(path) && !protected.roots.iter().any(|r| r.starts_with(path)),
        "protected root"
    );
    ensure!(
        !protected
            .own
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(path)),
        "protected tend path"
    );
    for ancestor in parent.ancestors() {
        ensure!(
            ancestor.file_name().is_none_or(|s| s != ".git")
                && !ancestor.join(".git").try_exists()?,
            "nested repository"
        );
    }
    Ok(())
}
