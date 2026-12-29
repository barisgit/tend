//! Descriptor-relative removal of a private, already verified tree.

use rustix::fs::{
    AtFlags, CWD, Dev, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat, unlinkat,
};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

/// Errors kept per removal; the rest are counted.
const ERRORS_KEPT: usize = 10;

#[derive(Default)]
pub(crate) struct Removal {
    pub(crate) freed: u64,
    pub(crate) errors: Vec<String>,
    more: usize,
}

impl Removal {
    fn error(&mut self, path: &Path, error: &dyn std::fmt::Display) {
        if self.errors.len() < ERRORS_KEPT {
            self.errors.push(format!("{}: {error}", path.display()));
        } else {
            self.more += 1;
        }
    }
}

/// Removes a tree without following symlinks or leaving its filesystem: every directory is
/// opened with `O_NOFOLLOW` and checked against what `lstat` saw, and entries go by name
/// relative to it (`unlinkat`), so a directory swapped for a symlink mid-removal is refused
/// instead of followed. A vanished entry is fine; every other error is recorded with its path
/// and the rest is still removed.
pub(super) fn remove_tree(path: &Path) -> Removal {
    let mut removal = Removal::default();
    remove_at(CWD, path.as_os_str(), path, None, &mut removal);
    counted(removal)
}

/// [`remove_tree`], if `path` is still the object with inode `ino`: the directory opened is
/// compared with it before anything in it goes.
pub(crate) fn remove_object(path: &Path, ino: u64) -> Removal {
    let mut removal = Removal::default();
    match statat(CWD, path, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if stat.st_ino == ino => {
            remove_entry(CWD, path.as_os_str(), path, &stat, None, &mut removal);
        }
        Ok(_) => removal.error(path, &"is another object now; left in place"),
        Err(e) => removal.error(path, &e),
    }
    counted(removal)
}

fn counted(mut removal: Removal) -> Removal {
    if removal.more > 0 {
        removal.errors.push(format!("and {} more", removal.more));
    }
    removal
}

/// Removes entry `name` of directory `dir` (shown as `path`). `dev` is the tree's device,
/// `None` for the root.
fn remove_at(dir: BorrowedFd, name: &OsStr, path: &Path, dev: Option<Dev>, removal: &mut Removal) {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return,
        Err(e) => return removal.error(path, &e),
    };
    remove_entry(dir, name, path, &stat, dev, removal);
}

/// Removes the entry `stat` describes; a directory only if the one opened is the same.
fn remove_entry(
    dir: BorrowedFd,
    name: &OsStr,
    path: &Path,
    stat: &Stat,
    dev: Option<Dev>,
    removal: &mut Removal,
) {
    let blocks = u64::try_from(stat.st_blocks).unwrap_or(0) * 512;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return settle(unlinkat(dir, name, AtFlags::empty()), path, blocks, removal);
    }
    let tree_dev = dev.unwrap_or(stat.st_dev);
    if stat.st_dev != tree_dev {
        return removal.error(path, &"another filesystem; left in place");
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // A bind mount can share st_dev with its parent. Never descend across it.
    #[cfg(target_os = "linux")]
    let opened = if dev.is_some() {
        rustix::fs::openat2(
            dir,
            name,
            flags,
            Mode::empty(),
            rustix::fs::ResolveFlags::NO_XDEV,
        )
    } else {
        openat(dir, name, flags, Mode::empty())
    };
    #[cfg(target_os = "macos")]
    let opened = openat(dir, name, flags, Mode::empty());
    let child = match opened {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return,
        Err(e) => return removal.error(path, &e),
    };
    match fstat(&child) {
        Ok(now) if now.st_dev == stat.st_dev && now.st_ino == stat.st_ino => {}
        Ok(_) => return removal.error(path, &"changed while being removed; left in place"),
        Err(e) => return removal.error(path, &e),
    }
    let errors_before = removal.errors.len() + removal.more;
    for entry in entries(&child, path, removal) {
        remove_at(
            child.as_fd(),
            &entry,
            &path.join(&entry),
            Some(tree_dev),
            removal,
        );
    }
    // A directory something inside could not leave is not empty; its error says enough.
    if removal.errors.len() + removal.more == errors_before {
        settle(
            unlinkat(dir, name, AtFlags::REMOVEDIR),
            path,
            blocks,
            removal,
        );
    }
}

/// The names in directory `dir`, read before any is removed.
fn entries(dir: &OwnedFd, path: &Path, removal: &mut Removal) -> Vec<OsString> {
    let listing = match Dir::read_from(dir) {
        Ok(listing) => listing,
        Err(e) => {
            removal.error(path, &e);
            return Vec::new();
        }
    };
    let mut names = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => {
                let name = entry.file_name().to_bytes();
                if name != b"." && name != b".." {
                    names.push(OsStr::from_bytes(name).to_owned());
                }
            }
            Err(e) => {
                removal.error(path, &e);
                break;
            }
        }
    }
    names
}

fn settle(result: rustix::io::Result<()>, path: &Path, blocks: u64, removal: &mut Removal) {
    match result {
        Ok(()) => removal.freed += blocks,
        Err(Errno::NOENT) => {}
        Err(e) => removal.error(path, &e),
    }
}
