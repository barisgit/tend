//! Uniform random samples of the files a walk keeps (reservoir sampling), for the restore
//! drill: drawn from tend's own walk, so the drill never lists a whole snapshot. Files inside
//! `.git` have a sample of their own: history can hold far more files than the working trees,
//! or far fewer, and neither may crowd the other out.

use std::fs::{self, Metadata};
use std::hash::{BuildHasher as _, RandomState};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// Decides from a kept file's path and `lstat` whether it may be drawn.
pub type Accept = Box<dyn Fn(&Path, &Metadata) -> bool>;

pub(super) struct Sampler {
    accept: Accept,
    files: Reservoir,
    git: Reservoir,
}

impl Sampler {
    /// Draws up to `count` files outside `.git` and as many inside.
    pub(super) fn new(count: usize, accept: Accept) -> Self {
        Self {
            accept,
            files: Reservoir::new(count),
            git: Reservoir::new(count),
        }
    }

    /// Offers a kept path outside `.git`.
    pub(super) fn offer(&mut self, path: &Path) {
        if self.admits(path, None) {
            self.files.offer(path);
        }
    }

    /// Offers every file inside `git_dir`, which the set backs up whole, on the filesystem
    /// `dev`. Symlinks are not followed.
    pub(super) fn offer_git(&mut self, git_dir: &Path, dev: u64, progress: &mut dyn FnMut()) {
        let mut stack = vec![git_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.dev() == dev) {
                continue;
            }
            // Unreadable or deleted meanwhile: the drill only samples.
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                progress();
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    stack.push(path);
                } else if self.admits(&path, Some(dev)) {
                    self.git.offer(&path);
                }
            }
        }
    }

    /// Whether `path` is a regular file `accept` admits, on the filesystem `dev` if given: a file
    /// can be a mount point too.
    fn admits(&self, path: &Path, dev: Option<u64>) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_type().is_file()
                && dev.is_none_or(|dev| meta.dev() == dev)
                && (self.accept)(path, &meta)
        })
    }

    pub(super) fn into_chosen(self) -> Vec<PathBuf> {
        [self.files.chosen, self.git.chosen].concat()
    }
}

/// Every path offered so far had an equal chance to be among the chosen.
struct Reservoir {
    count: usize,
    /// Paths offered so far.
    seen: u64,
    chosen: Vec<PathBuf>,
    random: RandomState,
}

impl Reservoir {
    fn new(count: usize) -> Self {
        Self {
            count,
            seen: 0,
            chosen: Vec::with_capacity(count),
            random: RandomState::new(),
        }
    }

    fn offer(&mut self, path: &Path) {
        self.seen += 1;
        if self.chosen.len() < self.count {
            self.chosen.push(path.to_path_buf());
            return;
        }
        let slot = self.random.hash_one(self.seen) % self.seen;
        if let Some(chosen) = usize::try_from(slot)
            .ok()
            .and_then(|slot| self.chosen.get_mut(slot))
        {
            path.clone_into(chosen);
        }
    }
}
