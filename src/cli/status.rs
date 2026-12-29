//! `tend status`: per (set, destination) and per destination: state, ages, next due and what
//! needs the user, plus whether the daemon runs. Ages are computed at read time, so a stopped
//! daemon still shows growing ages.

use std::fmt::Write as _;
use std::process::ExitCode;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::output::{self, BAD, GOOD, HEADING, Table, WARN, paint};
use crate::config::Config;
use crate::locations::Locations;
use crate::remove;
use crate::restic::{CHECK_BUCKETS, Outcome};
use crate::schedule::{self, Alert, DestinationRecords, Hold};
use crate::state::{
    CleanRecord, CommandRecord, DaemonRecord, DrillVerdict, PairRecord, SetRecord, StateDir,
    TaskRecord, UpkeepRecord,
};
use crate::usage;

/// Largest excluded paths listed per set by `--excluded`, and folders by `--included`.
const LIST_SHOWN: usize = 15;

/// The per-set lists text output adds; `--json` always carries both.
#[derive(Clone, Copy)]
pub struct Lists {
    pub excluded: bool,
    pub included: bool,
}

#[derive(Serialize)]
struct Status {
    daemon: DaemonStatus,
    pairs: Vec<PairStatus>,
    destinations: Vec<DestinationStatus>,
    sets: Vec<SetStatus>,
    /// The last real cleanup pass.
    cleanup: Option<CleanRecord>,
    /// What `tend remove` holds, still taking its space; `None` when that cannot be read.
    removed: Option<Removed>,
    /// Conditions that need the user, as the daemon alerts them.
    needs_you: Vec<Alert>,
}

#[derive(Serialize)]
struct Removed {
    items: usize,
    bytes: u64,
}

#[derive(Serialize)]
struct DaemonStatus {
    running: bool,
    record: Option<DaemonRecord>,
}

#[derive(Serialize)]
struct PairStatus {
    #[serde(flatten)]
    record: PairRecord,
    /// `None`: due now.
    next_backup: Option<Timestamp>,
    overdue: bool,
}

#[derive(Serialize)]
struct DestinationStatus {
    name: String,
    every_seconds: i64,
    #[serde(flatten)]
    upkeep: UpkeepRecord,
    /// `None`: due now, unless held.
    next_prune: Option<Timestamp>,
    next_check: Option<Timestamp>,
    next_drill: Option<Timestamp>,
    /// What keeps the task from running whatever `next_*` says; `None` when nothing does.
    /// The drill is held as the check is.
    prune_hold: Option<Hold>,
    check_hold: Option<Hold>,
}

#[derive(Serialize)]
struct SetStatus {
    name: String,
    walk: Option<SetRecord>,
}

pub fn run(
    config: &Config,
    locations: &Locations,
    state: &StateDir,
    lists: Lists,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let now = Timestamp::now();
    let records = DestinationRecords::load(config, state)?;
    let cleanup = state.read_clean()?;
    let cause = (!config.usage_roots.is_empty())
        .then(|| {
            let samples = usage::read(state, now).samples;
            usage::cause(&samples, &config.usage_roots, locations)
        })
        .flatten();
    let mut status = Status {
        daemon: DaemonStatus {
            running: state.daemon_running(),
            record: state.read_daemon()?,
        },
        pairs: Vec::new(),
        destinations: Vec::new(),
        sets: Vec::new(),
        cleanup: cleanup.clone(),
        removed: removed(locations),
        needs_you: [
            schedule::alerts(&records, now),
            schedule::cleanup_alerts(cleanup.as_ref(), cause.as_deref()),
            state
                .archive_error(config.archiving_enabled())?
                .as_deref()
                .map(Alert::archive_error)
                .into_iter()
                .collect(),
        ]
        .concat(),
    };
    for set in &config.sets {
        status.sets.push(SetStatus {
            name: set.name.clone(),
            walk: state.read_set(&set.name)?,
        });
    }
    for r in records {
        let every = r.destination.every;
        let held = schedule::holds(&r.pairs, &r.upkeep);
        status.destinations.push(DestinationStatus {
            name: r.destination.name.clone(),
            every_seconds: every.as_secs(),
            next_prune: schedule::prune_next(&r.upkeep),
            next_check: schedule::check_next(&r.upkeep),
            next_drill: schedule::drill_next(&r.upkeep),
            prune_hold: held.prune,
            check_hold: held.check,
            upkeep: r.upkeep,
        });
        for pair in r.pairs {
            status.pairs.push(PairStatus {
                next_backup: schedule::backup_next(&pair, every),
                overdue: schedule::overdue(&pair, every, now).is_some(),
                record: pair,
            });
        }
    }
    if json {
        output::print_json("status", true, &[], &status);
    } else {
        print_daemon(&status.daemon, now);
        print_pairs(&status, now);
        print_destinations(&status, now);
        print_cleanup(status.cleanup.as_ref(), now);
        print_removed(status.removed.as_ref());
        if !status.needs_you.is_empty() {
            println!("\n{}", paint(HEADING, "needs you:"));
            for alert in &status.needs_you {
                println!("  {}: {}", paint(BAD, alert.kind.as_str()), alert.message);
            }
        }
        if lists.excluded {
            print_excluded(&status, locations);
        }
        if lists.included {
            print_included(&status, locations);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn removed(locations: &Locations) -> Option<Removed> {
    let items = remove::Hold::new(locations.removed_dir()).items().ok()?;
    Some(Removed {
        bytes: items.iter().filter_map(|item| item.bytes_left).sum(),
        items: items.len(),
    })
}

fn print_removed(removed: Option<&Removed>) {
    match removed {
        None => println!("removed by hand: {}", paint(BAD, "cannot be read")),
        Some(held) if held.items > 0 => println!(
            "removed by hand: {} item(s) held, still taking {}; see tend removed",
            held.items,
            output::bytes(held.bytes)
        ),
        Some(_) => {}
    }
}

fn print_daemon(daemon: &DaemonStatus, now: Timestamp) {
    let last = daemon
        .record
        .as_ref()
        .and_then(|r| r.last_pass)
        .map_or_else(|| "never".to_owned(), |at| output::age(at, now));
    if daemon.running {
        let pid = daemon.record.as_ref().map_or(0, |r| r.pid);
        println!(
            "daemon: {} (pid {pid}), last pass {last}",
            paint(GOOD, "running")
        );
    } else {
        println!("daemon: {}, last pass {last}", paint(WARN, "not running"));
    }
    if let Some(blocked) = daemon.record.as_ref().and_then(|r| r.blocked.as_deref()) {
        println!(
            "  {}: {}",
            paint(BAD, "blocked"),
            blocked.lines().next().unwrap_or_default()
        );
    }
}

fn print_pairs(status: &Status, now: Timestamp) {
    let mut table = Table::new(
        vec![
            "SET",
            "DEST",
            "STATE",
            "LAST COMPLETE",
            "NEXT BACKUP",
            "FORGET",
            "SNAPSHOT",
            "EXCLUDED",
        ],
        vec![],
    );
    for pair in &status.pairs {
        let record = &pair.record;
        let walk = status
            .sets
            .iter()
            .find(|s| s.name == record.set)
            .and_then(|s| s.walk.as_ref());
        let mut state = pair_state(record);
        if pair.overdue {
            state.push_str(&paint(WARN, ", overdue"));
        }
        table.row(vec![
            record.set.clone(),
            record.destination.clone(),
            state,
            record
                .last_complete
                .as_ref()
                .map_or_else(|| "never".to_owned(), |c| output::age(c.at, now)),
            until(pair.next_backup, now),
            task_age(&record.forget, now) + &output::kept_for_roots(record.kept_for_roots),
            record
                .last_snapshot
                .as_ref()
                .map_or_else(|| "-".to_owned(), |s| s.id.chars().take(8).collect()),
            walk.map_or_else(
                || "not walked yet".to_owned(),
                |w| {
                    format!(
                        "{} paths, {}",
                        w.excluded_count,
                        output::bytes(w.excluded_bytes)
                    )
                },
            ),
        ]);
    }
    print!("{}", table.render());
    for pair in &status.pairs {
        let record = &pair.record;
        if let Some(attempt) = record
            .last_attempt
            .as_ref()
            .filter(|a| a.outcome != Outcome::Complete)
            && let Some(cause) = &attempt.cause
        {
            println!("  {} -> {}: {cause}", record.set, record.destination);
        }
    }
}

fn print_destinations(status: &Status, now: Timestamp) {
    let mut table = Table::new(
        vec![
            "DEST",
            "EVERY",
            "STATE",
            "PRUNE",
            "NEXT PRUNE",
            "CHECK",
            "NEXT CHECK",
            "DRILL",
        ],
        vec![],
    );
    for dest in &status.destinations {
        let upkeep = &dest.upkeep;
        let check = format!(
            "{}, bucket {}/{CHECK_BUCKETS} cycle {}",
            task_age(&upkeep.check, now),
            upkeep.cursor.bucket,
            upkeep.cursor.cycle
        );
        table.row(vec![
            dest.name.clone(),
            interval(SignedDuration::from_secs(dest.every_seconds)),
            if upkeep.damaged.is_some() {
                paint(BAD, "damaged")
            } else {
                paint(GOOD, "ok")
            },
            task_age(&upkeep.prune, now),
            next(dest.next_prune, dest.prune_hold, now),
            check,
            next(dest.next_check, dest.check_hold, now),
            drill_state(upkeep, now),
        ]);
    }
    println!();
    print!("{}", table.render());
}

fn print_cleanup(record: Option<&CleanRecord>, now: Timestamp) {
    let Some(record) = record else {
        println!("\ncleanup: never run");
        return;
    };
    println!(
        "\ncleanup: last {} ({}), removed {}, freed up to {}, {} suggested, {} refused by G1",
        output::age(record.finished, now),
        record.trigger,
        record.removed,
        output::bytes(record.freed_bytes),
        output::bytes(record.suggested_bytes),
        record.refused,
    );
    if record.commands_ran > 0 {
        println!(
            "  ran {} command(s), free space changed by about {}",
            record.commands_ran,
            super::clean::freed_about(record.commands_freed_about)
        );
    }
    for (name, command) in &record.commands {
        print_command(name, command, now);
    }
    for (rule, failure) in &record.rule_failures {
        println!(
            "  rule {rule} {} ({} pass(es) in a row): {}",
            paint(BAD, "failed"),
            failure.passes,
            failure.error.lines().next().unwrap_or_default()
        );
    }
    if !record.quarantine.is_empty() {
        println!(
            "  {} item(s) left in the quarantine; the next pass retries them",
            record.quarantine.len()
        );
    }
}

/// The last drill's verdict and age, `failed <age>` when the last attempt could not run, or
/// `never`.
fn drill_state(upkeep: &UpkeepRecord, now: Timestamp) -> String {
    let Some(last) = &upkeep.last_drill else {
        return task_age(&upkeep.drill, now);
    };
    if upkeep.drill.error.is_some() {
        return task_age(&upkeep.drill, now);
    }
    let verified: usize = last.sets.iter().map(|s| s.verified).sum();
    let sampled: usize = last.sets.iter().map(|s| s.sampled).sum();
    let age = output::age(last.at, now);
    match last.verdict {
        DrillVerdict::Passed => format!("{} {age}, {verified}/{sampled}", paint(GOOD, "passed")),
        DrillVerdict::Inconclusive => format!("{} {age}", paint(WARN, "inconclusive")),
        DrillVerdict::Damaged => format!("{} {age}", paint(BAD, "damaged")),
    }
}

/// `ok`, `incomplete`, `interrupted`, `failed: <kind> (n)` or `never run`, painted.
fn pair_state(record: &PairRecord) -> String {
    let Some(attempt) = &record.last_attempt else {
        return paint(WARN, "never run");
    };
    match attempt.outcome {
        Outcome::Complete => paint(GOOD, "ok"),
        Outcome::Failed => {
            let kind = attempt.failure.map_or("error", |f| f.as_str());
            if record.retry.failures > 0 {
                paint(BAD, format!("failed: {kind} ({}x)", record.retry.failures))
            } else {
                paint(WARN, format!("waiting: {kind}"))
            }
        }
        outcome => paint(WARN, outcome.as_str()),
    }
}

/// `3m ago`, `never`, or `failed 3m ago` when the last attempt failed.
fn task_age(task: &TaskRecord, now: Timestamp) -> String {
    match (&task.error, task.last_attempt, task.last_complete) {
        (Some(_), Some(at), _) => format!("failed {}", output::age(at, now)),
        (_, _, Some(at)) => output::age(at, now),
        _ => "never".to_owned(),
    }
}

/// The hold's reason, or when the task is next due.
fn next(at: Option<Timestamp>, hold: Option<Hold>, now: Timestamp) -> String {
    hold.map_or_else(|| until(at, now), |h| h.describe().to_owned())
}

fn print_command(name: &str, command: &CommandRecord, now: Timestamp) {
    let mut line = format!("  command {name} ({}): ", command.mode.as_str());
    match command.last_run {
        None => line.push_str("never ran"),
        Some(run) => {
            let _ = write!(line, "last ran {}", output::age(run.finished, now));
            if run.low_disk {
                line.push_str(" under low disk");
            }
        }
    }
    if let Some(error) = command.error.as_ref().filter(|_| command.failures > 0) {
        let _ = write!(
            line,
            ", {} {} in a row: {}",
            paint(BAD, "failed"),
            command.failures,
            error.lines().next().unwrap_or_default()
        );
    }
    if let Some(at) = command.not_before.filter(|at| *at > now) {
        let _ = write!(line, ", held back {}", until(Some(at), now));
    }
    if let Some(error) = &command.due_error {
        let _ = write!(
            line,
            ", {} {}",
            paint(BAD, "due failed:"),
            output::headline(error)
        );
    }
    println!("{line}");
}

/// `in 3h`, or `now` when it is due.
pub(super) fn until(next: Option<Timestamp>, now: Timestamp) -> String {
    match next {
        Some(at) if at > now => format!("in {}", short(at.duration_since(now))),
        _ => "now".to_owned(),
    }
}

fn interval(every: SignedDuration) -> String {
    short(every)
}

fn short(d: SignedDuration) -> String {
    let secs = d.as_secs();
    match secs {
        ..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn print_excluded(status: &Status, locations: &Locations) {
    for set in &status.sets {
        let Some(walk) = &set.walk else { continue };
        println!(
            "\n{}: largest of {} excluded paths ({}), walked {}",
            paint(HEADING, &set.name),
            walk.excluded_count,
            output::bytes(walk.excluded_bytes),
            output::age(walk.walked_at, Timestamp::now())
        );
        let mut table = Table::new(vec!["SIZE", "PATH", "DECIDED BY"], vec![0]);
        for excluded in walk.largest.iter().take(LIST_SHOWN) {
            let mut path = locations.display(&excluded.path);
            if excluded.is_dir {
                path.push('/');
            }
            table.row(vec![
                output::bytes(excluded.bytes),
                path,
                excluded.reason.describe(&locations.home),
            ]);
        }
        print!("{}", table.render());
        for error in &walk.errors {
            println!("  {}: {error}", paint(WARN, "warning"));
        }
        if !walk.unnameable.is_empty() {
            println!(
                "  {} path(s) cannot be excluded by name and are backed up",
                walk.unnameable.len()
            );
        }
    }
}

fn print_included(status: &Status, locations: &Locations) {
    for set in &status.sets {
        let Some(walk) = &set.walk else { continue };
        let Some(total) = walk.included_bytes else {
            println!(
                "\n{}: not measured yet; the next backup measures it",
                paint(HEADING, &set.name)
            );
            continue;
        };
        if total == 0 {
            println!("\n{}: nothing backed up", paint(HEADING, &set.name));
            continue;
        }
        println!(
            "\n{}: {} backed up, walked {}; largest folders, each without its listed subfolders",
            paint(HEADING, &set.name),
            output::bytes(total),
            output::age(walk.walked_at, Timestamp::now())
        );
        let mut table = Table::new(vec!["SIZE", "SHARE", "PATH"], vec![0, 1]);
        for folder in walk.largest_included.iter().take(LIST_SHOWN) {
            let share = folder.bytes * 100 / total;
            table.row(vec![
                output::bytes(folder.bytes),
                format!("{share}%"),
                locations.display(&folder.path) + "/",
            ]);
        }
        print!("{}", table.render());
    }
}
