//! Where a set's backed-up bytes sit: the folders that hold the most of them.
//!
//! Every byte belongs to the nearest folder that gets a row. A folder gets one when the bytes
//! it holds outside its subfolders' rows come to at least [`SHARE`] of the set; a root gets
//! one for any remainder. So the rows add up to the set, a folder of many small projects is
//! one row, and a folder whose bytes all sit in listed subfolders is not repeated. A
//! repository's `.git` is one folder.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The fraction of the set a folder must hold to be listed: one in a hundred.
const SHARE: u64 = 100;

/// One backed-up folder and the allocated bytes it holds outside listed subfolders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Included {
    pub path: PathBuf,
    pub bytes: u64,
}

/// The rows, largest first, from folders' bytes (subtree totals), the roots and their total.
/// Folders under the floor may be left out. `usage` lists what is big on the disk with it too.
pub fn largest(folders: &[(PathBuf, u64)], roots: &[PathBuf], total: u64) -> Vec<Included> {
    let floor = (total / SHARE).max(1);
    // A folder under the floor holds no row and passes all its bytes up; above it, deepest
    // first, so each folder knows what its subfolders' rows took.
    let mut heavy: Vec<(&Path, u64)> = folders
        .iter()
        .filter(|(path, bytes)| *bytes >= floor || roots.contains(path))
        .map(|(path, bytes)| (path.as_path(), *bytes))
        .collect();
    heavy.sort_by_key(|(path, _)| Reverse(path.components().count()));
    let mut taken: HashMap<&Path, u64> = HashMap::new();
    let mut listed = Vec::new();
    for (path, bytes) in heavy {
        let rest = bytes.saturating_sub(taken.get(path).copied().unwrap_or(0));
        let is_root = roots.iter().any(|root| root == path);
        let row = rest >= floor || (is_root && rest > 0);
        if row {
            listed.push(Included {
                path: path.to_path_buf(),
                bytes: rest,
            });
        }
        if let Some(parent) = path.parent().filter(|_| !is_root) {
            *taken.entry(parent).or_default() += if row { bytes } else { bytes - rest };
        }
    }
    listed.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    listed
}
