//! Which files git tracks, whatever spelling its index has for them.
//!
//! The index keeps the name a file was added under. On a case-insensitive filesystem the disk
//! may show another case, and macOS and Linux may write the same letters in another Unicode
//! form. git's own answer to "tracked but ignored" compares the index's spelling with the ignore
//! lines, not the disk's, so the walk asks for every tracked file and compares names itself.
//! Where spellings are different files, the untracked one is backed up too.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use unicode_normalization::UnicodeNormalization as _;

use super::repo::git;

/// Tracked files by a hash of their folded absolute path, since a set may hold millions. Two
/// paths with one hash only back up a file too many.
#[derive(Default)]
pub(super) struct Tracked(HashSet<u64>);

impl Tracked {
    /// Adds every file tracked in `work_tree`. Any git failure is an error: callers fail closed.
    pub fn add(&mut self, work_tree: &Path) -> Result<(), String> {
        let output = git(work_tree)
            .args(["ls-files", "-z"])
            .output()
            .map_err(|e| format!("cannot run git in {}: {e}", work_tree.display()))?;
        if !output.status.success() {
            return Err(format!(
                "git ls-files failed in {}: {}",
                work_tree.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let names = output.stdout.split(|&b| b == 0).filter(|n| !n.is_empty());
        self.0
            .extend(names.map(|name| key(&work_tree.join(OsStr::from_bytes(name)))));
        Ok(())
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.0.contains(&key(path))
    }
}

/// The same for every spelling of `path` a case- and normalisation-insensitive filesystem takes
/// for one file. Upper case first, so that `ß` meets `SS` and `ς` meets `σ`.
fn key(path: &Path) -> u64 {
    let name = path.to_string_lossy();
    let folded = if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        name.nfd()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
            .nfd()
            .collect()
    };
    let mut hasher = DefaultHasher::new();
    folded.hash(&mut hasher);
    hasher.finish()
}
