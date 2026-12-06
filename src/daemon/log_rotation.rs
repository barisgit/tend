//! Rotation of the daemon's launchd log. launchd opens `StandardErrorPath` once and never
//! rotates it, so the daemon does: when its stderr is that file and has grown past
//! [`ROTATE_AT`], it moves the file to `<name>.1` (replacing the previous one), opens a fresh
//! one at the path and points stdout and stderr at it. Workers started later inherit the new
//! file; running ones finish writing into the old one.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use rustix::fs::{Stat, fstat, stat};
use rustix::stdio::{dup2_stderr, dup2_stdout};

/// Size past which the log is rotated; with one old copy kept the log never exceeds twice it.
pub const ROTATE_AT: u64 = 10 * 1024 * 1024;

/// Rotates `path` when stderr is that file and holds more than `limit` bytes; `Ok(true)` when
/// it rotated. A daemon run by hand (stderr a terminal or another file) never rotates.
pub fn rotate(path: &Path, limit: u64) -> io::Result<bool> {
    let Ok(on_disk) = stat(path) else {
        return Ok(false);
    };
    let stderr = fstat(io::stderr())?;
    if !same_file(&stderr, &on_disk) || u64::try_from(stderr.st_size).unwrap_or(0) <= limit {
        return Ok(false);
    }
    let stdout_too = fstat(io::stdout()).is_ok_and(|s| same_file(&s, &on_disk));
    fs::rename(path, previous(path))?;
    let fresh = File::options().create(true).append(true).open(path)?;
    if stdout_too {
        dup2_stdout(fresh.as_fd())?;
    }
    dup2_stderr(fresh.as_fd())?;
    Ok(true)
}

fn same_file(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

/// `tend.log` -> `tend.log.1`.
fn previous(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".1");
    PathBuf::from(name)
}
