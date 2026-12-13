//! A uniform random sample of the files a walk keeps (reservoir sampling), for the restore
//! drill: drawn from tend's own walk, so the drill never lists a whole snapshot.

use std::fs::{self, Metadata};
use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};

/// Decides from a kept file's path and `lstat` whether it may be drawn.
pub type Accept = Box<dyn Fn(&Path, &Metadata) -> bool>;

pub(super) struct Sampler {
    count: usize,
    accept: Accept,
    /// Files admitted so far.
    seen: u64,
    chosen: Vec<PathBuf>,
    random: RandomState,
}

impl Sampler {
    pub(super) fn new(count: usize, accept: Accept) -> Self {
        Self {
            count,
            accept,
            seen: 0,
            chosen: Vec::with_capacity(count),
            random: RandomState::new(),
        }
    }

    /// Offers a kept path; regular files `accept` admits are drawn with equal chance.
    pub(super) fn offer(&mut self, path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.file_type().is_file() || !(self.accept)(path, &meta) {
            return;
        }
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

    pub(super) fn into_chosen(self) -> Vec<PathBuf> {
        self.chosen
    }
}
