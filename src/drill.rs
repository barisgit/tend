//! The restore drill: whether sampled files of each set come back byte for byte.
//!
//! Per set going to the destination: draw [`SAMPLE`] files from a fresh walk of the live
//! tree, keeping only files whose ctime predates the set's last snapshot; ask restic what
//! the set's latest snapshot recorded for them (`ls` of those paths only); keep the files
//! whose size, mtime and ctime still match; restore them in one `restore --verify` into a
//! scratch directory; compare each byte for byte with the live file. Files that changed or
//! are not in the snapshot are skipped, never failures. Files that did not come back intact
//! are drawn again by the next drill, so damage is re-tested where it was found.

use std::fs::{self, File, Metadata};
use std::io::{self, Read as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use jiff::Timestamp;

use crate::config::{BackupSet, Config, Destination};
use crate::locations::Locations;
use crate::restic::{Halt, Restic, SnapshotFile};
use crate::state::{DrillRecord, DrillVerdict, SetDrill, StateDir};
use crate::walk;

/// Files drawn per set.
pub const SAMPLE: usize = 30;
/// Larger files are not drawn: one would dominate the drill's download and scratch space.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// How a drill ended.
#[derive(Debug)]
pub enum Outcome {
    Verdict(DrillRecord),
    /// restic gave no answer about the data (network, lock, password, interrupted).
    Halted(Halt),
}

/// Drills every set going to `destination` that has a snapshot. Needs the destination's
/// lock. `previous` is the last drill's verdict, whose damaged files are drawn again. A halt
/// after damage was found ends the drill with that damage, not the halt.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    destination: &Destination,
    previous: Option<&DrillRecord>,
    on_activity: &mut dyn FnMut(),
) -> anyhow::Result<Outcome> {
    let scratch = Scratch::new(state.drill_dir(&destination.name))?;
    let drill = Drill {
        config,
        locations,
        state,
        destination,
        restic: Restic::new(destination, locations),
        scratch: &scratch,
    };
    let mut sets = Vec::new();
    let mut cause = None;
    for set in config
        .sets
        .iter()
        .filter(|set| set.to.contains(&destination.name))
    {
        let retest = previous
            .and_then(|p| p.sets.iter().find(|s| s.set == set.name))
            .map_or(&[][..], |s| &s.damaged);
        match drill.set(set, retest, sets.len(), on_activity)? {
            Ok(Some((record, found))) => {
                cause = cause.or(found);
                sets.push(record);
            }
            Ok(None) => {}
            // Damage already found stands; the sets left are drilled next time.
            Err(_) if cause.is_some() => break,
            Err(halt) => return Ok(Outcome::Halted(halt)),
        }
    }
    let verdict = if cause.is_some() {
        DrillVerdict::Damaged
    } else if sets.iter().any(|s| s.verified > 0) {
        DrillVerdict::Passed
    } else {
        DrillVerdict::Inconclusive
    };
    Ok(Outcome::Verdict(DrillRecord {
        at: Timestamp::now(),
        verdict,
        cause,
        sets,
    }))
}

/// The verdict in words: `passed: ...`, `inconclusive: ...` or `damaged: <cause>`.
pub fn summary(record: &DrillRecord) -> String {
    let sampled: usize = record.sets.iter().map(|s| s.sampled).sum();
    let verified: usize = record.sets.iter().map(|s| s.verified).sum();
    match record.verdict {
        DrillVerdict::Passed if verified == sampled => {
            format!("passed: all {sampled} sampled file(s) came back byte for byte")
        }
        DrillVerdict::Passed => format!(
            "passed: {verified} of {sampled} sampled file(s) came back byte for byte, \
             the rest changed since the snapshot"
        ),
        DrillVerdict::Inconclusive if sampled == 0 => {
            "inconclusive: no file unchanged since the snapshot to sample".to_owned()
        }
        DrillVerdict::Inconclusive => format!(
            "inconclusive: all {sampled} sampled file(s) changed since the snapshot or are gone"
        ),
        DrillVerdict::Damaged => format!(
            "damaged: {}",
            record
                .cause
                .as_deref()
                .unwrap_or("a file did not come back intact")
        ),
    }
}

struct Drill<'a> {
    config: &'a Config,
    locations: &'a Locations,
    state: &'a StateDir,
    destination: &'a Destination,
    restic: Restic<'a>,
    scratch: &'a Scratch,
}

/// One set's drill and the first damage it found.
type SetResult = Option<(SetDrill, Option<String>)>;

impl Drill<'_> {
    /// `None` when the set has no snapshot here yet.
    fn set(
        &self,
        set: &BackupSet,
        retest: &[PathBuf],
        index: usize,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<SetResult, Halt>> {
        let pair = self.state.pair(&set.name, &self.destination.name)?;
        let Some(snapshot) = pair.last_snapshot else {
            return Ok(Ok(None));
        };
        let before = snapshot.at;
        let accept: walk::Accept = Box::new(move |path, meta| {
            walk::exact_line(path).is_some()
                && meta.len() <= MAX_FILE_BYTES
                && changed_at(meta).is_some_and(|ctime| ctime < before)
        });
        let mut sample = walk::sample(set, &self.locations.state_dir, SAMPLE, accept);
        for path in retest {
            if !sample.contains(path) {
                sample.push(path.clone());
            }
        }
        let mut record = SetDrill {
            set: set.name.clone(),
            snapshot: None,
            sampled: sample.len(),
            verified: 0,
            damaged: Vec::new(),
        };
        if sample.is_empty() {
            return Ok(Ok(Some((record, None))));
        }
        let listing =
            match self
                .restic
                .list(&self.config.machine, &set.name, &sample, on_activity)?
            {
                Ok(listing) => listing,
                Err(halt) => return Ok(Err(halt)),
            };
        record.snapshot = Some(listing.snapshot.clone());
        let wanted: Vec<&SnapshotFile> = listing
            .files
            .iter()
            // A retest path that became a directory lists its children: not drawn.
            .filter(|file| sample.contains(&file.path) && unchanged(file))
            .collect();
        if wanted.is_empty() {
            return Ok(Ok(Some((record, None))));
        }
        match self.verify(&listing.snapshot, &wanted, index, &mut record, on_activity)? {
            Ok(cause) => Ok(Ok(Some((record, cause)))),
            Err(halt) => Ok(Err(halt)),
        }
    }

    /// Restores `wanted` from `snapshot` in one batch and compares each with its live file,
    /// counting into `record`. Returns the first damage found.
    fn verify(
        &self,
        snapshot: &str,
        wanted: &[&SnapshotFile],
        index: usize,
        record: &mut SetDrill,
        on_activity: &mut dyn FnMut(),
    ) -> anyhow::Result<Result<Option<String>, Halt>> {
        let target = self.scratch.0.join(index.to_string());
        let include = self.scratch.0.join(format!("{index}.include"));
        let lines: String = wanted
            .iter()
            .filter_map(|file| walk::exact_line(&file.path))
            .map(|line| line + "\n")
            .collect();
        fs::write(&include, lines)?;
        let problems = match self
            .restic
            .restore(snapshot, &include, &target, on_activity)?
        {
            Ok(problems) => problems,
            Err(halt) => return Ok(Err(halt)),
        };
        let mut cause = problems.first().map(|p| {
            format!(
                "restore drill: restic could not restore {}: {}",
                p.path, p.message
            )
        });
        // Files restic named, or all of them when its errors name none of the sample.
        let named: Vec<PathBuf> = wanted
            .iter()
            .map(|file| file.path.clone())
            .filter(|path| problems.iter().any(|p| Path::new(&p.path) == path))
            .collect();
        record.damaged = if named.is_empty() && !problems.is_empty() {
            wanted.iter().map(|file| file.path.clone()).collect()
        } else {
            named
        };
        for file in wanted {
            if record.damaged.contains(&file.path) {
                continue;
            }
            let restored = target.join(file.path.strip_prefix("/").unwrap_or(&file.path));
            match compare(&restored, file) {
                Comparison::Same => record.verified += 1,
                Comparison::Changed => {}
                Comparison::Damaged(problem) => {
                    cause.get_or_insert_with(|| {
                        format!("restore drill: {} {problem}", file.path.display())
                    });
                    record.damaged.push(file.path.clone());
                }
            }
        }
        remove_tree(&target)?;
        Ok(Ok(cause))
    }
}

enum Comparison {
    Same,
    /// The live file changed while it was compared, or cannot be read: skipped.
    Changed,
    Damaged(&'static str),
}

/// Compares a restored file with its live file, which matched the snapshot when listed.
fn compare(restored: &Path, file: &SnapshotFile) -> Comparison {
    if fs::symlink_metadata(restored).is_err() {
        return Comparison::Damaged("was not restored");
    }
    match same_bytes(restored, &file.path) {
        Ok(true) => Comparison::Same,
        Ok(false) if unchanged(file) => Comparison::Damaged("differs from the unchanged live file"),
        Ok(false) | Err(_) => Comparison::Changed,
    }
}

/// Whether the live file is still what the snapshot recorded: same size, mtime and ctime.
fn unchanged(file: &SnapshotFile) -> bool {
    fs::symlink_metadata(&file.path).is_ok_and(|meta| {
        meta.file_type().is_file()
            && meta.len() == file.size
            && modified_at(&meta) == Some(file.mtime)
            && changed_at(&meta) == Some(file.ctime)
    })
}

fn modified_at(meta: &Metadata) -> Option<Timestamp> {
    timestamp(meta.mtime(), meta.mtime_nsec())
}

fn changed_at(meta: &Metadata) -> Option<Timestamp> {
    timestamp(meta.ctime(), meta.ctime_nsec())
}

fn timestamp(seconds: i64, nanos: i64) -> Option<Timestamp> {
    Timestamp::new(seconds, i32::try_from(nanos).ok()?).ok()
}

/// Whether two files hold the same bytes.
fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let mut left = vec![0; 64 * 1024];
    let mut right = vec![0; 64 * 1024];
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right[..1])? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

/// The drill's scratch directory, emptied before use and removed when dropped, whatever the
/// outcome. One a killed drill left behind is removed by the next.
struct Scratch(PathBuf);

impl Scratch {
    fn new(dir: PathBuf) -> anyhow::Result<Self> {
        remove_tree(&dir)?;
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// Removes a restored tree; restic restores directory modes, which may deny removal.
fn remove_tree(dir: &Path) -> io::Result<()> {
    fn writable(path: &Path) {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                writable(&entry.path());
            }
        }
    }
    writable(dir);
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
