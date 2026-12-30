//! Disjoint sets of local commits. Each commit counts once even with many names.
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::{git, list, text};

// `--all` also walks every worktree's HEAD. Excluding every ref from that expansion
// leaves the HEADs, including detached ones, without needing a special case for unborn HEAD.
const HEADS_ONLY: [&str; 2] = ["--exclude=refs/*", "--all"];

pub(crate) struct History {
    pub unpushed: Vec<String>,
    pub other: Vec<String>,
    pub namespaces: BTreeSet<String>,
}

/// Branch examples first, then commits kept by a tag or detached HEAD alone. Stashes
/// have their own reflog-based count. Other refs are not evidence of an unpushed branch.
pub(crate) fn history(dir: &Path) -> Result<History, String> {
    let mut unpushed = list(dir, &["--branches", "--not", "--remotes"])?;
    let extra = [
        &["--tags"][..],
        &HEADS_ONLY,
        &["--not", "--branches", "--remotes"],
    ]
    .concat();
    unpushed.extend(list(dir, &extra)?);
    let args = [
        &[
            "rev-list",
            "--no-commit-header",
            "--format=%H %h %s",
            "--exclude=refs/stash",
            "--all",
            "--not",
            "--branches",
            "--tags",
            "--remotes",
        ][..],
        &HEADS_ONLY,
        &["--"],
    ]
    .concat();
    let output = text(&git(dir, &args)?);
    let mut ids = HashSet::new();
    let mut other = Vec::new();
    for line in output.lines() {
        let (id, example) = line.split_once(' ').ok_or("invalid Git history")?;
        ids.insert(id);
        other.push(example.to_owned());
    }
    let mut namespaces = BTreeSet::new();
    if !ids.is_empty() {
        // A contributing namespace has a tip in this set. Peel annotated tags, too.
        let refs = git(
            dir,
            &[
                "for-each-ref",
                "--format=%(objectname) %(*objectname) %(refname)",
            ],
        )?;
        for line in text(&refs).lines() {
            let mut fields = line.split(' ');
            let tip = fields.next().ok_or("missing Git object")?;
            let peeled = fields.next().ok_or("missing peeled object")?;
            let name = fields.next().ok_or("missing Git ref")?;
            if name != "refs/stash" && (ids.contains(tip) || ids.contains(peeled)) {
                namespaces.insert(name.split('/').take(2).collect::<Vec<_>>().join("/"));
            }
        }
    }
    Ok(History {
        unpushed,
        other,
        namespaces,
    })
}
