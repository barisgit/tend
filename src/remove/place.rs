//! Where a path is, and what no one may remove there, whatever it holds.
//!
//! Protected paths are compared by device and inode: on macOS `/Users` and
//! `/System/Volumes/Data/Users` are one directory, and a filesystem that ignores case has many
//! spellings of one name.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::os::unix::fs::{DirEntryExt as _, MetadataExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use rustix::fs::Access;

use super::fact::Fact;
use crate::clean;
use crate::config::Config;
use crate::locations::{Locations, canonical, undisplay};
use crate::presence;
use crate::usage::{PrivateFolders, resolve};

type Node = (u64, u64);

fn node(meta: &Metadata) -> Node {
    (meta.dev(), meta.ino())
}

/// One file system object. The birth time tells it from a later one that got its inode; a rename
/// changes none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    /// Nanoseconds since 1970; 0 where the filesystem does not say.
    pub born: u64,
}

impl Identity {
    pub fn of(meta: &Metadata) -> Self {
        let born = meta
            .created()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            born: born.map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or_default()),
        }
    }
}

/// The one spelling of `path`, which may be relative: symlinks in no parent, letters as on disk.
/// Its last part is not followed.
pub fn spelled(path: &Path) -> Result<PathBuf, Fact> {
    let unreadable = |path: &Path, e: &dyn std::fmt::Display| {
        Fact::refuse(
            "unreadable",
            format!("cannot be found: {}: {e}", path.display()),
        )
    };
    let absolute = std::path::absolute(undisplay(path)).map_err(|e| unreadable(path, &e))?;
    if absolute.to_str().is_none() {
        let text = "has a name that is not valid UTF-8, which tend cannot record";
        return Err(Fact::refuse("name", text));
    }
    let mut plain = PathBuf::new();
    let mut parts = absolute.components().peekable();
    while let Some(part) = parts.next() {
        if part == Component::ParentDir {
            plain.pop();
            continue;
        }
        plain.push(part);
        if parts.peek().is_none() {
            break;
        }
        let looked = presence::look(&plain).map_err(|e| unreadable(&plain, &e))?;
        if looked.is_some_and(|meta| meta.is_symlink()) {
            let text = format!("is reached through the link {}", plain.display());
            return Err(Fact::refuse("link-in-path", text));
        }
    }
    let gone = || Fact::refuse("missing", "does not exist");
    let meta = presence::look(&plain).map_err(|e| unreadable(&plain, &e))?;
    let meta = meta.ok_or_else(gone)?;
    let (Some(parent), Some(name)) = (plain.parent(), plain.file_name()) else {
        return Ok(plain);
    };
    let real = if meta.is_symlink() {
        resolve(parent).map(|parent| {
            let name = name_on_disk(&parent, name, &meta);
            parent.join(name)
        })
    } else {
        resolve(&plain)
    };
    real.map_err(|e| unreadable(&plain, &e))
}

/// The name `parent` lists `meta` under, which the filesystem also found as `name`. That one stays
/// when it is listed itself, or when several names of the object leave it open which was meant.
fn name_on_disk(parent: &Path, name: &OsStr, meta: &Metadata) -> OsString {
    let entries = fs::read_dir(parent).into_iter().flatten().flatten();
    let same = entries.filter(|entry| entry.ino() == meta.ino());
    let mut names: Vec<OsString> = same.map(|entry| entry.file_name()).collect();
    match names.pop() {
        Some(only) if names.is_empty() => only,
        _ => name.to_owned(),
    }
}

/// A path that must stay.
struct Kept {
    node: Node,
    /// The directories holding it.
    above: HashSet<Node>,
    /// Whether what it holds must stay too.
    whole: bool,
    what: String,
}

/// The places tend never removes, and those it may.
pub struct Places {
    kept: Vec<Kept>,
    /// Home and the usage roots.
    within: HashSet<Node>,
    pub(super) private: PrivateFolders,
    /// The filesystem of the hold, the only one a rename into it works on.
    dev: Option<u64>,
}

impl Places {
    pub fn new(config: &Config, locations: &Locations) -> Self {
        let mut places = Self {
            kept: Vec::new(),
            within: HashSet::new(),
            private: PrivateFolders::new(&canonical(&locations.home), cfg!(target_os = "macos")),
            dev: locations
                .state_dir
                .ancestors()
                .find_map(|dir| dir.metadata().ok())
                .map(|meta| meta.dev()),
        };
        places.keep(&locations.home, false, "your home folder");
        for set in &config.sets {
            // Without a link in the root as written, the set finds nothing.
            for root in set.roots.iter().chain(&set.written) {
                let what = format!(
                    "{}, a root of backup set {}",
                    locations.display(root),
                    set.name
                );
                places.keep(root, false, &what);
            }
        }
        // The running program, and where the README and `tend agent print` put it: the system may
        // not say through which link it was started.
        let binary = std::env::current_exe().ok();
        let installed = locations.expand("~/.local/bin/tend");
        for own in clean::protected(config, locations)
            .own
            .into_iter()
            .chain(binary)
            .chain([installed])
        {
            let what = format!("{}, which tend needs", locations.display(&own));
            places.keep(&own, true, &what);
        }
        for root in std::iter::once(&locations.home).chain(&config.usage_roots) {
            places
                .within
                .extend(root.metadata().ok().as_ref().map(node));
        }
        places
    }

    /// Keeps `path` and every link that leads there. What does not exist needs no keeping.
    fn keep(&mut self, path: &Path, whole: bool, what: &str) {
        let (links, real) = follow(path);
        let link = format!("a link on the way to {what}");
        let links = links.iter().map(|path| (path, &link));
        for (path, what) in links.chain([(&real, &what.to_owned())]) {
            if let Ok(meta) = path.symlink_metadata() {
                self.kept.push(Kept {
                    node: node(&meta),
                    above: nodes_above(path),
                    whole,
                    what: what.clone(),
                });
            }
        }
    }

    /// Why `path`, spelled as [`spelled`] does, cannot be removed whatever it holds.
    pub fn refuses(&self, path: &Path, meta: &Metadata) -> Option<Fact> {
        let refuse = |code, text: String| Some(Fact::refuse(code, text));
        let own = node(meta);
        let above = nodes_above(path);
        for kept in &self.kept {
            if kept.node == own {
                return refuse("protected", format!("is {}", kept.what));
            }
            if kept.above.contains(&own) {
                return refuse("protected", format!("holds {}", kept.what));
            }
            if kept.whole && above.contains(&kept.node) {
                return refuse("protected", format!("lies in {}", kept.what));
            }
        }
        let Some(parent) = path.parent() else {
            return refuse("protected", "is the root of the filesystem".to_owned());
        };
        if self.private.hold(path) {
            return refuse(
                "private",
                "is a folder macOS guards with a privacy prompt".to_owned(),
            );
        }
        if let Some(inside) = self.private.inside(path) {
            let name = inside.display();
            return refuse(
                "private",
                format!("holds {name}, which macOS guards with a privacy prompt"),
            );
        }
        if !self.within.contains(&own) && above.is_disjoint(&self.within) {
            return refuse(
                "outside",
                "is outside your home folder and the usage roots".to_owned(),
            );
        }
        if parent.symlink_metadata().ok().map(|m| m.dev()) != Some(meta.dev()) {
            return refuse("mount", "is a mount point".to_owned());
        }
        if self.dev != Some(meta.dev()) {
            return refuse(
                "volume",
                "is on another volume than tend's state folder".to_owned(),
            );
        }
        if !owned(meta) {
            return refuse("owner", "belongs to another user".to_owned());
        }
        None
    }
}

pub(super) fn owned(meta: &Metadata) -> bool {
    meta.uid() == rustix::process::getuid().as_raw()
}

/// Why the user's permissions do not allow moving `path`. A directory records its parent, so
/// moving one writes to it too.
pub(super) fn unmovable(path: &Path, meta: &Metadata) -> Option<Fact> {
    let denied = |path: &Path| {
        rustix::fs::access(path, Access::WRITE_OK | Access::EXEC_OK)
            .err()
            .map(|e| {
                Fact::refuse(
                    "permission",
                    format!("cannot be moved: {}: {e}", path.display()),
                )
            })
    };
    path.parent()
        .and_then(denied)
        .or_else(|| meta.is_dir().then(|| denied(path)).flatten())
}

/// The links on the way to `path`, also those that links lead over, and where it ends. No link is in
/// the parents of any of them.
fn follow(path: &Path) -> (Vec<PathBuf>, PathBuf) {
    let parts = |path: &Path| -> Vec<PathBuf> {
        let parts = path.components().rev();
        parts.map(|part| PathBuf::from(part.as_os_str())).collect()
    };
    let mut links = Vec::new();
    let mut plain = PathBuf::new();
    let mut ahead = parts(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    while let Some(part) = ahead.pop() {
        match part.as_os_str().as_encoded_bytes() {
            b"." => continue,
            b".." => {
                plain.pop();
                continue;
            }
            _ => plain.push(part),
        }
        // As many as the system follows, at most.
        if links.len() < 40
            && let Ok(target) = plain.read_link()
        {
            links.push(plain.clone());
            plain.pop();
            ahead.extend(parts(&target));
        }
    }
    (links, plain)
}

fn nodes_above(path: &Path) -> HashSet<Node> {
    path.ancestors()
        .skip(1)
        .filter_map(|dir| dir.metadata().ok())
        .map(|meta| node(&meta))
        .collect()
}
