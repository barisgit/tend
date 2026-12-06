//! The fixed power gate (D17: power only, not configurable): no new scheduled work on battery
//! below [`MIN_BATTERY_PERCENT`]. Work already running continues.

/// Below this charge on battery, scheduled work waits for the charger.
pub const MIN_BATTERY_PERCENT: u32 = 30;

/// The power source as `pmset -g batt` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    Ac,
    Battery {
        percent: Option<u32>,
    },
    /// Unreadable output: the gate stays open rather than stopping backups.
    Unknown,
}

impl Power {
    /// Parses `pmset -g batt`, whose first line is `Now drawing from 'AC Power'` or
    /// `'Battery Power'`, followed by a battery line with `NN%;`.
    pub fn parse(pmset: &str) -> Self {
        if pmset.contains("'AC Power'") {
            return Self::Ac;
        }
        if !pmset.contains("'Battery Power'") {
            return Self::Unknown;
        }
        let percent = pmset
            .split_whitespace()
            .find_map(|word| word.strip_suffix("%;")?.parse().ok());
        Self::Battery { percent }
    }

    pub fn allows_work(self) -> bool {
        match self {
            Self::Ac | Self::Unknown => true,
            Self::Battery { percent } => percent.is_some_and(|p| p >= MIN_BATTERY_PERCENT),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_below_the_fixed_level_stops_new_work() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t12%; charging; present: true\n";
        assert!(Power::parse(ac).allows_work(), "on AC any charge is fine");
        let low = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t29%; discharging; 2:01 remaining present: true\n";
        assert_eq!(Power::parse(low), Power::Battery { percent: Some(29) });
        assert!(!Power::parse(low).allows_work());
        let ok = low.replace("29%", "30%");
        assert!(Power::parse(&ok).allows_work());
        assert!(
            Power::parse("").allows_work(),
            "unknown power does not stop backups"
        );
    }
}
