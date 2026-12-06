//! One foreground backup of a set: walk once, write the exclude file, then one
//! `restic backup` per destination (D13), each recorded in its own state file.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Context as _;
use jiff::Timestamp;

use crate::config::{BackupSet, Config, Destination};
use crate::locations::Locations;
use crate::restic::{BackupRequest, Outcome, Progress, Restic};
use crate::state::{Attempt, PairRecord, SetRecord, SnapshotRef, StateDir};
use crate::walk::{self, WalkReport};

/// Excluded paths kept in the set record for `tend status --excluded`.
const LARGEST_KEPT: usize = 50;
/// Skipped paths kept per attempt.
const PROBLEMS_KEPT: usize = 20;

/// The recorded attempt for one destination.
pub struct PairResult {
    pub destination: String,
    pub attempt: Attempt,
}

/// What one set's backup did.
pub struct SetResult {
    pub walk: WalkReport,
    pub pairs: Vec<PairResult>,
}

/// Walks `set` once and backs it up to each of `destinations` in turn.
///
/// `on_progress` receives restic's status lines per destination.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    set: &BackupSet,
    destinations: &[&Destination],
    on_progress: &mut dyn FnMut(&str, Progress),
) -> anyhow::Result<SetResult> {
    let walk = walk_and_record(set, locations, state)?;
    let exclude_file = state.exclude_file(&set.name);
    let mut pairs = Vec::new();
    // Ctrl-C reaches restic through the terminal. A registered handler keeps tend alive to
    // record the attempt; restic's own exit says whether it was interrupted.
    let caught = Arc::new(AtomicBool::new(false));
    let signal = signal_hook::flag::register(signal_hook::consts::SIGINT, caught)
        .context("cannot install the Ctrl-C handler")?;
    for destination in destinations {
        let lock = state.lock_pair(&set.name, &destination.name)?;
        let started = Timestamp::now();
        let request = BackupRequest {
            machine: &config.machine,
            set: &set.name,
            roots: &set.roots,
            exclude_file: &exclude_file,
        };
        let run = Restic::new(destination, locations)
            .backup(&request, &mut |p| on_progress(&destination.name, p))?;
        let problems_total = run.classified.problems.len();
        let attempt = Attempt {
            started,
            finished: Timestamp::now(),
            outcome: run.classified.outcome,
            exit_code: run.exit_code,
            cause: run.classified.cause,
            problems: run
                .classified
                .problems
                .into_iter()
                .take(PROBLEMS_KEPT)
                .collect(),
            problems_total,
            summary: run.summary,
        };
        record(state, &lock, &set.name, &destination.name, &attempt)?;
        let stop = attempt.outcome == Outcome::Interrupted;
        pairs.push(PairResult {
            destination: destination.name.clone(),
            attempt,
        });
        if stop {
            break;
        }
    }
    signal_hook::low_level::unregister(signal);
    Ok(SetResult { walk, pairs })
}

/// Walks a set under its lock and stores the exclude file and walk record.
fn walk_and_record(
    set: &BackupSet,
    locations: &Locations,
    state: &StateDir,
) -> anyhow::Result<WalkReport> {
    let lock = state.lock_set(&set.name)?;
    let report = walk::walk(set, &locations.state_dir);
    let exclude_file = report.exclude_file();
    let mut largest = report.excluded.clone();
    largest.sort_unstable_by_key(|e| std::cmp::Reverse(e.bytes));
    largest.truncate(LARGEST_KEPT);
    let record = SetRecord {
        walked_at: Timestamp::now(),
        duration_ms: u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
        entries: report.entries,
        repositories: report.repositories,
        excluded_count: report.excluded.len(),
        excluded_bytes: report.excluded_bytes(),
        exclude_file_bytes: exclude_file.len(),
        largest,
        errors: report.errors.clone(),
        unnameable: report.unnameable.clone(),
    };
    state.write_set(&lock, &set.name, &exclude_file, &record)?;
    Ok(report)
}

/// Updates the pair record: the attempt always, snapshots when one was written.
fn record(
    state: &StateDir,
    lock: &crate::state::Lock,
    set: &str,
    destination: &str,
    attempt: &Attempt,
) -> anyhow::Result<()> {
    let mut record = state.read_pair(set, destination)?.unwrap_or(PairRecord {
        set: set.to_owned(),
        destination: destination.to_owned(),
        last_attempt: None,
        last_snapshot: None,
        last_complete: None,
    });
    let snapshot = attempt
        .summary
        .as_ref()
        .and_then(|s| s.snapshot_id.clone())
        .map(|id| SnapshotRef {
            at: attempt.started,
            id,
        });
    if let Some(snapshot) = snapshot {
        if attempt.outcome == Outcome::Complete {
            record.last_complete = Some(snapshot.clone());
        }
        record.last_snapshot = Some(snapshot);
    }
    record.last_attempt = Some(attempt.clone());
    state.write_pair(lock, &record)
}
