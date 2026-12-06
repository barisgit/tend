//! Scheduling decisions as pure functions of state records, config and an injected `now`
//! (D9, D11, D17): what is due per destination and when cleanup runs, how failures back off,
//! which conditions need the user, and the fixed power gate. The daemon and `tend status` share them.

mod alerts;
mod cleanup;
mod due;
mod power;

#[cfg(test)]
mod tests;

pub use alerts::{Alert, DestinationRecords, alerts, repair_steps, to_deliver};
pub use cleanup::{CleanTrigger, cleanup_alerts, cleanup_due};
pub use due::{
    End, Hold, Plan, after_attempt, backup_next, check_next, holds, overdue, plan, prune_next,
};
pub use power::Power;

use std::fmt;

use serde::{Deserialize, Serialize};

/// The scheduled tasks of one destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "task", content = "set", rename_all = "kebab-case")]
pub enum Task {
    Backup(String),
    Forget(String),
    Prune,
    Check,
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backup(set) => write!(f, "backup {set}"),
            Self::Forget(set) => write!(f, "forget {set}"),
            Self::Prune => f.write_str("prune"),
            Self::Check => f.write_str("check"),
        }
    }
}
