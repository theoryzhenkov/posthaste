use posthaste_vocab::{Backoff, Instant};

/// The shell's numbers for the planner and the mailbox unit.
///
/// @spec docs/kernel/L2-planner#5-settling
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Refused or unanswered attempts allowed before a row leaves with a notice.
    pub attempt_cap: u32,
    pub backoff: Backoff,
    /// The most messages in one command; the driver passes the smaller of this
    /// and the account's `Promises::max_batch`.
    pub batch_limit: usize,
}

impl Config {
    /// The attempt count after one more failure, or `None` when the row has
    /// used up its attempts.
    pub(crate) fn next_attempt(&self, attempts: u32) -> Option<u32> {
        attempts
            .checked_add(1)
            .filter(|next| *next <= self.attempt_cap)
    }

    /// When a row refused for the `attempts`-th time may be planned again.
    pub(crate) fn retry_at(&self, attempts: u32, now: Instant) -> Instant {
        now.saturating_add(self.backoff.delay(attempts))
    }
}
