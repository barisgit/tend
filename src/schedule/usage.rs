//! When the daemon measures disk usage.

use std::path::PathBuf;

use jiff::{SignedDuration, Timestamp};

use crate::state::UsageRecord;

/// Time between measurements, and the longest a failure holds the next one back.
const USAGE_EVERY: SignedDuration = SignedDuration::from_hours(6);
/// Least time between two starts, for a worker that dies before it records its attempt.
const RESTART_GAP: SignedDuration = SignedDuration::from_mins(15);

/// Whether a measurement of the `declared` roots is due: no sample of them and no start is
/// recent. A time the clock has not reached, after it was set back, holds nothing: only a
/// backoff that can be real does. `spawned` is the daemon's last start of the worker.
pub fn usage_due(
    record: &UsageRecord,
    declared: &[PathBuf],
    spawned: Option<Timestamp>,
    now: Timestamp,
) -> bool {
    let since = |at: Timestamp| now.duration_since(at);
    let within = |at, time| !since(at).is_negative() && since(at) < time;
    let backs_off = record
        .task
        .retry
        .not_before
        .is_some_and(|at| at > now && at.duration_since(now) <= USAGE_EVERY);
    let mut samples = record.samples.iter().filter(|s| s.declared == declared);
    !(backs_off
        || spawned.is_some_and(|at| within(at, RESTART_GAP))
        || samples.any(|s| within(s.at, USAGE_EVERY)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restic::Failure;
    use crate::schedule::{End, after_attempt};
    use crate::usage::sample;

    fn at(hours: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_hours(hours)
    }

    #[test]
    fn a_measurement_is_due_six_hours_after_the_last_of_the_same_roots() {
        let mut record = UsageRecord::default();
        let roots = ["/r".into()];
        assert!(usage_due(&record, &roots, None, at(9)));
        assert!(!usage_due(&record, &roots, Some(at(9)), at(9)));
        record.samples.push(sample(at(10), &[]));
        assert!(!usage_due(&record, &roots, None, at(15)));
        assert!(usage_due(&record, &roots, None, at(16)));
        assert!(usage_due(&record, &["/other".into()], None, at(15)));
        // The clock was set back.
        assert!(usage_due(&record, &roots, Some(at(10)), at(9)));
    }

    #[test]
    fn a_failure_backs_off_unless_its_time_cannot_be_real() {
        let mut record = UsageRecord::default();
        let roots = ["/r".into()];
        after_attempt(&mut record.task.retry, at(24), End::Failed(Failure::Other));
        let soon = at(24) + SignedDuration::from_mins(14);
        assert!(!usage_due(&record, &roots, None, soon));
        assert!(usage_due(&record, &roots, None, at(25)));
        assert!(usage_due(&record, &roots, None, at(1)));
        record.task.retry.not_before = Some(Timestamp::MAX);
        assert!(usage_due(&record, &roots, None, Timestamp::MIN));
    }
}
