//! `tend check <dest>`: the rotating check and the restore drill after it, now, in the
//! foreground.

use std::process::ExitCode;

use anyhow::Context as _;
use serde::Serialize;

use super::backup::{self, BUSY};
use super::output::{self, BAD, GOOD, WARN, paint};
use crate::config::Config;
use crate::drill;
use crate::locations::Locations;
use crate::restic::{CHECK_BUCKETS, CheckResult, Failure, Halt};
use crate::schedule;
use crate::state::{CheckCursor, Damaged, DrillVerdict, LockError, SetDrill, StateDir, Verifier};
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
    /// The destination's damage after this run: a passing check leaves what a drill found.
    #[serde(skip_serializing_if = "Option::is_none")]
    damaged: Option<Damaged>,
    /// The repair commands, while damaged.
    #[serde(skip_serializing_if = "Option::is_none")]
    repair: Option<String>,
    /// The restore drill run after the check; absent when busy or the check was interrupted.
    #[serde(skip_serializing_if = "Option::is_none")]
    drill: Option<DrillData>,
}

#[derive(Serialize)]
struct DrillData {
    /// `passed`, `inconclusive` (nothing unchanged to compare), `damaged`, `failed` (could not
    /// run) or `interrupted`.
    result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    sets: Vec<SetDrill>,
}

impl DrillData {
    fn new(outcome: drill::Outcome) -> Self {
        match outcome {
            drill::Outcome::Verdict(record) => Self {
                result: match record.verdict {
                    DrillVerdict::Passed => "passed",
                    DrillVerdict::Inconclusive => "inconclusive",
                    DrillVerdict::Damaged => "damaged",
                },
                failure: None,
                cause: Some(drill::summary(&record)),
                sets: record.sets,
            },
            drill::Outcome::Halted(Halt::Failed { failure, cause }) => Self {
                result: "failed",
                failure: Some(failure),
                cause: Some(cause),
                sets: Vec::new(),
            },
            drill::Outcome::Halted(Halt::Interrupted) => Self {
                result: "interrupted",
                failure: None,
                cause: None,
                sets: Vec::new(),
            },
        }
    }

    fn ok(&self) -> bool {
        matches!(self.result, "passed" | "inconclusive")
    }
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
                    damaged: None,
                    repair: None,
                    drill: None,
                };
                output::print_json("check", false, &[backup::busy(&cause)], &data);
            }
            return Ok(ExitCode::from(BUSY));
        }
        Err(LockError::Io(e)) => return Err(e),
    };
    let (bucket, result) = upkeep::check(locations, state, &lock, destination, &mut || {})?;
    let drill = if result == CheckResult::Interrupted {
        None
    } else {
        let outcome = upkeep::drill(config, locations, state, &lock, destination, &mut || {})?;
        Some(DrillData::new(outcome))
    };
    let upkeep = state.upkeep(name)?;
    let cursor = upkeep.cursor;
    let mut data = Data {
        destination: name,
        bucket: Some(bucket),
        result: "passed",
        failure: None,
        cause: None,
        next: Some(cursor),
        repair: upkeep
            .damaged
            .as_ref()
            .map(|_| schedule::repair_steps(destination)),
        damaged: upkeep.damaged,
        drill,
    };
    match &result {
        CheckResult::Passed => {}
        CheckResult::Damaged { cause } => {
            data.result = "damaged";
            data.cause = Some(cause);
        }
        CheckResult::Failed { failure, cause } => {
            data.result = "failed";
            data.failure = Some(*failure);
            data.cause = Some(cause);
        }
        CheckResult::Interrupted => data.result = "interrupted",
    }
    let drill_result = data.drill.as_ref().map(|d| d.result);
    let ok = result == CheckResult::Passed
        && data.drill.as_ref().is_some_and(DrillData::ok)
        && data.damaged.is_none();
    let code = if ok {
        ExitCode::SUCCESS
    } else if data.result == "interrupted" || drill_result == Some("interrupted") {
        ExitCode::from(130)
    } else {
        ExitCode::FAILURE
    };
    if json {
        output::print_json("check", ok, &[], &data);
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
            println!("{name}: check {}: {cause}", paint(BAD, "damaged"));
        }
        CheckResult::Failed { cause, .. } => {
            println!("{name}: check {}: {cause}", paint(BAD, "could not run"));
        }
        CheckResult::Interrupted => println!("{name}: check {}", paint(WARN, "interrupted")),
    }
    if let Some(drill) = &data.drill {
        let cause = drill.cause.as_deref().unwrap_or_default();
        match drill.result {
            "passed" => println!("{name}: drill {cause}"),
            "inconclusive" => println!("{name}: drill {}", paint(WARN, cause)),
            "damaged" => println!("{name}: drill {}", paint(BAD, cause)),
            "failed" => println!("{name}: drill {}: {cause}", paint(BAD, "could not run")),
            _ => println!("{name}: drill {}", paint(WARN, "interrupted")),
        }
    }
    if let (Some(damaged), Some(repair)) = (&data.damaged, &data.repair) {
        let by: Vec<&str> = damaged
            .found_by
            .iter()
            .map(|v| match v {
                Verifier::Check => "check",
                Verifier::Drill => "drill",
            })
            .collect();
        let until = match by.as_slice() {
            [one] => format!("the {one} passes"),
            _ => "the check and the drill pass".to_owned(),
        };
        println!(
            "{name}: {} until {until}; forget and prune are paused",
            paint(BAD, "damaged"),
        );
        println!("  {repair}");
    }
}
