//! Scratch directories for restore drills and declared commands.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

/// A directory created empty and private, and removed when dropped, whatever the outcome. A later
/// drill also removes its predecessor’s abandoned restore tree.
pub struct Scratch(PathBuf);

impl Scratch {
    /// Never reclaim a predictable name in a shared /tmp. Keep the same cleanup for
    /// read-only trees as a drill, even when the tool left them behind.
    pub fn command() -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("tend-command-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        Ok(Self(dir.keep()))
    }

    /// Fails when something else creates `dir` between the removal and the creation.
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        remove_tree(&dir)?;
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// Removes a tree whose directory modes may deny removal (restic restores them; tools write
/// read-only directories).
pub fn remove_tree(dir: &Path) -> io::Result<()> {
    fn writable(path: &Path) {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                writable(&entry.path());
            }
        }
    }
    writable(dir);
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
