//! Where a set's backed-up bytes sit: the folders that hold the most of them.
//!
//! Every byte belongs to its nearest folder holding at least [`SHARE`] of the set. A folder is
//! listed with the bytes it holds outside its listed subfolders, when that remainder is itself
//! at least [`SHARE`]. So the sizes never count a byte twice, a folder of many small projects
//! shows as one row, and a folder whose bytes all sit in listed subfolders is not repeated.
//! A repository's `.git` is one folder.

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

/// The listed folders, largest first, from every visited folder's backed-up bytes (subtree
/// totals) and the set's total.
pub(super) fn largest(folders: &[(PathBuf, u64)], total: u64) -> Vec<Included> {
    let floor = (total / SHARE).max(1);
    let heavy: Vec<&(PathBuf, u64)> = folders.iter().filter(|(_, b)| *b >= floor).collect();
    let mut own: HashMap<&Path, u64> = heavy.iter().map(|(p, b)| (p.as_path(), *b)).collect();
    for (path, bytes) in &heavy {
        if let Some(parent) = path.parent().and_then(|p| own.get_mut(p)) {
            *parent = parent.saturating_sub(*bytes);
        }
    }
    let mut listed: Vec<Included> = own
        .into_iter()
        .filter(|(_, bytes)| *bytes >= floor)
        .map(|(path, bytes)| Included {
            path: path.to_path_buf(),
            bytes,
        })
        .collect();
    listed.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    listed
}
