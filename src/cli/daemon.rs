//! `tend daemon` and the internal `tend worker`.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Context as _;

use crate::config::Config;
use crate::daemon::{self, Options};
use crate::locations::Locations;
use crate::state::{LockError, StateDir};

/// Exit code of a worker whose destination another tend process holds (`EX_TEMPFAIL`).
const BUSY: u8 = 75;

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
