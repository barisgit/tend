//! One measurement: the allocated bytes of every directory under the roots.
//!
//! Symlinks are not followed, in no part of a path, and a root's other filesystems not entered. A few threads share
//! one stack of directories, depth first; a directory's total goes to its parent as soon as
//! everything below it is read, and only directories of at least [`THRESHOLD`] outlive that.
//! So memory follows the directories in progress, not the files. The exception is files with
//! several hard links: each needs an entry, since it counts once, some 60 bytes of memory.
//!
//! A hard-linked file counts where its shallowest link is, the first by name among equals. The
//! choice must not depend on which thread comes first, or bytes would move between directories
//! from one sample to the next and look like growth. Of a store and the projects linking into
//! it, the store is usually the shallower.
//!
//! APFS clones are counted at full size each: their shared blocks show only through a macOS
//! call that needs unsafe code.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, Dev, Dir as Listing, FileType, Mode, OFlags, Stat};
use rustix::fs::{lstat, statat};
use rustix::io::Errno;

use super::THRESHOLD;
use super::private_folders::{PrivateFolders, resolve};

/// More threads than this gain little on one disk.
const THREADS: usize = 4;
/// Hard-linked files a thread holds before it hands them over.
const BATCH: usize = 1024;
/// Most unreadable directories kept by path; past that the roots stand for all.
const UNREADABLE_KEPT: usize = 1000;
/// How often progress is reported.
const REPORT: Duration = Duration::from_secs(1);

/// What one measurement found.
#[derive(Debug, Default)]
pub struct Measured {
    /// The roots measured: resolved, without those inside another.
    pub roots: Vec<PathBuf>,
    /// Those that are missing, not a directory or not readable.
    pub unavailable: Vec<PathBuf>,
    /// Every root and every directory of at least [`THRESHOLD`], with all it holds.
    pub dirs: BTreeMap<PathBuf, u64>,
    /// The roots together.
    pub bytes: u64,
    /// Those of them on the home folder's filesystem; `None` when none is.
    pub on_home_volume: Option<u64>,
    pub entries: u64,
    /// Directories and entries that could not be read.
    pub unreadable: u64,
    /// The directories those were in, or the roots when there are too many.
    pub unreadable_dirs: BTreeSet<PathBuf>,
    /// Private folders passed over ([`PrivateFolders`]).
    pub skipped: Vec<PathBuf>,
}

/// Measures `roots`, passing over `hold`; `None` when `stop` was set before the end.
pub fn measure(
    roots: &[PathBuf],
    home: &Path,
    hold: &Path,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Option<Measured> {
    let home = resolve(home).unwrap_or_else(|_| home.to_path_buf());
    let mut walk = Walk::new(&home, hold, stop);
    let roots = walk.open_roots(roots);
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(THREADS));
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| walk.work());
        }
        walk.report(progress);
    });
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    Some(walk.finish(&roots, &home))
}

/// A directory being measured. It lives until everything below it is read, or to the end when
/// it is large, holds a counted hard link, or has such a directory below it.
struct Dir {
    parent: Option<Arc<Dir>>,
    /// Its name; a root's whole path.
    name: OsString,
    /// Components of its path.
    depth: usize,
    dev: Dev,
    bytes: AtomicU64,
    /// Itself while unread, plus its subdirectories not yet settled.
    pending: AtomicUsize,
}

impl Dir {
    fn new(parent: Option<Arc<Dir>>, name: OsString, depth: usize, stat: &Stat) -> Self {
        Self {
            parent,
            name,
            depth,
            dev: stat.st_dev,
            bytes: AtomicU64::new(allocated(stat)),
            pending: AtomicUsize::new(1),
        }
    }

    fn path(&self) -> PathBuf {
        let mut path = self.parent.as_ref().map_or_else(PathBuf::new, |p| p.path());
        path.push(&self.name);
        path
    }

    /// Whether a file linked in both directories counts here: a total order on directories.
    fn precedes(&self, other: &Self) -> bool {
        if self.depth != other.depth {
            return self.depth < other.depth;
        }
        let (mut a, mut b) = (self, other);
        while let (Some(x), Some(y)) = (&a.parent, &b.parent) {
            if Arc::ptr_eq(x, y) {
                return a.name < b.name;
            }
            (a, b) = (x, y);
        }
        // Different roots.
        a.path() < b.path()
    }
}

/// Directories to read, and how many are unread or being read.
#[derive(Default)]
struct Queue {
    unread: Vec<Arc<Dir>>,
    open: usize,
}

/// A hard-linked file: its device and inode, allocated bytes and the directory it counts in.
type Links = HashMap<(Dev, u64), (u64, Arc<Dir>)>;

struct Walk<'a> {
    private: PrivateFolders,
    /// What the user removed is not where space goes: moving it there must not look like growth.
    hold: &'a Path,
    stop: &'a AtomicBool,
    queue: Mutex<Queue>,
    changed: Condvar,
    links: Mutex<Links>,
    large: Mutex<Vec<Arc<Dir>>>,
    skipped: Mutex<BTreeSet<PathBuf>>,
    unavailable: Vec<PathBuf>,
    entries: AtomicU64,
    unreadable: AtomicU64,
    unreadable_dirs: Mutex<BTreeSet<PathBuf>>,
}

impl<'a> Walk<'a> {
    fn new(home: &Path, hold: &'a Path, stop: &'a AtomicBool) -> Self {
        Self {
            hold,
            private: PrivateFolders::new(home, cfg!(target_os = "macos")),
            stop,
            queue: Mutex::default(),
            changed: Condvar::new(),
            links: Mutex::default(),
            large: Mutex::default(),
            skipped: Mutex::default(),
            unavailable: Vec::new(),
            entries: AtomicU64::new(0),
            unreadable: AtomicU64::new(0),
            unreadable_dirs: Mutex::default(),
        }
    }

    /// Queues the roots, leaving out each that the walk of another one reaches.
    fn open_roots(&mut self, roots: &[PathBuf]) -> Vec<Arc<Dir>> {
        let mut paths = BTreeSet::new();
        for root in roots {
            match resolve(root) {
                // Before anything opens it.
                Ok(path) if self.private.hold(&path) => self.skip(&path),
                // State is JSON, which holds only UTF-8 names.
                Ok(path) if path.to_str().is_some() && open_dir(&path).is_ok() => {
                    paths.insert(path);
                }
                _ => self.unavailable.push(root.clone()),
            }
        }
        let mut open: Vec<(PathBuf, Arc<Dir>)> = Vec::new();
        // In order, so an outer root comes before those inside it.
        for path in paths {
            let Ok(stat) = lstat(&path) else {
                self.unavailable.push(path);
                continue;
            };
            let inside = |(root, dir): &(PathBuf, Arc<Dir>)| {
                path.starts_with(root) && dir.dev == stat.st_dev
            };
            if !open.iter().any(inside) {
                let depth = path.components().count();
                let name = path.clone().into_os_string();
                open.push((path, Arc::new(Dir::new(None, name, depth, &stat))));
            }
        }
        let roots: Vec<_> = open.into_iter().map(|(_, dir)| dir).collect();
        let mut queue = lock(&self.queue);
        queue.open = roots.len();
        queue.unread.clone_from(&roots);
        roots
    }

    /// One thread: reads directories until none is left.
    fn work(&self) {
        while let Some(dir) = self.next() {
            let found = self.read(&dir);
            settle(&dir, &self.large);
            let mut queue = lock(&self.queue);
            queue.open += found.len();
            queue.open -= 1;
            queue.unread.extend(found);
            self.changed.notify_all();
        }
        self.changed.notify_all();
    }

    fn next(&self) -> Option<Arc<Dir>> {
        let mut queue = lock(&self.queue);
        loop {
            if queue.open == 0 || self.stop.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(dir) = queue.unread.pop() {
                return Some(dir);
            }
            queue = self
                .changed
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Reports the entries seen until the walk ends.
    fn report(&self, progress: &mut dyn FnMut(u64)) {
        let mut queue = lock(&self.queue);
        let mut next = std::time::Instant::now() + REPORT;
        while queue.open > 0 && !self.stop.load(Ordering::Relaxed) {
            let wait = next.saturating_duration_since(std::time::Instant::now());
            if wait.is_zero() {
                drop(queue);
                progress(self.entries.load(Ordering::Relaxed));
                next = std::time::Instant::now() + REPORT;
                queue = lock(&self.queue);
                continue;
            }
            queue = self
                .changed
                .wait_timeout(queue, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Adds `dir`'s files to it and returns its subdirectories.
    fn read(&self, dir: &Arc<Dir>) -> Vec<Arc<Dir>> {
        let path = dir.path();
        let mut found = Vec::new();
        let mut listing = match open_dir(&path).and_then(Listing::new) {
            Ok(listing) => listing,
            Err(e) => {
                self.failed(&path, e);
                return found;
            }
        };
        let (mut seen, mut bytes) = (0, 0);
        let mut linked = Vec::new();
        while let Some(entry) = listing.read() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.failed(&path, e);
                    break;
                }
            };
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            seen += 1;
            if matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
                && self.passes_over(&path.join(name))
            {
                continue;
            }
            let looked = listing
                .fd()
                .and_then(|fd| statat(fd, name, AtFlags::SYMLINK_NOFOLLOW));
            let stat = match looked {
                Ok(stat) => stat,
                Err(e) => {
                    self.failed(&path, e);
                    continue;
                }
            };
            if stat.st_dev != dir.dev {
                continue;
            }
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let parent = Some(Arc::clone(dir));
                let child = Dir::new(parent, name.to_owned(), dir.depth + 1, &stat);
                found.push(Arc::new(child));
            } else if stat.st_nlink > 1 {
                linked.push(((stat.st_dev, stat.st_ino), allocated(&stat)));
                if linked.len() == BATCH {
                    self.link(dir, &mut linked);
                }
            } else {
                bytes += allocated(&stat);
            }
        }
        self.link(dir, &mut linked);
        dir.bytes.fetch_add(bytes, Ordering::Relaxed);
        dir.pending.fetch_add(found.len(), Ordering::Relaxed);
        self.entries.fetch_add(seen, Ordering::Relaxed);
        found
    }

    /// Counts hard-linked files found in `dir` there, unless they belong elsewhere.
    fn link(&self, dir: &Arc<Dir>, linked: &mut Vec<((Dev, u64), u64)>) {
        if linked.is_empty() {
            return;
        }
        let mut links = lock(&self.links);
        for (file, bytes) in linked.drain(..) {
            let link = links
                .entry(file)
                .or_insert_with(|| (bytes, Arc::clone(dir)));
            if dir.precedes(&link.1) {
                link.1 = Arc::clone(dir);
            }
        }
    }

    /// Whether the walk leaves out directory `path`.
    fn passes_over(&self, path: &Path) -> bool {
        let private = self.private.hold(path);
        if private {
            self.skip(path);
        }
        private || self.private.repeat(path) || path == self.hold
    }

    fn skip(&self, path: &Path) {
        lock(&self.skipped).insert(nameable(path));
    }

    /// Something in `dir` could not be read; an entry deleted meanwhile is no gap.
    fn failed(&self, dir: &Path, error: Errno) {
        if error != Errno::NOENT {
            self.unreadable.fetch_add(1, Ordering::Relaxed);
            let mut dirs = lock(&self.unreadable_dirs);
            if dirs.len() <= UNREADABLE_KEPT {
                dirs.insert(nameable(dir));
            }
        }
    }

    fn finish(self, roots: &[Arc<Dir>], home: &Path) -> Measured {
        let mut large = into_inner(self.large);
        for (bytes, dir) in into_inner(self.links).into_values() {
            let mut above = Some(&dir);
            while let Some(dir) = above {
                let before = dir.bytes.fetch_add(bytes, Ordering::Relaxed);
                if before < THRESHOLD && before + bytes >= THRESHOLD {
                    large.push(Arc::clone(dir));
                }
                above = dir.parent.as_ref();
            }
        }
        let total = |dir: &Arc<Dir>| dir.bytes.load(Ordering::Relaxed);
        let home_dev = lstat(home).ok().map(|stat| stat.st_dev);
        let paths: Vec<PathBuf> = roots.iter().map(|dir| dir.path()).collect();
        let mut unreadable_dirs = into_inner(self.unreadable_dirs);
        if unreadable_dirs.len() > UNREADABLE_KEPT {
            unreadable_dirs = paths.iter().cloned().collect();
        }
        Measured {
            unavailable: self.unavailable,
            dirs: large
                .iter()
                .chain(roots)
                .map(|dir| (dir.path(), total(dir)))
                // Not nameable in state; its bytes count in the parent.
                .filter(|(path, _)| path.to_str().is_some())
                .collect(),
            bytes: roots.iter().map(total).sum(),
            on_home_volume: roots
                .iter()
                .filter(|dir| Some(dir.dev) == home_dev)
                .map(total)
                .reduce(|a, b| a + b),
            entries: self.entries.into_inner(),
            unreadable: self.unreadable.into_inner(),
            unreadable_dirs,
            skipped: into_inner(self.skipped).into_iter().collect(),
            roots: paths,
        }
    }
}

/// Marks one part of `dir` done. The last part hands its total up, and so on.
fn settle(dir: &Arc<Dir>, large: &Mutex<Vec<Arc<Dir>>>) {
    let mut dir = dir;
    while dir.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
        let bytes = dir.bytes.load(Ordering::Relaxed);
        if bytes >= THRESHOLD {
            lock(large).push(Arc::clone(dir));
        }
        let Some(parent) = &dir.parent else { return };
        parent.bytes.fetch_add(bytes, Ordering::Relaxed);
        dir = parent;
    }
}

/// Opens a directory, refusing a symlink in any part of `path`: one swapped in after its
/// parent was read must not lead elsewhere.
fn open_dir(path: &Path) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    #[cfg(target_os = "macos")]
    return rustix::fs::openat(CWD, path, flags | OFlags::NOFOLLOW_ANY, Mode::empty());
    #[cfg(target_os = "linux")]
    return rustix::fs::openat2(
        CWD,
        path,
        flags,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_SYMLINKS,
    );
}

/// `path`, or the nearest directory above it that JSON can hold.
fn nameable(path: &Path) -> PathBuf {
    let mut above = path.ancestors();
    let named = above.find(|p| p.to_str().is_some());
    named.unwrap_or(Path::new("/")).to_path_buf()
}

fn allocated(stat: &Stat) -> u64 {
    u64::try_from(stat.st_blocks).unwrap_or(0) * 512
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn into_inner<T>(mutex: Mutex<T>) -> T {
    mutex.into_inner().unwrap_or_else(PoisonError::into_inner)
}
