//! Scheduling decisions as pure functions of state records, config and an injected `now`:
//! what is due per destination, when cleanup runs and disk usage is measured, how failures back off, how verdicts
//! move `damaged`,
//! which conditions need the user, and the fixed power gate. The daemon and `tend status` share them.

mod alerts;
mod cleanup;
mod commands;
mod damage;
mod due;
mod power;
mod usage;

#[cfg(test)]
mod tests;

pub use alerts::{
    Alert, CHANGE_SHOWN, DestinationRecords, alerts, live_changes, repair_steps, to_deliver,
};
pub use cleanup::{CleanTrigger, cleanup_alerts, cleanup_due};
pub use commands::{CommandHistory, RunEnd};
pub use damage::{found, passed};
pub use due::{
    End, Hold, Plan, after_attempt, backup_next, check_next, drill_next, holds, overdue, plan,
    prune_next,
};
pub use power::Power;
pub use usage::usage_due;

use std::fmt;

use serde::{Deserialize, Serialize};

/// The scheduled tasks of one destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "task", content = "set", rename_all = "kebab-case")]
pub enum Task {
    Backup(String),
    /// Looking up what a rule change dropped, after a complete backup.
    Compare(String),
    Forget(String),
    Prune,
    Check,
    Drill,
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backup(set) => write!(f, "backup {set}"),
            Self::Compare(set) => write!(f, "compare {set}"),
            Self::Forget(set) => write!(f, "forget {set}"),
            Self::Prune => f.write_str("prune"),
            Self::Check => f.write_str("check"),
            Self::Drill => f.write_str("drill"),
        }
    }
}
