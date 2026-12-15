//! Time as values: the pure units never read a clock; the shell stamps each
//! transaction with a [`Clocks`] and the units compare and offset it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// A reading of the shell's monotonic clock, in nanoseconds from an origin the
/// shell chooses. Opaque: it only compares and offsets, and a reading from
/// before a restart means nothing after it. Deliberately not
/// `std::time::Instant`.
///
/// @spec docs/kernel/L1-kernel#3-the-units
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
pub struct Instant(u64);

impl Instant {
    pub const ZERO: Self = Self(0);

    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// `self + delta`, saturating at the largest reading.
    pub fn saturating_add(self, delta: Duration) -> Self {
        let nanos = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(nanos))
    }
}

/// The stamp of one transaction: the monotonic reading (for holds and
/// backoffs) and the wall time (for scheduled sends).
///
/// @spec docs/kernel/L1-kernel#3-the-units
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Clocks {
    pub mono: Instant,
    pub wall: Timestamp,
}

/// Exponential backoff from a base, capped, with no jitter.
///
/// @spec docs/kernel/L2-planner#5-settling
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Backoff {
    pub base: Duration,
    pub max: Duration,
}

impl Backoff {
    /// The wait after `failures` failures (the first failure is 1): `base`,
    /// then doubling, never more than `max`.
    pub fn delay(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.base.saturating_mul(1 << doublings).min(self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_offsets_and_saturates() {
        let at = Instant::from_nanos(5).saturating_add(Duration::from_nanos(7));

        assert_eq!(at.as_nanos(), 12);
        assert_eq!(
            Instant::from_nanos(u64::MAX).saturating_add(Duration::from_secs(1)),
            Instant::from_nanos(u64::MAX)
        );
    }

    #[test]
    fn backoff_doubles_then_caps() {
        let backoff = Backoff {
            base: Duration::from_secs(2),
            max: Duration::from_secs(10),
        };

        let delays: Vec<u64> = (0..6).map(|n| backoff.delay(n).as_secs()).collect();

        assert_eq!(delays, [2, 2, 4, 8, 10, 10]);
        assert_eq!(backoff.delay(u32::MAX), Duration::from_secs(10));
    }
}
