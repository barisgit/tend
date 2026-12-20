//! Opt-in retirement of whole repositories. Preview is offline and non-destructive;
//! apply independently proves the Git and restic copies before moving any source.
//! The archive holds the backup set's selection of the checkout; only standard artifacts
//! may be left out ([`selection`]).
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

pub use marker::restore;
pub use selection::Item;
use selection::{Judge, Selection};

#[derive(Serialize)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub verdict: &'static str,
    pub reason: String,
    /// Standard artifacts the archive leaves out; removed with the checkout.
    pub discards: Vec<Item>,
    /// Excluded paths that stop the archive until backed up or removed.
    pub blockers: Vec<Item>,
}

pub struct Session<'a> {
    pub config: &'a Config,
    pub locations: &'a Locations,
    pub state: &'a StateDir,
}

impl Session<'_> {
    pub fn run(&self, apply: bool, progress: &mut dyn FnMut()) -> Result<Vec<Entry>> {
        if !self.config.archiving_enabled() {
            return Ok(Vec::new());
        }
        if !apply {
            return self.scan(false, progress);
        }
        let lock = self.state.lock_clean()?;
        // Acquire each participating destination once, before any checkout moves.
        // Contention is a retryable command outcome, not a persistent archive error.
        let destinations = self
            .config
            .sets
            .iter()
            .filter(|set| set.archive_after.is_some())
            .flat_map(|set| &set.to)
            .collect::<std::collections::BTreeSet<_>>();
        let _locks = destinations
            .into_iter()
            .map(|name| self.state.lock_destination(name))
            .collect::<Result<Vec<_>, _>>()?;
        let result = marker::prepare(self.locations).and_then(|()| self.scan(true, progress));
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

    fn scan(&self, apply: bool, progress: &mut dyn FnMut()) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        let protected = clean::protected(self.config, self.locations);
        let table = config::std_artifacts()?;
        let judge = Judge {
            table: &table,
            protected: &protected,
        };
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
                    let mut entry = scan.inspect(path, progress);
                    if apply && entry.verdict == "candidate" {
                        match self.archive(set, path, after, &entry.discards, &judge, progress) {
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
                    entries.push(entry);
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
        let mut entry = Entry {
            path: path.to_owned(),
            bytes: 0,
            verdict: "blocked",
            reason: String::new(),
            discards: Vec::new(),
            blockers: Vec::new(),
        };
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
