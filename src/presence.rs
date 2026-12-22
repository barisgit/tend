//! Whether something is still on disk, for decisions that must not take "cannot tell" for "gone".

use std::fs::Metadata;
use std::io;
use std::path::Path;

/// The `lstat` of `path`, or `None` when it is proven gone. Any other error is no answer.
pub fn look(path: &Path) -> io::Result<Option<Metadata>> {
    use io::ErrorKind::{NotADirectory, NotFound};
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(None),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("cannot look at {}: {e}", path.display()),
        )),
    }
}
