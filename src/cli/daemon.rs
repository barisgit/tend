//! `tend daemon` and the internal `tend worker`, `tend clean-worker` and
//! `tend usage-worker`.

use std::fmt::Write as _;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Context as _;
use jiff::Timestamp;

use super::backup::BUSY;
use crate::clean::{self, Busy};
use crate::cli::output::bytes;
use crate::config::Config;
use crate::daemon::{self, Options, WorkerEvent};
use crate::locations::Locations;
use crate::schedule::CleanTrigger;
use crate::state::{LockError, StateDir};
use crate::usage;

pub fn run(
    locations: &Locations,
    state: &StateDir,
    poll: u64,
    stall: u64,
) -> anyhow::Result<ExitCode> {
    let options = Options {
        poll: Duration::from_secs(poll.max(1)),
        stall: Duration::from_secs(stall.max(1)),
    };
    daemon::run(locations, state, &options)
}

pub fn worker(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    name: &str,
) -> anyhow::Result<ExitCode> {
    let destination = config
        .destination(name)
        .with_context(|| format!("no destination named {name}"))?;
    let lock = match state.lock_destination(name) {
        Ok(lock) => lock,
        Err(LockError::Busy(what)) => {
            daemon::log(&format!(
                "{name}: skipped, another tend process is working on {what}"
            ));
            return Ok(ExitCode::from(BUSY));
        }
        Err(LockError::Io(e)) => return Err(e),
    };
    // The daemon stops workers with SIGTERM to their process group: restic gets it too and
    // ends the current task, which is then recorded as interrupted.
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop))?;
    daemon::worker::run(config, locations, state, &lock, destination, &stop)?;
    Ok(ExitCode::SUCCESS)
}

/// One cleanup pass for the daemon: reports progress on stdout for the watchdog and logs a
/// summary. SIGTERM ends it where it stands; the next pass recovers the quarantine.
pub fn clean_worker(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    trigger: CleanTrigger,
) -> anyhow::Result<ExitCode> {
    let mut counter = 0;
    let mut progress = || {
        counter += 1;
        if let Ok(line) = serde_json::to_string(&WorkerEvent::Progress { counter }) {
            println!("{line}");
        }
    };
    let report = match clean::run(
        config,
        locations,
        state,
        None,
        trigger.as_str(),
        &mut progress,
    ) {
        Ok(report) => report,
        Err(e) if e.is::<Busy>() => {
            daemon::log(&format!("cleanup: skipped, {e}"));
            return Ok(ExitCode::from(BUSY));
        }
        Err(e) => return Err(e),
    };
    let actions = || report.recovered.iter().chain(&report.actions);
    let removed = actions()
        .filter(|a| a.result == clean::ActionResult::Removed)
        .count();
    let freed: u64 = actions().map(|a| a.freed).sum();
    let mut line = format!(
        "cleanup ({}): removed {removed}, freed up to {}",
        trigger.as_str(),
        bytes(freed)
    );
    for action in actions().filter(|a| a.result != clean::ActionResult::Removed) {
        let _ = write!(
            line,
            "; {} {}",
            action.result.label(),
            action.path.display()
        );
    }
    for run in &report.ran {
        let _ = write!(
            line,
            "; ran {}: {}, freed about {}",
            run.command,
            run.result.label(),
            super::clean::freed_about(run.freed_about)
        );
    }
    for error in &report.plan.rule_errors {
        let _ = write!(line, "; rule {} failed: {}", error.rule, error.error);
    }
    daemon::log(&line);
    Ok(ExitCode::SUCCESS)
}

/// One disk usage measurement for the daemon, at low priority. Its failure is recorded with
/// its backoff, for `tend usage` to show.
pub fn usage_worker(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
) -> anyhow::Result<ExitCode> {
    // Before any thread starts: on Linux each has its own priority, inherited from its creator.
    // Without `renice` it only runs at normal priority.
    let _ = Command::new("renice")
        .args(["-n", "10", "-p", &std::process::id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop))?;
    match usage::run(config, locations, state, &stop, &mut daemon::progress())? {
        usage::Outcome::Measured => {
            if let Some(sample) = usage::read(state, Timestamp::now()).samples.last() {
                daemon::log(&format!(
                    "disk usage: measured {} in {}s",
                    bytes(sample.bytes),
                    sample.duration_ms / 1000
                ));
            }
        }
        usage::Outcome::Interrupted => daemon::log("disk usage: interrupted"),
        usage::Outcome::Busy(what) => {
            daemon::log(&format!(
                "disk usage: skipped, another tend process is working on {what}"
            ));
            return Ok(ExitCode::from(BUSY));
        }
    }
    Ok(ExitCode::SUCCESS)
}
