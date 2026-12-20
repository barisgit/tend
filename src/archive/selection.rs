//! What an archive leaves out of a work tree. It uploads the backup set's selection; of what
//! the set excludes there, only standard artifacts that cleanup's engine would remove may be
//! discarded with the checkout. Anything else excluded blocks until it is backed up or removed.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::clean::{self, OpenFiles, Protected};
use crate::config::Artifact;
use crate::walk::{self, WalkReport};

/// One excluded path with its allocated size and why it is discarded or blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    pub path: PathBuf,
    pub bytes: u64,
    pub why: String,
}

#[derive(Debug, Default)]
pub(super) struct Selection {
    /// Standard artifacts left out of the archive and removed with the checkout.
    pub discards: Vec<Item>,
    pub blockers: Vec<Item>,
}

/// What decides whether an excluded directory is a disposable artifact; built once per run
/// and shared by every candidate and its recheck. Open files are passed per selection.
pub(super) struct Judge<'a> {
    pub table: &'a [Artifact],
    pub protected: &'a Protected,
}

impl Selection {
    /// Sorts everything `report` excludes at or under `tree`.
    pub fn of(report: &WalkReport, tree: &Path, judge: &Judge<'_>, open: &OpenFiles) -> Self {
        let now = SystemTime::now();
        let mut selection = Self::default();
        let home = &judge.protected.home;
        for excluded in report.excluded.iter().filter(|e| e.path.starts_with(tree)) {
            let item = |why| Item {
                path: excluded.path.clone(),
                bytes: excluded.bytes,
                why,
            };
            match clean::regenerable(&excluded.path, judge.table, judge.protected, open, now) {
                Ok(artifact) => selection.discards.push(item(artifact)),
                Err(why) => selection
                    .blockers
                    .push(item(format!("{}; {why}", excluded.reason.describe(home)))),
            }
        }
        for path in report.unnameable.iter().filter(|p| p.starts_with(tree)) {
            selection.blockers.push(Item {
                path: path.clone(),
                bytes: walk::du(path),
                why: "no exclude line can name it".to_owned(),
            });
        }
        // A folded drop inside an already verified artifact is part of that discard.
        for path in report
            .dropped_in_ignored
            .iter()
            .filter(|p| p.starts_with(tree))
        {
            if !selection.discards.iter().any(|d| path.starts_with(&d.path)) {
                selection.blockers.push(Item {
                    path: path.clone(),
                    bytes: walk::du(path),
                    why: "the set drops it inside an ignored directory".to_owned(),
                });
            }
        }
        selection.discards.sort_by(|a, b| a.path.cmp(&b.path));
        selection.blockers.sort_by(|a, b| a.path.cmp(&b.path));
        selection
    }
}

/// The discarded directories relative to `tree`, as [`super::tree::measure`] omits them.
pub(super) fn omit(tree: &Path, discards: &[Item]) -> Result<BTreeSet<PathBuf>> {
    discards
        .iter()
        .map(|item| {
            Ok(item
                .path
                .strip_prefix(tree)
                .context("discard outside the checkout")?
                .to_owned())
        })
        .collect()
}
