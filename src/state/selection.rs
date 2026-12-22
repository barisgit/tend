//! What a set's last compared backup selected, and the backed-up paths rule changes took out
//! since (`dests/<dest>/sets/<set>.selection`, JSON). Kept apart from the pair's record, which
//! `tend status` and every daemon pass read: a set can exclude thousands of paths.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// The baseline the next complete backup compares its selection with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Baseline {
    /// The full id of the complete snapshot that holds this selection.
    pub snapshot: String,
    pub roots: Vec<PathBuf>,
    /// Every excluded path; anything else under the roots was backed up.
    pub excluded: Vec<PathBuf>,
    /// Recent changes, oldest first, with every path they lost.
    pub changes: Vec<Change>,
}

/// One backup that no longer held paths the backup before it did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub at: Timestamp,
    /// The last snapshot holding `paths`.
    pub snapshot: String,
    pub paths: Vec<LostPath>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostPath {
    pub path: PathBuf,
    /// What dropped it, for people: `~/code/.gitignore notes/`.
    pub reason: String,
}

/// A [`Change`] as the pair's record carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shrunk {
    pub at: Timestamp,
    pub snapshot: String,
    pub total: usize,
    /// The first of the lost paths.
    pub examples: Vec<LostPath>,
}

impl Shrunk {
    /// `2 backed-up path(s) are no longer backed up: /a (<reason>), ...; snapshot 1f2e3d4c has
    /// them and is kept while this alert lasts`.
    pub fn describe(&self) -> String {
        let mut named: Vec<String> = self
            .examples
            .iter()
            .map(|lost| format!("{} ({})", lost.path.display(), lost.reason))
            .collect();
        let more = self.total.saturating_sub(named.len());
        if more > 0 {
            named.push(format!("and {more} more"));
        }
        let id: String = self.snapshot.chars().take(8).collect();
        format!(
            "{} backed-up path(s) are no longer backed up: {}; snapshot {id} has them and \
             is kept while this alert lasts",
            self.total,
            named.join(", ")
        )
    }
}

impl Change {
    /// Lost paths named in the pair's record.
    const EXAMPLES: usize = 3;

    pub fn summary(&self) -> Shrunk {
        Shrunk {
            at: self.at,
            snapshot: self.snapshot.clone(),
            total: self.paths.len(),
            examples: self.paths.iter().take(Self::EXAMPLES).cloned().collect(),
        }
    }
}
