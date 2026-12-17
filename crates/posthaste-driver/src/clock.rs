use std::time::Duration;

use posthaste_vocab::{Clocks, Instant, Timestamp};
use time::OffsetDateTime;

/// Monotonic + wall clock source for a driver loop and its user transactions.
///
/// Using `tokio::time::Instant` in [`SystemClock`] lets tests pause and
/// advance virtual time deterministically via `tokio::time::pause`.
pub trait Clock: Send + Sync {
    /// Current monotonic + wall clock reading.
    fn now(&self) -> Clocks;

    /// Remaining duration until monotonic instant `at` (`Duration::ZERO` if
    /// `at` is already reached).
    fn delay_until(&self, at: Instant) -> Duration {
        let now = self.now().mono.as_nanos();
        Duration::from_nanos(at.as_nanos().saturating_sub(now))
    }
}

/// Default clock anchored at its construction instant on Tokio's monotonic
/// clock and reading UTC wall time from `OffsetDateTime::now_utc`.
#[derive(Clone, Debug)]
pub struct SystemClock {
    origin: tokio::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Clocks {
        let elapsed = self.origin.elapsed();
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let wall = Timestamp::from_offset_date_time(OffsetDateTime::now_utc())
            .unwrap_or(Timestamp::UNIX_EPOCH);
        Clocks {
            mono: Instant::from_nanos(nanos),
            wall,
        }
    }
}
