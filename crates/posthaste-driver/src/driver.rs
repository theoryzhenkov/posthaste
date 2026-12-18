use std::sync::Arc;

use posthaste_kernel::Config as KernelConfig;
use posthaste_kernel_store::{KernelStore, StoreError};
use posthaste_port::{Port, Promises, PullError};
use posthaste_vocab::{AccountId, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::clock::{Clock, SystemClock};
use crate::config::{DriverConfig, DriverError, DriverState};
use crate::connector::Connector;
use crate::handle::{DriverHandle, Shared};

/// Handle to the spawned background driver task.
pub struct DriverTask {
    join: JoinHandle<Result<(), DriverError>>,
}

impl DriverTask {
    /// Awaits clean exit of the driver task.
    pub async fn join(self) -> Result<(), DriverError> {
        match self.join.await {
            Ok(result) => result,
            Err(join_err) => {
                if join_err.is_panic() {
                    std::panic::resume_unwind(join_err.into_panic());
                }
                Ok(())
            }
        }
    }
}

/// Entry point for spawning one sequential per-account driver loop.
///
/// @spec docs/kernel/L2-driver#2-the-loop
pub struct Driver;

impl Driver {
    /// Spawns a driver using [`SystemClock`].
    pub fn spawn<C: Connector>(
        account: AccountId,
        store: Arc<KernelStore>,
        connector: C,
        config: DriverConfig,
    ) -> (DriverHandle, DriverTask) {
        Self::spawn_with_clock(
            account,
            store,
            connector,
            config,
            Arc::new(SystemClock::new()),
        )
    }

    /// Spawns a driver with an explicit [`Clock`] implementation.
    pub fn spawn_with_clock<C: Connector>(
        account: AccountId,
        store: Arc<KernelStore>,
        connector: C,
        config: DriverConfig,
        clock: Arc<dyn Clock>,
    ) -> (DriverHandle, DriverTask) {
        let (shared, shutdown_rx) = Shared::new(account, store, clock, config);
        let handle = DriverHandle::new(shared.clone());
        let runner = Runner::new(shared, shutdown_rx, connector);
        let join = tokio::spawn(async move { runner.run().await });
        (handle, DriverTask { join })
    }
}

struct Connected<P> {
    port: P,
    promises: Promises,
    kernel_config: KernelConfig,
}

struct Runner<C: Connector> {
    shared: Arc<Shared>,
    shutdown: watch::Receiver<bool>,
    connector: C,
    conn: Option<Connected<C::Port>>,
    pull_wanted: bool,
    reset_pull: bool,
    reconnect_attempts: u32,
    next_reconnect_at: Option<Instant>,
    next_unit_deadline: Option<Instant>,
    next_sync_at: Option<Instant>,
}

impl<C: Connector> Runner<C> {
    fn new(shared: Arc<Shared>, shutdown: watch::Receiver<bool>, connector: C) -> Self {
        Self {
            shared,
            shutdown,
            connector,
            conn: None,
            pull_wanted: true,
            reset_pull: false,
            reconnect_attempts: 0,
            next_reconnect_at: None,
            next_unit_deadline: None,
            next_sync_at: None,
        }
    }

    async fn run(mut self) -> Result<(), DriverError> {
        // Startup recovery (L2-driver §4): settle any journal row as Unknown
        // and re-arm every monotonic deadline from the new clock before the
        // first connect or claim.
        let initial_cfg = self.shared.config.kernel_config_unconnected();
        let now = self.shared.clock.now();
        let startup = offload_store(&self.shared, move |store, account| {
            store.run_restart(account, &initial_cfg, &now)
        })
        .await?;
        self.pull_wanted = startup.pull_wanted || self.pull_wanted;
        self.shared.bump_generation();

        loop {
            if self.is_shutdown() {
                break;
            }
            if self.shared.take_pull_request() {
                self.pull_wanted = true;
            }

            self.step_connect().await;
            if self.is_shutdown() {
                break;
            }

            if self.conn.is_some() && self.pull_wanted {
                self.step_pull().await?;
            }
            if self.is_shutdown() {
                break;
            }

            if self.conn.is_some() && self.step_claim_and_execute().await? {
                // Executed a command (or reverted Unsent): immediately re-enter
                // the loop so any pull_wanted or subsequent ready command runs
                // without waiting for an external wake.
                continue;
            }

            self.step_wait().await;
        }

        self.shared.set_state(DriverState::Stopped);
        Ok(())
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    async fn step_connect(&mut self) {
        if self.conn.is_some() {
            return;
        }
        let now = self.shared.clock.now();
        let forced = self.shared.take_reconnect_request();
        let due = self.next_reconnect_at.is_none_or(|at| now.mono >= at);
        if !forced && !due {
            return;
        }

        match self.connector.connect().await {
            Ok(port) => {
                let promises = port.promises();
                let kernel_config = self
                    .shared
                    .config
                    .kernel_config(promises.tier, Some(promises.max_batch));
                self.conn = Some(Connected {
                    port,
                    promises,
                    kernel_config,
                });
                self.reconnect_attempts = 0;
                self.next_reconnect_at = None;
                self.pull_wanted = true;
                self.schedule_next_sync();
            }
            Err(err) => {
                self.enter_offline(Some(err));
            }
        }
    }

    fn enter_offline(&mut self, error: Option<String>) {
        self.conn = None;
        self.next_sync_at = None;
        self.reconnect_attempts = self.reconnect_attempts.saturating_add(1);
        let delay = self
            .shared
            .config
            .reconnect_backoff
            .delay(self.reconnect_attempts);
        let retry_at = self.shared.clock.now().mono.saturating_add(delay);
        self.next_reconnect_at = Some(retry_at);
        self.shared.set_state(DriverState::Offline {
            attempts: self.reconnect_attempts,
            last_error: error,
            next_retry: Some(retry_at),
        });
    }

    fn schedule_next_sync(&mut self) {
        self.next_sync_at = self
            .shared
            .config
            .sync_interval
            .map(|interval| self.shared.clock.now().mono.saturating_add(interval));
    }

    async fn step_pull(&mut self) -> Result<(), DriverError> {
        self.shared.set_state(DriverState::Pulling);
        loop {
            if self.is_shutdown() {
                break;
            }
            let from = if self.reset_pull {
                None
            } else {
                offload_store(&self.shared, |store, account| store.checkpoint(account)).await?
            };
            let Some(connected) = self.conn.as_mut() else {
                break;
            };
            let promises = connected.promises;
            match connected.port.pull(from).await {
                Ok(chunk) => {
                    let more = chunk.more;
                    offload_store(&self.shared, move |store, account| {
                        store.run_ingest(account, &chunk, &promises)
                    })
                    .await?;
                    self.shared.record_pull(self.shared.clock.now().wall);
                    self.shared.bump_generation();
                    self.reset_pull = false;
                    if !more {
                        self.pull_wanted = false;
                        self.schedule_next_sync();
                        break;
                    }
                }
                Err(PullError::Reset) => {
                    if self.reset_pull {
                        // Already pulling from None and server still asked for Reset:
                        // back off rather than spinning.
                        self.enter_offline(Some(
                            "provider returned Reset on full pull".to_string(),
                        ));
                        break;
                    }
                    // Continue immediately from None to obtain a full listing
                    // merged by version (reset-safe).
                    self.reset_pull = true;
                }
                Err(PullError::Unreachable) => {
                    self.enter_offline(Some("provider unreachable during pull".to_string()));
                    break;
                }
            }
        }
        Ok(())
    }

    /// Runs one claim -> execute -> settle cycle while connected.
    /// Returns `true` if a command was claimed and settled (caller should loop
    /// again immediately without sleeping).
    async fn step_claim_and_execute(&mut self) -> Result<bool, DriverError> {
        let Some(cfg) = self.conn.as_ref().map(|c| c.kernel_config) else {
            return Ok(false);
        };
        let now = self.shared.clock.now();
        let claim = offload_store(&self.shared, move |store, account| {
            store.run_claim(account, &cfg, &now)
        })
        .await?;
        self.next_unit_deadline = claim.deadline;
        let mutated = claim_mutated(&claim.writes);
        if mutated {
            self.shared.bump_generation();
        }
        let Some(command) = claim.command else {
            // If claim applied evidence transitions (e.g. Uncertain -> Delivered)
            // or retirements/rekeys without issuing a command, re-poll right away
            // so follow-up adoption or rekeyed patches run immediately.
            return Ok(mutated);
        };

        self.shared.set_state(DriverState::Executing);
        let Some(connected) = self.conn.as_mut() else {
            return Ok(false);
        };
        let result = connected.port.execute(command.clone()).await;
        let was_unsent = result.is_err();
        let settle_now = self.shared.clock.now();
        let writes = offload_store(&self.shared, move |store, account| {
            store.run_settle(account, &command, result, &cfg, &settle_now)
        })
        .await?;
        self.shared.bump_generation();
        if writes.pull_wanted {
            self.pull_wanted = true;
        }
        if was_unsent {
            self.enter_offline(Some(
                "connection failed before command was sent".to_string(),
            ));
        }
        Ok(true)
    }

    async fn step_wait(&mut self) {
        if self.conn.is_some() {
            self.shared.set_state(DriverState::Idle);
        }

        // Pin and enable the Notify future BEFORE checking the atomic flags so
        // no concurrent wake can slip in between the check and the await.
        let shared = self.shared.clone();
        let notified = shared.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if self.is_shutdown() || shared.has_pending_signal() {
            shared.take_wake();
            return;
        }

        let (deadline, is_sync_timer) = self.earliest_wakeup();
        match deadline {
            Some(at) => {
                let delay = shared.clock.delay_until(at);
                let sleep = tokio::time::sleep(delay);
                tokio::pin!(sleep);
                tokio::select! {
                    _ = self.shutdown.changed() => {}
                    _ = notified => {
                        shared.take_wake();
                    }
                    _ = &mut sleep => {
                        if is_sync_timer {
                            self.pull_wanted = true;
                        }
                    }
                }
            }
            None => {
                tokio::select! {
                    _ = self.shutdown.changed() => {}
                    _ = notified => {
                        shared.take_wake();
                    }
                }
            }
        }
    }

    /// Returns `(earliest_instant, is_sync_timer)` for the next timer wakeup.
    fn earliest_wakeup(&self) -> (Option<Instant>, bool) {
        if self.conn.is_none() {
            return (self.next_reconnect_at, false);
        }
        match (self.next_unit_deadline, self.next_sync_at) {
            (Some(unit), Some(sync)) => {
                if sync <= unit {
                    (Some(sync), true)
                } else {
                    (Some(unit), false)
                }
            }
            (Some(unit), None) => (Some(unit), false),
            (None, Some(sync)) => (Some(sync), true),
            (None, None) => (None, false),
        }
    }
}

fn claim_mutated(writes: &posthaste_kernel::Writes) -> bool {
    !writes.patches.is_empty()
        || !writes.authored.is_empty()
        || !writes.notices.is_empty()
        || !matches!(writes.journal, posthaste_kernel::JournalWrite::Keep)
}

async fn offload_store<F, T>(shared: &Arc<Shared>, op: F) -> Result<T, DriverError>
where
    F: FnOnce(&KernelStore, &AccountId) -> Result<T, StoreError> + Send + 'static,
    T: Send + 'static,
{
    let store = shared.store.clone();
    let account = shared.account.clone();
    tokio::task::spawn_blocking(move || op(&store, &account))
        .await
        .map_err(|err| DriverError::BlockingTask(err.to_string()))?
        .map_err(DriverError::Store)
}

#[cfg(test)]
mod send_assert {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn handle_is_send() {
        assert_send::<DriverHandle>();
    }
}
