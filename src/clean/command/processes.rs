//! The `unless_running` check: which processes are running, by name.

use std::collections::{HashMap, HashSet};
use std::process::Command;

/// The names of running processes other than tend and its ancestors (a shell running
/// `tend clean` from a `pnpm` script directory is not pnpm): each executable's basename and the
/// basename of every argument, so a script run by an interpreter or launcher (`node …/pnpm`,
/// `corepack pnpm`) is found by its own name. Matching too much only delays a command.
pub struct Running(HashSet<String>);

impl Running {
    /// One `ps` listing; `Err` means every command with `unless_running` counts as blocked.
    pub fn snapshot() -> Result<Self, String> {
        let list = |column: &str| {
            let output = Command::new("/bin/ps")
                .args(["-axww", "-o", column])
                .output()
                .map_err(|e| format!("cannot run ps: {e}"))?;
            if !output.status.success() || output.stdout.is_empty() {
                return Err(format!("ps listed nothing ({})", output.status));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let parents: HashMap<u32, u32> = list("pid=,ppid=")?
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace().map(str::parse);
                Some((fields.next()?.ok()?, fields.next()?.ok()?))
            })
            .collect();
        let mut own = HashSet::new();
        let mut pid = std::process::id();
        while pid > 1 && own.insert(pid.to_string()) {
            pid = parents.get(&pid).copied().unwrap_or(0);
        }
        let mut names = HashSet::new();
        for column in ["pid=,comm=", "pid=,args="] {
            for line in list(column)?.lines() {
                let line = line.trim_start();
                let (pid, rest) = line.split_once(' ').unwrap_or((line, ""));
                if own.contains(pid) {
                    continue;
                }
                let words: Vec<&str> = if column == "pid=,comm=" {
                    vec![rest.trim()]
                } else {
                    rest.split_whitespace().collect()
                };
                names.extend(
                    words
                        .into_iter()
                        .map(|w| w.rsplit('/').next().unwrap_or(w).to_owned()),
                );
            }
        }
        Ok(Self(names))
    }

    /// The first of `names` that is running.
    pub fn any<'n>(&self, names: &'n [String]) -> Option<&'n str> {
        names
            .iter()
            .find(|n| self.0.contains(n.as_str()))
            .map(String::as_str)
    }
}

/// Why a command with `unless_running` may not run now, from `running` (a snapshot or why it
/// could not be taken); `None` when it may.
pub fn blocked(names: &[String], running: &Result<Running, String>) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    match running {
        Ok(running) => running.any(names).map(|name| format!("{name} is running")),
        Err(e) => Some(e.clone()),
    }
}
