//! The selection walk: what a backup set leaves out, as exact paths.
//!
//! [`walk`] visits a set's roots once with the set's filter and returns every excluded path.
//! restic walks the roots itself and skips exactly these (the exclude file errs toward backing
//! up more). The same report answers coverage for cleanup: a path is covered when some
//! set's roots contain it and no excluded path is it or an ancestor.
//!
//! Kept regardless of `.gitignore`: `.git` entries (descended only to sample), nested repositories
//! under ignored directories, files git tracks under any spelling, and what a `.resticignore`
//! `!` line or the set's `keep` lines name. Kept regardless of anything except a set statement
//! (`exclude` or `.resticignore`): nothing; those lines are the user's word about backup. Git
//! errors and unreadable directories fail toward backing up.

mod exclude_file;
mod included;
mod layers;
mod repo;
mod sample;
mod tracked;
mod walker;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::BackupSet;

pub use exclude_file::line as exact_line;
pub use included::{Included, largest};
pub(crate) use repo::{RepositoryNames, git, is_dot_git};
pub use sample::Accept;
pub(crate) use walker::du;

/// Why a path is excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "kebab-case")]
pub enum Reason {
    Gitignore {
        file: PathBuf,
        pattern: String,
    },
    Resticignore {
        file: PathBuf,
        pattern: String,
    },
    SetExclude {
        pattern: String,
    },
    /// A mount point under a root; restic runs with `--one-file-system`.
    OtherFilesystem,
    /// tend's own state directory.
    StateDir,
}

impl Reason {
    /// Short human form: `.gitignore:target/` style.
    pub fn describe(&self, home: &Path) -> String {
        let short = |file: &Path| {
            file.strip_prefix(home).map_or_else(
                |_| file.display().to_string(),
                |p| format!("~/{}", p.display()),
            )
        };
        match self {
            Self::Gitignore { file, pattern } | Self::Resticignore { file, pattern } => {
                format!("{} {pattern}", short(file))
            }
            Self::SetExclude { pattern } => format!("set exclude {pattern}"),
            Self::OtherFilesystem => "other filesystem".to_owned(),
            Self::StateDir => "tend state".to_owned(),
        }
    }
}

/// One excluded path. `bytes` is allocated size (for a mount point: 0, not measured).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Excluded {
    pub path: PathBuf,
    pub is_dir: bool,
    pub bytes: u64,
    pub reason: Reason,
}

/// Everything one walk of a set found.
#[derive(Debug, Default)]
pub struct WalkReport {
    pub roots: Vec<PathBuf>,
    /// Excluded paths in walk order; none is an ancestor of a kept path.
    pub excluded: Vec<Excluded>,
    /// Problems that made the walk back up more than the filter asks (unreadable directories,
    /// ignore files, git failures).
    pub errors: Vec<String>,
    /// The first of them that came from git or an ignore file: more than the rules ask is
    /// backed up, so what is excluded says nothing about them. A mount point or a missing root
    /// is not one.
    pub fell_back: Option<String>,
    /// Paths that no exclude line can name exactly; backed up instead.
    pub unnameable: Vec<PathBuf>,
    /// Paths the set itself drops (exclude, `.resticignore`, other filesystem) that lie
    /// inside a gitignored directory and are covered by its single entry in `excluded`.
    pub dropped_in_ignored: Vec<PathBuf>,
    /// Allocated bytes backed up, `.git` included; 0 unless [`walk_measured`].
    pub included_bytes: u64,
    /// The folders holding the most of them, largest first; empty unless [`walk_measured`].
    pub included: Vec<Included>,
    pub repositories: usize,
    /// Work trees encountered under the set, excluding explicitly dropped subtrees.
    pub work_trees: Vec<PathBuf>,
    pub entries: u64,
    pub duration: Duration,
}

impl WalkReport {
    /// Reports a git or ignore-file problem the walk backs up more for.
    fn fall_back(&mut self, error: String) {
        self.fell_back.get_or_insert_with(|| error.clone());
        self.errors.push(error);
    }

    /// The exact `--exclude-file` contents.
    pub fn exclude_file(&self) -> String {
        let mut text = String::new();
        for excluded in &self.excluded {
            if let Some(line) = exclude_file::line(&excluded.path) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        text
    }

    pub fn excluded_bytes(&self) -> u64 {
        self.excluded.iter().map(|e| e.bytes).sum()
    }
}

/// Walks every root of `set`, never selecting anything under `state_dir`.
pub fn walk(set: &BackupSet, state_dir: &Path) -> WalkReport {
    walker::walk(set, state_dir, false, None, &mut || {})
}

/// [`walk`], calling `progress` as entries are read and measured, so a watchdog sees a long
/// walk move while one blocked on a single directory stays still.
pub fn walk_with_progress(
    set: &BackupSet,
    state_dir: &Path,
    progress: &mut dyn FnMut(),
) -> WalkReport {
    walker::walk(set, state_dir, false, None, progress)
}

/// The selection of one directory the set keeps, as [`walk`] reports it at and below `dir`,
/// without walking the rest of the set. Errors when the set does not keep `dir`. `progress`
/// is called as in [`walk_with_progress`].
pub fn walk_under(
    set: &BackupSet,
    state_dir: &Path,
    dir: &Path,
    progress: &mut dyn FnMut(),
) -> WalkReport {
    walker::walk_under(set, state_dir, dir, progress)
}

/// [`walk_under`] for `path`, a directory or anything else; `None` when the set does not keep it,
/// `Err` when that cannot be told.
pub fn selection(
    set: &BackupSet,
    state_dir: &Path,
    path: &Path,
    is_dir: bool,
) -> Result<Option<WalkReport>, String> {
    if !set.roots.iter().any(|root| path.starts_with(root)) {
        return Ok(None);
    }
    match walker::under(set, state_dir, path, is_dir, &mut || {}) {
        (report, None) => Ok(Some(report)),
        (_, Some(walker::Chain::Dropped)) => Ok(None),
        (_, Some(walker::Chain::Unreadable)) => Err("its folder cannot be read".to_owned()),
    }
}

/// [`walk`], also measuring what is backed up: `included_bytes` and `included`.
pub fn walk_measured(set: &BackupSet, state_dir: &Path) -> WalkReport {
    walker::walk(set, state_dir, true, None, &mut || {})
}

/// Up to `count` regular files the set backs up outside `.git` and up to `count` inside, each
/// drawn uniformly at random from those `accept` admits. `progress` is called as in
/// [`walk_with_progress`].
pub fn sample(
    set: &BackupSet,
    state_dir: &Path,
    count: usize,
    accept: Accept,
    progress: &mut dyn FnMut(),
) -> Vec<PathBuf> {
    let mut sampler = sample::Sampler::new(count, accept);
    walker::walk(set, state_dir, false, Some(&mut sampler), progress);
    sampler.into_chosen()
}

/// Whether some set backs up `dir` or anything under it now, deciding only the path from each
/// root down to `dir`: coverage recomputed at action time. Fails closed: what cannot be
/// read counts as covered.
pub fn covered_now(sets: &[BackupSet], state_dir: &Path, dir: &Path) -> bool {
    sets.iter().any(|set| walker::covers(set, state_dir, dir))
}

/// Coverage answers from the walks of every set.
pub struct Coverage {
    sets: Vec<(Vec<PathBuf>, BTreeSet<PathBuf>)>,
}

impl Coverage {
    pub fn new<'a>(reports: impl IntoIterator<Item = &'a WalkReport>) -> Self {
        let sets = reports
            .into_iter()
            .map(|report| {
                let excluded = report.excluded.iter().map(|e| e.path.clone()).collect();
                (report.roots.clone(), excluded)
            })
            .collect();
        Self { sets }
    }

    /// True when some set backs up `path` or anything under it.
    pub fn covers(&self, path: &Path) -> bool {
        self.sets.iter().any(|(roots, excluded)| {
            roots.iter().any(|root| path.starts_with(root))
                && !path
                    .ancestors()
                    .take_while(|a| roots.iter().any(|root| a.starts_with(root)))
                    .any(|a| excluded.contains(a))
        })
    }
}
