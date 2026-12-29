//! Free space on the home volume and the low-disk level, shared by the daemon's probe and
//! cleanup (rules may relax their thresholds under low disk).

use std::path::Path;

/// Below this much free space the daemon cleans at once and rules see `ctx.low_disk`.
pub const LOW_DISK_BYTES: u64 = 50 << 30;

/// Free bytes available to this user on the volume holding `path`. `statvfs` ignores macOS
/// purgeable space, the conservative reading.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Bytes in use on the volume holding `path`; on APFS, by every volume that shares its space.
pub fn used_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    let used = stat.f_blocks.saturating_sub(stat.f_bfree);
    Some(used.saturating_mul(stat.f_frsize))
}

/// The size of the volume holding `path`.
pub fn total_bytes(path: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(stat.f_blocks.saturating_mul(stat.f_frsize))
}

/// Whether the volume holding `path` is below [`LOW_DISK_BYTES`]; unknown counts as not low.
pub fn is_low(free: Option<u64>) -> bool {
    free.is_some_and(|f| f < LOW_DISK_BYTES)
}

#[cfg(test)]
mod tests {
    #[test]
    fn pressure_starts_strictly_below_fifty_gib() {
        let threshold = 50_u64 << 30;
        assert!(super::is_low(Some(threshold - 1)));
        assert!(!super::is_low(Some(threshold)));
        assert!(!super::is_low(None));
    }
}
