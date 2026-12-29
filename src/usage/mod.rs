//! Where the disk space goes: `usage(roots = [...])` opts in to measuring those roots.
//!
//! [`run`] takes one measurement ([`measure`]) and adds it to the kept samples, each holding
//! only directories of at least [`THRESHOLD`]. [`compare`] says what grew between two samples,
//! [`biggest`] what is big in one. Nothing here decides or changes anything on the disk.

mod growth;
mod measure;
mod private_folders;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::bail;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};

#[cfg(test)]
pub use growth::tests::sample;
use measure::Measured;
pub(crate) use private_folders::{PrivateFolders, resolve};

pub use growth::{Comparison, Grown, LISTED, baseline, biggest, compare, grew, latest};

use crate::cli::output::bytes;
use crate::config::Config;
use crate::disk;
use crate::locations::Locations;
use crate::restic::Failure;
use crate::schedule::{End, after_attempt};
use crate::state::{LockError, StateDir, TaskError, UsageRecord, UsageSample, UsageVolume};

/// Smaller directories are not in a sample; their bytes count in the directory above.
pub const THRESHOLD: u64 = 256 << 20;
/// Samples older than this are dropped.
const KEPT: SignedDuration = SignedDuration::from_hours(14 * 24);
/// Of the samples behind the newest, one is kept for each stretch of this length.
const SPACING: SignedDuration = SignedDuration::from_hours(24);
/// What is wrong with a root in `UsageSample::unavailable`.
pub const UNAVAILABLE: &str = "missing, not a directory or not readable";
/// Directories an alert names.
const NAMED: usize = 3;

/// How a measurement ended, failures aside.
pub enum Outcome {
    Measured,
    Interrupted,
    /// Another tend process is measuring.
    Busy(String),
}

/// Measures the configured roots and records the sample. `progress` receives the number of
/// entries seen so far, about once a second. The attempt is recorded as failed before it
/// starts, so one that is killed or crashes backs off like one that reports a failure.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> anyhow::Result<Outcome> {
    let lock = match state.lock_usage() {
        Ok(lock) => lock,
        Err(LockError::Busy(what)) => return Ok(Outcome::Busy(what)),
        Err(LockError::Io(e)) => return Err(e),
    };
    let started = Timestamp::now();
    let mut record = read(state, started);
    let before = record.task.clone();
    record.task.last_attempt = Some(started);
    fail(&mut record, "it was killed or crashed before it finished");
    state.write_usage(&lock, &record)?;

    let free = disk::free_bytes(&locations.home);
    let hold = locations.removed_dir();
    let roots = &config.usage_roots;
    let Some(measured) = measure::measure(roots, &locations.home, &hold, stop, progress) else {
        record.task = before;
        after_attempt(&mut record.task.retry, Timestamp::now(), End::Interrupted);
        state.write_usage(&lock, &record)?;
        return Ok(Outcome::Interrupted);
    };
    if measured.roots.is_empty() {
        let cause = no_roots(&measured, locations);
        record.task = before;
        record.task.last_attempt = Some(started);
        fail(&mut record, &cause);
        state.write_usage(&lock, &record)?;
        bail!(cause);
    }
    let shrunk = shrunk(&record.samples, &measured);
    let at = Timestamp::now();
    let volume = free
        .zip(disk::used_bytes(&locations.home))
        .zip(measured.on_home_volume)
        .map(|((free, used), measured)| UsageVolume {
            used,
            free,
            measured,
        });
    let sample = UsageSample {
        at,
        duration_ms: u64::try_from(at.duration_since(started).as_millis()).unwrap_or_default(),
        declared: config.usage_roots.clone(),
        unavailable: measured.unavailable,
        bytes: measured.bytes,
        entries: measured.entries,
        unreadable: measured.unreadable,
        unreadable_dirs: measured.unreadable_dirs,
        roots: measured.roots,
        skipped: measured.skipped,
        volume,
        dirs: measured.dirs,
        shrunk,
    };
    add(&mut record.samples, sample);
    record.task.last_complete = Some(at);
    record.task.error = None;
    after_attempt(&mut record.task.retry, at, End::Success);
    state.write_usage(&lock, &record)?;
    Ok(Outcome::Measured)
}

/// Allocated bytes of each of `dirs` that can be read, measured now.
pub fn sizes(dirs: &[PathBuf], locations: &Locations) -> BTreeMap<PathBuf, u64> {
    let (hold, stop) = (locations.removed_dir(), AtomicBool::new(false));
    let measured = measure::measure(dirs, &locations.home, &hold, &stop, &mut |_| {});
    measured.unwrap_or_default().dirs
}

/// The record without samples whose time cannot be: older than [`KEPT`], or ahead of a clock
/// that was set back. Everything reads it here, so no other time reaches a calculation.
pub fn read(state: &StateDir, now: Timestamp) -> UsageRecord {
    let mut record = state.read_usage();
    let age = |sample: &UsageSample| now.duration_since(sample.at);
    record.samples.retain(|s| s.at <= now && age(s) <= KEPT);
    record
}

/// The directories of earlier samples that a comparison must not take for vanished.
fn shrunk(samples: &[UsageSample], measured: &Measured) -> BTreeSet<PathBuf> {
    let there = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let earlier: BTreeSet<&PathBuf> = samples.iter().flat_map(|s| s.dirs.keys()).collect();
    let small = earlier
        .into_iter()
        .filter(|path| !measured.dirs.contains_key(*path) && there(path));
    small.cloned().collect()
}

fn no_roots(measured: &Measured, locations: &Locations) -> String {
    let missing = measured.unavailable.iter().map(|root| (root, UNAVAILABLE));
    let private = "behind a macOS privacy prompt";
    let private = measured.skipped.iter().map(|root| (root, private));
    let why: Vec<String> = missing
        .chain(private)
        .map(|(root, why)| format!("{} is {why}", locations.display(root)))
        .collect();
    format!("no usage root can be measured: {}", why.join(", "))
}

fn fail(record: &mut UsageRecord, cause: &str) {
    record.task.error = Some(TaskError {
        failure: Failure::Other,
        cause: cause.to_owned(),
    });
    let retry = &mut record.task.retry;
    after_attempt(retry, Timestamp::now(), End::Failed(Failure::Other));
}

fn add(samples: &mut Vec<UsageSample>, new: UsageSample) {
    samples.retain(|s| s.at < new.at && new.at.duration_since(s.at) <= KEPT);
    if let [.., before, last] = samples.as_slice()
        && last.declared == before.declared
        && last.at.duration_since(before.at) < SPACING
    {
        samples.pop();
    }
    samples.push(new);
}

/// What an alert says about low space, such as `Since 22 Dec: /var/tmp +21.0 GiB, ~/x +9.0 GiB`;
/// `None` without a comparison of the `declared` roots in which something grew.
pub fn cause(
    samples: &[UsageSample],
    declared: &[PathBuf],
    locations: &Locations,
) -> Option<String> {
    let comparison = compare(samples, declared).filter(|c| !c.grown.is_empty())?;
    let grown: Vec<String> = comparison
        .grown
        .iter()
        .take(NAMED)
        .map(|g| format!("{} +{}", locations.display(&g.path), bytes(g.bytes)))
        .collect();
    Some(format!(
        "Since {}: {}",
        day(comparison.since),
        grown.join(", ")
    ))
}

/// `22 Dec`, in local time.
pub fn day(at: Timestamp) -> String {
    at.to_zoned_datetime(TimeZone::system())
        .strftime("%-d %b")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_last_two_weeks_one_a_day_besides_the_newest() {
        let at = |hours| Timestamp::UNIX_EPOCH + SignedDuration::from_hours(hours);
        let mut samples = Vec::new();
        for hours in (0..24 * 20).step_by(6) {
            add(&mut samples, growth::tests::sample(at(hours), &[]));
            assert_eq!(samples.last().expect("the new one").at, at(hours));
            let oldest = (hours - 14 * 24).max(0);
            let first = samples[0].at.duration_since(at(oldest));
            assert!(first < SPACING, "{hours} h: {first:?} later than kept");
        }
        assert!(samples.len() <= 16, "{}", samples.len());
        // After the clock was set back, samples ahead of it go.
        add(&mut samples, growth::tests::sample(at(24 * 10), &[]));
        assert_eq!(samples.last().map(|s| s.at), Some(at(24 * 10)));
    }
}
