//! Offline inventory. The roots, not the backup selection, decide where to look.
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use jiff::Timestamp;
use serde::Serialize;

use crate::clean;
use crate::config::{self, Artifact, Config};
use crate::remove::git;
use crate::state::StateDir;
use crate::usage;
use crate::walk::{RepositoryNames, is_dot_git};

#[derive(Serialize)]
pub struct Inventory {
    pub pushed: &'static str,
    pub projects: Vec<Project>,
    pub walk_errors: Vec<String>,
}

#[derive(Serialize)]
pub struct Project {
    pub path: String,
    pub set: String,
    pub bytes: Option<u64>,
    pub kind: Kind,
    pub branch: Option<String>,
    pub last_commit: Option<Timestamp>,
    pub has_remote: Option<bool>,
    pub unpushed: Option<usize>,
    pub other_refs: Option<OtherRefs>,
    pub stashes: Option<usize>,
    pub changed: Option<usize>,
    pub untracked: Option<usize>,
    pub worktrees: Option<Vec<String>>,
    pub ignored: Option<Ignored>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Checkout,
    Linked,
    Bare,
}

#[derive(Serialize)]
pub struct OtherRefs {
    pub count: usize,
    pub namespaces: BTreeSet<String>,
}

#[derive(Serialize)]
pub struct Ignored {
    pub count: usize,
    pub bytes: u64,
    pub largest: Vec<String>,
}

/// Inspect each checkout independently, sharing the last recorded sizes across workers.
pub fn inventory(config: &Config, state: &StateDir) -> anyhow::Result<Inventory> {
    let table = config::std_artifacts()?;
    let samples = usage::read(state, Timestamp::now()).samples;
    let sample = usage::latest(&samples, &config.usage_roots).map(|(s, _)| s);
    let mut walk_errors = Vec::new();
    let mut repos = Vec::new();
    for set in &config.sets {
        let mut stack = set.roots.clone();
        while let Some(dir) = stack.pop() {
            match discover(&dir, &mut stack) {
                Ok(Some(kind)) => repos.push((dir, &set.name, kind)),
                Ok(None) => (),
                Err(e) => walk_errors.push(format!("{}: {e}", dir.display())),
            }
        }
    }
    repos.sort_by(|a, b| a.0.cmp(&b.0));
    // Stable sort keeps the first declared set for a path reached through several sets.
    repos.dedup_by(|a, b| a.0 == b.0);
    // A .git file can name a store inside its own checkout (including a bare hub).
    let stores: BTreeSet<_> = repos
        .iter()
        .filter(|(p, _, kind)| *kind == Kind::Checkout && p.join(".git").is_file())
        .filter_map(|(p, _, _)| git::git_dir(p).ok())
        .collect();
    // A store represented by its checkout still separates its files from the parent.
    let rows: Vec<_> = repos
        .iter()
        .filter(|(p, _, kind)| *kind != Kind::Bare || !stores.contains(p))
        .collect();
    walk_errors.sort();
    walk_errors.dedup();
    let workers = thread::available_parallelism()?.get();
    let inspect = |(path, set, kind): &(PathBuf, &String, Kind)| {
        let bytes = sample.and_then(|s| s.dirs.get(path)).copied();
        let nested: Vec<_> = repos
            .iter()
            .filter_map(|(p, _, _)| p.strip_prefix(path).ok())
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        inspect(path, set, *kind, bytes, &table, &nested)
    };
    let projects = thread::scope(|scope| {
        let handles: Vec<_> = rows
            .chunks(rows.len().div_ceil(workers).max(1))
            .map(|chunk| {
                scope.spawn(move || chunk.iter().copied().map(inspect).collect::<Vec<_>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("project inspection worker"))
            .collect()
    });
    Ok(Inventory {
        pushed: "as of the last fetch or push",
        projects,
        walk_errors,
    })
}

/// Include ignored and nested repositories, but never descend into Git's own metadata.
fn discover(dir: &Path, stack: &mut Vec<PathBuf>) -> std::io::Result<Option<Kind>> {
    let mut names = RepositoryNames::default();
    let start = stack.len();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        names.add(name.as_encoded_bytes(), kind);
        if kind.is_dir() && !is_dot_git(name.as_encoded_bytes()) {
            stack.push(entry.path());
        }
    }
    Ok(if names.dot_git {
        Some(Kind::Checkout)
    } else if names.is_repository() {
        stack.truncate(start);
        Some(Kind::Bare)
    } else {
        None
    })
}

fn inspect(
    path: &Path,
    set: &str,
    kind: Kind,
    bytes: Option<u64>,
    table: &[Artifact],
    nested: &[&Path],
) -> Project {
    let mut row = Project {
        path: path.display().to_string(),
        set: set.to_owned(),
        kind,
        bytes,
        branch: None,
        last_commit: None,
        has_remote: None,
        unpushed: None,
        other_refs: None,
        stashes: None,
        changed: None,
        untracked: None,
        worktrees: None,
        ignored: None,
        error: None,
    };
    let mut errors = Vec::new();
    if let Err(e) = row.read(path, table, nested, &mut errors) {
        errors.push(e);
    }
    errors.sort();
    errors.dedup();
    if !errors.is_empty() {
        row.error = Some(errors.join("; "));
    }
    row
}

/// A failed query must not discard facts obtained independently of it.
fn answer<T>(result: Result<T, String>, errors: &mut Vec<String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

impl Project {
    fn read(
        &mut self,
        path: &Path,
        table: &[Artifact],
        nested: &[&Path],
        errors: &mut Vec<String>,
    ) -> Result<(), String> {
        let common = if self.kind == Kind::Bare {
            path.to_owned()
        } else {
            let dir = git::git_dir(path)?;
            let common = git::common_dir(&dir);
            if common != dir {
                self.kind = Kind::Linked;
            } else if answer(git::is_bare(path), errors) == Some(true) {
                self.kind = Kind::Bare;
            }
            common
        };
        self.worktrees = answer(git::worktrees_outside(&common, path), errors)
            .map(|paths| paths.iter().map(|p| p.display().to_string()).collect());
        if let Some(head) = answer(git::head(path), errors) {
            (self.branch, self.last_commit) = head;
        }
        self.has_remote = answer(git::has_remote(path), errors);
        if let Some(history) = answer(git::history(&common), errors) {
            self.unpushed = Some(history.unpushed.len());
            self.other_refs = Some(OtherRefs {
                count: history.other.len(),
                namespaces: history.namespaces,
            });
        }
        self.stashes = answer(git::stashes(&common), errors).map(|s| s.len());
        if self.kind != Kind::Bare {
            self.ignored = answer(ignored(path, table, nested), errors);
            let changes = git::changes(path, None)?;
            let own = |name: &&String| !nested.iter().any(|dir| Path::new(name).starts_with(dir));
            self.untracked = Some(changes.untracked.iter().filter(own).count());
            self.changed = Some(changes.changed.iter().filter(own).count());
            let unknown = changes.unknown.iter().filter(own).count();
            let hidden = changes.hidden?.iter().filter(own).count();
            if unknown + hidden > 0 {
                errors.push(format!("Git cannot check changes: {unknown} require filters, {hidden} hidden by the index"));
            }
        }
        Ok(())
    }
}

/// Git supplies the names, not the sizes. Stat only the files outside recognized build output.
fn ignored(root: &Path, table: &[Artifact], nested: &[&Path]) -> Result<Ignored, String> {
    let mut artifacts = HashMap::new();
    let mut files = Vec::new();
    let mut bytes = 0;
    for name in git::ignored(root)? {
        if name.ends_with(".DS_Store") || nested.iter().any(|dir| name.starts_with(dir)) {
            continue;
        }
        let artifact = name.ancestors().skip(1).any(|dir| {
            let Some(base) = dir.file_name() else {
                return false;
            };
            if !table
                .iter()
                .any(|row| row.dirs.iter().any(|d| d.as_str() == base))
            {
                return false;
            }
            *artifacts
                .entry(dir.to_owned())
                .or_insert_with(|| clean::is_artifact(&root.join(dir), table))
        });
        if artifact {
            continue;
        }
        let meta = root
            .join(&name)
            .symlink_metadata()
            .map_err(|e| format!("{}: {e}", name.display()))?;
        bytes += meta.len();
        files.push((Reverse(meta.len()), name));
    }
    files.sort_unstable();
    Ok(Ignored {
        count: files.len(),
        bytes,
        largest: files
            .into_iter()
            .take(5)
            .map(|(_, p)| p.display().to_string())
            .collect(),
    })
}
