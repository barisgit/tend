//! Which paths a snapshot holds with content.

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use super::{Halt, Restic, Snapshot};

/// Bytes of paths handed to one `restic ls`, well under the argument limit of either platform.
const ARGUMENT_BYTES: usize = 128 * 1024;

impl Restic<'_> {
    /// The `wanted` paths `snapshot` holds as, or above, anything but a directory: a path it has
    /// only as empty directories has no content. Only what `counts` accepts does, and only
    /// directories it accepts are searched. restic lists a directory's direct children, so
    /// subdirectories are asked for level by level until a file decides.
    pub fn holding(
        &self,
        snapshot: Snapshot,
        wanted: &[PathBuf],
        counts: &mut dyn FnMut(&Path) -> io::Result<bool>,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<BTreeSet<PathBuf>, Halt>> {
        let mut open: BTreeSet<PathBuf> = wanted.iter().cloned().collect();
        let mut held = BTreeSet::new();
        let mut asked: HashSet<PathBuf> = open.iter().cloned().collect();
        let mut level: Vec<PathBuf> = open.iter().cloned().collect();
        while !level.is_empty() {
            let mut below = Vec::new();
            for paths in chunks(&level) {
                on_activity();
                let listing = match self.list(snapshot, paths, on_activity)? {
                    Ok(listing) => listing,
                    Err(halt) => return Ok(Err(halt)),
                };
                let files = listing.files.into_iter().map(|file| file.path);
                for path in files.chain(listing.others) {
                    if path.ancestors().any(|a| open.contains(a)) && counts(&path)? {
                        held.extend(path.ancestors().filter_map(|a| open.take(a)));
                    }
                }
                below.extend(listing.dirs);
            }
            level.clear();
            for dir in below {
                if dir.ancestors().any(|a| open.contains(a))
                    && !asked.contains(&dir)
                    && counts(&dir)?
                {
                    asked.insert(dir.clone());
                    level.push(dir);
                }
            }
        }
        Ok(Ok(held))
    }
}

/// `paths` in runs of at most [`ARGUMENT_BYTES`].
fn chunks(paths: &[PathBuf]) -> impl Iterator<Item = &[PathBuf]> {
    let mut rest = paths;
    std::iter::from_fn(move || {
        let mut bytes = 0;
        let fits = rest
            .iter()
            .take_while(|path| {
                bytes += path.as_os_str().len() + 1;
                bytes <= ARGUMENT_BYTES
            })
            .count();
        let (chunk, after) = rest.split_at(fits.max(1).min(rest.len()));
        rest = after;
        (!chunk.is_empty()).then_some(chunk)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_path_lists_are_split_without_losing_a_path() {
        let long = |n: usize| PathBuf::from(format!("/{n}/{}", "x".repeat(ARGUMENT_BYTES / 3)));
        let paths: Vec<PathBuf> = (0..5).map(long).collect();
        let split: Vec<usize> = chunks(&paths).map(<[_]>::len).collect();
        assert_eq!(split, [2, 2, 1]);
        let oversized = [PathBuf::from("y".repeat(ARGUMENT_BYTES * 2))];
        assert_eq!(chunks(&oversized).count(), 1);
        assert_eq!(chunks(&[]).count(), 0);
    }
}
