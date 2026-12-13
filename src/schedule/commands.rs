//! A declared command's runs, replayed from the cleanup ledger, and the engine's own gate on
//! them: a failed or timed-out run backs off like any task (15 min, 1 h, then 6 h) whatever
//! the command's `due` says; an interrupted one is retried at the next pass. When it is due
//! otherwise is the config's `due` function.

use jiff::Timestamp;

use super::due::{End, after_attempt};
use crate::restic::Failure;
use crate::state::{CommandRun, Retry};

/// A command's runs, replayed from the ledger in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandHistory {
    pub last_run: Option<CommandRun>,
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
    /// Adds a run that started under `low_disk` (or not) and ended at `at`.
    pub fn record(&mut self, at: Timestamp, low_disk: bool, end: RunEnd, error: Option<String>) {
        self.last_run = Some(CommandRun {
            finished: at,
            low_disk,
            ok: end == RunEnd::Done,
        });
        let end = match end {
            RunEnd::Done => {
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

    /// Until when failures hold the command back, whatever its `due` says.
    pub fn backoff(&self, now: Timestamp) -> Option<Timestamp> {
        self.retry.not_before.filter(|at| *at > now)
    }
}
