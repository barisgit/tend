//! Removal the user asks for: a check that says what removing a path means, a move into the hold
//! that can be undone, and a separate purge.
//!
//! [`Remover::check`] refuses what must not go ([`place`], [`tree`]), warns about what may exist
//! nowhere else ([`backup`], [`git`]) and gives a [`token`] for what it saw. [`Remover::remove`]
//! takes the token back, checks again and moves the path into the [`held`] folder. A check that
//! cannot finish never counts as passed.

mod backup;
mod fact;
pub(crate) mod git;
mod held;
mod place;
mod token;
mod tree;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::clean::{self, BuildOutput, OpenFiles};
use crate::config::{self, Artifact, Config};
use crate::locations::Locations;
use crate::state::StateDir;

use backup::Backups;
pub use fact::{Fact, Level};
use held::Refusal;
pub use held::{Hold, Item, Purged, Status};
use place::Identity;
pub use place::Places;
use token::Mismatch;
pub use token::Token;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Only information.
    Clear,
    /// The user must accept the warnings.
    Confirm,
    Refused,
}

/// What removing one path would mean.
#[derive(Debug, Serialize)]
pub struct Check {
    /// As it is on disk, or as given when it cannot be found.
    pub path: String,
    /// Allocated bytes; 0 when refused.
    pub bytes: u64,
    pub verdict: Verdict,
    pub facts: Vec<Fact>,
    /// What [`Remover::remove`] takes back; `None` when refused.
    pub token: Option<String>,
    #[serde(skip)]
    object: Option<(PathBuf, Identity)>,
    /// Inodes of the files with several hard links.
    #[serde(skip)]
    linked: HashSet<u64>,
}

/// How the removal of one path ended.
#[derive(Debug, Serialize)]
pub struct Outcome {
    pub path: String,
    /// What the hold knows it by.
    pub id: Option<String>,
    pub bytes: u64,
    pub status: Removed,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Removed {
    Held,
    Refused,
    /// Not what the token saw.
    Changed,
    Failed,
}

pub struct Remover<'a> {
    config: &'a Config,
    locations: &'a Locations,
    state: &'a StateDir,
    places: Places,
    /// The artifacts whose signature proves build output.
    table: Vec<Artifact>,
}

impl<'a> Remover<'a> {
    pub fn new(
        config: &'a Config,
        locations: &'a Locations,
        state: &'a StateDir,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            config,
            locations,
            state,
            places: Places::new(config, locations),
            table: config::std_artifacts()?,
        })
    }

    /// Checks `path` and changes nothing. `open` is a recent look at the open files.
    pub fn check(&self, path: &Path, open: &Result<OpenFiles, String>) -> Check {
        let mut check = Check {
            path: path.to_string_lossy().into_owned(),
            bytes: 0,
            verdict: Verdict::Refused,
            facts: Vec::new(),
            token: None,
            object: None,
            linked: HashSet::new(),
        };
        if let Err(refused) = self.look(path, open, &mut check) {
            check.facts.insert(0, refused);
            return check;
        }
        check
            .facts
            .sort_by_key(|fact| std::cmp::Reverse(fact.level));
        check.verdict = match check.facts.first().map(|fact| fact.level) {
            Some(Level::Refuse) => Verdict::Refused,
            Some(Level::Warn) => Verdict::Confirm,
            Some(Level::Info) | None => Verdict::Clear,
        };
        if check.verdict == Verdict::Refused {
            check.bytes = 0;
        }
        if let Some((path, object)) = &check.object
            && check.verdict != Verdict::Refused
        {
            check.token = Some(Token::new(path, *object, &check.facts).encode());
        }
        check
    }

    /// Fills in `check`, ending at the first reason to refuse.
    fn look(
        &self,
        path: &Path,
        open: &Result<OpenFiles, String>,
        check: &mut Check,
    ) -> Result<(), Fact> {
        let path = place::spelled(path)?;
        check.path = path.to_string_lossy().into_owned();
        let meta = path
            .symlink_metadata()
            .map_err(|e| Fact::refuse("missing", e.to_string()))?;
        check.object = Some((path.clone(), Identity::of(&meta)));
        let refused = self.places.refuses(&path, &meta);
        if let Some(refused) = refused.or_else(|| place::unmovable(&path, &meta)) {
            return Err(refused);
        }
        let open = in_use(&path, open)?;

        let is_dir = meta.is_dir();
        let made = clean::build_output(&path, &self.table);
        let (config, locations) = (self.config, self.locations);
        let mut backups = Backups::new(config, locations, self.state, &self.table, &path, is_dir);
        let top = backups.top();
        let tree = tree::survey(&path, &meta, &self.places, open, &top, &mut backups)?;
        check.bytes = tree.bytes;
        if let Some(BuildOutput {
            name, signature, ..
        }) = &made
        {
            let text = format!("{name}: build output its tool makes again (signed by {signature})");
            check.facts.push(Fact::info("build-output", text));
        }
        if !made.is_some_and(|made| made.proven) {
            check.facts.extend(backups.facts());
        }
        check.facts.extend(git::facts(&path, &tree, locations));
        check.linked = tree.linked;
        Ok(())
    }

    /// Checks `path` again and moves it into the hold if it is what `token` saw. The caller holds
    /// the cleanup lock.
    pub fn remove(&self, path: &Path, token: &Token, accept: bool, hold: &Hold) -> Outcome {
        let check = self.check(path, &OpenFiles::snapshot());
        let (id, status, error) = match act(&check, token, accept, hold) {
            Ok(id) => (Some(id), Removed::Held, None),
            Err((status, why)) => (None, status, Some(why)),
        };
        Outcome {
            path: check.path,
            id,
            bytes: check.bytes,
            status,
            error,
        }
    }
}

/// Moves what `check` found into the hold, or says why not.
fn act(
    check: &Check,
    token: &Token,
    accept: bool,
    hold: &Hold,
) -> Result<String, (Removed, String)> {
    let changed = |why: &str| (Removed::Changed, format!("{why}; check it again"));
    let refused = |check: &Check| {
        let first = check.facts.first();
        let why = first.map_or_else(|| "refused".to_owned(), |fact| fact.text.clone());
        (Removed::Refused, why)
    };
    let Some((path, object)) = &check.object else {
        let missing = check.facts.iter().any(|fact| fact.code == "missing");
        return Err(if missing {
            changed("it is no longer there")
        } else {
            refused(check)
        });
    };
    match token.holds(path, *object, &check.facts) {
        Err(Mismatch::OtherPath) => {
            return Err((Removed::Refused, "the token is for another path".to_owned()));
        }
        Err(Mismatch::OtherObject) => return Err(changed("something else is there now")),
        _ if check.verdict == Verdict::Refused => return Err(refused(check)),
        Err(Mismatch::NewWarnings(new)) => {
            return Err(changed(&format!("new since the check: {}", new.join("; "))));
        }
        Ok(()) => {}
    }
    if check.verdict == Verdict::Confirm && !accept {
        let why = "it has warnings; accept them with --accept";
        return Err((Removed::Refused, why.to_owned()));
    }
    hold.take(path, *object, check).map_err(|e| match e {
        Refusal::Open(why) => (Removed::Refused, why),
        Refusal::OtherObject => changed("something else took its place"),
        Refusal::Failed(e) => (Removed::Failed, format!("{e:#}")),
    })
}

fn in_use<'o>(path: &Path, open: &'o Result<OpenFiles, String>) -> Result<&'o OpenFiles, Fact> {
    match open {
        Err(e) => {
            let text = format!("may be in use: {e}");
            Err(Fact::refuse("open", text))
        }
        Ok(open) => open.under(path).map_or(Ok(open), |file| {
            let text = format!(
                "is in use: a process has {} open or works there",
                file.display()
            );
            Err(Fact::refuse("open", text))
        }),
    }
}
