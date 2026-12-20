//! Atomic moves to and from quarantine. Never clobber a replacement.

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, renameat_with};
use std::path::Path;

/// Renames `from` into the quarantine at `to`, refusing when any component of `from`'s parent
/// is a symlink (including intermediate components): the path the checks judged is the one that moves.
pub(crate) fn into_quarantine(from: &Path, to: &Path) -> std::io::Result<()> {
    let (Some(parent), Some(name)) = (from.parent(), from.file_name()) else {
        return Err(std::io::Error::other("no parent directory"));
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    #[cfg(target_os = "macos")]
    let parent = rustix::fs::openat(CWD, parent, flags | OFlags::NOFOLLOW_ANY, Mode::empty())?;
    // Fail closed on old kernels: O_NOFOLLOW alone only protects the last component.
    #[cfg(target_os = "linux")]
    let parent = rustix::fs::openat2(
        CWD,
        parent,
        flags,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_SYMLINKS,
    )?;
    renameat_with(&parent, name, CWD, to, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
}

/// Renames without replacing anything at `to`.
pub(crate) fn restore(from: &Path, to: &Path) -> std::io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn an_intermediate_symlink_cannot_redirect_a_quarantine_move() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("actual/project/target");
        fs::create_dir_all(&target).unwrap();
        symlink(root.join("actual"), root.join("alias")).unwrap();
        let held = root.join("held");
        assert!(super::into_quarantine(&root.join("alias/project/target"), &held).is_err());
        assert!(target.is_dir() && !held.exists());
    }
}
