//! The worker: one destination's due work in a child process of the daemon (`tend worker`).
//!
//! It takes the destination's lock, decides again what is due (state may have moved since the
//! daemon looked), runs due backups with their forget, then prune, check and the restore
//! drill when due. It reports each task and its progress counter on stdout for the daemon's
//! watchdog and logs outcomes on stderr, which the daemon shares.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use jiff::Timestamp;

use super::{WorkerEvent, log};
use crate::backup::{self, Activity, Control};
use crate::cli::output::{self, bytes};
use crate::config::{Config, Destination};
use crate::drill;
use crate::locations::Locations;
use crate::loss::Comparison;
use crate::restic::{CheckResult, Halt, Outcome, TaskResult};
use crate::schedule::{self, Task};
use crate::state::{Lock, StateDir};
use crate::upkeep;

/// Progress events are sent at most this often; the watchdog needs only whether they move.
const EVENT_INTERVAL: Duration = Duration::from_secs(1);

/// Only supervised archive runs share stdout with the watchdog. A silent restic call
/// remains subject to the same stall deadline as any other worker activity.
pub fn archive_progress() -> impl FnMut() {
    let supervised = std::env::var_os(super::children::ARCHIVE_ENV).as_deref()
        == Some(std::ffi::OsStr::new("1"));
    let mut reporter = Reporter::default();
    move || {
        if supervised {
            reporter.tick();
        }
    }
}

/// Reports a progress counter to the watchdog.
pub fn progress() -> impl FnMut(u64) {
    let mut reporter = Reporter::default();
    move |counter| reporter.counter(counter)
}

/// Runs what is due for `destination`. `stop` is set when the daemon asks the worker to end
/// (SIGTERM): restic received the same signal, so the current task ends as interrupted.
pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    lock: &Lock,
    destination: &Destination,
    stop: &Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let mut reporter = Reporter::default();
    let mut work = Work {
        config,
        locations,
        state,
        lock,
        destination,
    };
    let plan = work.plan()?;
    for set in &plan.backups {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let set = config.set(set).context("set vanished from config")?;
        reporter.task(&Task::Backup(set.name.clone()));
        work.backup(set, stop, &mut reporter)?;
    }
    // Decide upkeep from the records the backups just wrote.
    let plan = work.plan()?;
    if plan.prune && !stop.load(Ordering::Relaxed) {
        reporter.task(&Task::Prune);
        let result = upkeep::prune(locations, state, lock, destination, &mut || reporter.tick())?;
        let verdict = match &result {
            TaskResult::Done { .. } => "done",
            TaskResult::Failed { cause, .. } => cause,
            TaskResult::Interrupted => "interrupted",
        };
        log(&format!("{}: prune {verdict}", destination.name));
    }
    if plan.check && !stop.load(Ordering::Relaxed) {
        reporter.task(&Task::Check);
        let (bucket, result) =
            upkeep::check(locations, state, lock, destination, &mut || reporter.tick())?;
        let verdict = match result {
            CheckResult::Passed => "passed".to_owned(),
            CheckResult::Damaged { cause } => format!("found damage: {cause}"),
            CheckResult::Failed { cause, .. } => format!("failed: {cause}"),
            CheckResult::Interrupted => "interrupted".to_owned(),
        };
        log(&format!(
            "{}: check bucket {bucket}/{} {verdict}",
            destination.name,
            crate::restic::CHECK_BUCKETS
        ));
    }
    if plan.drill && !stop.load(Ordering::Relaxed) {
        reporter.task(&Task::Drill);
        let outcome = upkeep::drill(config, locations, state, lock, destination, &mut || {
            reporter.tick();
        })?;
        log(&format!(
            "{}: drill {}",
            destination.name,
            drill_verdict(&outcome)
        ));
    }
    Ok(())
}

struct Work<'a> {
    config: &'a Config,
    locations: &'a Locations,
    state: &'a StateDir,
    lock: &'a Lock,
    destination: &'a Destination,
}

impl Work<'_> {
    fn plan(&self) -> anyhow::Result<schedule::Plan> {
        let pairs = self
            .config
            .sets
            .iter()
            .filter(|set| set.to.contains(&self.destination.name))
            .map(|set| self.state.pair(&set.name, &self.destination.name))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let upkeep = self.state.upkeep(&self.destination.name)?;
        Ok(schedule::plan(
            self.destination,
            &pairs,
            &upkeep,
            Timestamp::now(),
        ))
    }

    fn backup(
        &mut self,
        set: &crate::config::BackupSet,
        stop: &AtomicBool,
        reporter: &mut Reporter,
    ) -> anyhow::Result<()> {
        let mut forget_started = false;
        let mut compare_started = false;
        let mut on_activity = |activity| match activity {
            Activity::Backup(progress) => reporter.counter(progress.counter()),
            Activity::Upkeep if !forget_started => {
                forget_started = true;
                reporter.task(&Task::Forget(set.name.clone()));
            }
            Activity::Comparing if !compare_started => {
                compare_started = true;
                reporter.task(&Task::Compare(set.name.clone()));
            }
            Activity::Walking | Activity::Comparing | Activity::Upkeep => reporter.tick(),
        };
        let control = Control {
            stop,
            on_activity: &mut on_activity,
        };
        let result = backup::run(
            self.config,
            self.locations,
            self.state,
            self.lock,
            set,
            self.destination,
            control,
        )?;
        let attempt = &result.attempt;
        let mut line = format!(
            "{}: backup {} {}",
            self.destination.name,
            set.name,
            attempt.outcome.as_str()
        );
        if let Some(summary) = &attempt.summary {
            let _ = write!(
                line,
                ", snapshot {}, added {}",
                summary
                    .snapshot_id
                    .as_deref()
                    .map_or("-", |id| &id[..id.len().min(8)]),
                bytes(summary.data_added)
            );
        }
        if let Some(cause) = attempt
            .cause
            .as_deref()
            .filter(|_| attempt.outcome != Outcome::Complete)
        {
            let _ = write!(line, " ({cause})");
        }
        match &result.comparison {
            Some(Comparison::Answered(Some(lost))) => {
                let _ = write!(line, "; {} backed-up path(s) dropped by a rule", lost.total);
            }
            Some(Comparison::Postponed(cause)) => {
                let _ = write!(
                    line,
                    "; comparison with the last backup postponed ({cause})"
                );
            }
            Some(Comparison::Answered(None)) | None => {}
        }
        match &result.forget {
            Some(forget) => {
                let _ = write!(line, "; forget {}", describe(forget));
            }
            None if attempt.outcome == Outcome::Complete => {
                line.push_str("; forget paused (damaged)");
            }
            None => {}
        }
        log(&line);
        Ok(())
    }
}

fn drill_verdict(outcome: &drill::Outcome) -> String {
    match outcome {
        drill::Outcome::Verdict(record) => drill::summary(record),
        drill::Outcome::Halted(Halt::Failed { cause, .. }) => format!("failed: {cause}"),
        drill::Outcome::Halted(Halt::Interrupted) => "interrupted".to_owned(),
    }
}

fn describe(result: &TaskResult) -> String {
    match result {
        TaskResult::Done {
            removed,
            kept_for_roots,
        } => format!(
            "done, {removed} snapshot(s) removed{}",
            output::kept_for_roots(*kept_for_roots)
        ),
        TaskResult::Failed { cause, .. } => format!("failed: {cause}"),
        TaskResult::Interrupted => "interrupted".to_owned(),
    }
}

/// Writes [`WorkerEvent`]s to stdout: each task as it starts, and the progress counter when it
/// moved, at most once per [`EVENT_INTERVAL`].
#[derive(Default)]
struct Reporter {
    counter: u64,
    sent: Option<(u64, Instant)>,
}

impl Reporter {
    fn task(&mut self, task: &Task) {
        Self::send(&WorkerEvent::Task { task: task.clone() });
        self.sent = None;
    }

    /// Activity without a counter of its own (walk, upkeep output lines).
    fn tick(&mut self) {
        self.counter(self.counter + 1);
    }

    fn counter(&mut self, counter: u64) {
        self.counter = counter;
        let due = self
            .sent
            .is_none_or(|(sent, at)| sent != counter && at.elapsed() >= EVENT_INTERVAL);
        if due {
            Self::send(&WorkerEvent::Progress { counter });
            self.sent = Some((counter, Instant::now()));
        }
    }

    fn send(event: &WorkerEvent) {
        if let Ok(line) = serde_json::to_string(event) {
            let mut stdout = std::io::stdout().lock();
            // The daemon reads every line; a closed pipe means it is gone, and the work
            // continues to its recorded end regardless.
            let _ = writeln!(stdout, "{line}");
            let _ = stdout.flush();
        }
    }
}
