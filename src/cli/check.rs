//! `tend check <dest>`: the rotating check, now, in the foreground.

use std::process::ExitCode;

use anyhow::Context as _;

use crate::config::Config;
use crate::locations::Locations;
use crate::restic::{CHECK_BUCKETS, CheckResult};
use crate::state::StateDir;
use crate::upkeep;

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    name: &str,
) -> anyhow::Result<ExitCode> {
    let destination = config
        .destination(name)
        .with_context(|| format!("no destination named {name}"))?;
    let lock = state.lock_destination(name)?;
    let (bucket, result) = upkeep::check(locations, state, &lock, destination, &mut || {})?;
    let cursor = state.upkeep(name)?.cursor;
    let next = format!(
        "next: bucket {}/{CHECK_BUCKETS}, cycle {}",
        cursor.bucket, cursor.cycle
    );
    Ok(match result {
        CheckResult::Passed => {
            println!(
                "{name}: check passed (structure and bucket {bucket}/{CHECK_BUCKETS}); {next}"
            );
            ExitCode::SUCCESS
        }
        CheckResult::Damaged { cause } => {
            println!("{name}: damaged: {cause}");
            println!(
                "  forget and prune are paused. Repair: restic -r {} repair index, then: \
                 tend backup --dest {name}, then: tend check {name}",
                destination.repo
            );
            ExitCode::FAILURE
        }
        CheckResult::Failed { cause, .. } => {
            println!("{name}: check could not run: {cause}");
            ExitCode::FAILURE
        }
        CheckResult::Interrupted => {
            println!("{name}: check interrupted");
            ExitCode::from(130)
        }
    })
}
