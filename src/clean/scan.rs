//! Finds artifact-table candidates under a rule's roots and measures them.
//!
//! The scan stops at candidates and `.git` but continues into siblings, so nested projects
//! are found (kondo stops at the first project root). Symlinks and other filesystems are not
//! entered.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::SystemTime;

use crate::config::Artifact;

/// `CACHEDIR.TAG` must start with this header (<https://bford.info/cachedir/>).
const CACHEDIR_HEADER: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// A directory an artifact row matched.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    /// The directory holding the row's markers.
    pub project: PathBuf,
    pub artifact: String,
    /// The tool-written signature found inside, if any.
    pub signature: Option<String>,
    pub measure: Measure,
}

/// Size and activity of a candidate's subtree.
#[derive(Debug, Clone, Copy)]
pub struct Measure {
    pub bytes: u64,
    /// Newest modification time of the candidate or anything under it.
    pub newest: SystemTime,
    /// A `.git` entry lies somewhere inside.
    pub contains_git: bool,
    /// Entries that could not be read or stat'ed: the measure is a lower bound.
    pub unreadable: u64,
}

/// Candidates under `roots` for `table`, measured.
pub fn scan(roots: &[PathBuf], table: &[Artifact]) -> Vec<Candidate> {
    let mut found = Vec::new();
    for root in roots {
        let Ok(meta) = fs::symlink_metadata(root) else {
            continue;
        };
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            visit(&dir, meta.dev(), table, &mut stack, &mut found);
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    measure_all(&found)
}

/// A matched directory, its project directory and the row that matched.
type Found<'t> = (PathBuf, PathBuf, &'t Artifact);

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
        if !is_dir || name == ".git" {
            continue;
        }
        let path = dir.join(name);
        if let Some(row) = row(table, name, has) {
            found.push((path, dir.to_path_buf(), row));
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
/// row's markers. The same match as [`scan`], for one known path.
pub fn candidate(path: &Path, table: &[Artifact]) -> Option<Candidate> {
    if !path.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let project = path.parent()?;
    let name = path.file_name()?.to_str()?;
    let row = row(table, name, |marker| {
        project.join(marker).symlink_metadata().is_ok()
    })?;
    Some(Candidate {
        signature: signature(path, &row.signatures),
        measure: measure(path),
        path: path.to_owned(),
        project: project.to_owned(),
        artifact: row.name.clone(),
    })
}

/// Measures candidates on a few threads; subtree walks dominate a clean pass.
fn measure_all(found: &[Found<'_>]) -> Vec<Candidate> {
    let workers = thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let chunk = found.len().div_ceil(workers).max(1);
    thread::scope(|scope| {
        let handles: Vec<_> = found
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(path, project, row)| Candidate {
                            signature: signature(path, &row.signatures),
                            measure: measure(path),
                            path: path.clone(),
                            project: project.clone(),
                            artifact: row.name.clone(),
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

/// The first of `signatures` present inside `candidate`; `CACHEDIR.TAG` must be valid.
pub fn signature(candidate: &Path, signatures: &[String]) -> Option<String> {
    signatures
        .iter()
        .find(|name| {
            let path = candidate.join(name);
            if name.as_str() == "CACHEDIR.TAG" {
                valid_cachedir_tag(&path)
            } else {
                path.symlink_metadata().is_ok()
            }
        })
        .cloned()
}

fn valid_cachedir_tag(path: &Path) -> bool {
    use rustix::fs::{Mode, OFlags, open};
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = open(path, flags, Mode::empty()) else {
        return false;
    };
    let mut file = File::from(fd);
    let mut header = [0u8; CACHEDIR_HEADER.len()];
    file.metadata().is_ok_and(|meta| meta.is_file())
        && file.read_exact(&mut header).is_ok()
        && header == CACHEDIR_HEADER
}

/// Walks a subtree without following symlinks or leaving its filesystem.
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
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            measure.unreadable += 1;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                measure.unreadable += 1;
                continue;
            };
            if entry.file_name() == ".git" {
                measure.contains_git = true;
            }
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
    }
    measure
}

fn add(measure: &mut Measure, meta: &fs::Metadata) {
    measure.bytes += meta.blocks() * 512;
    if let Ok(modified) = meta.modified() {
        measure.newest = measure.newest.max(modified);
    }
}
