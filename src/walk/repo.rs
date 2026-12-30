//! Git facts the walk needs per repository: `info/exclude` and the tracked files.

use std::fs::{self, FileType};
use std::path::{Path, PathBuf};
use std::process::Command;

use ignore::gitignore::Gitignore;

use super::layers;
use super::tracked::Tracked;

/// One repository's ignore facts.
pub(super) struct Repo {
    pub info_exclude: Option<Gitignore>,
    /// Set when git or `info/exclude` failed; the walk then backs up the repository unfiltered
    /// by git's files.
    pub git_error: Option<String>,
}

impl Repo {
    /// Reads the repository whose work tree is `work_tree` (it holds a `.git` entry),
    /// adding its files to `tracked`.
    pub fn open(work_tree: &Path, tracked: &mut Tracked) -> Self {
        let info_exclude = git_dir(work_tree)
            .map(|dir| common_dir(&dir).join("info/exclude"))
            .filter(|path| path.is_file())
            .map(|path| layers::read_ignore_file(work_tree, &path))
            .transpose();
        match info_exclude {
            Ok(info_exclude) => Self {
                info_exclude,
                git_error: tracked.add(work_tree).err(),
            },
            Err(error) => Self {
                info_exclude: None,
                git_error: Some(error),
            },
        }
    }
}

/// What the names in one directory say about a repository there, in any case: on a case-insensitive
/// filesystem git takes `.Git` and `head` too.
#[derive(Default)]
pub(crate) struct RepositoryNames {
    pub dot_git: bool,
    /// Which of the three entries every repository has at its top.
    top: [bool; 3],
}

impl RepositoryNames {
    pub fn add(&mut self, name: &[u8], kind: FileType) {
        self.dot_git |= is_dot_git(name);
        // A file and two directories, or links to them.
        self.top[0] |= !kind.is_dir() && name.eq_ignore_ascii_case(b"HEAD");
        self.top[1] |= !kind.is_file() && name.eq_ignore_ascii_case(b"objects");
        self.top[2] |= !kind.is_file() && name.eq_ignore_ascii_case(b"refs");
    }

    /// The directory is itself a repository: a bare one, or a `.git`.
    pub fn is_repository(&self) -> bool {
        self.top == [true; 3]
    }
}

pub(crate) fn is_dot_git(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".git")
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
