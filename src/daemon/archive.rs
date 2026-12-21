//! One daily archive attempt across daemon restarts. Only the daemon (under daemon.lock)
//! writes the timestamp; a failed spawn or a worker killed before reporting still counts.
//! A worker the watchdog killed cannot record its failure, so the daemon records it.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::time::SystemTime;

use jiff::{SignedDuration, Timestamp};

use crate::state::{LockError, StateDir};

/// What `tend status` shows for an archive worker the watchdog killed.
const KILLED: &str =
    "watchdog stopped the archive worker; inspect state/archives for interrupted holds";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Killed {
    Recorded,
    /// A pass that started after the kill recorded its own result, which stands.
    Superseded,
    /// Another tend process holds the cleanup lock: try again later.
    Busy,
}

/// Records the failure of the archive worker the watchdog killed at `at`, under the cleanup
/// lock, unless a newer pass already recorded its result.
pub(super) fn record_killed(state: &StateDir, at: SystemTime) -> anyhow::Result<Killed> {
    let lock = match state.lock_clean() {
        Ok(lock) => lock,
        Err(LockError::Busy(_)) => return Ok(Killed::Busy),
        Err(LockError::Io(e)) => return Err(e),
    };
    Ok(if state.record_archive_ended(&lock, KILLED, at)? {
        Killed::Recorded
    } else {
        Killed::Superseded
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Slot {
    Free,
    /// Let existing workers finish without admitting another wave.
    Drain,
    Start,
}

pub(super) fn reserve(
    state: &Path,
    now: Timestamp,
    enabled: bool,
    powered: impl FnOnce() -> bool,
    busy: bool,
) -> anyhow::Result<Slot> {
    if !enabled {
        return Ok(Slot::Free);
    }
    let path = state.join("archive-attempt");
    match fs::read_to_string(&path) {
        Ok(text) => {
            let last = text.trim().parse::<Timestamp>()?;
            if now.duration_since(last) < SignedDuration::from_hours(24) {
                return Ok(Slot::Free);
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !powered() {
        return Ok(Slot::Free);
    }
    if busy {
        return Ok(Slot::Drain);
    }
    let mut stamp = tempfile::NamedTempFile::new_in(state)?;
    writeln!(stamp, "{now}")?;
    stamp.as_file().sync_all()?;
    stamp.persist(path)?;
    Ok(Slot::Start)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn archive_waits_for_power_and_an_exclusive_slot_then_reserves_a_day() {
        let state = tempfile::tempdir().expect("state");
        let path = state.path();
        let now = Timestamp::UNIX_EPOCH;
        let attempt = |enabled, powered, busy, hours| {
            reserve(
                path,
                now + SignedDuration::from_hours(hours),
                enabled,
                || powered,
                busy,
            )
            .expect("archive schedule")
        };
        assert_eq!(attempt(false, true, false, 0), Slot::Free);
        assert_eq!(attempt(true, false, false, 0), Slot::Free);
        assert_eq!(attempt(true, true, true, 0), Slot::Drain);
        assert_eq!(attempt(true, true, false, 0), Slot::Start);
        assert_eq!(attempt(true, true, false, 0), Slot::Free);
        assert_eq!(attempt(true, true, false, 23), Slot::Free);
        assert_eq!(attempt(true, false, false, 24), Slot::Free);
        assert_eq!(attempt(true, true, false, 24), Slot::Start);
    }

    /// A child another test is spawning can inherit a dropped lock until it execs, so a lock
    /// this test released may stay busy for a moment.
    fn once_released<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = attempt() {
                return value;
            }
            assert!(Instant::now() < deadline, "the cleanup lock stayed busy");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_killed_archive_is_recorded_once_cleanup_is_free_unless_a_newer_pass_recorded() {
        let dir = tempfile::tempdir().expect("state");
        let state = StateDir::new(dir.path().to_owned());
        let failed = |state: &StateDir| state.archive_error(true).expect("archive error");
        let record = |killed| {
            once_released(|| {
                Some(record_killed(&state, killed).unwrap()).filter(|k| *k != Killed::Busy)
            })
        };

        let busy = state.lock_clean().expect("cleanup lock");
        let killed = SystemTime::now();
        assert_eq!(record_killed(&state, killed).unwrap(), Killed::Busy);
        assert_eq!(failed(&state), None);
        drop(busy);
        assert_eq!(record(killed), Killed::Recorded);
        assert!(failed(&state).is_some_and(|e| e.contains("watchdog")));

        let killed = SystemTime::now();
        let newer = once_released(|| match state.lock_clean() {
            Ok(lock) => Some(lock),
            Err(LockError::Busy(_)) => None,
            Err(LockError::Io(e)) => panic!("cleanup lock: {e:#}"),
        });
        state.record_archive(&newer, None).expect("newer pass");
        drop(newer);
        assert_eq!(record(killed), Killed::Superseded);
        assert_eq!(failed(&state), None, "the newer success stands");
    }
}
