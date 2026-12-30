//! Git work that exists only in what would go: changes, untracked files, commits on no remote and
//! stashes.
//!
//! The folder may come from anywhere, so its repositories' own configuration must not run
//! programs. The archive inspects a view of a repository without its configuration, but accepts
//! only plain ones; here worktrees, submodules and the like must be judged too, so the settings
//! that name programs are overridden instead. What only a filter program could tell is reported
//! as a check that did not finish.

mod history;
pub(crate) use history::history;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::fact::Fact;
use super::tree::{Tree, in_git_dir};
use crate::locations::{Locations, canonical};
use crate::presence;
use crate::walk;

/// File names handed to git at once.
const ARGUMENTS: usize = 500;
/// Files, commits and stashes named per fact.
const EXAMPLES: usize = 5;

/// The facts about the repositories in `tree`, and about the one `path` lies in.
pub fn facts(path: &Path, tree: &Tree, locations: &Locations) -> Vec<Fact> {
    let mut facts = Vec::new();
    let part_of = repository_around(path);
    if let Some(repository) = part_of {
        facts.extend(needed(&locations.display(repository), repository, path));
    }
    if part_of.is_some() || in_git_dir(path) {
        let text = "is part of a Git repository, which will not work without it";
        facts.push(Fact::warn("inside-git", "", 1, text));
    }
    let check = |name: String, facts: &mut Vec<Fact>, check: &dyn Fn(&mut Repo) -> Checked| {
        let mut repo = Repo {
            name: name.clone(),
            facts: Vec::new(),
        };
        let result = check(&mut repo);
        facts.append(&mut repo.facts);
        if let Err(e) = result {
            let text = format!("Git could not say what is only in {name}: {e}");
            // Apart from the files only a filter could compare, which are counted.
            let subject = format!("the rest of {name}");
            facts.push(Fact::warn("check-incomplete", &subject, 1, text));
        }
    };
    for work_tree in &tree.work_trees {
        let name = locations.display(work_tree);
        check(name, &mut facts, &|repo| repo.work_tree(work_tree, path));
    }
    // A submodule's repository was looked at with its work tree, if it still has one.
    let seen: Vec<PathBuf> = tree
        .work_trees
        .iter()
        .filter_map(|dir| git_dir(dir).ok())
        .collect();
    for bare in &tree.bare {
        if !seen.contains(&canonical(bare)) {
            check(locations.display(bare), &mut facts, &|repo| {
                repo.stores(bare, path)
            });
        }
    }
    let enclosing = path
        .ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").symlink_metadata().is_ok());
    if let Some(work_tree) = enclosing {
        let name = locations.display(work_tree);
        check(name, &mut facts, &|repo| repo.part_of(work_tree, path));
    }
    facts
}

type Checked = Result<(), String>;

struct Repo {
    name: String,
    facts: Vec<Fact>,
}

impl Repo {
    /// A work tree that goes as a whole; its repository may lie elsewhere.
    fn work_tree(&mut self, work_tree: &Path, removed: &Path) -> Checked {
        let git_dir = git_dir(work_tree)?;
        let common = common_dir(&git_dir);
        let status = self.status(work_tree, None);
        let goes = common.starts_with(removed);
        // What the repository holds, and who needs it, does not depend on a sound index.
        if goes && git_dir == common {
            return self.stores(&common, removed).and(status);
        }
        status?;
        // A repository that goes with its linked worktree is looked at on its own.
        if !goes && git_dir != common {
            let text = format!(
                "{} is a linked worktree of the repository {}, which stays",
                self.name,
                common.display()
            );
            let fact = Fact::warn("linked-worktree", &self.name, 1, text);
            self.facts.push(fact);
            // Its HEAD goes with it, and with that the only name of commits on no branch.
            let commits = ["HEAD", "--not", "--branches", "--tags", "--remotes"];
            if git(work_tree, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok() {
                self.commits(work_tree, &commits, "on no branch")?;
            }
        }
        Ok(())
    }

    /// `path` is something in `work_tree`, or in its `.git`.
    fn part_of(&mut self, work_tree: &Path, path: &Path) -> Checked {
        let git_dir = work_tree.join(".git");
        if path == git_dir && git_dir.is_dir() {
            return self.stores(&git_dir, path);
        }
        if path.starts_with(&git_dir) {
            return Ok(());
        }
        let inside = path.strip_prefix(work_tree).map_err(|e| e.to_string())?;
        self.status(work_tree, Some(inside))
    }

    /// The repository itself goes: its commits, its stashes and what other worktrees need.
    fn stores(&mut self, dir: &Path, removed: &Path) -> Checked {
        self.facts.extend(needed(&self.name, dir, removed));
        let history = history(dir)?;
        self.found(
            "unpushed",
            "commit",
            "commits",
            "on no remote branch",
            &history.unpushed,
        );
        let names = history
            .namespaces
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        let whose = format!("reachable only from other refs ({names})");
        self.found("other-refs", "commit", "commits", &whose, &history.other);
        let stashes = stashes(dir)?;
        self.found("stashed", "stash entry", "stash entries", "", &stashes);
        Ok(())
    }

    fn commits(&mut self, dir: &Path, range: &[&str], whose: &str) -> Checked {
        let commits = list(dir, range)?;
        self.found("unpushed", "commit", "commits", whose, &commits);
        Ok(())
    }

    /// Changed and untracked files, only `inside` when given. A submodule or nested repository is
    /// looked at on its own.
    fn status(&mut self, work_tree: &Path, inside: Option<&Path>) -> Checked {
        let Changes {
            changed,
            untracked,
            unknown,
            hidden,
        } = changes(work_tree, inside, None)?;
        let (one, many) = ("uncommitted change", "uncommitted changes");
        self.found("uncommitted", one, many, "", &changed);
        self.found(
            "untracked",
            "untracked file",
            "untracked files",
            "",
            &untracked,
        );

        let (one, many) = ("file", "files");
        let why = "whose changes only its own filter program could tell, which tend does not run";
        self.found("check-incomplete", one, many, why, &unknown);
        let hidden = hidden?;
        let why = "Git is told to report no changes of";
        self.found("hidden-changes", one, many, why, &hidden);
        Ok(())
    }

    /// Warns about `items`, naming the first few.
    fn found(&mut self, code: &str, one: &str, many: &str, whose: &str, items: &[String]) {
        if items.is_empty() {
            return;
        }
        let what = if items.len() == 1 { one } else { many };
        let mut named = items[..items.len().min(EXAMPLES)].join(", ");
        if items.len() > EXAMPLES {
            named.push_str(", ...");
        }
        let space = if whose.is_empty() { "" } else { " " };
        let text = format!(
            "{} has {} {what}{space}{whose}: {named}",
            self.name,
            items.len()
        );
        let fact = Fact::warn(code, &self.name, items.len() as u64, text);
        self.facts.push(fact);
    }
}

/// Keep the other answers even if the second index query failed.
pub(crate) struct Changes {
    pub changed: Vec<String>,
    pub untracked: Vec<String>,
    pub unknown: Vec<String>,
    pub hidden: Result<Vec<String>, String>,
}

/// One protected status walk for both modified and ignored files. Removal does not need
/// ignored names and leaves ignored directories closed.
pub(crate) fn checkout(
    work_tree: &Path,
) -> (Result<Changes, String>, Result<Vec<PathBuf>, String>) {
    let mut names = Vec::new();
    let status = changes(work_tree, None, Some(&mut names));
    // Even when status fails (for example, in a filter check), Git may still know ignored names.
    let ignored = if status.is_ok() {
        Ok(names)
    } else {
        ignored(work_tree)
    };
    (status, ignored)
}

fn changes(
    work_tree: &Path,
    inside: Option<&Path>,
    mut ignored: Option<&mut Vec<PathBuf>>,
) -> Result<Changes, String> {
    check_root(work_tree)?;
    let inside = inside.map(Path::as_os_str);
    let within = |args: &[&'static str]| {
        let args = args.iter().map(OsStr::new).chain(inside);
        args.map(OsStr::to_owned).collect::<Vec<_>>()
    };
    let filters = filters(work_tree)?;
    let mut args = STATUS.to_vec();
    if ignored.is_some() {
        args.insert(1, "--ignored");
    }
    let mut status = command(work_tree, &within(&args));
    for (n, (key, value)) in filters.iter().enumerate() {
        status
            .env(format!("GIT_CONFIG_KEY_{n}"), OsStr::from_bytes(key))
            .env(format!("GIT_CONFIG_VALUE_{n}"), value);
    }
    status.env("GIT_CONFIG_COUNT", filters.len().to_string());
    let output = run(status)?;
    let (mut changed, mut untracked, mut unstaged) = (Vec::new(), Vec::new(), Vec::new());
    for entry in fields(&output).filter(|e| e.len() > 3) {
        let name = &entry[3..];
        match &entry[..2] {
            b"??" | b"!!" if name.ends_with(b"/") => {}
            b"!!" => {
                if let Some(names) = &mut ignored {
                    names.push(PathBuf::from(OsStr::from_bytes(name)));
                }
            }
            b"??" => untracked.push(text(name)),
            b" M" if !filters.is_empty() => unstaged.push(name),
            _ => changed.push(text(name)),
        }
    }
    let unknown = filtered(work_tree, &unstaged)?;
    changed.extend(
        unstaged
            .iter()
            .filter(|n| !unknown.contains(*n))
            .map(|n| text(n)),
    );
    changed.sort_unstable();
    let unknown: Vec<String> = unknown.iter().map(|n| text(n)).collect();
    let hidden = run(command(work_tree, &within(&["ls-files", "-v", "-z", "--"]))).map(|index| {
        fields(&index)
            .filter(|entry| {
                entry.len() > 2 && hides(entry[0], &work_tree.join(OsStr::from_bytes(&entry[2..])))
            })
            .map(|entry| text(&entry[2..]))
            .collect()
    });
    Ok(Changes {
        changed,
        untracked,
        unknown,
        hidden,
    })
}

pub(crate) fn stashes(dir: &Path) -> Result<Vec<String>, String> {
    // rev-parse can succeed with a warning and no id for a broken ref.
    let output = command(dir, &["rev-parse", "--revs-only", "refs/stash"])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "cannot read refs/stash: {}",
            text(&output.stderr).trim()
        ));
    }
    if output.stdout.is_empty() {
        return Ok(Vec::new());
    }
    // All but the newest are named only by the reference's log, which may be missing.
    let stashes = list(dir, &["--walk-reflogs", "refs/stash"])?;
    if stashes.is_empty() {
        list(dir, &["--no-walk", "refs/stash"])
    } else {
        Ok(stashes)
    }
}

pub(crate) fn is_bare(dir: &Path) -> Result<bool, String> {
    Ok(git(dir, &["rev-parse", "--is-bare-repository"])? == b"true\n")
}

/// Don't attribute status from a configured core.worktree elsewhere to this folder.
fn check_root(dir: &Path) -> Checked {
    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    let root = Path::new(OsStr::from_bytes(root.strip_suffix(b"\n").unwrap_or(&root)));
    if canonical(root) != canonical(dir) {
        return Err(format!("Git work tree is elsewhere: {}", root.display()));
    }
    Ok(())
}

fn ignored(dir: &Path) -> Result<Vec<PathBuf>, String> {
    check_root(dir)?;
    let output = git(
        dir,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ],
    )?;
    // Git reports a nested repository as a directory; it has its own row.
    Ok(fields(&output)
        .filter(|name| !name.ends_with(b"/"))
        .map(|name| PathBuf::from(OsStr::from_bytes(name)))
        .collect())
}

pub(crate) fn head(dir: &Path) -> Result<(Option<String>, Option<jiff::Timestamp>), String> {
    let head = command(dir, &["symbolic-ref", "-q", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    let branch = match head.status.code() {
        Some(0) => Some(
            text(&head.stdout)
                .trim_end()
                .trim_start_matches("refs/heads/")
                .to_owned(),
        ),
        Some(1) => None, // detached HEAD
        _ => return Err(text(&head.stderr).trim().to_owned()),
    };
    if branch.is_some() && git(dir, &["rev-parse", "--revs-only", "HEAD"])?.is_empty() {
        return Ok((branch, None));
    }
    let last = git(dir, &["rev-list", "-1", "--timestamp", "HEAD", "--"])?;
    let seconds = text(&last)
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("invalid Git commit time")?;
    let at = jiff::Timestamp::from_second(seconds).map_err(|e| e.to_string())?;
    Ok((branch, Some(at)))
}

pub(crate) fn has_remote(dir: &Path) -> Result<bool, String> {
    Ok(!git(dir, &["remote"])?.is_empty())
}

const STATUS: [&str; 7] = [
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=all",
    "--no-renames",
    "--ignore-submodules=all",
    "--",
];

/// The configuration that switches off every filter program set anywhere: `git status` runs them
/// to compare a file.
fn filters(work_tree: &Path) -> Result<Vec<(Vec<u8>, &'static str)>, String> {
    let config = git(work_tree, &["config", "--name-only", "-z", "--list"])?;
    let filters = fields(&config).filter(|name| name.starts_with(b"filter."));
    let off = |name: &[u8]| {
        if name.ends_with(b".required") {
            "false"
        } else {
            ""
        }
    };
    Ok(filters.map(|name| (name.to_vec(), off(name))).collect())
}

/// Those of `files` that a filter applies to.
fn filtered<'a>(work_tree: &Path, files: &[&'a [u8]]) -> Result<Vec<&'a [u8]>, String> {
    let mut found = Vec::new();
    for files in files.chunks(ARGUMENTS) {
        let mut args = ["check-attr", "-z", "filter", "--"]
            .map(OsStr::new)
            .to_vec();
        args.extend(files.iter().map(|name| OsStr::from_bytes(name)));
        let output = run(command(work_tree, &args))?;
        // Per file: its name, the attribute and its value.
        let values = fields(&output).skip(2).step_by(3);
        let applies = |value: &[u8]| !matches!(value, b"unspecified" | b"unset");
        found.extend(
            files
                .iter()
                .zip(values)
                .filter(|(_, v)| applies(v))
                .map(|(name, _)| *name),
        );
    }
    Ok(found)
}

/// Whether an entry's `ls-files -v` tag keeps Git from reporting changes of the file: it is marked
/// assume-unchanged, or as left out of a sparse checkout though it is there.
fn hides(tag: u8, file: &Path) -> bool {
    tag.is_ascii_lowercase() || tag == b'S' && file.symlink_metadata().is_ok()
}

fn fields(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|field| !field.is_empty())
}

fn text(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// git in `dir`, not writing to its index, fetching or asking anything.
fn command(dir: &Path, args: &[impl AsRef<OsStr>]) -> Command {
    let mut command = walk::git(dir);
    command
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    // In a repository itself, git would go to the work tree it names, which may be gone.
    if dir.join(".git").symlink_metadata().is_ok() {
        command.env("GIT_DIR", ".git");
    } else {
        command.env("GIT_DIR", ".").env("GIT_WORK_TREE", ".");
    }
    command
}

fn run(mut command: Command) -> Result<Vec<u8>, String> {
    let output = command
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(error.lines().next().unwrap_or("git failed").to_owned())
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    run(command(dir, args))
}

/// One line per commit of `range`. Unlike `git log`, `rev-list` heeds no configuration.
fn list(dir: &Path, range: &[&str]) -> Result<Vec<String>, String> {
    let head = ["rev-list", "--no-commit-header", "--format=%h %s"];
    let output = git(dir, &[&head, range, &["--"]].concat())?;
    let text = String::from_utf8_lossy(&output);
    Ok(text.lines().map(str::to_owned).collect())
}

/// The git directory of a work tree: `.git`, or where a `.git` file points.
pub(crate) fn git_dir(work_tree: &Path) -> Result<PathBuf, String> {
    let dot_git = work_tree.join(".git");
    if dot_git.is_dir() {
        return Ok(canonical(&dot_git));
    }
    let text = fs::read_to_string(&dot_git).map_err(|e| format!("{}: {e}", dot_git.display()))?;
    let target = text.lines().find_map(|line| line.strip_prefix("gitdir:"));
    let target = target.ok_or_else(|| format!("{} is no Git file", dot_git.display()))?;
    Ok(canonical(&work_tree.join(target.trim())))
}

/// Where a linked worktree's git directory finds the shared one; itself for any other.
pub(crate) fn common_dir(git_dir: &Path) -> PathBuf {
    fs::read_to_string(git_dir.join("commondir")).map_or_else(
        |_| git_dir.to_path_buf(),
        |dir| canonical(&git_dir.join(dir.trim())),
    )
}

/// The repository that `path` is a part of, bare or a `.git`; none for a work tree in its folder.
fn repository_around(path: &Path) -> Option<&Path> {
    let there = |path: PathBuf| path.symlink_metadata().is_ok();
    let names = ["HEAD", "objects", "refs"];
    path.ancestors()
        .take_while(|dir| !there(dir.join(".git")))
        .skip(1)
        .find(|dir| dir.ends_with(".git") || names.iter().all(|name| there(dir.join(name))))
}

/// Refuses `removed`, which is or is in the repository at `dir`, when a worktree elsewhere needs it.
fn needed(name: &str, dir: &Path, removed: &Path) -> Option<Fact> {
    let text = match worktrees_outside(dir, removed) {
        Ok(outside) => {
            let outside = outside.first()?.display().to_string();
            format!(
                "{name} is the repository of the linked worktree {outside}, which would stop working"
            )
        }
        Err(e) => {
            format!("{name} may be the repository of other worktrees, which cannot be told: {e}")
        }
    };
    Some(Fact::refuse("worktrees", text))
}

/// Linked worktrees of the repository at `common` that lie outside `removed`. One that is gone
/// does not count, unless it is locked: then its disk may only be away.
pub(crate) fn worktrees_outside(common: &Path, removed: &Path) -> Result<Vec<PathBuf>, String> {
    let mut outside = Vec::new();
    let list = common.join("worktrees");
    let entries = match fs::read_dir(&list) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(outside),
        Err(e) => return Err(format!("{}: {e}", list.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", list.display()))?;
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let entry = entry.path();
        let gitdir = entry.join("gitdir");
        let target =
            fs::read_to_string(&gitdir).map_err(|e| format!("{}: {e}", gitdir.display()))?;
        if target.trim().is_empty() {
            return Err(format!("{} is empty", gitdir.display()));
        }
        let dot_git = entry.join(target.trim());
        let work_tree = canonical(dot_git.parent().unwrap_or(&dot_git));
        if work_tree.starts_with(removed) {
            continue;
        }
        let there = presence::look(&dot_git).map_or(true, |meta| meta.is_some());
        if there || entry.join("locked").exists() {
            outside.push(work_tree);
        }
    }
    outside.sort();
    Ok(outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fact_counts_all_and_names_five() {
        let mut repo = Repo {
            name: "~/code".to_owned(),
            facts: Vec::new(),
        };
        let items: Vec<String> = (1..=7).map(|n| n.to_string()).collect();
        repo.found(
            "unpushed",
            "commit",
            "commits",
            "on no remote branch",
            &items,
        );
        repo.found("stashed", "stash entry", "stash entries", "", &items[..1]);
        repo.found("untracked", "untracked file", "untracked files", "", &[]);
        let texts: Vec<&str> = repo.facts.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "~/code has 7 commits on no remote branch: 1, 2, 3, 4, 5, ...",
                "~/code has 1 stash entry: 1"
            ]
        );
    }
}
