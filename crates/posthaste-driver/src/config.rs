use std::time::Duration;

use posthaste_kernel::Config as KernelConfig;
use posthaste_kernel_store::StoreError;
use posthaste_port::Tier;
use posthaste_vocab::{Backoff, Instant, Timestamp};
use thiserror::Error;

/// Configuration for one account's driver loop.
///
/// @spec docs/kernel/L2-driver#2-the-loop
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DriverConfig {
    /// Planner and mailbox unit settings. `batch_limit` is clamped at connect
    /// time to `Promises::max_batch`.
    pub planner: posthaste_planner::Config,
    /// Send unit settings (undo window, retry cap, backoff).
    pub send: posthaste_send::Config,
    /// Periodic background sync interval while connected (`None` disables the
    /// periodic timer; pushes, restarts, and unknown outcomes still pull).
    pub sync_interval: Option<Duration>,
    /// Backoff schedule between reconnect attempts while offline.
    pub reconnect_backoff: Backoff,
}

impl DriverConfig {
    /// Builds a [`KernelConfig`] using the connected adapter's `tier` and
    /// `max_batch`.
    pub(crate) fn kernel_config(&self, tier: Tier, max_batch: Option<usize>) -> KernelConfig {
        let mut planner = self.planner;
        if let Some(limit) = max_batch {
            planner.batch_limit = planner.batch_limit.min(limit).max(1);
        }
        KernelConfig {
            planner,
            send: self.send,
            tier,
        }
    }

    /// Builds a [`KernelConfig`] for transactions (`user`, `restart`) that run
    /// without a connected adapter. Neither transaction produces `Applied`
    /// write-through facts, so ordering tier is unused; the real tier comes
    /// solely from `Port::promises()` at connect time.
    pub(crate) fn kernel_config_unconnected(&self) -> KernelConfig {
        self.kernel_config(Tier::Linearizable, None)
    }
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            planner: posthaste_planner::Config {
                batch_limit: 64,
                attempt_cap: 5,
                backoff: Backoff {
                    base: Duration::from_secs(2),
                    max: Duration::from_secs(60),
                },
            },
            send: posthaste_send::Config {
                undo_window: Duration::from_secs(10),
                attempt_cap: 3,
                backoff: Backoff {
                    base: Duration::from_secs(5),
                    max: Duration::from_secs(60),
                },
            },
            sync_interval: Some(Duration::from_secs(60)),
            reconnect_backoff: Backoff {
                base: Duration::from_secs(1),
                max: Duration::from_secs(60),
            },
        }
    }
}

/// Observable lifecycle state of one account driver (L1-backend §5).
///
/// Account health is derived directly from this value rather than written from
/// scattered sites.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DriverState {
    Starting,
    Offline {
        attempts: u32,
        last_error: Option<String>,
        next_retry: Option<Instant>,
    },
    Pulling,
    Executing,
    Idle,
    Stopped,
}

/// Point-in-time snapshot published over the driver's `watch` channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverSnapshot {
    pub state: DriverState,
    /// Monotonically increasing store generation counter for this run.
    pub generation: u64,
    /// Monotonically increasing count of completed pull chunks for this run.
    pub pull_count: u64,
    /// Wall timestamp of the last completed pull chunk, if any.
    pub last_pull: Option<Timestamp>,
    /// Last connection error observed, cleared once connected.
    pub last_error: Option<String>,
}

impl Default for DriverSnapshot {
    fn default() -> Self {
        Self {
            state: DriverState::Starting,
            generation: 0,
            pull_count: 0,
            last_pull: None,
            last_error: None,
        }
    }
}

/// Fatal errors that stop a driver loop (only unrecoverable store failures).
#[derive(Debug, Error)]
pub enum DriverError {
    #[error("kernel store error: {0}")]
    Store(#[from] StoreError),
    #[error("blocking store task failed: {0}")]
    BlockingTask(String),
}
