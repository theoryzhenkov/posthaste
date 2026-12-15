//! The shell's numbers. An input to `step`, never part of persisted state.
//!
//! @spec docs/kernel/L2-authored-mail#3-the-send-machine

/// Undo window, attempt caps, the backoff schedule, and the settle bound. The kernel requires
/// only that the caps are finite (they are `u32`s).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// How long a monotonic hold lasts when a restart re-arms it.
    pub undo_window_ms: u64,
    /// Automatic send attempts (each answered `NotDispatched`) before `Failed`.
    pub send_attempt_cap: u32,
    /// Attempts of one copy command (each answered `NotApplied`) before `Stuck`.
    pub copy_attempt_cap: u32,
    /// `backoff(1)`; doubles per attempt up to `backoff_max_ms`.
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    /// The settle bound `T` (L2-sync axiom P4): a command whose outcome is
    /// unknown may still land strictly before its outcome's stamp plus this.
    pub settle_ms: u64,
}

impl Config {
    /// The wait after `attempt` failed (`attempt` starts at 1).
    pub fn backoff_ms(&self, attempt: u32) -> u64 {
        let doublings = attempt.saturating_sub(1).min(63);
        self.backoff_base_ms
            .saturating_mul(1u64 << doublings)
            .min(self.backoff_max_ms)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            undo_window_ms: 10_000,
            send_attempt_cap: 5,
            copy_attempt_cap: 5,
            backoff_base_ms: 2_000,
            backoff_max_ms: 60_000,
            settle_ms: 60_000,
        }
    }
}
