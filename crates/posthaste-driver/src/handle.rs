use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use posthaste_kernel::{UserEvent, Writes};
use posthaste_kernel_store::{KernelStore, UserError};
use posthaste_vocab::{AccountId, Timestamp};
use tokio::sync::{watch, Notify};

use crate::clock::Clock;
use crate::config::{DriverConfig, DriverSnapshot, DriverState};

/// Shared coordination primitives between [`DriverHandle`]s and the single
/// sequential driver loop for one account.
pub(crate) struct Shared {
    pub account: AccountId,
    pub store: Arc<KernelStore>,
    pub clock: Arc<dyn Clock>,
    pub config: DriverConfig,
    woken: AtomicBool,
    pull_requested: AtomicBool,
    reconnect_requested: AtomicBool,
    generation: AtomicU64,
    pub notify: Notify,
    pub shutdown_tx: watch::Sender<bool>,
    pub snapshot_tx: watch::Sender<DriverSnapshot>,
}

impl Shared {
    pub(crate) fn new(
        account: AccountId,
        store: Arc<KernelStore>,
        clock: Arc<dyn Clock>,
        config: DriverConfig,
    ) -> (Arc<Self>, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (snapshot_tx, _) = watch::channel(DriverSnapshot::default());
        let shared = Arc::new(Self {
            account,
            store,
            clock,
            config,
            woken: AtomicBool::new(false),
            pull_requested: AtomicBool::new(false),
            reconnect_requested: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            notify: Notify::new(),
            shutdown_tx,
            snapshot_tx,
        });
        (shared, shutdown_rx)
    }

    pub(crate) fn signal_wake(&self) {
        self.woken.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub(crate) fn signal_pull(&self) {
        self.pull_requested.store(true, Ordering::Release);
        self.signal_wake();
    }

    pub(crate) fn signal_reconnect(&self) {
        self.reconnect_requested.store(true, Ordering::Release);
        self.signal_wake();
    }

    pub(crate) fn take_wake(&self) -> bool {
        self.woken.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn take_pull_request(&self) -> bool {
        self.pull_requested.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn take_reconnect_request(&self) -> bool {
        self.reconnect_requested.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn has_pending_signal(&self) -> bool {
        self.woken.load(Ordering::Acquire)
            || self.pull_requested.load(Ordering::Acquire)
            || self.reconnect_requested.load(Ordering::Acquire)
    }

    pub(crate) fn bump_generation(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.snapshot_tx.send_modify(|snap| {
            snap.generation = next;
        });
        next
    }

    pub(crate) fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn set_state(&self, state: DriverState) {
        self.snapshot_tx.send_modify(|snap| {
            if let DriverState::Offline { ref last_error, .. } = state {
                snap.last_error.clone_from(last_error);
            } else if matches!(
                state,
                DriverState::Pulling | DriverState::Executing | DriverState::Idle
            ) {
                snap.last_error = None;
            }
            snap.state = state;
        });
    }

    pub(crate) fn record_pull(&self, at: Timestamp) {
        self.snapshot_tx.send_modify(|snap| {
            snap.pull_count = snap.pull_count.saturating_add(1);
            snap.last_pull = Some(at);
        });
    }
}

/// Cloneable handle to a running account driver.
///
/// User transactions run directly against SQLite through [`Self::submit_user`]
/// (never calling the adapter) and wake the loop via its level-triggered flag.
/// Push listeners wake the loop through [`Self::request_pull`].
///
/// @spec docs/kernel/L2-driver#3-user-transactions
#[derive(Clone)]
pub struct DriverHandle {
    shared: Arc<Shared>,
}

impl DriverHandle {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// The account id owned by this driver.
    pub fn account(&self) -> &AccountId {
        &self.shared.account
    }

    /// Borrow the underlying store for read-only view queries.
    pub fn store(&self) -> &Arc<KernelStore> {
        &self.shared.store
    }

    /// Commits a user event in one SQLite transaction (`L2-driver §3`), bumps
    /// the store generation, and wakes the driver loop. Never touches the
    /// provider adapter.
    pub fn submit_user(&self, event: UserEvent) -> Result<(Writes, u64), UserError> {
        let cfg = self.shared.config.kernel_config_unconnected();
        let now = self.shared.clock.now();
        let writes = self
            .shared
            .store
            .run_user(&self.shared.account, event, &cfg, &now)?;
        let generation = self.shared.bump_generation();
        self.shared.signal_wake();
        Ok((writes, generation))
    }

    /// Async wrapper around [`Self::submit_user`] that offloads the blocking
    /// SQLite write transaction onto Tokio's blocking thread pool so HTTP/UI
    /// worker threads stay responsive.
    pub async fn submit_user_async(&self, event: UserEvent) -> Result<(Writes, u64), UserError> {
        let handle = self.clone();
        tokio::task::spawn_blocking(move || handle.submit_user(event))
            .await
            .map_err(|err| {
                posthaste_kernel_store::StoreError::Corrupt(format!(
                    "blocking submit_user task failed: {err}"
                ))
            })?
    }

    /// Level-triggered wake: coalesces into one flag so repeated wakes while
    /// the loop is busy cause at most one additional iteration (`wake-is-level`).
    pub fn wake(&self) {
        self.shared.signal_wake();
    }

    /// Marks a pull wanted and wakes the loop (called by push listeners and
    /// manual sync triggers).
    pub fn request_pull(&self) {
        self.shared.signal_pull();
    }

    /// Requests an immediate reconnect attempt if the driver is currently
    /// offline (bypassing remaining reconnect backoff).
    pub fn reconnect(&self) {
        self.shared.signal_reconnect();
    }

    /// Signals the driver loop to stop cleanly once any in-flight step settles.
    pub fn shutdown(&self) {
        let _ = self.shared.shutdown_tx.send(true);
        self.shared.notify.notify_one();
    }

    /// Latest published [`DriverSnapshot`].
    pub fn snapshot(&self) -> DriverSnapshot {
        self.shared.snapshot_tx.borrow().clone()
    }

    /// Subscribes to live [`DriverSnapshot`] updates (state transitions and
    /// store generation bumps).
    pub fn subscribe(&self) -> watch::Receiver<DriverSnapshot> {
        self.shared.snapshot_tx.subscribe()
    }

    /// Current store generation counter.
    pub fn generation(&self) -> u64 {
        self.shared.current_generation()
    }
}
