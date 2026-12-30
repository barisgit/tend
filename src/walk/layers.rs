//! The filter for one directory: set `exclude`, layered `.resticignore` and `.gitignore`.
//!
//! Precedence, highest first: tend's state directory, the set's `exclude` lines (drop only),
//! `.resticignore` files deepest first (a `!` line keeps a path git ignores), the set's `keep`
//! lines (keep only, like `!` lines of a `.resticignore` at the root), then the current
//! repository's `.gitignore` files deepest first and its `info/exclude`. `.gitignore` layering
//! restarts at each nested repository, as git treats it as a boundary; `.resticignore` lines
//! are statements about backup and carry across.
//!
//! An ignore file that cannot be read completely fails closed: git's ignore files stop applying
//! below it, so more is backed up rather than less. Below a `.resticignore` that cannot be read the
//! ones above it stop too: it may re-include what they drop.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use super::Reason;

/// What the filter says about one path.
pub(super) enum Decision {
    Keep,
    /// Dropped by a statement about backup: state directory, `exclude` or `.resticignore`.
    DropForBackup(Reason),
    /// Dropped by a statement about git: `.gitignore` or `info/exclude`.
    DropForGit(Reason),
}

/// The ignore files in force for one directory. Cheap to clone: layers are shared.
#[derive(Clone)]
pub(super) struct Layers {
    exclude: Rc<Gitignore>,
    keep: Rc<Gitignore>,
    resticignore: Vec<Rc<Gitignore>>,
    gitignore: Vec<Rc<Gitignore>>,
    info_exclude: Option<Rc<Gitignore>>,
    /// False when git failed in this repository or a `.gitignore` was unreadable: git's files
    /// are then not applied, so more is backed up (fail closed).
    git_enabled: bool,
    /// A `.resticignore` above could not be read: its `!` lines may be lost, so git's files stay
    /// off in nested repositories too.
    resticignore_lost: bool,
}

impl Layers {
    /// Layers for a root: only the set's `exclude` and `keep` lines, anchored at the root.
    pub fn root(
        root: &Path,
        exclude_lines: &[String],
        keep_lines: &[String],
    ) -> (Self, Vec<String>) {
        let mut errors = Vec::new();
        let mut build = |what: &str, lines: &mut dyn Iterator<Item = String>| {
            let mut builder = GitignoreBuilder::new(root);
            for line in lines {
                if let Err(e) = builder.add_line(None, &line) {
                    errors.push(format!("{what} line {line:?}: {e}"));
                }
            }
            builder.build().unwrap_or_else(|e| {
                errors.push(format!("{what} lines: {e}"));
                Gitignore::empty()
            })
        };
        let exclude = build("exclude", &mut exclude_lines.iter().cloned());
        let keep = build(
            "keep",
            &mut keep_lines.iter().map(|line| format!("!{line}")),
        );
        let layers = Self {
            exclude: Rc::new(exclude),
            keep: Rc::new(keep),
            resticignore: Vec::new(),
            gitignore: Vec::new(),
            info_exclude: None,
            git_enabled: true,
            resticignore_lost: false,
        };
        (layers, errors)
    }

    /// Starts a repository: drops outer `.gitignore` layers and applies `info/exclude`.
    #[must_use]
    pub fn enter_repository(&self, info_exclude: Option<Gitignore>, git_ok: bool) -> Self {
        let git_enabled = git_ok && !self.resticignore_lost;
        Self {
            gitignore: Vec::new(),
            info_exclude: info_exclude.filter(|_| git_enabled).map(Rc::new),
            git_enabled,
            ..self.clone()
        }
    }

    /// Stops applying git's ignore files below this directory.
    #[must_use]
    pub fn without_git(&self) -> Self {
        Self {
            gitignore: Vec::new(),
            info_exclude: None,
            git_enabled: false,
            ..self.clone()
        }
    }

    /// Marks a `.resticignore` here as unreadable. Its `!` lines may re-include what the ones above
    /// or git's files drop, so neither apply below, in nested repositories too.
    #[must_use]
    pub fn resticignore_lost(&self) -> Self {
        Self {
            resticignore: Vec::new(),
            resticignore_lost: true,
            ..self.without_git()
        }
    }

    #[must_use]
    pub fn with_gitignore(&self, file: Gitignore) -> Self {
        let mut next = self.clone();
        if next.git_enabled {
            next.gitignore.push(Rc::new(file));
        }
        next
    }

    #[must_use]
    pub fn with_resticignore(&self, file: Gitignore) -> Self {
        let mut next = self.clone();
        next.resticignore.push(Rc::new(file));
        next
    }

    pub fn git_enabled(&self) -> bool {
        self.git_enabled
    }

    /// The full decision for a path whose parent is kept.
    pub fn decide(&self, path: &Path, is_dir: bool) -> Decision {
        if let Some(reason) = self.backup_drop(path, is_dir) {
            return Decision::DropForBackup(reason);
        }
        for file in self.resticignore.iter().rev() {
            if let Match::Whitelist(_) = file.matched(path, is_dir) {
                return Decision::Keep;
            }
        }
        if let Match::Whitelist(_) = self.keep.matched(path, is_dir) {
            return Decision::Keep;
        }
        let git_files = self.gitignore.iter().rev().chain(&self.info_exclude);
        for file in git_files {
            match file.matched(path, is_dir) {
                Match::Ignore(glob) => {
                    return Decision::DropForGit(Reason::Gitignore {
                        file: source(glob.from()),
                        pattern: glob.original().to_owned(),
                    });
                }
                Match::Whitelist(_) => return Decision::Keep,
                Match::None => {}
            }
        }
        Decision::Keep
    }

    /// The backup statements alone (`exclude`, then `.resticignore` drops): used inside a
    /// directory git ignores, where only these can stop a nested repository's rescue.
    pub fn backup_drop(&self, path: &Path, is_dir: bool) -> Option<Reason> {
        if let Match::Ignore(glob) = self.exclude.matched(path, is_dir) {
            return Some(Reason::SetExclude {
                pattern: glob.original().to_owned(),
            });
        }
        for file in self.resticignore.iter().rev() {
            match file.matched(path, is_dir) {
                Match::Ignore(glob) => {
                    return Some(Reason::Resticignore {
                        file: source(glob.from()),
                        pattern: glob.original().to_owned(),
                    });
                }
                Match::Whitelist(_) => return None,
                Match::None => {}
            }
        }
        None
    }
}

/// Reads one ignore file whose patterns are relative to `base`. Any unreadable byte or invalid
/// line is an error, because a lost `!` line would back up less.
pub(super) fn read_ignore_file(base: &Path, path: &Path) -> Result<Gitignore, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // git, like the ignore crate's own reader, skips a UTF-8 byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut builder = GitignoreBuilder::new(base);
    for line in text.lines() {
        builder
            .add_line(Some(path.to_path_buf()), line)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    builder
        .build()
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn source(from: Option<&Path>) -> PathBuf {
    from.map_or_default(Path::to_path_buf)
}
