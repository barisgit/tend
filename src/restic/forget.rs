//! `forget`: retention for one set, except that the last snapshot holding a root the set no
//! longer backs up is never removed.
//!
//! The policy counts snapshots, not what is in them, so newer snapshots without a removed root
//! would push out the only ones that have it. So the policy only ever runs dry: exactly what it
//! names, minus the protected snapshots, is removed by id. An answer that cannot be read, or that
//! names a snapshot the listing did not, removes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::maintain::task_end;
use super::snapshots::SnapshotEntry;
use super::{Failure, Halt, Restic, Snapshot, TaskResult};
use crate::config::Keep;

/// Snapshot ids handed to one `restic forget`; 64 characters each, far below either
/// platform's argument limit.
const IDS_PER_COMMAND: usize = 500;

/// What to forget.
pub struct ForgetRequest<'a> {
    pub machine: &'a str,
    pub set: &'a str,
    /// The id of the complete snapshot just written: its paths are what the set backs up now.
    pub newest: &'a str,
    /// Snapshots kept whatever the policy says: the one the next comparison of the selection
    /// needs (`loss`) and those its alerts name.
    pub needed: &'a [&'a str],
    pub keep: &'a Keep,
}

impl Restic<'_> {
    /// Removes this machine's snapshots of a set beyond the policy, grouped by host and tags.
    pub fn forget(
        &self,
        request: &ForgetRequest,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<TaskResult> {
        let snapshots = match self.snapshots(request.machine, request.set, on_activity)? {
            Ok(snapshots) => snapshots,
            Err(halt) => return Ok(halted(halt)),
        };
        // A listing without the snapshot just written is out of date or incomplete.
        let Some(newest) = snapshots.iter().find(|s| s.id == request.newest) else {
            return Ok(unusable(
                "restic does not list the snapshot just written; nothing was forgotten",
            ));
        };
        on_activity();
        let run = self.run_task(&policy_args(request), false, on_activity)?;
        if let Some(halt) = run.halted() {
            return Ok(halted(halt));
        }
        let Some(mut remove) = removals(&run.stdout) else {
            return Ok(unusable(
                "cannot read what restic forget --dry-run would remove; nothing was forgotten",
            ));
        };
        if !remove
            .iter()
            .all(|id| snapshots.iter().any(|s| &s.id == id))
        {
            return Ok(unusable(
                "restic forget --dry-run names a snapshot restic did not list; nothing was forgotten",
            ));
        }
        let mut holders = last_holders(&snapshots, newest);
        holders.retain(|_, holder| remove.iter().any(|id| id == holder));
        match self.covered(newest, holders.keys(), on_activity)? {
            Ok(covered) => holders.retain(|root, _| !covered.contains(*root)),
            Err(halt) => return Ok(halted(halt)),
        }
        let holders: BTreeSet<&str> = holders.into_values().collect();
        // By date an older snapshot from a clock set ahead passes for the newest.
        let kept =
            |id: &str| id == request.newest || request.needed.contains(&id) || holders.contains(id);
        remove.retain(|id| !kept(id));
        for ids in remove.chunks(IDS_PER_COMMAND) {
            let mut args = vec!["forget".to_owned(), "--json".to_owned()];
            args.extend_from_slice(ids);
            on_activity();
            if let Some(end) = task_end(&self.run_task(&args, false, on_activity)?) {
                return Ok(end);
            }
        }
        Ok(TaskResult::Done {
            removed: remove.len(),
            kept_for_roots: holders.len(),
        })
    }

    /// Those of the former `roots` that `newest` holds with content through a wider root. Its
    /// paths alone do not say so: an exclude may drop them. Without an answer none is covered.
    fn covered<'a>(
        &self,
        newest: &SnapshotEntry,
        roots: impl Iterator<Item = &'a &'a Path>,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<BTreeSet<PathBuf>, Halt>> {
        let inside: Vec<PathBuf> = roots
            .filter(|path| newest.paths.iter().any(|root| path.starts_with(root)))
            .map(|path| path.to_path_buf())
            .collect();
        let id = Snapshot::Id(&newest.id);
        let held = self.holding(id, &inside, &mut |_| Ok(true), on_activity)?;
        Ok(match held {
            Err(Halt::Failed { .. }) => Ok(BTreeSet::new()),
            answer => answer,
        })
    }
}

/// The set's retention, only to be asked what it would remove.
fn policy_args(request: &ForgetRequest) -> Vec<String> {
    let mut args = [
        "forget",
        "--json",
        "--dry-run",
        "--host",
        request.machine,
        "--tag",
        &format!("set:{}", request.set),
        "--group-by",
        "host,tags",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(request.keep.restic_args());
    args
}

/// Every path some snapshot was made of and `newest` was not, with the latest snapshot made of
/// it.
fn last_holders<'a>(
    snapshots: &'a [SnapshotEntry],
    newest: &SnapshotEntry,
) -> BTreeMap<&'a Path, &'a str> {
    let mut by_age: Vec<&SnapshotEntry> = snapshots.iter().collect();
    by_age.sort_by_key(|s| s.time);
    by_age
        .into_iter()
        .flat_map(|s| s.paths.iter().map(|path| (path.as_path(), s.id.as_str())))
        .filter(|(path, _)| !newest.paths.iter().any(|root| root == path))
        .collect()
}

/// The ids `restic forget --json` removes across all groups; `None` unless every one reads as
/// a full snapshot id.
fn removals(stdout: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Group {
        remove: Option<Vec<Removed>>,
    }
    #[derive(Deserialize)]
    struct Removed {
        id: String,
    }
    let groups: Vec<Group> = serde_json::from_str(stdout).ok()?;
    let ids: Vec<String> = groups
        .into_iter()
        .flat_map(|group| group.remove.unwrap_or_default())
        .map(|removed| removed.id)
        .collect();
    let full = |id: &String| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit());
    ids.iter().all(full).then_some(ids)
}

fn halted(halt: Halt) -> TaskResult {
    match halt {
        Halt::Interrupted => TaskResult::Interrupted,
        Halt::Failed { failure, cause } => TaskResult::Failed { failure, cause },
    }
}

fn unusable(cause: &str) -> TaskResult {
    TaskResult::Failed {
        failure: Failure::Other,
        cause: cause.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Snapshots an hour apart, oldest first, named by position.
    fn history(paths: &[&[&str]]) -> Vec<SnapshotEntry> {
        paths
            .iter()
            .enumerate()
            .map(|(n, paths)| SnapshotEntry {
                id: n.to_string(),
                time: format!("2026-12-01T{n:02}:00:00Z").parse().unwrap(),
                paths: paths.iter().map(PathBuf::from).collect(),
            })
            .collect()
    }

    #[test]
    fn a_root_the_newest_snapshot_was_not_made_of_is_last_held_by_the_latest_that_was() {
        let holders = |paths: &[&[&str]]| -> Vec<(String, String)> {
            let snapshots = history(paths);
            last_holders(&snapshots, snapshots.last().unwrap())
                .into_iter()
                .map(|(path, id)| (path.display().to_string(), id.to_owned()))
                .collect()
        };
        let owned = |path: &str, id: &str| (path.to_owned(), id.to_owned());
        assert_eq!(holders(&[&["/a"], &["/a"]]), []);
        assert_eq!(
            holders(&[&["/a", "/b"], &["/a", "/b"], &["/a"]]),
            [owned("/b", "1")]
        );
        assert_eq!(
            holders(&[&["/a", "/b"], &["/a", "/c"], &["/a"]]),
            [owned("/b", "0"), owned("/c", "1")]
        );
        // A wider or narrower root is another path.
        assert_eq!(
            holders(&[&["/a/b"], &["/a"], &["/a/b/c"]]),
            [owned("/a", "1"), owned("/a/b", "0")]
        );
    }

    #[test]
    fn removals_count_every_group_and_refuse_what_is_not_a_snapshot_id() {
        let id = "ab".repeat(32);
        let groups = format!(
            r#"[{{"keep":[{{}}],"remove":[{{"id":"{id}"}}]}},{{"keep":[{{}}],"remove":null}}]"#
        );
        assert_eq!(removals(&groups), Some(vec![id]));
        for bad in [
            "",
            "{}",
            r#"[{"remove":[{"id":""}]}]"#,
            r#"[{"remove":[{}]}]"#,
        ] {
            assert_eq!(removals(bad), None, "{bad}");
        }
    }
}
