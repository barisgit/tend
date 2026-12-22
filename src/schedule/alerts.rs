//! Needs-you alerts: which conditions the user must act on, and when to repeat them.
//!
//! Alerts exist to make the user act, so each message names the cause and the next command.
//! Network and lock failures never alert on their own; they surface as overdue.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::due;
use crate::config::{Config, Destination};
use crate::restic::Outcome;
use crate::state::{PairRecord, Shrunk, StateDir, TaskRecord, UpkeepRecord};

/// An alert is delivered again after this long while its condition lasts.
pub const REPEAT: SignedDuration = SignedDuration::from_hours(24);
/// Consecutive real failures of one task before it alerts.
const FAILURES_TO_ALERT: u32 = 2;
/// How long a rule change that dropped backed-up paths stays an alert.
pub const CHANGE_SHOWN: SignedDuration = SignedDuration::from_hours(7 * 24);

/// The closed set of alert classes. `as_str` is a stable contract (status `--json`, keys).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlertKind {
    /// A check or restore drill found repository damage.
    Damaged,
    /// A task failed repeatedly for a reason other than network or locks.
    Failing,
    /// No complete backup for two intervals.
    Overdue,
    /// A rule change took backed-up paths out of the backup.
    SelectionShrunk,
    /// config.star does not evaluate: nothing is scheduled.
    ConfigInvalid,
    /// A delete-mode cleanup rule failed in passes in a row.
    RuleError,
    /// A delete-mode command failed or timed out in runs in a row.
    CommandError,
    /// A repository could not be archived safely.
    ArchiveError,
    /// Free space stayed below the low-disk level after a cleanup pass.
    LowDisk,
}

impl AlertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Damaged => "damaged",
            Self::Failing => "failing",
            Self::Overdue => "overdue",
            Self::SelectionShrunk => "selection-shrunk",
            Self::ConfigInvalid => "config-invalid",
            Self::RuleError => "rule-error",
            Self::CommandError => "command-error",
            Self::ArchiveError => "archive-error",
            Self::LowDisk => "low-disk",
        }
    }

    /// Whether it is delivered again while it lasts. A rule change is an event the user may
    /// have meant: told once, then only shown.
    fn repeats(self) -> bool {
        self != Self::SelectionShrunk
    }
}

/// One condition that needs the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Alert {
    /// Identity for rate limiting: kind plus scope.
    pub key: String,
    pub kind: AlertKind,
    pub message: String,
}

impl Alert {
    pub(super) fn new(kind: AlertKind, scope: &str, message: String) -> Self {
        Self {
            key: format!("{}:{scope}", kind.as_str()),
            kind,
            message,
        }
    }

    pub fn archive_error(message: &str) -> Self {
        Self::new(
            AlertKind::ArchiveError,
            "repositories",
            format!(
                "Archive failed: {message}. Inspect the log and preview with tend archive --dry-run. The next successful apply clears this alert."
            ),
        )
    }

    pub fn config_invalid(detail: &str) -> Self {
        Self::new(
            AlertKind::ConfigInvalid,
            "config",
            format!(
                "config.star has errors, so no backups are scheduled ({detail}). Run: tend check-config"
            ),
        )
    }
}

/// One destination's records: its upkeep and one pair per set that backs up there.
pub struct DestinationRecords<'a> {
    pub destination: &'a Destination,
    pub upkeep: UpkeepRecord,
    pub pairs: Vec<PairRecord>,
}

impl<'a> DestinationRecords<'a> {
    /// Reads every destination's records.
    pub fn load(config: &'a Config, state: &StateDir) -> anyhow::Result<Vec<Self>> {
        config
            .destinations
            .iter()
            .map(|destination| {
                let pairs = config
                    .sets
                    .iter()
                    .filter(|set| set.to.contains(&destination.name))
                    .map(|set| state.pair(&set.name, &destination.name))
                    .collect::<anyhow::Result<_>>()?;
                Ok(Self {
                    destination,
                    upkeep: state.upkeep(&destination.name)?,
                    pairs,
                })
            })
            .collect()
    }
}

/// restic's repair sequence for a damaged destination, after its troubleshooting guide:
/// corrupted packs (which `check --read-data` names) need `repair packs` in place of
/// `repair index`; the backup stores lost data again from the source; snapshots whose
/// trees were lost need `repair snapshots`.
pub fn repair_steps(destination: &Destination) -> String {
    let (name, repo) = (&destination.name, &destination.repo);
    format!(
        "Repair: restic -r {repo} repair index, or, if restic -r {repo} check --read-data \
         names damaged packs, restic -r {repo} repair packs <ids> instead; \
         tend backup --dest {name}; tend check {name}. \
         If the check still fails: restic -r {repo} repair snapshots --forget; tend check {name}"
    )
}

/// Every alert the records raise at `now`.
pub fn alerts(destinations: &[DestinationRecords], now: Timestamp) -> Vec<Alert> {
    let mut alerts = Vec::new();
    for records in destinations {
        let dest = &records.destination.name;
        if let Some(damaged) = &records.upkeep.damaged {
            alerts.push(Alert::new(
                AlertKind::Damaged,
                dest,
                format!(
                    "{dest}: repository damaged ({}). Forget and prune are paused. {}",
                    damaged.cause,
                    repair_steps(records.destination)
                ),
            ));
        }
        for (task, record) in [
            ("prune", &records.upkeep.prune),
            ("check", &records.upkeep.check),
            ("drill", &records.upkeep.drill),
        ] {
            if let Some(alert) = failing(&format!("{task} {dest}"), record) {
                alerts.push(alert);
            }
        }
        for pair in &records.pairs {
            alerts.extend(pair_alerts(records.destination, pair, now));
        }
    }
    alerts
}

fn pair_alerts(destination: &Destination, pair: &PairRecord, now: Timestamp) -> Vec<Alert> {
    let scope = format!("{}@{}", pair.set, pair.destination);
    let cause = pair.last_attempt.as_ref().map_or("none yet", |a| {
        a.cause.as_deref().unwrap_or(a.outcome.as_str())
    });
    let mut alerts = Vec::new();
    if pair.retry.failures >= FAILURES_TO_ALERT {
        alerts.push(Alert::new(
            AlertKind::Failing,
            &format!("backup {scope}"),
            format!(
                "Backup {} -> {} failed {} times: {cause}. After fixing it run: tend backup {} --dest {}",
                pair.set, pair.destination, pair.retry.failures, pair.set, pair.destination
            ),
        ));
    }
    if let Some(alert) = failing(&format!("forget {scope}"), &pair.forget) {
        alerts.push(alert);
    }
    if let Some(postponed) = &pair.comparison_postponed
        && postponed.failures >= FAILURES_TO_ALERT
    {
        alerts.push(Alert::new(
            AlertKind::Failing,
            &format!("compare {scope}"),
            format!(
                "Comparing {} -> {} with its last compared backup was postponed {} times, for \
                 {}h: {}. Until it succeeds, backed-up paths that a rule drops go unnoticed. \
                 After fixing it run: tend backup {} --dest {}",
                pair.set,
                pair.destination,
                postponed.count,
                now.duration_since(postponed.since).as_hours(),
                postponed.error.cause,
                pair.set,
                pair.destination
            ),
        ));
    }
    if let Some(age) = due::overdue(pair, destination.every, now) {
        // A complete last attempt explains nothing (the daemon was not running); say only why
        // the last attempt fell short.
        let last = match &pair.last_attempt {
            Some(a) if a.outcome == Outcome::Complete => String::new(),
            _ => format!(" Last attempt: {cause}."),
        };
        let since = if pair.last_complete.is_some() {
            format!("for {}h", age.as_hours())
        } else {
            "yet".to_owned()
        };
        alerts.push(Alert::new(
            AlertKind::Overdue,
            &scope,
            format!(
                "No complete backup of {} to {} {since}.{last} See: tend status",
                pair.set, pair.destination
            ),
        ));
    }
    alerts.extend(live_changes(pair, now).map(|change| shrunk(&scope, pair, change)));
    alerts
}

/// The rule changes still alerted at `now`; forget keeps the snapshots they name.
pub fn live_changes(pair: &PairRecord, now: Timestamp) -> impl Iterator<Item = &Shrunk> {
    let live = move |change: &&Shrunk| now.duration_since(change.at) < CHANGE_SHOWN;
    pair.shrunk.iter().filter(live)
}

/// One alert per change, so a second one is delivered too and hides nothing.
fn shrunk(scope: &str, pair: &PairRecord, change: &Shrunk) -> Alert {
    let id: String = change.snapshot.chars().take(8).collect();
    Alert::new(
        AlertKind::SelectionShrunk,
        &format!("{scope}:{id}"),
        format!(
            "{} -> {}: {}. If that was not intended, undo the rule and run: \
             tend backup {} --dest {}",
            pair.set,
            pair.destination,
            change.describe(),
            pair.set,
            pair.destination
        ),
    )
}

fn failing(scope: &str, task: &TaskRecord) -> Option<Alert> {
    let error = task.error.as_ref()?;
    (task.retry.failures >= FAILURES_TO_ALERT).then(|| {
        Alert::new(
            AlertKind::Failing,
            scope,
            format!(
                "{scope} failed {} times: {}. See: tend status",
                task.retry.failures, error.cause
            ),
        )
    })
}

/// The alerts to deliver now: new ones and those last delivered [`REPEAT`] ago. Updates
/// `notified` for them and forgets keys whose condition cleared, so a recurrence alerts again.
pub fn to_deliver<'a>(
    alerts: &'a [Alert],
    notified: &mut BTreeMap<String, Timestamp>,
    now: Timestamp,
) -> Vec<&'a Alert> {
    notified.retain(|key, _| alerts.iter().any(|a| &a.key == key));
    let mut due = Vec::new();
    for alert in alerts {
        let last = notified.get(&alert.key);
        let repeat = |&at| alert.kind.repeats() && now.duration_since(at) >= REPEAT;
        if last.is_none_or(repeat) {
            notified.insert(alert.key.clone(), now);
            due.push(alert);
        }
    }
    due
}
