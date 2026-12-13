//! `tend check <dest>`: the rotating check, now, in the foreground.

use std::process::ExitCode;

use anyhow::Context as _;
use serde::Serialize;

use super::backup::{self, BUSY};
use super::output::{self, BAD, GOOD, WARN, paint};
use crate::config::Config;
use crate::locations::Locations;
use crate::restic::{CHECK_BUCKETS, CheckResult, Failure};
use crate::schedule;
use crate::state::{CheckCursor, LockError, StateDir};
use crate::upkeep;

#[derive(Serialize)]
struct Data<'a> {
    destination: &'a str,
    /// The data bucket this check read, 1..=20; absent when busy.
    #[serde(skip_serializing_if = "Option::is_none")]
    bucket: Option<u32>,
    /// `passed`, `damaged`, `failed` (could not run), `interrupted`, or `busy` when another
    /// tend process holds the destination.
    result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<&'a str>,
    /// What the next check reads; absent when busy and the record cannot be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<CheckCursor>,
    /// The repair commands, for `damaged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    repair: Option<String>,
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    name: &str,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let destination = config
        .destination(name)
        .with_context(|| format!("no destination named {name}"))?;
    let lock = match state.lock_destination(name) {
        Ok(lock) => lock,
        Err(error @ LockError::Busy(_)) => {
            eprintln!("{name}: {error}; try again when it is done");
            if json {
                let cause = error.to_string();
                let data = Data {
                    destination: name,
                    bucket: None,
                    result: "busy",
                    failure: None,
                    cause: Some(&cause),
                    next: state.upkeep(name).ok().map(|u| u.cursor),
                    repair: None,
                };
                output::print_json("check", false, &[backup::busy(&cause)], &data);
            }
            return Ok(ExitCode::from(BUSY));
        }
        Err(LockError::Io(e)) => return Err(e),
    };
    let (bucket, result) = upkeep::check(locations, state, &lock, destination, &mut || {})?;
    let cursor = state.upkeep(name)?.cursor;
    let mut data = Data {
        destination: name,
        bucket: Some(bucket),
        result: "passed",
        failure: None,
        cause: None,
        next: Some(cursor),
        repair: None,
    };
    let code = match &result {
        CheckResult::Passed => ExitCode::SUCCESS,
        CheckResult::Damaged { cause } => {
            data.result = "damaged";
            data.cause = Some(cause);
            data.repair = Some(schedule::repair_steps(destination));
            ExitCode::FAILURE
        }
        CheckResult::Failed { failure, cause } => {
            data.result = "failed";
            data.failure = Some(*failure);
            data.cause = Some(cause);
            ExitCode::FAILURE
        }
        CheckResult::Interrupted => {
            data.result = "interrupted";
            ExitCode::from(130)
        }
    };
    if json {
        output::print_json("check", result == CheckResult::Passed, &[], &data);
    } else {
        print(&data, &result, bucket, cursor);
    }
    Ok(code)
}

fn print(data: &Data, result: &CheckResult, bucket: u32, next: CheckCursor) {
    let name = data.destination;
    match result {
        CheckResult::Passed => println!(
            "{name}: check {} (structure and bucket {}/{CHECK_BUCKETS}); next: bucket {}/{CHECK_BUCKETS}, cycle {}",
            paint(GOOD, "passed"),
            bucket,
            next.bucket,
            next.cycle
        ),
        CheckResult::Damaged { cause } => {
            println!("{name}: {}: {cause}", paint(BAD, "damaged"));
            println!("  forget and prune are paused");
            println!("  {}", data.repair.as_deref().unwrap_or_default());
        }
        CheckResult::Failed { cause, .. } => {
            println!("{name}: check {}: {cause}", paint(BAD, "could not run"));
        }
        CheckResult::Interrupted => println!("{name}: check {}", paint(WARN, "interrupted")),
    }
}
