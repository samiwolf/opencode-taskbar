//! Status model for the taskbar widget: what state the account is in and
//! which color represents it.
//!
//! Colors match the classic usage-ring semantics:
//! - `Meter`: green < 70%, amber 70–90%, red >= 90% or when a limit is active.
//! - `NoLimits`: indigo (connected, but no limits data).
//! - `Offline`: gray.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Meter,
    NoLimits,
    Offline,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Spec {
    pub kind: Kind,
    pub pct: f64,
    pub limited: bool,
}

impl Spec {
    /// RGB status color, 0–255 per channel.
    pub fn color(&self) -> (f64, f64, f64) {
        match self.kind {
            Kind::Meter => meter_color(self.pct, self.limited),
            Kind::NoLimits => (99.0, 102.0, 241.0),
            Kind::Offline => (130.0, 137.0, 145.0),
        }
    }
}

fn meter_color(pct: f64, limited: bool) -> (f64, f64, f64) {
    if limited || pct >= 90.0 {
        (232.0, 77.0, 61.0)
    } else if pct >= 70.0 {
        (241.0, 196.0, 15.0)
    } else {
        (39.0, 174.0, 96.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_thresholds() {
        assert_eq!(meter_color(0.0, false), (39.0, 174.0, 96.0)); // green
        assert_eq!(meter_color(75.0, false), (241.0, 196.0, 15.0)); // amber
        assert_eq!(meter_color(95.0, false), (232.0, 77.0, 61.0)); // red
        assert_eq!(meter_color(10.0, true), (232.0, 77.0, 61.0)); // limited → red
    }

    #[test]
    fn fixed_kinds() {
        assert_eq!(
            Spec {
                kind: Kind::NoLimits,
                pct: 0.0,
                limited: false
            }
            .color(),
            (99.0, 102.0, 241.0)
        );
        assert_eq!(
            Spec {
                kind: Kind::Offline,
                pct: 0.0,
                limited: false
            }
            .color(),
            (130.0, 137.0, 145.0)
        );
    }
}
