//! Git facts the walk needs per repository: `info/exclude` and tracked files git ignores.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use ignore::gitignore::Gitignore;

use super::layers;

/// One repository's ignore facts.
pub(super) struct Repo {
    pub info_exclude: Option<Gitignore>,
    /// Absolute paths of tracked files that match an ignore line: always backed up.
    pub tracked_ignored: HashSet<PathBuf>,
    /// Set when git or `info/exclude` failed; the walk then backs up the repository unfiltered
    /// by git's files.
    pub git_error: Option<String>,
}

impl Repo {
    /// Reads the repository whose work tree is `work_tree` (it holds a `.git` entry).
    pub fn open(work_tree: &Path) -> Self {
        let info_exclude = match git_dir(work_tree)
            .map(|dir| common_dir(&dir).join("info/exclude"))
            .filter(|path| path.is_file())
            .map(|path| layers::read_ignore_file(work_tree, &path))
            .transpose()
        {
            Ok(info_exclude) => info_exclude,
            Err(error) => {
                return Self {
                    info_exclude: None,
                    tracked_ignored: HashSet::new(),
                    git_error: Some(error),
                };
            }
        };
        match tracked_ignored(work_tree) {
            Ok(tracked_ignored) => Self {
                info_exclude,
                tracked_ignored,
                git_error: None,
            },
            Err(error) => Self {
                info_exclude,
                tracked_ignored: HashSet::new(),
                git_error: Some(error),
            },
        }
    }
}

/// The variables that point git at another repository, index or config
/// (`git rev-parse --local-env-vars`). A git hook sets some of them for its children.
const REPOSITORY_ENV: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// `git` in `dir`, asking that directory's own repository whatever tend's environment names.
pub(crate) fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in REPOSITORY_ENV {
        command.env_remove(name);
    }
    // A repository's config must not start a monitor process.
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false"]);
    command
}

/// Tracked files at or under `dir` that git's ignore files match, as absolute paths. `dir` is
/// a work tree or a directory inside one. Any git failure is an error: callers fail closed.
pub(super) fn tracked_ignored(dir: &Path) -> Result<HashSet<PathBuf>, String> {
    let output = git(dir)
        .args(["ls-files", "-ci", "--exclude-standard", "-z"])
        .output()
        .map_err(|e| format!("cannot run git in {}: {e}", dir.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    // ls-files prints paths relative to the directory it runs in.
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| dir.join(OsStr::from_bytes(name)))
        .collect())
}

/// The nearest ancestor of `path` (exclusive) holding a `.git` entry.
pub(super) fn enclosing_work_tree(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
}

/// The git directory for a work tree: `.git` itself, or the target of a `gitdir:` file.
fn git_dir(work_tree: &Path) -> Option<PathBuf> {
    let dot_git = work_tree.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let target = text.lines().find_map(|line| line.strip_prefix("gitdir:"))?;
    Some(work_tree.join(target.trim()))
}

/// A linked worktree's git directory names the shared one in `commondir`.
fn common_dir(git_dir: &Path) -> PathBuf {
    fs::read_to_string(git_dir.join("commondir"))
        .map_or_else(|_| git_dir.to_path_buf(), |c| git_dir.join(c.trim()))
}
