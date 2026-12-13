//! When a declared command is due, from its runs in the cleanup ledger: `every` after its last
//! completed run, and under low disk also once it has not completed one for
//! [`LOW_DISK_EVERY`]. A failed or timed-out run backs off like any task (15 min, 1 h, then
//! 6 h); an interrupted one is retried at the next pass.

use jiff::{SignedDuration, Timestamp};

use super::due::{End, after_attempt, next_due};
use crate::restic::Failure;
use crate::state::Retry;

/// Under low disk a command is due once its last completed run is this old; fixed.
pub const LOW_DISK_EVERY: SignedDuration = SignedDuration::from_hours(24);

/// A command's runs, replayed from the ledger in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandHistory {
    pub last_done: Option<Timestamp>,
    pub retry: Retry,
    /// Why the last run failed, while it keeps failing.
    pub last_error: Option<String>,
}

/// How a run ended, as far as scheduling cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    Done,
    Failed,
    Interrupted,
}

impl CommandHistory {
    /// Adds a run that ended at `at`.
    pub fn record(&mut self, at: Timestamp, end: RunEnd, error: Option<String>) {
        let end = match end {
            RunEnd::Done => {
                self.last_done = Some(at);
                self.last_error = None;
                End::Success
            }
            RunEnd::Failed => {
                self.last_error = error;
                End::Failed(Failure::Other)
            }
            RunEnd::Interrupted => End::Interrupted,
        };
        after_attempt(&mut self.retry, at, end);
    }
}

/// When the command may next run; `None` means now.
pub fn command_next(
    history: &CommandHistory,
    every: SignedDuration,
    low_disk: bool,
) -> Option<Timestamp> {
    let by_every = next_due(history.last_done, every, &history.retry);
    if !low_disk {
        return by_every;
    }
    let by_low_disk = next_due(history.last_done, LOW_DISK_EVERY, &history.retry);
    by_every.zip(by_low_disk).map(|(a, b)| a.min(b))
}
