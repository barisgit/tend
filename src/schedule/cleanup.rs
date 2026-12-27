//! When the daemon cleans, and which cleanup conditions need the user.
//!
//! Cleanup runs hourly, and early when free space falls below the low-disk level and the
//! last pass ran without low disk (at most every [`LOW_DISK_GAP`]). It never waits on backups or the network; the power gate
//! holds it except under low disk (the daemon applies that).

use jiff::{SignedDuration, Timestamp};

use super::alerts::{Alert, AlertKind};
use crate::cli::output::{bytes, headline};
use crate::config::Mode;
use crate::disk;
use crate::state::{CleanRecord, CommandRecord};

/// Time between cleanup passes.
const CLEAN_EVERY: SignedDuration = SignedDuration::from_hours(1);
/// Least time between passes when low disk starts one early: free space hovering at the
/// level must not restart full scans every minute.
const LOW_DISK_GAP: SignedDuration = SignedDuration::from_mins(10);
/// Passes in a row a delete-mode rule fails before it alerts.
const RULE_FAILURES_TO_ALERT: u32 = 2;
/// Runs in a row a delete-mode command fails or times out, or passes in a row its `due` fails,
/// before it alerts.
const COMMAND_FAILURES_TO_ALERT: u32 = 2;

/// Why the daemon starts a cleanup pass; recorded in the cleanup record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CleanTrigger {
    Hourly,
    LowDisk,
}

impl CleanTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::LowDisk => "low-disk",
        }
    }
}

/// Whether a cleanup pass is due at `now`. `last` is the last recorded pass; `spawned` the
/// daemon's last start of a cleanup worker, so a worker that dies before recording is not
/// restarted every pass.
pub fn cleanup_due(
    last: Option<&CleanRecord>,
    spawned: Option<Timestamp>,
    low_disk: bool,
    now: Timestamp,
) -> Option<CleanTrigger> {
    let trigger = if low_disk {
        CleanTrigger::LowDisk
    } else {
        CleanTrigger::Hourly
    };
    let attempted = last.map(|r| r.started).max(spawned);
    let Some(attempted) = attempted else {
        return Some(trigger);
    };
    if attempted + CLEAN_EVERY <= now {
        return Some(trigger);
    }
    // Low disk arrived since the last recorded pass.
    let recorded_without = last.is_none_or(|r| !r.low_disk);
    (low_disk && recorded_without && attempted + LOW_DISK_GAP <= now)
        .then_some(CleanTrigger::LowDisk)
}

/// The cleanup conditions that need the user: a delete-mode rule that keeps failing (its
/// findings are skipped, so its clutter grows), a delete-mode command whose runs keep failing
/// (until one succeeds) or whose `due` keeps failing (until it evaluates), and free space still
/// low after a pass. `cause` is what `usage::cause` says about that.
pub fn cleanup_alerts(last: Option<&CleanRecord>, cause: Option<&str>) -> Vec<Alert> {
    let Some(record) = last else {
        return Vec::new();
    };
    let mut alerts: Vec<Alert> = record
        .rule_failures
        .iter()
        .filter(|(_, f)| f.mode == Mode::Delete && f.passes >= RULE_FAILURES_TO_ALERT)
        .map(|(rule, failure)| {
            Alert::new(
                AlertKind::RuleError,
                rule,
                format!(
                    "Cleanup rule {rule} failed {} passes in a row, so tend deletes nothing \
                     for it: {}. Run: tend clean --dry-run --rule {rule}",
                    failure.passes,
                    failure.error.lines().next().unwrap_or_default()
                ),
            )
        })
        .collect();
    alerts.extend(
        record
            .commands
            .iter()
            .filter(|(_, c)| c.mode == Mode::Delete)
            .filter_map(|(name, command)| command_alert(name, command)),
    );
    if record.low_disk && disk::is_low(record.free_after) {
        let free = bytes(record.free_after.unwrap_or_default());
        let message = cause.map_or_else(
            || {
                format!(
                    "Free space is {free} after cleanup freed up to {}; {} more is only \
                     suggested. Run: tend clean --dry-run",
                    bytes(record.freed_bytes),
                    bytes(record.suggested_bytes)
                )
            },
            |cause| format!("Free space is {free}. {cause}. Run: tend usage"),
        );
        alerts.push(Alert::new(AlertKind::LowDisk, "home", message));
    }
    alerts
}

/// A delete-mode command's `command-error`: its runs or its `due` failed twice in a row.
fn command_alert(name: &str, command: &CommandRecord) -> Option<Alert> {
    let first_line = |e: Option<&str>| headline(e.unwrap_or_default()).to_owned();
    let message = if command.due_failures >= COMMAND_FAILURES_TO_ALERT {
        format!(
            "Cleanup command {name}'s due failed {} passes in a row, so it never runs: {}. \
             Run: tend clean --dry-run",
            command.due_failures,
            first_line(command.due_error.as_deref())
        )
    } else if command.failures >= COMMAND_FAILURES_TO_ALERT {
        format!(
            "Cleanup command {name} failed {} runs in a row: {}. Run: tend status",
            command.failures,
            first_line(command.error.as_deref())
        )
    } else {
        return None;
    };
    Some(Alert::new(AlertKind::CommandError, name, message))
}
