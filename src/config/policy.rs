//! Backup schedule, retention and minimum archive age. Prune and check cadences are fixed.

use crate::diagnostic::{Code, Diagnostic};
use crate::locations::{Locations, canonical};
use crate::usage::resolve;
use std::path::Path;
use std::time::Duration;

use jiff::SignedDuration;
use serde::Serialize;

/// Archiving retires a checkout; never accept an interval under one day.
pub(super) fn archive_age(set: &str, text: &str) -> Result<Duration, Diagnostic> {
    parse_duration(text)
        .and_then(|d| Duration::try_from(d).ok())
        .filter(|age| *age >= Duration::from_hours(24))
        .ok_or_else(|| {
            Diagnostic::error(
                Code::InvalidArchiveAfter,
                format!(
                    "backup set {set}: archive_after = {text:?} must be a duration of at least 24h"
                ),
            )
        })
}

/// Why `root` may not be one: it is or lies in what `tend remove` holds.
pub(super) fn in_hold(owner: &str, root: &Path, locations: &Locations) -> Option<Diagnostic> {
    let real = |path: &Path| resolve(path).unwrap_or_else(|_| canonical(path));
    let hold = real(&locations.removed_dir());
    real(root).starts_with(&hold).then(|| {
        let (root, hold) = (root.display(), hold.display());
        let text = format!("{owner}: root {root} lies in what tend remove holds, {hold}");
        Diagnostic::error(Code::RootInHold, text)
    })
}

/// Backup interval when `every` is omitted.
pub const DEFAULT_EVERY: SignedDuration = SignedDuration::from_hours(24);

/// What `restic forget` keeps in each (machine, set) group; zero leaves a rule unused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Keep {
    pub within_hours: u32,
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
}

impl Keep {
    /// Everything from the last 48 h, 7 daily, 4 weekly, 12 monthly.
    pub const DEFAULT: Self = Self {
        within_hours: 48,
        daily: 7,
        weekly: 4,
        monthly: 12,
    };

    /// A policy that keeps nothing beyond the newest snapshot; config validation rejects it.
    pub fn is_empty(&self) -> bool {
        *self
            == Self {
                within_hours: 0,
                daily: 0,
                weekly: 0,
                monthly: 0,
            }
    }

    /// `restic forget` policy flags. `--keep-last 1` makes "the newest snapshot survives"
    /// hold for any policy, independent of how restic anchors `--keep-within`.
    pub fn restic_args(&self) -> Vec<String> {
        let mut args = vec!["--keep-last".to_owned(), "1".to_owned()];
        let rules = [
            ("--keep-within", self.within_hours, "h"),
            ("--keep-daily", self.daily, ""),
            ("--keep-weekly", self.weekly, ""),
            ("--keep-monthly", self.monthly, ""),
        ];
        for (flag, value, unit) in rules {
            if value > 0 {
                args.push(flag.to_owned());
                args.push(format!("{value}{unit}"));
            }
        }
        args
    }
}

/// Parses a whole number with one unit: `90s`, `15m`, `24h`, `7d`. Zero is rejected.
pub fn parse_duration(text: &str) -> Option<SignedDuration> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(split);
    let n: i64 = number.parse().ok().filter(|n| *n > 0)?;
    let seconds = match unit {
        "s" => n,
        "m" => n.checked_mul(60)?,
        "h" => n.checked_mul(3600)?,
        "d" => n.checked_mul(86_400)?,
        _ => return None,
    };
    Some(SignedDuration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_one_unit_and_reject_zero() {
        assert_eq!(parse_duration("24h"), Some(SignedDuration::from_hours(24)));
        assert_eq!(parse_duration("7d"), Some(SignedDuration::from_hours(168)));
        assert_eq!(parse_duration("90s"), Some(SignedDuration::from_secs(90)));
        for bad in ["0h", "h", "24", "1h30m", "-1h", "2w"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_policy_keeps_the_newest_snapshot() {
        let only_daily = Keep {
            within_hours: 0,
            daily: 1,
            weekly: 0,
            monthly: 0,
        };
        assert_eq!(
            only_daily.restic_args(),
            ["--keep-last", "1", "--keep-daily", "1"]
        );
        assert!(Keep::DEFAULT.restic_args().contains(&"48h".to_owned()));
    }
}
