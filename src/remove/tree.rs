//! One look at everything a path holds, before it moves and before it is deleted.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::fact::Fact;
use super::place::{Places, owned};
use crate::archive;
use crate::clean::OpenFiles;

/// What a tree holds.
#[derive(Default)]
pub struct Tree {
    /// Allocated bytes, a file with several hard links once.
    pub bytes: u64,
    pub work_trees: Vec<PathBuf>,
    /// Repositories without a work tree, and those of submodules, which lie in the `.git` above
    /// them and stay there when the submodule is gone.
    pub bare: Vec<PathBuf>,
    /// Inodes of the files with several hard links.
    pub linked: HashSet<u64>,
}

/// Told of every file with its directory's `mark`; gives a directory's mark from its parent's.
pub trait Visitor {
    type Mark: Clone;
    fn enter(&mut self, dir: &Path, meta: &Metadata, above: &Self::Mark) -> Self::Mark;
    fn file(&mut self, path: &Path, meta: &Metadata, mark: &Self::Mark);
}

/// Walks `path` without following links. Ends at the first thing that must not be removed, or
/// that cannot be looked at: what tend cannot see may be a mount.
pub fn survey<V: Visitor>(
    path: &Path,
    meta: &Metadata,
    places: &Places,
    open: &OpenFiles,
    top: &V::Mark,
    visitor: &mut V,
) -> Result<Tree, Fact> {
    if let Some(mount) = mounted_in(path)? {
        return Err(mount);
    }
    let mut survey = Survey {
        places,
        open,
        dev: meta.dev(),
        tree: Tree::default(),
    };
    survey.entry(path, meta)?;
    if !meta.is_dir() {
        visitor.file(path, meta, top);
        return Ok(survey.tree);
    }
    let mut stack = vec![(path.to_path_buf(), visitor.enter(path, meta, top))];
    while let Some((dir, mark)) = stack.pop() {
        let mut names = Names::default();
        for entry in fs::read_dir(&dir).map_err(|e| unseen(&dir, &e))? {
            let entry = entry.map_err(|e| unseen(&dir, &e))?;
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(unseen(&path, &e)),
            };
            survey.entry(&path, &meta)?;
            names.add(entry.file_name().as_encoded_bytes());
            if meta.is_dir() {
                let mark = visitor.enter(&path, &meta, &mark);
                stack.push((path, mark));
            } else {
                visitor.file(&path, &meta, &mark);
            }
        }
        if names.git {
            survey.tree.work_trees.push(dir);
        } else if names.bare == 3 && !dir.ends_with(".git") {
            survey.tree.bare.push(dir);
        }
    }
    Ok(survey.tree)
}

/// Whether `path` is or lies in a `.git`.
pub fn in_git_dir(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == ".git")
}

/// What the names in a directory say about it.
#[derive(Default)]
struct Names {
    git: bool,
    /// How many of the three names every repository has at its top.
    bare: u8,
}

impl Names {
    fn add(&mut self, name: &[u8]) {
        match name {
            b".git" => self.git = true,
            b"HEAD" | b"objects" | b"refs" => self.bare += 1,
            _ => {}
        }
    }
}

struct Survey<'a> {
    places: &'a Places,
    open: &'a OpenFiles,
    dev: u64,
    tree: Tree,
}

impl Survey<'_> {
    /// Refuses the entry or adds its bytes.
    fn entry(&mut self, path: &Path, meta: &Metadata) -> Result<(), Fact> {
        if meta.dev() != self.dev {
            return Err(mount(path));
        }
        if !owned(meta) {
            let text = format!("holds {}, which belongs to another user", path.display());
            return Err(Fact::refuse("owner", text));
        }
        if self.open.has(meta) {
            let name = path.display();
            let text = format!("is in use: a process has {name} open or works there");
            return Err(Fact::refuse("open", text));
        }
        if meta.is_dir() && self.places.private.hold(path) {
            let name = path.display();
            let text = format!("holds {name}, which macOS guards with a privacy prompt");
            return Err(Fact::refuse("private", text));
        }
        if meta.is_file() && archive::is_marker(path, meta) {
            let text = format!(
                "holds {}, the only pointer to an archived project; see tend restore",
                path.display()
            );
            return Err(Fact::refuse("archive", text));
        }
        if meta.is_dir() || meta.nlink() == 1 || self.tree.linked.insert(meta.ino()) {
            self.tree.bytes += meta.blocks() * 512;
        }
        Ok(())
    }
}

fn mount(path: &Path) -> Fact {
    Fact::refuse("mount", format!("holds the mount point {}", path.display()))
}

fn unseen(path: &Path, error: &std::io::Error) -> Fact {
    let text = format!(
        "holds {}, which cannot be looked at ({error}), so what is mounted or guarded there is unknown",
        path.display()
    );
    Fact::refuse("unreadable", text)
}

/// The directories of the held tree at `path` that its owner may not write to, as package caches
/// leave them; nothing in them could be deleted. An error when something is mounted or open in it,
/// or when that cannot be told.
pub fn locked(path: &Path, open: &OpenFiles) -> Result<Vec<PathBuf>, String> {
    let shown = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(mount) = mounted_in(path).map_err(|fact| fact.text)? {
        return Err(mount.text);
    }
    let used = |path: &Path| format!("{} is open", path.display());
    if let Some(file) = open.under(path) {
        return Err(used(file));
    }
    let top = path.symlink_metadata().map_err(|e| shown(path, e))?;
    if open.has(&top) {
        return Err(used(path));
    }
    let mut locked = Vec::new();
    let mut stack = Vec::new();
    stack.extend(top.is_dir().then(|| (path.to_path_buf(), top.clone())));
    while let Some((dir, meta)) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| shown(&dir, e))? {
            let entry = entry.map_err(|e| shown(&dir, e))?;
            let meta = entry.metadata().map_err(|e| shown(&entry.path(), e))?;
            if meta.dev() != top.dev() {
                return Err(mount(&entry.path()).text);
            }
            if open.has(&meta) {
                return Err(used(&entry.path()));
            }
            if meta.is_dir() {
                stack.push((entry.path(), meta));
            }
        }
        if meta.mode() & 0o200 == 0 {
            locked.push(dir);
        }
    }
    Ok(locked)
}

/// A mount point at or under `path` that shares its device number, as a bind mount does. macOS
/// has none; every other shows in the walk.
#[cfg(target_os = "macos")]
#[expect(clippy::unnecessary_wraps, reason = "Linux may fail to say")]
fn mounted_in(_: &Path) -> Result<Option<Fact>, Fact> {
    Ok(None)
}

#[cfg(target_os = "linux")]
fn mounted_in(path: &Path) -> Result<Option<Fact>, Fact> {
    let table = fs::read("/proc/self/mountinfo")
        .map_err(|e| Fact::refuse("mount", format!("cannot be checked for mounts: {e}")))?;
    Ok(mount_points(&table)
        .find(|at| at.starts_with(path))
        .map(|at| mount(&at)))
}

/// The mount points in a `/proc/self/mountinfo`: the fifth field, with octal escapes.
#[cfg(any(target_os = "linux", test))]
fn mount_points(table: &[u8]) -> impl Iterator<Item = PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let field = |line: &[u8]| line.split(|b| *b == b' ').nth(4).map(<[u8]>::to_vec);
    table.split(|b| *b == b'\n').filter_map(field).map(|raw| {
        let mut name = Vec::with_capacity(raw.len());
        let mut rest = raw.as_slice();
        while let Some((&byte, after)) = rest.split_first() {
            let octal = after
                .get(..3)
                .filter(|_| byte == b'\\')
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            name.push(octal.unwrap_or(byte));
            rest = if octal.is_some() { &after[3..] } else { after };
        }
        PathBuf::from(std::ffi::OsString::from_vec(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_are_read_with_their_spaces() {
        let table = b"36 35 98:0 / /home/me/a\\040b\\134c rw - ext4 /dev/x rw\n\
                      37 35 98:0 /sub /home/me/plain rw - ext4 /dev/x rw\n";
        let points: Vec<PathBuf> = mount_points(table).collect();
        assert_eq!(
            points,
            [Path::new("/home/me/a b\\c"), Path::new("/home/me/plain")]
        );
    }
}
