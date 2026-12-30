//! Offline inventory. The roots, not the backup selection, decide where to look.
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jiff::Timestamp;
use rayon::prelude::*;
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

#[derive(Clone, Serialize)]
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

/// Distribute directories and checkouts individually: a single large subtree or a group of
/// linked worktrees can take longer than all the other roots combined.
pub fn inventory(config: &Config, state: &StateDir) -> anyhow::Result<Inventory> {
    // More simultaneous walks contend for the same disk (as in cleanup's artifact scan).
    let workers = std::thread::available_parallelism()?.get().min(8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;
    pool.install(|| collect(config, state))
}

fn collect(config: &Config, state: &StateDir) -> anyhow::Result<Inventory> {
    let table = config::std_artifacts()?;
    let samples = usage::read(state, Timestamp::now()).samples;
    let sample = usage::latest(&samples, &config.usage_roots).map(|(s, _)| s);

    let found = Discovery::default();
    rayon::scope(|scope| {
        for (index, set) in config.sets.iter().enumerate() {
            for root in &set.roots {
                found.visit(scope, root.clone(), index);
            }
        }
    });

    let mut repos = found.repos.into_inner().expect("discovery worker");
    let mut walk_errors = found.errors.into_inner().expect("discovery worker");
    repos.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    // The first declared set wins, independently of discovery order.
    repos.dedup_by(|a, b| a.0 == b.0);
    // A .git file can name a store inside its own checkout (including a bare hub).
    let stores: BTreeSet<_> = repos
        .iter()
        .filter(|(p, _, kind)| *kind == Kind::Checkout && p.join(".git").is_file())
        .filter_map(|(p, _, _)| git::git_dir(p).ok())
        .collect();
    // A store represented by its checkout still separates its files from the parent.
    let mut groups = HashMap::new();
    for (path, index, kind) in &repos {
        if *kind == Kind::Bare && stores.contains(path) {
            continue;
        }
        let mut kind = *kind;
        let common = if kind == Kind::Bare {
            Ok(path.clone())
        } else {
            git::git_dir(path).map(|dir| {
                let common = git::common_dir(&dir);
                if common != dir {
                    kind = Kind::Linked;
                }
                common
            })
        };
        groups
            .entry(common)
            .or_insert_with(Vec::new)
            .push((path, &config.sets[*index].name, kind));
    }
    walk_errors.sort();
    walk_errors.dedup();
    let nested = |path: &Path| {
        repos
            .iter()
            .filter_map(|(p, _, _)| p.strip_prefix(path).ok())
            .filter(|p| !p.as_os_str().is_empty())
            .collect::<Vec<_>>()
    };
    let table = &table;
    let mut inspected: Vec<_> = groups
        .into_par_iter()
        .flat_map(|(common, rows)| {
            let shared = Shared::read(common);
            rows.into_par_iter().map(move |(path, set, kind)| {
                let bytes = sample.and_then(|s| s.dirs.get(path)).copied();
                (
                    path,
                    inspect(path, set, kind, bytes, table, &nested(path), &shared),
                )
            })
        })
        .collect();
    inspected.sort_unstable_by_key(|(path, _)| *path);
    let projects = inspected.into_iter().map(|(_, row)| row).collect();

    Ok(Inventory {
        pushed: "as of the last fetch or push",
        projects,
        walk_errors,
    })
}

#[derive(Default)]
struct Discovery {
    repos: Mutex<Vec<(PathBuf, usize, Kind)>>,
    errors: Mutex<Vec<String>>,
}

impl Discovery {
    fn visit<'a>(&'a self, scope: &rayon::Scope<'a>, dir: PathBuf, set: usize) {
        let mut children = Vec::new();
        match discover(&dir, &mut children) {
            Ok(Some(kind)) => self
                .repos
                .lock()
                .expect("discovery worker")
                .push((dir, set, kind)),
            Ok(None) => (),
            Err(e) => self
                .errors
                .lock()
                .expect("discovery worker")
                .push(format!("{}: {e}", dir.display())),
        }
        for child in children {
            scope.spawn(move |s| self.visit(s, child, set));
        }
    }
}

/// Include ignored and nested repositories, but never descend into Git's own metadata.
fn discover(dir: &Path, children: &mut Vec<PathBuf>) -> std::io::Result<Option<Kind>> {
    let mut names = RepositoryNames::default();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        names.add(name.as_encoded_bytes(), kind);
        if kind.is_dir() && !is_dot_git(name.as_encoded_bytes()) {
            children.push(entry.path());
        }
    }
    Ok(if names.dot_git {
        Some(Kind::Checkout)
    } else if names.is_repository() {
        children.clear();
        Some(Kind::Bare)
    } else {
        None
    })
}

/// History belongs to the store, not to an individual worktree.
#[derive(Default)]
struct Shared {
    common: Option<PathBuf>,
    unpushed: Option<usize>,
    other_refs: Option<OtherRefs>,
    stashes: Option<usize>,
    errors: Vec<String>,
}

impl Shared {
    fn read(common: Result<PathBuf, String>) -> Self {
        let mut shared = Self::default();
        if let Some(dir) = answer(common, &mut shared.errors) {
            if let Some(history) = answer(git::history(&dir), &mut shared.errors) {
                shared.unpushed = Some(history.unpushed.len());
                shared.other_refs = Some(OtherRefs {
                    count: history.other.len(),
                    namespaces: history.namespaces,
                });
            }
            shared.stashes = answer(git::stashes(&dir), &mut shared.errors).map(|s| s.len());
            shared.common = Some(dir);
        }
        shared
    }
}

fn inspect(
    path: &Path,
    set: &str,
    kind: Kind,
    bytes: Option<u64>,
    table: &[Artifact],
    nested: &[&Path],
    shared: &Shared,
) -> Project {
    let mut row = Project {
        path: path.display().to_string(),
        set: set.to_owned(),
        kind,
        bytes,
        branch: None,
        last_commit: None,
        has_remote: None,
        unpushed: shared.unpushed,
        other_refs: shared.other_refs.clone(),
        stashes: shared.stashes,
        changed: None,
        untracked: None,
        worktrees: None,
        ignored: None,
        error: None,
    };
    let mut errors = shared.errors.clone();
    if let Some(common) = &shared.common
        && let Err(e) = row.read(path, common, table, nested, &mut errors)
    {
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
        common: &Path,
        table: &[Artifact],
        nested: &[&Path],
        errors: &mut Vec<String>,
    ) -> Result<(), String> {
        if self.kind == Kind::Checkout && answer(git::is_bare(path), errors) == Some(true) {
            self.kind = Kind::Bare;
        }
        self.worktrees = answer(git::worktrees_outside(common, path), errors)
            .map(|paths| paths.iter().map(|p| p.display().to_string()).collect());
        if let Some(head) = answer(git::head(path), errors) {
            (self.branch, self.last_commit) = head;
        }
        self.has_remote = answer(git::has_remote(path), errors);
        if self.kind != Kind::Bare {
            let (changes, names) = git::checkout(path);
            self.ignored = answer(
                names.and_then(|names| ignored(path, table, nested, names)),
                errors,
            );
            let changes = changes?;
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
fn ignored(
    root: &Path,
    table: &[Artifact],
    nested: &[&Path],
    names: Vec<PathBuf>,
) -> Result<Ignored, String> {
    let mut artifacts = HashMap::new();
    let mut files = Vec::new();
    let mut bytes = 0;
    for name in names {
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
