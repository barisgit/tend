//! The recursive walk behind [`super::walk`].
//!
//! Inside a directory git ignores the walk keeps descending (`readdir` only, plus `lstat` of
//! dropped files for their size) to find nested repositories and tracked files. A dropped
//! directory with nothing kept below collapses into one exclude line; otherwise its dropped
//! children get their own lines, so no line is an ancestor of a kept path (restic cannot
//! re-include inside an excluded directory). When measuring, kept files are `lstat`ed and
//! each `.git` measured whole, for [`super::included`].

use std::ffi::OsString;
use std::fs::{self, FileType};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ignore::gitignore::Gitignore;

use super::layers::{self, Decision, Layers};
use super::repo::{self, Repo};
use super::sample::Sampler;
use super::tracked::Tracked;
use super::{Excluded, Reason, WalkReport, exclude_file, included};
use crate::config::BackupSet;

pub(super) fn walk(
    set: &BackupSet,
    state_dir: &Path,
    measure: bool,
    mut sampler: Option<&mut Sampler>,
    progress: &mut dyn FnMut(),
) -> WalkReport {
    let start = Instant::now();
    let mut folders = Vec::new();
    let mut report = WalkReport {
        roots: set.roots.clone(),
        ..WalkReport::default()
    };
    for root in &set.roots {
        let (layers, errors) = Layers::root(root, &set.exclude, &set.keep);
        report.errors.extend(errors);
        let Ok(meta) = fs::symlink_metadata(root) else {
            report
                .errors
                .push(format!("root {} is missing", root.display()));
            continue;
        };
        let mut walker = Walker {
            state_dir,
            dev: meta.dev(),
            tracked: Tracked::default(),
            measure,
            folders: Vec::new(),
            sampler: sampler.as_deref_mut(),
            progress: &mut *progress,
            report: &mut report,
        };
        walker.add_enclosing_tracked(root);
        let mut out = Vec::new();
        let kept_bytes = walker.visit(root, &layers, None, &mut out).kept_bytes;
        folders.append(&mut walker.folders);
        report.included_bytes += kept_bytes;
        report.excluded.extend(out);
    }
    report.included = included::largest(&folders, &report.roots, report.included_bytes);
    split_unnameable(&mut report);
    report.duration = start.elapsed();
    report
}

fn split_unnameable(report: &mut WalkReport) {
    let (nameable, unnameable): (Vec<_>, Vec<_>) = report
        .excluded
        .drain(..)
        .partition(|e| exclude_file::line(&e.path).is_some());
    report.excluded = nameable;
    report.unnameable = unnameable.into_iter().map(|e| e.path).collect();
}

/// The walk of `dir` alone, with the filter in force where it lies under one of the set's
/// roots: what a full walk reports at and below a directory it keeps. A `dir` the set
/// drops, or a path to it that cannot be read, is an error, never an empty selection.
pub(super) fn walk_under(
    set: &BackupSet,
    state_dir: &Path,
    dir: &Path,
    progress: &mut dyn FnMut(),
) -> WalkReport {
    let (mut report, end) = under(set, state_dir, dir, true, progress);
    match end {
        Some(Chain::Unreadable) => report
            .errors
            .push(format!("cannot read the path to {}", dir.display())),
        Some(Chain::Dropped) => report
            .errors
            .push(format!("{} is not backed up", dir.display())),
        None => {}
    }
    report
}

/// The walk of `path`, a directory or anything else, as [`walk_under`] does it, or why the set
/// does not reach it.
pub(super) fn under(
    set: &BackupSet,
    state_dir: &Path,
    path: &Path,
    is_dir: bool,
    progress: &mut dyn FnMut(),
) -> (WalkReport, Option<Chain>) {
    let start = Instant::now();
    let mut report = WalkReport {
        roots: vec![path.to_owned()],
        ..WalkReport::default()
    };
    let Some(root) = set.roots.iter().find(|root| path.starts_with(root)) else {
        report
            .errors
            .push(format!("{} is outside the set", path.display()));
        return (report, None);
    };
    let (layers, errors) = Layers::root(root, &set.exclude, &set.keep);
    report.errors.extend(errors);
    let Ok(meta) = fs::symlink_metadata(root) else {
        report
            .errors
            .push(format!("root {} is missing", root.display()));
        return (report, None);
    };
    let mut walker = Walker::new(state_dir, meta.dev(), &mut report, progress);
    walker.add_enclosing_tracked(root);
    let mut out = Vec::new();
    let dir = path.parent().filter(|_| !is_dir).unwrap_or(path);
    let end = match walker.chain(root, layers, dir) {
        Ok((layers, rescue)) if is_dir => {
            walker.visit(dir, &layers, rescue.as_ref(), &mut out);
            None
        }
        Ok((layers, rescue)) => walker
            .lone(path, &layers, rescue.as_ref())
            .map_or(Some(Chain::Unreadable), |kept| {
                (!kept).then_some(Chain::Dropped)
            }),
        Err(end) => Some(end),
    };
    report.excluded = out;
    split_unnameable(&mut report);
    report.duration = start.elapsed();
    (report, end)
}

/// Whether the walk of the set would back up `dir` or anything under it, deciding only the
/// directories from the root down to `dir` and, when git ignores `dir`, what its subtree
/// rescues. Agrees with a full walk's [`super::Coverage`]; anything this cannot read counts
/// as covered: coverage recomputed at action time fails closed.
pub(super) fn covers(set: &BackupSet, state_dir: &Path, dir: &Path) -> bool {
    set.roots
        .iter()
        .filter(|root| dir.starts_with(root))
        .any(|root| chain_covers(set, root, state_dir, dir))
}

fn chain_covers(set: &BackupSet, root: &Path, state_dir: &Path, target: &Path) -> bool {
    let (layers, _) = Layers::root(root, &set.exclude, &set.keep);
    let Ok(meta) = fs::symlink_metadata(root) else {
        return true;
    };
    let mut report = WalkReport::default();
    let mut quiet = || {};
    let mut walker = Walker::new(state_dir, meta.dev(), &mut report, &mut quiet);
    walker.add_enclosing_tracked(root);
    match walker.chain(root, layers, target) {
        Err(Chain::Unreadable) => true,
        Err(Chain::Dropped) => false,
        // Inside a directory git ignores, only nested repositories and tracked files are kept.
        Ok((layers, rescue)) => rescue.is_none_or(|reason| {
            walker
                .visit(target, &layers, Some(&reason), &mut Vec::new())
                .kept
        }),
    }
}

/// Why the path from a root down to a directory ends before it.
pub(super) enum Chain {
    /// A directory on the way could not be read.
    Unreadable,
    /// The set drops the directory or an ancestor, or it lies on another filesystem.
    Dropped,
}

struct Walker<'a> {
    state_dir: &'a Path,
    /// Device of the root being walked; other devices are mount points.
    dev: u64,
    /// Files git tracks, from every repository seen so far: kept though git ignores them.
    tracked: Tracked,
    /// Whether to measure what is backed up: a backup records it, coverage does not need it.
    measure: bool,
    /// Every visited directory and `.git` with the allocated bytes backed up below it.
    folders: Vec<(PathBuf, u64)>,
    /// Offered every kept file, when sampling; only then is `.git` descended into.
    sampler: Option<&'a mut Sampler>,
    /// Called for every entry read, so a supervised caller's watchdog sees a long walk move
    /// and a walk blocked on one directory stays stalled.
    progress: &'a mut dyn FnMut(),
    report: &'a mut WalkReport,
}

/// The result of visiting one directory.
struct Visit {
    /// Something below is backed up, so the directory cannot collapse into one line.
    kept: bool,
    /// Allocated bytes below, counted only inside directories git ignores.
    bytes: u64,
    /// Allocated bytes backed up below.
    kept_bytes: u64,
}

impl<'a> Walker<'a> {
    fn new(
        state_dir: &'a Path,
        dev: u64,
        report: &'a mut WalkReport,
        progress: &'a mut dyn FnMut(),
    ) -> Self {
        Self {
            state_dir,
            dev,
            tracked: Tracked::default(),
            measure: false,
            folders: Vec::new(),
            sampler: None,
            progress,
            report,
        }
    }

    /// The layers in force for `target`'s children and the git reason when `target` lies
    /// inside a directory git ignores, deciding each directory from `root` down.
    fn chain(
        &mut self,
        root: &Path,
        mut layers: Layers,
        target: &Path,
    ) -> Result<(Layers, Option<Reason>), Chain> {
        let relative = target.strip_prefix(root).map_err(|_| Chain::Dropped)?;
        let mut dir = root.to_path_buf();
        let mut rescue: Option<Reason> = None;
        for component in relative.components() {
            let entries = read_dir_sorted(&dir, self.progress).map_err(|_| Chain::Unreadable)?;
            (self.progress)();
            let (next, kept_rescue) = self.enter(&dir, &entries, &layers, rescue.as_ref());
            let kept_rescue = kept_rescue.cloned();
            layers = next;
            let child = dir.join(component);
            if self.is_mount(&child) {
                return Err(Chain::Dropped);
            }
            rescue = match self.decide(&child, true, &layers, kept_rescue.as_ref()) {
                Decision::Keep => None,
                Decision::DropForBackup(_) => return Err(Chain::Dropped),
                Decision::DropForGit(reason) => Some(reason),
            };
            dir = child;
        }
        Ok((layers, rescue))
    }

    /// Whether the set keeps `path`, which is no directory; `layers` and `rescue` are those
    /// its directory is reached with.
    fn lone(
        &mut self,
        path: &Path,
        layers: &Layers,
        rescue: Option<&Reason>,
    ) -> std::io::Result<bool> {
        let dir = path.parent().unwrap_or(path);
        let entries = read_dir_sorted(dir, self.progress)?;
        let (layers, rescue) = self.enter(dir, &entries, layers, rescue);
        let mut visit = Visit {
            kept: false,
            bytes: 0,
            kept_bytes: 0,
        };
        let path = path.to_path_buf();
        self.child(path, false, &layers, rescue, &mut visit, &mut Vec::new());
        Ok(visit.kept)
    }

    /// A root inside a repository still keeps that repository's tracked files.
    fn add_enclosing_tracked(&mut self, root: &Path) {
        if root.join(".git").symlink_metadata().is_ok() {
            return;
        }
        if let Some(work_tree) = repo::enclosing_work_tree(root)
            && let Err(e) = self.tracked.add(&work_tree)
        {
            self.report.fall_back(e);
        }
    }

    /// Visits `dir`'s children, appending exclusions to `out`. `rescue` is the git reason when
    /// `dir` lies inside a directory git ignores.
    fn visit(
        &mut self,
        dir: &Path,
        layers: &Layers,
        rescue: Option<&Reason>,
        out: &mut Vec<Excluded>,
    ) -> Visit {
        let entries = match read_dir_sorted(dir, self.progress) {
            Ok(entries) => entries,
            Err(e) => {
                self.report
                    .errors
                    .push(format!("cannot read {}: {e}", dir.display()));
                // Unknown contents are never excluded as a whole.
                return Visit {
                    kept: true,
                    bytes: 0,
                    kept_bytes: 0,
                };
            }
        };
        let (layers, rescue) = self.enter(dir, &entries, layers, rescue);
        let mut visit = Visit {
            kept: rescue.is_none(),
            bytes: 0,
            kept_bytes: 0,
        };
        for (name, file_type) in entries {
            self.report.entries += 1;
            (self.progress)();
            let path = dir.join(&name);
            if name == ".git" {
                visit.kept = true;
                if let Some(sampler) = self.sampler.as_deref_mut()
                    && file_type.is_dir()
                {
                    sampler.offer_git(&path, self.dev, self.progress);
                }
                let bytes = self.kept_size(&path, file_type.is_dir());
                if bytes > 0 {
                    visit.kept_bytes += bytes;
                    self.folders.push((path, bytes));
                }
                continue;
            }
            self.child(path, file_type.is_dir(), &layers, rescue, &mut visit, out);
        }
        if visit.kept_bytes > 0 {
            self.folders.push((dir.to_path_buf(), visit.kept_bytes));
        }
        visit
    }

    /// The layers and rescue reason in force for the children of `dir`, given its entries and
    /// the layers and rescue it was reached with.
    fn enter<'r>(
        &mut self,
        dir: &Path,
        entries: &[(OsString, FileType)],
        layers: &Layers,
        rescue: Option<&'r Reason>,
    ) -> (Layers, Option<&'r Reason>) {
        let has = |name: &str| entries.iter().any(|(n, _)| n == name);
        let is_repository = has(".git");
        let mut layers = if is_repository {
            self.enter_repository(dir, layers)
        } else {
            layers.clone()
        };
        let mut rescue = if is_repository { None } else { rescue };
        if has(".resticignore") {
            if let Some(file) = self.ignore_file(dir, ".resticignore") {
                layers = layers.with_resticignore(file);
            } else {
                layers = layers.resticignore_lost();
                // It may re-include what git's files drop with a directory above.
                rescue = None;
            }
        }
        if rescue.is_none() && has(".gitignore") && layers.git_enabled() {
            layers = match self.ignore_file(dir, ".gitignore") {
                Some(file) => layers.with_gitignore(file),
                None => layers.without_git(),
            };
        }
        (layers, rescue)
    }

    /// The filter's decision for one child, before the mount-point check.
    fn decide(
        &self,
        path: &Path,
        is_dir: bool,
        layers: &Layers,
        rescue: Option<&Reason>,
    ) -> Decision {
        if path == self.state_dir {
            Decision::DropForBackup(Reason::StateDir)
        } else if let Some(reason) = rescue {
            layers.backup_drop(path, is_dir).map_or_else(
                || Decision::DropForGit(reason.clone()),
                Decision::DropForBackup,
            )
        } else {
            layers.decide(path, is_dir)
        }
    }

    fn child(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        layers: &Layers,
        rescue: Option<&Reason>,
        visit: &mut Visit,
        out: &mut Vec<Excluded>,
    ) {
        let decision = self.decide(&path, is_dir, layers, rescue);
        if is_dir && !matches!(decision, Decision::DropForBackup(_)) && self.is_mount(&path) {
            self.report.errors.push(format!(
                "{} is another filesystem and is not backed up",
                path.display()
            ));
            out.push(excluded(path, true, 0, Reason::OtherFilesystem));
            return;
        }
        match decision {
            Decision::Keep if is_dir => {
                visit.kept_bytes += self.visit(&path, layers, None, out).kept_bytes;
                visit.kept = true;
            }
            Decision::Keep => {
                visit.kept_bytes += self.kept_file(&path);
                visit.kept = true;
            }
            Decision::DropForBackup(reason) => {
                let bytes = if is_dir {
                    du_reporting(&path, self.progress)
                } else {
                    file_bytes(&path)
                };
                visit.bytes += bytes;
                out.push(excluded(path, is_dir, bytes, reason));
            }
            Decision::DropForGit(reason) if is_dir => {
                let mut below = Vec::new();
                let inner = self.visit(&path, layers, Some(&reason), &mut below);
                if inner.kept {
                    out.append(&mut below);
                    visit.kept_bytes += inner.kept_bytes;
                    visit.kept = true;
                } else {
                    visit.bytes += inner.bytes;
                    // Folding hides the set's own drops inside; archive must still see them.
                    self.report.dropped_in_ignored.extend(
                        below
                            .into_iter()
                            .filter(|e| !matches!(e.reason, Reason::Gitignore { .. }))
                            .map(|e| e.path),
                    );
                    out.push(excluded(path, true, inner.bytes, reason));
                }
            }
            Decision::DropForGit(_) if self.tracked.contains(&path) => {
                visit.kept_bytes += self.kept_file(&path);
                visit.kept = true;
            }
            Decision::DropForGit(reason) => {
                let bytes = file_bytes(&path);
                visit.bytes += bytes;
                out.push(excluded(path, false, bytes, reason));
            }
        }
    }

    fn enter_repository(&mut self, work_tree: &Path, layers: &Layers) -> Layers {
        self.report.repositories += 1;
        self.report.work_trees.push(work_tree.to_owned());
        let repo = Repo::open(work_tree, &mut self.tracked);
        if let Some(error) = &repo.git_error {
            self.report.fall_back(format!(
                "{error}; backing up {} without its git ignore files",
                work_tree.display()
            ));
        }
        layers.enter_repository(repo.info_exclude, repo.git_error.is_none())
    }

    /// Reads `dir/name`; a problem is reported and the caller fails closed.
    fn ignore_file(&mut self, dir: &Path, name: &str) -> Option<Gitignore> {
        layers::read_ignore_file(dir, &dir.join(name))
            .map_err(|error| {
                self.report.fall_back(format!(
                    "{error}; backing up more of {} than its ignore files ask",
                    dir.display()
                ));
            })
            .ok()
    }

    /// A kept file outside `.git`: offered to the sampler, measured when measuring.
    fn kept_file(&mut self, path: &Path) -> u64 {
        if let Some(sampler) = self.sampler.as_deref_mut() {
            sampler.offer(path);
        }
        self.kept_size(path, false)
    }

    /// Allocated bytes of a kept path, or 0 when not measuring.
    fn kept_size(&mut self, path: &Path, is_dir: bool) -> u64 {
        match (self.measure, is_dir) {
            (false, _) => 0,
            (true, true) => du_reporting(path, self.progress),
            (true, false) => file_bytes(path),
        }
    }

    fn is_mount(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.dev() != self.dev)
    }
}

fn excluded(path: PathBuf, is_dir: bool, bytes: u64, reason: Reason) -> Excluded {
    Excluded {
        path,
        is_dir,
        bytes,
        reason,
    }
}

fn read_dir_sorted(
    dir: &Path,
    progress: &mut dyn FnMut(),
) -> std::io::Result<Vec<(OsString, FileType)>> {
    let mut entries = fs::read_dir(dir)?
        .map(|entry| {
            let e = entry?;
            progress();
            Ok((e.file_name(), e.file_type()?))
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn file_bytes(path: &Path) -> u64 {
    fs::symlink_metadata(path).map_or(0, |meta| meta.blocks() * 512)
}

/// Allocated bytes under `dir` on its own filesystem; unreadable parts count as zero.
pub(crate) fn du(dir: &Path) -> u64 {
    du_reporting(dir, &mut || {})
}

/// [`du`], calling `progress` for every entry measured.
fn du_reporting(dir: &Path, progress: &mut dyn FnMut()) -> u64 {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    let dev = meta.dev();
    let mut total = meta.blocks() * 512;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            progress();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.dev() != dev {
                continue;
            }
            total += meta.blocks() * 512;
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}
