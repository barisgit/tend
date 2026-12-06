//! What the daemon reads from the Mac: wake from sleep, free disk space and the power source.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use crate::schedule::Power;

/// A wall-clock jump beyond the monotonic clock by more than this means the Mac slept.
const SLEEP_GAP: Duration = Duration::from_secs(30);
/// Below this much free space on the home volume the daemon starts a pass at once. No alert:
/// nothing acts on low disk until cleanup can delete.
pub const LOW_DISK_BYTES: u64 = 20 * 1024 * 1024 * 1024;

/// Detects wake from sleep without `IOKit`: `Instant` (`CLOCK_UPTIME_RAW` on macOS) stops while
/// the Mac sleeps and the wall clock does not, so a gap between them is a sleep.
pub struct WakeDetector {
    mono: Instant,
    wall: SystemTime,
}

impl WakeDetector {
    pub fn new() -> Self {
        Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// The slept duration when the Mac slept since the last call.
    pub fn woke(&mut self) -> Option<Duration> {
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let mono_elapsed = mono.duration_since(self.mono);
        let wall_elapsed = wall.duration_since(self.wall).unwrap_or_default();
        self.mono = mono;
        self.wall = wall;
        let slept = wall_elapsed.saturating_sub(mono_elapsed);
        (slept > SLEEP_GAP).then_some(slept)
    }
}

/// Free bytes available to this user on the volume holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// The power source from `pmset -g batt`; unknown when pmset cannot run.
pub fn power() -> Power {
    Command::new("pmset")
        .args(["-g", "batt"])
        .output()
        .map_or(Power::Unknown, |output| {
            Power::parse(&String::from_utf8_lossy(&output.stdout))
        })
}
