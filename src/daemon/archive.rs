//! One daily archive attempt across daemon restarts. Only the daemon (under daemon.lock)
//! writes the timestamp; a failed spawn or a worker killed before reporting still counts.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::Path;

use jiff::{SignedDuration, Timestamp};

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
}
