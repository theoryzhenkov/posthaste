use serde::{Deserialize, Serialize};

/// A reading of the shell's monotonic clock, in milliseconds from an origin the
/// shell chooses. The kernel never reads a clock; it only compares and offsets
/// readings delivered by `Event::Tick`. Deliberately not `std::time::Instant`.
///
/// @spec docs/kernel/L1-kernel#4-time
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
pub struct Instant(u64);

impl Instant {
    pub const ZERO: Self = Self(0);

    pub const fn from_millis(millis: u64) -> Self {
        Self(millis)
    }

    pub const fn as_millis(self) -> u64 {
        self.0
    }

    pub const fn saturating_add_millis(self, millis: u64) -> Self {
        Self(self.0.saturating_add(millis))
    }
}
