//! Cleanup rules: what a rule scans for and where.

use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;

use super::{ConfigFunction, Mode};

/// A cleanup rule: what `scan` finds under `roots`, optionally filtered by `evaluate`.
pub struct Rule {
    pub name: String,
    pub roots: Vec<PathBuf>,
    pub scan: Scan,
    pub mode: Mode,
    pub evaluate: Option<ConfigFunction>,
}

impl fmt::Debug for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rule")
            .field("name", &self.name)
            .field("roots", &self.roots)
            .field("mode", &self.mode)
            .field("has_evaluate", &self.evaluate.is_some())
            .finish_non_exhaustive()
    }
}

/// What a rule looks for under its roots.
#[derive(Debug, Clone)]
pub enum Scan {
    /// Directories a row of the table matches, at any depth.
    Artifacts(Vec<Artifact>),
    /// Whatever lies directly inside a root. Nothing marks it as regenerable, so it is only
    /// ever suggested.
    Children,
}

/// One artifact-table row.
#[derive(Debug, Clone, Deserialize)]
pub struct Artifact {
    pub name: String,
    pub dirs: Vec<String>,
    pub markers: Vec<String>,
    /// Files the build tool writes inside the candidate; one must be present.
    pub signatures: Vec<String>,
    /// Without a signature, accept an install that a git-tracked `bun.lock` can repeat.
    #[serde(default)]
    pub bun_install: bool,
}
