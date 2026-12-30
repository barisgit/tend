//! Clearing restic locks left by this Mac's own dead restic processes.
//!
//! A killed restic leaves its lock behind and every exclusive operation fails with exit 11
//! until it is removed. `restic unlock` also removes any lock older than 30 minutes from any
//! host, so tend runs it only when every listed lock is provably dead and local: written by
//! this host (restic records `os.Hostname()`, not tend's `machine`) for a process that no
//! longer exists. A foreign or live lock is left alone and the run reports `locked`.

use anyhow::Context as _;
use rustix::process::{Pid, test_kill_process};
use serde::Deserialize;

use super::Restic;

#[derive(Deserialize)]
struct LockFile {
    hostname: String,
    pid: i32,
}

impl Restic<'_> {
    /// Removes the repository's locks when every one was read and is a dead process of this host.
    /// Returns whether the caller should try again.
    pub(super) fn clear_dead_locks(&self) -> anyhow::Result<bool> {
        let ids = self.output(&["list", "locks", "--no-lock"])?;
        let ids: Vec<&str> = ids.split_whitespace().collect();
        if ids.is_empty() {
            // The lock went away on its own; another attempt may succeed.
            return Ok(true);
        }
        let host = rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned();
        for id in ids {
            let Ok(text) = self.output(&["cat", "lock", id, "--no-lock"]) else {
                // Its owner may have removed it, or it is only unreadable: try again, unlock nothing.
                return Ok(true);
            };
            let lock: LockFile =
                serde_json::from_str(&text).with_context(|| format!("restic lock {id}"))?;
            if lock.hostname != host || process_exists(lock.pid) {
                return Ok(false);
            }
        }
        eprintln!("removing restic locks of dead processes on {host}");
        self.output(&["unlock"])?;
        Ok(true)
    }

    fn output(&self, args: &[&str]) -> anyhow::Result<String> {
        if self.stopped() {
            anyhow::bail!("interrupted");
        }
        let output = self
            .command()
            .args(args)
            .output()
            .context("cannot run restic")?;
        if !output.status.success() {
            anyhow::bail!(
                "restic {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// Whether a process with this pid exists. A process of another user (EPERM) exists.
fn process_exists(pid: i32) -> bool {
    match Pid::from_raw(pid) {
        Some(pid) => !matches!(test_kill_process(pid), Err(rustix::io::Errno::SRCH)),
        None => true,
    }
}
