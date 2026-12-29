//! What is big in a sample, and what grew between two.
//!
//! Growth is named once, at the most specific directory that explains it. Going up from the
//! deepest directories, one is listed when it grew by at least [`LISTED`] apart from what is
//! listed below it. So a chain of parents collapses into the directory at its end, and many
//! small growths into their common parent. A directory in both samples shows its true growth,
//! whatever its neighbours did. One missing from the older sample may only have taken the place
//! of others, as a cache's `v2` does of `v1`: what vanished beside it is taken off.
//!
//! A hard-linked file whose counted link was removed counts at its next link, which can look
//! like growth there; samples do not hold what would tell.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::THRESHOLD;
use crate::state::UsageSample;
use crate::walk::{self, Included};

/// Growth is measured against the oldest sample within this time.
const WINDOW: SignedDuration = SignedDuration::from_hours(7 * 24);
/// The least growth worth a line.
pub const LISTED: u64 = 1 << 30;

/// What grew between two samples of the same roots, most first.
#[derive(Debug)]
pub struct Comparison {
    pub since: Timestamp,
    pub grown: Vec<Grown>,
}

/// A directory that grew, apart from the listed directories inside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grown {
    pub path: PathBuf,
    /// How much it grew.
    pub bytes: u64,
    /// `bytes` is the least it can be: the older sample lacks the directory, which then held
    /// anything below [`THRESHOLD`], or its content under a name that vanished.
    pub at_least: bool,
    /// All it holds now, listed directories included.
    pub now_bytes: u64,
}

/// The directories holding the most, each without the listed ones inside it.
pub fn biggest(sample: &UsageSample) -> Vec<Included> {
    let dirs: Vec<(PathBuf, u64)> = sample.dirs.iter().map(|(p, b)| (p.clone(), *b)).collect();
    walk::largest(&dirs, &sample.roots, sample.bytes)
}

/// The newest sample of the `declared` roots, and the samples before it.
pub fn latest<'a>(
    samples: &'a [UsageSample],
    declared: &[PathBuf],
) -> Option<(&'a UsageSample, &'a [UsageSample])> {
    let last = samples.iter().rposition(|s| s.declared == declared)?;
    Some((&samples[last], &samples[..last]))
}

/// The newest sample of the `declared` roots and what its growth is measured from: the oldest
/// one of the week before it that measured the same directories. `None` without one.
pub fn baseline<'a>(
    samples: &'a [UsageSample],
    declared: &[PathBuf],
) -> Option<(&'a UsageSample, &'a UsageSample)> {
    let (new, earlier) = latest(samples, declared)?;
    let old = earlier
        .iter()
        .find(|old| new.at.duration_since(old.at) <= WINDOW && old.roots == new.roots)?;
    Some((old, new))
}

/// How much directory `path` grew from `old` to `new` with all it holds, 0 when it did not. The
/// least it can be when `old` lacks it, since it then held anything below [`THRESHOLD`]. `None`
/// when a sample does not say.
pub fn grew(old: &UsageSample, new: &UsageSample, path: &Path) -> Option<u64> {
    let now = *new.dirs.get(path)?;
    if path.ancestors().any(|p| old.unreadable_dirs.contains(p)) {
        return None;
    }
    let before = old.dirs.get(path).copied().unwrap_or(THRESHOLD);
    Some(now.saturating_sub(before))
}

/// What grew from the [`baseline`] of the `declared` roots to their newest sample.
pub fn compare(samples: &[UsageSample], declared: &[PathBuf]) -> Option<Comparison> {
    let (old, new) = baseline(samples, declared)?;
    let mut growth = Growth::new(old, new);
    for root in &new.roots {
        growth.explain(root, 0);
    }
    let mut grown = growth.grown;
    grown.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    Some(Comparison {
        since: old.at,
        grown,
    })
}

struct Growth<'a> {
    old: &'a UsageSample,
    new: &'a UsageSample,
    below: BTreeMap<&'a Path, BTreeSet<&'a Path>>,
    /// What the directories that vanished from a directory held.
    vanished: BTreeMap<&'a Path, u64>,
    /// How much of a directory's change may only be the older measurement not having read it.
    unknown: BTreeMap<&'a Path, i128>,
    grown: Vec<Grown>,
}

impl<'a> Growth<'a> {
    fn new(old: &'a UsageSample, new: &'a UsageSample) -> Self {
        let mut below: BTreeMap<&Path, BTreeSet<&Path>> = BTreeMap::new();
        for path in new.dirs.keys().filter(|path| !new.roots.contains(path)) {
            if let Some(parent) = path.parent() {
                below.entry(parent).or_default().insert(path);
            }
        }
        let mut vanished: BTreeMap<&Path, u64> = BTreeMap::new();
        for (path, bytes) in &old.dirs {
            let there = new.dirs.contains_key(path)
                || new.shrunk.contains(path)
                || new.unreadable_dirs.contains(path);
            if let Some(parent) = path.parent().filter(|_| !there) {
                let sum = vanished.entry(parent).or_default();
                *sum = sum.saturating_add(*bytes);
            }
        }
        let mut growth = Self {
            old,
            new,
            below,
            vanished,
            unknown: BTreeMap::new(),
            grown: Vec::new(),
        };
        for path in &old.unreadable_dirs {
            growth.discount(path);
        }
        growth
    }

    /// Takes what `path`, unreadable in the older sample, may have held then out of the change
    /// of every directory above it, up to its root.
    fn discount(&mut self, path: &'a Path) {
        let roots = &self.new.roots;
        if roots.iter().any(|root| root == path) {
            return;
        }
        let mut above: Vec<&Path> = Vec::new();
        for parent in path.ancestors().skip(1) {
            above.push(parent);
            if roots.iter().any(|root| root == parent) {
                break;
            }
        }
        let counted = above.iter().any(|p| self.old.unreadable_dirs.contains(*p));
        if counted {
            return;
        }
        let before = self.old.dirs.get(path).copied();
        let appeared = match self.new.dirs.get(path) {
            Some(now) => now.saturating_sub(before.unwrap_or_default()),
            None if before.is_some() || self.new.unreadable_dirs.contains(path) => 0,
            None => THRESHOLD,
        };
        for parent in above {
            *self.unknown.entry(parent).or_default() += i128::from(appeared);
        }
    }

    /// Lists what grew at and under `path`, which is in the newer sample. `replaced` is what it
    /// took over from vanished directories, if the older sample lacks it. Returns how much of
    /// its growth is accounted for.
    fn explain(&mut self, path: &'a Path, replaced: u64) -> i128 {
        if self.old.unreadable_dirs.contains(path) {
            return 0;
        }
        let now = self.new.dirs.get(path).copied().unwrap_or_default();
        let known = self.old.dirs.get(path).copied();
        // One missing from the older sample held anything below the threshold.
        let before = known.unwrap_or(replaced.max(THRESHOLD));
        let grew = i128::from(now) - i128::from(before) - self.unknown.get(path).unwrap_or(&0);

        // What vanished here, or what a new directory replaced as a whole, goes to the new
        // directories in it, largest first and each byte once.
        let mut left = self.vanished.get(path).copied().unwrap_or(replaced);
        let below = self.below.remove(path).unwrap_or_default();
        let size = |child: &Path| self.new.dirs.get(child).copied().unwrap_or_default();
        let mut below: Vec<(&Path, u64)> = below.into_iter().map(|c| (c, size(c))).collect();
        below.sort_by_key(|(_, bytes)| Reverse(*bytes));
        let mut listed = 0;
        for (child, bytes) in below {
            let new =
                !self.old.dirs.contains_key(child) && !self.old.unreadable_dirs.contains(child);
            let taken = if new { left.min(bytes) } else { 0 };
            left -= taken;
            listed += self.explain(child, taken);
        }

        let rest = grew - listed;
        if rest < i128::from(LISTED) {
            return listed.min(grew).max(0);
        }
        self.grown.push(Grown {
            path: path.to_path_buf(),
            bytes: u64::try_from(rest).unwrap_or(u64::MAX),
            at_least: known.is_none(),
            now_bytes: now,
        });
        grew
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// A sample of root `/r` holding the given directories, in tenths of a GiB.
    pub fn sample(at: Timestamp, dirs: &[(&str, u64)]) -> UsageSample {
        let root = PathBuf::from("/r");
        let dirs: BTreeMap<PathBuf, u64> = dirs
            .iter()
            .map(|(path, tenths)| (root.join(path), tenths * GIB / 10))
            .collect();
        UsageSample {
            at,
            duration_ms: 0,
            declared: vec![root.clone()],
            unavailable: Vec::new(),
            bytes: dirs.get(&root).copied().unwrap_or_default(),
            entries: 0,
            unreadable: 0,
            unreadable_dirs: BTreeSet::new(),
            roots: vec![root],
            skipped: Vec::new(),
            volume: None,
            dirs,
            shrunk: BTreeSet::new(),
        }
    }

    type Dirs<'a> = &'a [(&'a str, u64)];

    fn pair(old: Dirs<'_>, new: Dirs<'_>) -> [UsageSample; 2] {
        let later = Timestamp::UNIX_EPOCH + SignedDuration::from_hours(1);
        [sample(Timestamp::UNIX_EPOCH, old), sample(later, new)]
    }

    /// The grown paths under `/r` in tenths of a GiB, rounded.
    fn listed(samples: &[UsageSample]) -> Vec<(String, u64)> {
        let newest = samples.last().expect("a sample");
        let grown = compare(samples, &newest.declared)
            .expect("comparable")
            .grown;
        grown
            .into_iter()
            .map(|g| {
                let path = g.path.strip_prefix("/r").expect("under the root");
                (path.display().to_string(), (g.bytes * 10 + GIB / 2) / GIB)
            })
            .collect()
    }

    fn grown(old: Dirs<'_>, new: Dirs<'_>) -> Vec<(String, u64)> {
        listed(&pair(old, new))
    }

    fn at(expected: Dirs<'_>) -> Vec<(String, u64)> {
        expected
            .iter()
            .map(|(p, b)| ((*p).to_owned(), *b))
            .collect()
    }

    #[test]
    fn growth_is_named_once_at_the_deepest_directory_that_explains_it() {
        let old = [("", 100), ("a", 50), ("a/b", 40), ("a/b/c", 30)];
        let new = [("", 300), ("a", 250), ("a/b", 240), ("a/b/c", 230)];
        assert_eq!(grown(&old, &new), at(&[("a/b/c", 200)]));
        // The parent is listed too when it grew on its own, for those bytes only.
        let new = [("", 330), ("a", 280), ("a/b", 270), ("a/b/c", 230)];
        assert_eq!(grown(&old, &new), at(&[("a/b/c", 200), ("a/b", 30)]));
    }

    #[test]
    fn many_small_growths_are_named_at_their_common_parent() {
        let old = [("", 100), ("p", 90), ("p/1", 30), ("p/2", 30), ("p/3", 30)];
        let new = [("", 118), ("p", 108), ("p/1", 36), ("p/2", 36), ("p/3", 36)];
        assert_eq!(grown(&old, &new), at(&[("p", 18)]));
        // Losses beside them count.
        let new = [("", 102), ("p", 92), ("p/1", 39), ("p/2", 23), ("p/3", 30)];
        assert_eq!(grown(&old, &new), at(&[]));
    }

    #[test]
    fn a_loss_does_not_hide_growth_beside_it() {
        let old = [("", 400), ("films", 300), ("x", 20)];
        let new = [("", 330), ("films", 100), ("x", 150)];
        assert_eq!(grown(&old, &new), at(&[("x", 130)]));
        let deleted = [("", 230), ("x", 150)];
        assert_eq!(grown(&old, &deleted), at(&[("x", 130)]));
        // Nor does what vanished elsewhere reduce a new directory.
        let old = [("", 400), ("a", 300), ("a/films", 300), ("b", 20)];
        let new = [("", 220), ("b", 220), ("b/x", 200)];
        assert_eq!(grown(&old, &new), at(&[("b/x", 198)]));
    }

    #[test]
    fn a_new_directory_grew_by_more_than_what_vanished_beside_it() {
        let old = [("", 100), ("c", 20), ("c/v1", 20), ("c/v1/data", 20)];
        let new = [("", 120), ("c", 40), ("c/v2", 40), ("c/v2/data", 40)];
        assert_eq!(grown(&old, &new), at(&[("c/v2/data", 20)]));
        let same = [("", 100), ("c", 20), ("c/v2", 20), ("c/v2/data", 20)];
        assert_eq!(grown(&old, &same), at(&[]));
        // Two new directories do not both make up for the one that vanished.
        let two = [("", 180), ("c", 100), ("c/v2", 60), ("c/v3", 40)];
        assert_eq!(grown(&old, &two), at(&[("c/v2", 40), ("c/v3", 38)]));
    }

    #[test]
    fn a_directory_new_to_the_sample_is_not_overstated() {
        // It may have held up to 256 MiB.
        let samples = pair(&[("", 100)], &[("", 200), ("n", 100), ("n/deep", 100)]);
        let grown = compare(&samples, &samples[0].declared).expect("two").grown;
        assert_eq!(grown.len(), 1, "{grown:?}");
        assert_eq!(grown[0].path, Path::new("/r/n/deep"));
        assert_eq!(grown[0].bytes, 10 * GIB - THRESHOLD);
        assert!(grown[0].at_least);
        assert_eq!(grown[0].now_bytes, 10 * GIB);
    }

    #[test]
    fn what_the_older_sample_could_not_read_is_no_growth() {
        let old = [("", 100), ("a", 50)];
        let new = [
            ("", 330),
            ("a", 280),
            ("a/x", 200),
            ("a/x/y", 200),
            ("a/z", 30),
        ];
        let mut samples = pair(&old, &new);
        samples[0].unreadable_dirs.insert("/r/a/x".into());
        assert_eq!(listed(&samples), at(&[("a/z", 28)]));
        // Its content may also have stayed below the threshold since.
        samples[1].dirs = pair(&[], &[("", 111), ("a", 61)])[1].dirs.clone();
        assert_eq!(listed(&samples), at(&[]));
        // Still unreadable, it changed nothing.
        samples[1].unreadable_dirs.insert("/r/a/x".into());
        assert_eq!(listed(&samples), at(&[("a", 11)]));
        samples[0].unreadable_dirs.insert("/r".into());
        assert_eq!(listed(&samples), at(&[]));
    }

    #[test]
    fn a_measured_root_inside_another_is_not_part_of_it() {
        let mut samples = pair(
            &[("", 100), ("mnt", 100)],
            &[("", 130), ("mnt", 150), ("mnt/x", 50)],
        );
        for sample in &mut samples {
            sample.roots.push("/r/mnt".into());
        }
        assert_eq!(listed(&samples), at(&[("mnt/x", 48), ("", 30)]));
    }

    #[test]
    fn the_baseline_is_the_oldest_sample_of_the_week_with_the_same_roots() {
        let day = |n: i64| Timestamp::UNIX_EPOCH + SignedDuration::from_hours(24 * n);
        let mut samples: Vec<_> = (0..10).map(|n| sample(day(n), &[("", 100)])).collect();
        let declared = samples[0].declared.clone();
        let since = |samples: &[UsageSample]| compare(samples, &declared).map(|c| c.since);
        assert_eq!(since(&samples), Some(day(2)));
        // One of the roots led elsewhere.
        for sample in &mut samples[..5] {
            sample.roots = vec!["/other".into()];
        }
        assert_eq!(since(&samples), Some(day(5)));
        // The config named other roots for a while.
        samples[9].declared = vec!["/other".into()];
        samples[9].roots = vec!["/other".into()];
        let (newest, _) = latest(&samples, &declared).expect("the one before");
        assert_eq!(newest.at, day(8));
        assert_eq!(since(&samples), Some(day(5)));
        assert_eq!(since(&samples[..1]), None);
        assert_eq!(since(&[]), None);
    }
}
