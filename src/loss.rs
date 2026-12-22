//! Finds backed-up paths a rule change took out of the backup.
//!
//! An excluded path says nothing about whether it was ever backed up: a build directory that
//! appears already ignored never was. The last complete snapshot knows. Each complete backup
//! is compared with the [`Baseline`] the one before left: paths excluded now but not then, and
//! roots gone from the set, are looked up in the baseline's snapshot, and only what it holds
//! is lost. The baseline moves on only with an answer, so an unreachable repository postpones
//! the comparison and never fails the backup.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use jiff::Timestamp;

use crate::presence::look;
use crate::restic::{Failure, Halt, Restic, Snapshot};
use crate::schedule::CHANGE_SHOWN;
use crate::state::{Baseline, Change, Lock, LostPath, PairRecord, Shrunk, StateDir};
use crate::walk::{Reason, WalkReport};

/// How a comparison ended.
#[derive(Debug)]
pub enum Comparison {
    /// What this backup no longer holds, if anything.
    Answered(Option<Shrunk>),
    /// There was no answer; the next backup compares with the same baseline.
    Postponed(Halt),
}

/// What a comparison works with.
pub struct Comparer<'a> {
    pub restic: Restic<'a>,
    pub state: &'a StateDir,
    /// The destination's lock.
    pub lock: &'a Lock,
    pub machine: &'a str,
    pub home: &'a Path,
}

impl Comparer<'_> {
    /// Compares the selection `walk` of the complete snapshot `snapshot` with the pair's
    /// baseline, records what was lost in `pair` and makes this selection the new baseline.
    /// `on_activity` is called as restic is asked and answers. Without an answer the baseline
    /// stays and `pair` counts it.
    pub fn compare(
        &self,
        walk: &WalkReport,
        snapshot: &str,
        pair: &mut PairRecord,
        on_activity: &mut dyn FnMut(),
    ) -> Comparison {
        let failed = |e: anyhow::Error| {
            Comparison::Postponed(Halt::Failed {
                failure: Failure::Other,
                cause: format!("{e:#}"),
            })
        };
        let comparison = self
            .answer(walk, snapshot, pair, on_activity)
            .unwrap_or_else(failed);
        if let Comparison::Postponed(Halt::Failed { failure, cause }) = &comparison {
            pair.postpone_comparison(Timestamp::now(), *failure, cause);
            if let Err(e) = self.state.write_pair(self.lock, pair) {
                return failed(e);
            }
        }
        comparison
    }

    fn answer(
        &self,
        walk: &WalkReport,
        snapshot: &str,
        pair: &mut PairRecord,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Comparison> {
        if let Some(cause) = &walk.fell_back {
            // Its extra paths would look dropped once the ignore files work again.
            anyhow::bail!("more was backed up than the rules ask: {cause}");
        }
        let now = Timestamp::now();
        let selection = Selection::new(walk, self.home);
        let baseline = self.state.read_baseline(&pair.destination, &pair.set)?;
        let mut changes = Vec::new();
        let mut found = None;
        if let Some(baseline) = baseline {
            let dropped = selection.dropped_since(&baseline);
            let paths = match self.held(
                &baseline.snapshot,
                &pair.set,
                dropped,
                &selection,
                on_activity,
            )? {
                Ok(paths) => paths,
                Err(halt) => return Ok(Comparison::Postponed(halt)),
            };
            changes = selection.still_dropped(baseline.changes, now);
            if !paths.is_empty() {
                let change = Change {
                    at: now,
                    snapshot: baseline.snapshot,
                    paths,
                };
                found = Some(change.summary());
                changes.push(change);
            }
        }
        // The alert is recorded before the baseline moves: a crash between the two repeats the
        // comparison instead of losing its result.
        pair.shrunk = changes.iter().map(Change::summary).collect();
        self.state.write_pair(self.lock, pair)?;
        let baseline = Baseline {
            snapshot: snapshot.to_owned(),
            roots: walk.roots.clone(),
            excluded: walk.excluded.iter().map(|e| e.path.clone()).collect(),
            changes,
        };
        self.state
            .write_baseline(self.lock, &pair.destination, &pair.set, &baseline)?;
        // Only now: a baseline that cannot be written is a postponement like any other.
        if pair.comparison_postponed.take().is_some() {
            self.state.write_pair(self.lock, pair)?;
        }
        Ok(Comparison::Answered(found))
    }

    /// The `dropped` paths for which `snapshot` holds a file that is still on disk but no longer
    /// backed up: a file deleted since is no rule's doing. A snapshot missing from a complete
    /// listing of the set's holds nothing. Otherwise why there is no answer.
    fn held(
        &self,
        snapshot: &str,
        set: &str,
        mut dropped: Vec<LostPath>,
        selection: &Selection,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<Vec<LostPath>, Halt>> {
        let wanted: Vec<PathBuf> = dropped.iter().map(|lost| lost.path.clone()).collect();
        let mut counts = |path: &Path| Ok(!selection.keeps(path) && look(path)?.is_some());
        let id = Snapshot::Id(snapshot);
        let halt = match self.restic.holding(id, &wanted, &mut counts, on_activity)? {
            Ok(held) => {
                dropped.retain(|lost| held.contains(&lost.path));
                return Ok(Ok(dropped));
            }
            Err(Halt::Interrupted) => return Ok(Err(Halt::Interrupted)),
            Err(halt) => halt,
        };
        Ok(
            match self.restic.snapshots(self.machine, set, on_activity)? {
                Ok(all) if all.iter().all(|s| s.id != snapshot) => Ok(Vec::new()),
                Ok(_) => Err(halt),
                // Why the snapshot is not even listed says more: the network, a lock, a stop.
                Err(unlisted) => Err(unlisted),
            },
        )
    }
}

/// What a set backs up now.
struct Selection<'a> {
    walk: &'a WalkReport,
    /// Every excluded path and what drops it. In path order what lies below a path follows it.
    excluded: BTreeMap<&'a Path, &'a Reason>,
    home: &'a Path,
}

impl<'a> Selection<'a> {
    fn new(walk: &'a WalkReport, home: &'a Path) -> Self {
        let excluded = walk.excluded.iter();
        Self {
            walk,
            excluded: excluded.map(|e| (e.path.as_path(), &e.reason)).collect(),
            home,
        }
    }

    /// What drops `path` itself or an ancestor of it.
    fn dropped_by(&self, path: &Path) -> Option<&'a Reason> {
        path.ancestors().find_map(|a| self.excluded.get(a)).copied()
    }

    /// What drops `path`, or the first thing dropped below it.
    fn drops(&self, path: &Path) -> Option<&'a Reason> {
        let below = || {
            let (first, reason) = self.excluded.range(path..).next()?;
            first.starts_with(path).then_some(*reason)
        };
        self.dropped_by(path).or_else(below)
    }

    /// Whether `path` lies under a root and nothing drops it or an ancestor.
    fn keeps(&self, path: &Path) -> bool {
        under(&self.walk.roots, path) && self.dropped_by(path).is_none()
    }

    /// Earlier changes without what is backed up again and without those too old to show. A
    /// path stays while anything below it is dropped, though that may never have been backed
    /// up: a hidden loss is worse than an alert shown a few days too long. One deleted since
    /// stays too: the snapshot is all that is left of it.
    fn still_dropped(&self, mut changes: Vec<Change>, now: Timestamp) -> Vec<Change> {
        for change in &mut changes {
            change.paths.retain_mut(|lost| {
                if let Some(reason) = self.drops(&lost.path) {
                    lost.reason = reason.describe(self.home);
                    return true;
                }
                !self.keeps(&lost.path) || !matches!(look(&lost.path), Ok(Some(_)))
            });
        }
        changes.retain(|c| !c.paths.is_empty() && now.duration_since(c.at) < CHANGE_SHOWN);
        changes
    }

    /// What `baseline` may have held that this selection does not: roots no longer kept, by any
    /// root or because a rule drops them from a wider one, and newly excluded paths. Whether its
    /// snapshot really has them is for restic to say.
    fn dropped_since(&self, baseline: &Baseline) -> Vec<LostPath> {
        let before: HashSet<&Path> = baseline.excluded.iter().map(PathBuf::as_path).collect();
        let mut dropped = BTreeMap::new();
        for e in &self.walk.excluded {
            if under(&baseline.roots, &e.path) && !e.path.ancestors().any(|a| before.contains(a)) {
                dropped.insert(&e.path, e.reason.describe(self.home));
            }
        }
        for root in &baseline.roots {
            if !under(&self.walk.roots, root) {
                dropped.insert(root, "root removed from the set".to_owned());
            } else if let Some(reason) = self.dropped_by(root) {
                dropped.insert(root, reason.describe(self.home));
            }
        }
        dropped
            .into_iter()
            .map(|(path, reason)| LostPath {
                path: path.clone(),
                reason,
            })
            .collect()
    }
}

fn under(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}
