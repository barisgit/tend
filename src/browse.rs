//! One level of a directory with sizes: from the last usage sample at once, or listed live with
//! what the sample lacks measured. It opens no private folder and follows no link inside.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use jiff::Timestamp;
use rustix::fs::Access;
use serde::Serialize;

use crate::config::Config;
use crate::disk;
use crate::locations::{Locations, canonical};
use crate::presence;
use crate::remove::Places;
use crate::state::{StateDir, UsageSample};
use crate::usage::{self, PrivateFolders};

#[derive(Debug, Serialize)]
pub struct Listing {
    pub dir: PathBuf,
    pub parent: Option<PathBuf>,
    /// The places that are measured: home first, then the other usage roots.
    pub roots: Vec<PathBuf>,
    /// When the sample was taken; `None` when none covers the directory.
    pub sampled_at: Option<Timestamp>,
    /// When the sample `grew` compares with was taken.
    pub since: Option<Timestamp>,
    pub volume: Volume,
    /// The largest first, those of unknown size last.
    pub entries: Vec<Entry>,
}

/// The volume holding the directory, in bytes.
#[derive(Debug, Serialize)]
pub struct Volume {
    pub total: Option<u64>,
    pub free: Option<u64>,
    /// How much of it the sample accounts for; `None` for another volume than home's.
    pub measured: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub kind: Kind,
    /// Allocated bytes; `None` for what is not or cannot be measured.
    pub bytes: Option<u64>,
    /// How much a directory grew since [`Listing::since`]; at least that much when it is new.
    pub grew: Option<u64>,
    /// Whether it can be browsed.
    pub can_open: bool,
    /// Why it cannot be removed, as far as one look tells.
    pub blocked: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
    Link,
    Other,
}

/// Lists `dir`; `recorded` only what the last sample holds of it, which is no file and no
/// directory below [`usage::THRESHOLD`].
pub fn browse(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    dir: &Path,
    recorded: bool,
) -> anyhow::Result<Listing> {
    let shown = || format!("cannot browse {}", dir.display());
    let dir = usage::resolve(dir).with_context(shown)?;
    let private = PrivateFolders::new(&canonical(&locations.home), cfg!(target_os = "macos"));
    ensure!(
        !private.hold(&dir),
        "macOS guards {} with a privacy prompt",
        dir.display()
    );
    let meta = dir.metadata().with_context(shown)?;
    ensure!(meta.is_dir(), "{} is not a directory", dir.display());
    ensure!(
        dir.to_str().is_some(),
        "{} is not valid UTF-8",
        dir.display()
    );

    let samples = usage::read(state, Timestamp::now()).samples;
    let covers = |s: &&UsageSample| s.roots.iter().any(|root| dir.starts_with(root));
    let sample = usage::latest(&samples, &config.usage_roots).map(|(newest, _)| newest);
    let sample = sample.filter(covers);
    let older = usage::baseline(&samples, &config.usage_roots).map(|(old, _)| old);
    let older = older.filter(|_| sample.is_some());
    let lister = Lister {
        dev: meta.dev(),
        places: Places::new(config, locations),
        private,
        hold: usage::resolve(&locations.removed_dir()).ok(),
        sample,
        older,
    };
    let mut entries = if recorded {
        lister.recorded(&dir)
    } else {
        lister.live(&dir, locations).with_context(shown)?
    };
    entries.sort_by(|a, b| (Reverse(a.bytes), &a.name).cmp(&(Reverse(b.bytes), &b.name)));
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in std::iter::once(&locations.home).chain(&config.usage_roots) {
        let root = usage::resolve(root).ok();
        roots.extend(root.filter(|r| !roots.contains(r) && !lister.private.hold(r)));
    }
    let home = locations
        .home
        .metadata()
        .is_ok_and(|home| home.dev() == meta.dev());
    Ok(Listing {
        parent: dir.parent().map(Path::to_path_buf),
        roots,
        sampled_at: sample.map(|s| s.at),
        since: older.map(|s| s.at),
        volume: Volume {
            total: disk::total_bytes(&dir),
            free: disk::free_bytes(&dir),
            measured: sample
                .and_then(|s| s.volume)
                .filter(|_| home)
                .map(|v| v.measured),
        },
        entries,
        dir,
    })
}

struct Lister<'a> {
    /// The directory's filesystem.
    dev: u64,
    places: Places,
    private: PrivateFolders,
    /// What the user removed, which no size counts; `tend removed` says what it takes.
    hold: Option<PathBuf>,
    sample: Option<&'a UsageSample>,
    older: Option<&'a UsageSample>,
}

impl Lister<'_> {
    fn recorded(&self, dir: &Path) -> Vec<Entry> {
        let Some(sample) = self.sample else {
            return Vec::new();
        };
        let here = |path: &&PathBuf| path.parent() == Some(dir);
        let paths = sample.dirs.keys().chain(&sample.skipped).filter(here);
        // What was removed since is no longer there to browse.
        let look = |path: &PathBuf| Some((path.clone(), presence::look(path).ok()??));
        paths
            .filter_map(look)
            .map(|(path, meta)| self.entry(&path, &meta, &BTreeMap::new()))
            .collect()
    }

    fn live(&self, dir: &Path, locations: &Locations) -> std::io::Result<Vec<Entry>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            // One that is gone again, or that not even its directory can tell about.
            if let Ok(meta) = path.symlink_metadata() {
                found.push((path, meta));
            }
        }
        let unmeasured: Vec<PathBuf> = found
            .iter()
            .filter(|(path, meta)| self.measurable(path, meta) && self.sampled(path).is_none())
            .map(|(path, _)| path.clone())
            .collect();
        let sizes = if unmeasured.is_empty() {
            BTreeMap::new()
        } else {
            usage::sizes(&unmeasured, locations)
        };
        let entries = found
            .iter()
            .map(|(path, meta)| self.entry(path, meta, &sizes));
        Ok(entries.collect())
    }

    /// Whether `path` is a directory to walk: not another volume, which may be a slow one.
    fn measurable(&self, path: &Path, meta: &Metadata) -> bool {
        meta.is_dir()
            && meta.dev() == self.dev
            && !self.private.hold(path)
            && self.hold.as_deref() != Some(path)
    }

    fn sampled(&self, path: &Path) -> Option<u64> {
        self.sample?.dirs.get(path).copied()
    }

    fn entry(&self, path: &Path, meta: &Metadata, sizes: &BTreeMap<PathBuf, u64>) -> Entry {
        let kind = match meta.file_type() {
            t if t.is_dir() => Kind::Dir,
            t if t.is_file() => Kind::File,
            t if t.is_symlink() => Kind::Link,
            _ => Kind::Other,
        };
        let named = path.to_str().is_some();
        let private = self.private.hold(path);
        let readable = kind != Kind::Dir
            || private
            || rustix::fs::access(path, Access::READ_OK | Access::EXEC_OK).is_ok();
        let blocked = if !named {
            Some("has a name that is not valid UTF-8".to_owned())
        } else if !readable {
            Some("cannot be read".to_owned())
        } else {
            self.places.refuses(path, meta).map(|fact| fact.text)
        };
        let bytes = if kind == Kind::Dir {
            self.sampled(path).or_else(|| sizes.get(path).copied())
        } else {
            Some(meta.blocks() * 512)
        };
        Entry {
            path: path.to_string_lossy().into_owned(),
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            kind,
            bytes: bytes.filter(|_| !private && readable),
            grew: self
                .older
                .zip(self.sample)
                .and_then(|(old, new)| usage::grew(old, new, path)),
            can_open: kind == Kind::Dir && named && readable && !private,
            blocked,
        }
    }
}
