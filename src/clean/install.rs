//! Proof that a `node_modules` without a state file is an install `bun.lock` can repeat: Bun's
//! hoisted layout and the members of its workspaces.
//!
//! A lockfile beside a directory says nothing about what is inside, so both halves are needed:
//! a git-tracked `bun.lock` that lists the project as a workspace, and contents that look like
//! an install and nothing else, every package recorded by that lockfile. Anything unreadable
//! or unexpected is no proof.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::Value;

use super::guards;

const LOCKFILE: &str = "bun.lock";

/// Caches bundlers keep in `node_modules`: whatever they hold is disposable.
const CACHES: [&str; 3] = [".cache", ".vite", ".vite-temp"];

/// Where a package comes from when Bun links it, or copies it from this machine: a real
/// directory of that name is not something a lockfile can bring back.
const LOCAL: [&str; 4] = ["workspace:", "link:", "file:", "root:"];

/// The lockfiles met so far, each read once however many members share it. Use a new one to
/// see the disk afresh.
#[derive(Default)]
pub struct Lockfiles(Mutex<HashMap<PathBuf, Option<Arc<Lock>>>>);

impl Lockfiles {
    /// The lockfile that proves `modules` an install of the project holding it.
    pub fn prove(&self, modules: &Path) -> Option<PathBuf> {
        let project = modules.parent()?;
        let path = nearest(project)?;
        let lock = self
            .0
            .lock()
            .ok()?
            .entry(path.clone())
            .or_insert_with(|| Lock::read(&path).map(Arc::new))
            .clone()?;
        let member = project.strip_prefix(path.parent()?).ok()?.to_str()?;
        let workspace = lock.workspaces.get(member)?;
        // Bun records what it hoists to the root by its name there, and what stays in a
        // member's own `node_modules` below the member's name.
        let prefix = match (member, &workspace.name) {
            ("", _) => String::new(),
            (_, Some(name)) => format!("{name}/"),
            (_, None) => return None,
        };
        packages(modules)?
            .iter()
            .all(|name| lock.installs(&format!("{prefix}{name}"), &modules.join(name)))
            .then_some(path)
    }
}

/// The parts of `bun.lock` the proof needs.
#[derive(Deserialize)]
struct Lock {
    /// By directory relative to the lockfile, the root as `""`.
    workspaces: HashMap<String, Workspace>,
    /// Each record starts with `name@source`.
    packages: HashMap<String, Vec<Value>>,
}

#[derive(Deserialize)]
struct Workspace {
    name: Option<String>,
}

impl Lock {
    /// `None` unless git tracks this very file and it parses.
    fn read(path: &Path) -> Option<Self> {
        if !is_file(path) || !guards::is_tracked(path).ok()? {
            return None;
        }
        serde_json::from_str(&without_trailing_commas(&fs::read_to_string(path).ok()?)).ok()
    }

    /// Whether the record `key` installs the package in `dir`. Its version is not compared: an
    /// install older than its lockfile is still an install.
    fn installs(&self, key: &str, dir: &Path) -> bool {
        #[derive(Deserialize)]
        struct Manifest {
            name: String,
        }
        let record = self.packages.get(key).and_then(|record| record.first());
        let Some(record) = record.and_then(Value::as_str) else {
            return false;
        };
        // The first `@` may belong to a scope.
        let Some((at, _)) = record.char_indices().skip(1).find(|(_, c)| *c == '@') else {
            return false;
        };
        let (name, source) = (&record[..at], &record[at + 1..]);
        let manifest = dir.join("package.json");
        !LOCAL.iter().any(|local| source.starts_with(local))
            && is_file(&manifest)
            && fs::read(manifest)
                .ok()
                .and_then(|text| serde_json::from_slice::<Manifest>(&text).ok())
                .is_some_and(|manifest| manifest.name == name)
    }
}

/// `text` as JSON: Bun writes a comma after the last entry of a list or an object.
fn without_trailing_commas(text: &str) -> String {
    let mut json = String::with_capacity(text.len());
    let (mut quoted, mut escaped) = (false, false);
    for (at, c) in text.char_indices() {
        if quoted {
            quoted = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c == '"' {
            quoted = true;
        } else if c == ',' && text[at + 1..].trim_start().starts_with(['}', ']']) {
            continue;
        }
        json.push(c);
    }
    json
}

/// The `bun.lock` in the nearest directory that has one, from `project` up to the root of its
/// repository.
fn nearest(project: &Path) -> Option<PathBuf> {
    for dir in project.ancestors() {
        let lockfile = dir.join(LOCKFILE);
        if lockfile.symlink_metadata().is_ok() {
            return Some(lockfile);
        }
        if dir.join(".git").symlink_metadata().is_ok() {
            return None;
        }
    }
    None
}

/// The entries of `modules` that must be packages: all but links, caches and a `.bin` of links.
/// `None` when it holds no package or link, an unknown dot-entry, or cannot be read.
fn packages(modules: &Path) -> Option<Vec<String>> {
    let mut entries = Vec::new();
    for name in names(modules)? {
        let path = modules.join(&name);
        if name == ".bin" {
            let links = names(&path)?
                .iter()
                .all(|tool| path.join(tool).is_symlink());
            if path.is_symlink() || !links {
                return None;
            }
        } else if name.starts_with('.') {
            if !CACHES.contains(&name.as_str()) {
                return None;
            }
        } else if name.starts_with('@') && !path.is_symlink() {
            let scoped = names(&path)?;
            entries.extend(scoped.iter().map(|package| format!("{name}/{package}")));
        } else {
            entries.push(name);
        }
    }
    if entries.is_empty() {
        return None;
    }
    entries.retain(|name| !modules.join(name).is_symlink());
    Some(entries)
}

/// The names in `dir`; `None` when one cannot be read or is not UTF-8.
fn names(dir: &Path) -> Option<Vec<String>> {
    fs::read_dir(dir)
        .ok()?
        .map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect()
}

fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}
