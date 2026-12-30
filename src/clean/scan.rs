//! Finds a rule's candidates under its roots, artifact-table matches or the direct children of
//! a directory, and measures them.
//!
//! The artifact scan stops at candidates and `.git` but continues into siblings, so nested projects
//! are found (kondo stops at the first project root). Symlinks and other filesystems are not
//! entered.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::SystemTime;

use super::install::Lockfiles;
use crate::config::{Artifact, Scan};
use crate::walk::{RepositoryNames, is_dot_git};

/// `CACHEDIR.TAG` must start with this header (<https://bford.info/cachedir/>).
const CACHEDIR_HEADER: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Bytes read of a signature file; package managers list every package in theirs.
const SIGNATURE_LIMIT: u64 = 16 << 20;

/// A directory an artifact row matched, or a child of a listed directory.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    /// The directory holding the row's markers, or the listed directory.
    pub project: PathBuf,
    pub artifact: String,
    /// The tool-written signature found inside, if any. Never set for a child, and neither is
    /// `lockfile`: the engine deletes nothing without one of them.
    pub signature: Option<String>,
    /// Without a signature, the lockfile that proves a `bun_install` row's candidate.
    pub lockfile: Option<PathBuf>,
    pub measure: Measure,
}

/// Size and activity of a candidate's subtree.
#[derive(Debug, Clone, Copy)]
pub struct Measure {
    pub bytes: u64,
    /// Newest modification time of the candidate or anything under it.
    pub newest: SystemTime,
    /// It is or holds a Git repository, bare or with a work tree.
    pub contains_git: bool,
    /// Entries that could not be read or stat'ed: the measure is a lower bound.
    pub unreadable: u64,
}

/// Candidates under `roots`, measured. A missing root has none. What the user removed by hand
/// (`hold`) is not looked into: only he decides about it.
pub fn scan(roots: &[PathBuf], scan: &Scan, hold: &Path, lockfiles: &Lockfiles) -> Vec<Candidate> {
    let mut found = match scan {
        Scan::Artifacts(table) => artifacts(roots, table, hold),
        Scan::Children => roots.iter().flat_map(|dir| children(dir, hold)).collect(),
    };
    found.sort_by(|a, b| a.0.cmp(&b.0));
    measure_all(&found, lockfiles)
}

fn artifacts<'t>(roots: &[PathBuf], table: &'t [Artifact], hold: &Path) -> Vec<Found<'t>> {
    let mut found = Vec::new();
    for root in roots {
        let Ok(meta) = fs::symlink_metadata(root) else {
            continue;
        };
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if dir == hold {
                continue;
            }
            visit(&dir, meta.dev(), table, &mut stack, &mut found);
        }
    }
    found
}

/// Files and directories directly inside `dir`, on its filesystem; symlinks are left out, and so is
/// what is, holds or lies in `hold`: tend refuses to clean any of it, and measuring it would look in.
fn children(dir: &Path, hold: &Path) -> Vec<Found<'static>> {
    if dir.starts_with(hold) {
        return Vec::new();
    }
    let (Ok(own), Ok(entries)) = (fs::symlink_metadata(dir), fs::read_dir(dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some()
                && !hold.starts_with(entry.path())
                && entry
                    .metadata()
                    .is_ok_and(|meta| meta.dev() == own.dev() && (meta.is_dir() || meta.is_file()))
        })
        .map(|entry| (entry.path(), dir.to_path_buf(), None))
        .collect()
}

/// A candidate's path, its project directory and the row that matched; no row for a child.
type Found<'t> = (PathBuf, PathBuf, Option<&'t Artifact>);

fn visit<'t>(
    dir: &Path,
    dev: u64,
    table: &'t [Artifact],
    stack: &mut Vec<PathBuf>,
    found: &mut Vec<Found<'t>>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|e| {
            let is_dir = e.file_type().ok()?.is_dir();
            Some((e.file_name().into_string().ok()?, is_dir))
        })
        .collect();
    let has = |name: &str| entries.iter().any(|(n, _)| n == name);
    for (name, is_dir) in &entries {
        if !is_dir || is_dot_git(name.as_bytes()) {
            continue;
        }
        let path = dir.join(name);
        if let Some(row) = row(table, name, has) {
            found.push((path, dir.to_path_buf(), Some(row)));
        } else if fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == dev) {
            stack.push(path);
        }
    }
}

/// The first row naming `dir` whose markers `has` finds beside it.
fn row<'t>(table: &'t [Artifact], dir: &str, has: impl Fn(&str) -> bool) -> Option<&'t Artifact> {
    table
        .iter()
        .find(|row| row.dirs.iter().any(|d| d == dir) && row.markers.iter().all(|m| has(m)))
}

/// `path` as a measured candidate of `table`: a real directory some row names, beside that
/// row's markers. The same match as [`scan`], for one known path of the archive, which accepts
/// a signature as proof but not a lockfile.
pub fn candidate(path: &Path, table: &[Artifact]) -> Option<Candidate> {
    let row = row_at(path, table)?;
    let project = path.parent()?;
    Some(Candidate {
        signature: signature(path, &row.signatures),
        lockfile: None,
        measure: measure(path),
        path: path.to_owned(),
        project: project.to_owned(),
        artifact: row.name.clone(),
    })
}

/// The row naming the real directory `path` and its signature inside, found without measuring.
pub fn signed(path: &Path, table: &[Artifact]) -> Option<(String, String)> {
    let row = row_at(path, table)?;
    Some((row.name.clone(), signature(path, &row.signatures)?))
}

fn row_at<'t>(path: &Path, table: &'t [Artifact]) -> Option<&'t Artifact> {
    if !path.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let project = path.parent()?;
    row(table, path.file_name()?.to_str()?, |marker| {
        project.join(marker).symlink_metadata().is_ok()
    })
}

/// Measures candidates on a few threads; subtree walks dominate a clean pass.
fn measure_all(found: &[Found<'_>], lockfiles: &Lockfiles) -> Vec<Candidate> {
    let workers = thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let chunk = found.len().div_ceil(workers).max(1);
    thread::scope(|scope| {
        let handles: Vec<_> = found
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(path, project, row)| {
                            let signature = row.and_then(|row| signature(path, &row.signatures));
                            let by_lockfile =
                                signature.is_none() && row.is_some_and(|row| row.bun_install);
                            Candidate {
                                signature,
                                lockfile: by_lockfile.then(|| lockfiles.prove(path)).flatten(),
                                measure: measure(path),
                                path: path.clone(),
                                project: project.clone(),
                                artifact: row.map_or("child", |row| &row.name).to_owned(),
                            }
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    })
}

/// The first of `signatures` inside `candidate` that holds what its tool writes: a name alone
/// may be anyone's.
pub fn signature(candidate: &Path, signatures: &[String]) -> Option<String> {
    signatures
        .iter()
        .find(|name| written_by_tool(&candidate.join(name), name))
        .cloned()
}

fn written_by_tool(path: &Path, name: &str) -> bool {
    // Bun's is the store its isolated installs link into.
    if name == ".bun" {
        return path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
    }
    let Some(text) = contents(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&text);
    match name {
        "CACHEDIR.TAG" => text.as_bytes().starts_with(CACHEDIR_HEADER),
        "pyvenv.cfg" => text.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(key, value)| key.trim() == "home" && !value.trim().is_empty())
        }),
        "CMakeCache.txt" => text.contains("CMAKE_CACHE_MAJOR_VERSION:"),
        ".package-lock.json" => text.contains("\"lockfileVersion\""),
        ".modules.yaml" => text.contains("layoutVersion"),
        ".yarn-state.yml" => text.contains("__metadata:"),
        ".yarn-integrity" => text.contains("\"lockfileEntries\""),
        // A row of the user's own config: tend does not know what its tool writes.
        _ => !text.trim().is_empty(),
    }
}

/// The start of the regular file `path`, enough of it to know any signature by.
fn contents(path: &Path) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, open};
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::empty()).ok()?);
    let mut text = Vec::new();
    file.metadata().ok().filter(fs::Metadata::is_file)?;
    file.take(SIGNATURE_LIMIT).read_to_end(&mut text).ok()?;
    Some(text)
}

/// Walks a subtree (or takes a lone file) without following symlinks or leaving its filesystem.
pub fn measure(path: &Path) -> Measure {
    let mut measure = Measure {
        bytes: 0,
        newest: SystemTime::UNIX_EPOCH,
        contains_git: false,
        unreadable: 0,
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return measure;
    };
    let dev = meta.dev();
    add(&mut measure, &meta);
    let mut stack = Vec::new();
    if meta.is_dir() {
        stack.push(path.to_path_buf());
    }
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            measure.unreadable += 1;
            continue;
        };
        let mut names = RepositoryNames::default();
        for entry in entries {
            let Ok(entry) = entry else {
                measure.unreadable += 1;
                continue;
            };
            let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
            names.add(entry.file_name().as_encoded_bytes(), is_file);
            let Ok(meta) = entry.metadata() else {
                measure.unreadable += 1;
                continue;
            };
            if meta.dev() != dev {
                continue;
            }
            add(&mut measure, &meta);
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
        measure.contains_git |= names.dot_git || names.is_repository();
    }
    measure
}

fn add(measure: &mut Measure, meta: &fs::Metadata) {
    measure.bytes += meta.blocks() * 512;
    if let Ok(modified) = meta.modified() {
        measure.newest = measure.newest.max(modified);
    }
}
