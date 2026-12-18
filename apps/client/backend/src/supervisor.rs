//! Account supervisor: thin lifecycle manager over `posthaste_driver::Driver`.
//!
//! Each enabled account owns:
//! 1. One sequential [`posthaste_driver::Driver`] loop (`L2-driver §2`),
//! 2. One read-only push listener (`L2-driver §1`) that only calls
//!    `DriverHandle::request_pull()`,
//! 3. One snapshot observer that indexes FTS/address-book updates and publishes
//!    generation bumps onto [`EventBus`].
//!
//! Account health (`AccountRuntimeOverview`) is derived directly from
//! `DriverHandle::snapshot()` rather than maintained across scattered writers
//! (`L1-backend §5`, closes `K13`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthaste_algebra::{Delta, MessageState};
use posthaste_config::{ConfigRepository, SecretStore};
use posthaste_domain_model::{
    AccountId, AccountRuntimeOverview, AccountSettings, AccountStatus, DomainEvent, GatewayError,
    MailboxRole, PushStatus, ServiceError, SyncMode, SyncProgress, SyncProgressStage, SyncTrigger,
    EVENT_TOPIC_ACCOUNT_UPDATED, EVENT_TOPIC_MESSAGE_UPDATED, EVENT_TOPIC_SYNC_COMPLETED,
};
use posthaste_driver::{
    Driver, DriverConfig, DriverHandle, DriverSnapshot, DriverState, DriverTask,
};
use posthaste_kernel::{UserEvent, Writes};
use posthaste_kernel_store::{KernelStore, UserError};
use posthaste_observability::{events, ph_info, ph_warn};
use posthaste_planner::UserChange;
use posthaste_vocab::{Clocks, Instant, MessageRef};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use crate::backfill;
use crate::event_bus::EventBus;
use crate::gateway::{AccountConnector, AccountReader, PushWait, ReaderSlot};
use crate::store::AppStore;

/// Default periodic sync cadence (the safety net under push).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

const PUSH_DISABLED: u8 = 0;
const PUSH_CONNECTED: u8 = 1;
const PUSH_RECONNECTING: u8 = 2;
const PUSH_UNSUPPORTED: u8 = 3;

struct AccountRuntime {
    handle: DriverHandle,
    driver_task: DriverTask,
    observer_task: JoinHandle<()>,
    push_task: JoinHandle<()>,
    reader_slot: ReaderSlot,
    push_status: Arc<AtomicU8>,
    sync_cycles: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
}

/// Thin lifecycle supervisor for per-account kernel drivers (`L1-backend §5`).
pub struct AccountSupervisor {
    kernel_store: Arc<KernelStore>,
    app_store: Arc<AppStore>,
    config: Arc<dyn ConfigRepository>,
    secret_store: Arc<dyn SecretStore>,
    events: EventBus,
    poll_interval: Duration,
    runtimes: AsyncMutex<HashMap<AccountId, AccountRuntime>>,
    count: AtomicU64,
    scheduler_shutdown: watch::Sender<bool>,
    scheduler_task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl AccountSupervisor {
    pub fn new(
        kernel_store: Arc<KernelStore>,
        app_store: Arc<AppStore>,
        config: Arc<dyn ConfigRepository>,
        secret_store: Arc<dyn SecretStore>,
        events: EventBus,
        poll_interval: Duration,
    ) -> Arc<Self> {
        let (scheduler_shutdown, shutdown_rx) = watch::channel(false);
        let sup = Arc::new(Self {
            kernel_store,
            app_store,
            config,
            secret_store,
            events,
            poll_interval,
            runtimes: AsyncMutex::new(HashMap::new()),
            count: AtomicU64::new(0),
            scheduler_shutdown,
            scheduler_task: AsyncMutex::new(None),
        });
        let bg = Arc::clone(&sup);
        let task = tokio::spawn(async move {
            run_background_scheduler(bg, shutdown_rx).await;
        });
        if let Ok(mut guard) = sup.scheduler_task.try_lock() {
            *guard = Some(task);
        }
        sup
    }

    /// Number of currently running account drivers.
    pub fn account_count(&self) -> usize {
        self.count.load(Ordering::Acquire) as usize
    }

    /// Starts one account's driver, snapshot observer, and push listener.
    /// Disabled accounts are skipped. Replaces any existing runtime for the id.
    pub async fn start_account(&self, account: &AccountSettings) {
        self.stop_account(&account.id).await;
        if !account.enabled {
            return;
        }

        let reader_slot: ReaderSlot = Arc::new(Mutex::new(None));
        let connector = AccountConnector::new(
            account.clone(),
            self.secret_store.clone(),
            reader_slot.clone(),
        );
        let driver_config = DriverConfig {
            sync_interval: Some(self.poll_interval),
            ..DriverConfig::default()
        };
        let (handle, driver_task) = Driver::spawn(
            account.id.clone(),
            self.kernel_store.clone(),
            connector,
            driver_config,
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let push_status = Arc::new(AtomicU8::new(PUSH_RECONNECTING));
        let (sync_cycles, _) = watch::channel(0u64);

        let observer_task = spawn_snapshot_observer(ObserverArgs {
            account: account.clone(),
            handle: handle.clone(),
            kernel_store: self.kernel_store.clone(),
            app_store: self.app_store.clone(),
            config: self.config.clone(),
            events: self.events.clone(),
            sync_cycles: sync_cycles.clone(),
            shutdown: shutdown_rx.clone(),
        });
        let push_task = spawn_push_listener(
            account.id.clone(),
            handle.clone(),
            reader_slot.clone(),
            push_status.clone(),
            shutdown_rx,
        );

        let mut runtimes = self.runtimes.lock().await;
        runtimes.insert(
            account.id.clone(),
            AccountRuntime {
                handle,
                driver_task,
                observer_task,
                push_task,
                reader_slot,
                push_status,
                sync_cycles,
                shutdown_tx,
            },
        );
        self.count.store(runtimes.len() as u64, Ordering::Release);
        ph_info!(
            events::SUPERVISOR_ACCOUNT_RUNTIME_STARTED,
            account_id = %account.id,
            "account kernel driver started"
        );
    }

    /// Stops one account's driver and helper tasks cleanly.
    pub async fn stop_account(&self, account_id: &AccountId) {
        let runtime = {
            let mut runtimes = self.runtimes.lock().await;
            let removed = runtimes.remove(account_id);
            self.count.store(runtimes.len() as u64, Ordering::Release);
            removed
        };
        if let Some(rt) = runtime {
            stop_runtime(rt, Duration::from_secs(3)).await;
        }
    }

    /// Restarts an account's driver with updated settings or credentials.
    pub async fn restart_account(&self, account: &AccountSettings) {
        self.start_account(account).await;
    }

    /// Stops all running account drivers and the shared background scheduler.
    pub async fn stop_all(&self, deadline: Duration) {
        let _ = self.scheduler_shutdown.send(true);
        let task = self.scheduler_task.lock().await.take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(deadline, task).await;
        }
        let all: Vec<AccountRuntime> = {
            let mut runtimes = self.runtimes.lock().await;
            self.count.store(0, Ordering::Release);
            runtimes.drain().map(|(_, rt)| rt).collect()
        };
        for rt in all {
            stop_runtime(rt, deadline).await;
        }
    }

    /// Returns the live [`DriverHandle`] for a running account, if any.
    pub async fn handle(&self, account_id: &AccountId) -> Option<DriverHandle> {
        self.runtimes
            .lock()
            .await
            .get(account_id)
            .map(|rt| rt.handle.clone())
    }

    /// Commits a user event in one SQLite transaction (`L2-driver §3`), wakes
    /// the account driver if running, and bumps [`EventBus`]. Works even when
    /// the account is stopped or offline.
    pub async fn submit_user(
        &self,
        account_id: &AccountId,
        event: UserEvent,
    ) -> Result<(Writes, u64), UserError> {
        let maybe_handle = self.handle(account_id).await;
        let writes = match maybe_handle {
            Some(handle) => handle.submit_user_async(event).await?.0,
            None => {
                let store = self.kernel_store.clone();
                let account = account_id.clone();
                let cfg = posthaste_kernel::Config {
                    planner: DriverConfig::default().planner,
                    send: DriverConfig::default().send,
                    tier: posthaste_port::Tier::Linearizable,
                };
                let now = Clocks {
                    mono: Instant::from_nanos(0),
                    wall: posthaste_domain_model::timestamp_now(),
                };
                tokio::task::spawn_blocking(move || store.run_user(&account, event, &cfg, &now))
                    .await
                    .map_err(|err| {
                        posthaste_kernel_store::StoreError::Corrupt(format!(
                            "blocking run_user failed: {err}"
                        ))
                    })??
            }
        };
        let generation = self.events.bump();
        Ok((writes, generation))
    }

    /// Returns the account's off-pipeline read helper for lazy body/blob
    /// fetches and compose attachment uploads (`L2-driver §1`).
    pub(crate) async fn reader(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountReader, ServiceError> {
        let slot = {
            let runtimes = self.runtimes.lock().await;
            runtimes.get(account_id).map(|rt| rt.reader_slot.clone())
        };
        let Some(slot) = slot else {
            return Err(ServiceError::from(GatewayError::Unavailable(format!(
                "account {} is not running",
                account_id.as_str()
            ))));
        };
        slot.lock().ok().and_then(|g| g.clone()).ok_or_else(|| {
            ServiceError::from(GatewayError::Unavailable(format!(
                "account {} is not connected",
                account_id.as_str()
            )))
        })
    }

    /// Requests a non-blocking pull wake on a running account.
    pub async fn trigger_account_sync(
        &self,
        account_id: &AccountId,
        _trigger: SyncTrigger,
    ) -> Result<(), ServiceError> {
        if let Some(handle) = self.handle(account_id).await {
            handle.request_pull();
        }
        Ok(())
    }

    /// Requests a pull and waits (up to 30s) until a pull completes and the
    /// driver settles back to `Idle` (or reports an offline error).
    pub async fn sync_account(&self, account_id: &AccountId) -> Result<(), ServiceError> {
        self.sync_account_with_mode(account_id, SyncMode::Incremental)
            .await
    }

    /// Triggers a pull (delta or full) and waits until the cycle settles.
    pub async fn sync_account_with_mode(
        &self,
        account_id: &AccountId,
        mode: SyncMode,
    ) -> Result<(), ServiceError> {
        let (handle, mut cycles_rx) = {
            let runtimes = self.runtimes.lock().await;
            let Some(rt) = runtimes.get(account_id) else {
                return Err(ServiceError::from(GatewayError::Unavailable(format!(
                    "account {} is not running",
                    account_id.as_str()
                ))));
            };
            (rt.handle.clone(), rt.sync_cycles.subscribe())
        };
        let mut rx = handle.subscribe();
        let before_pull = rx.borrow().pull_count;
        handle.reconnect();
        handle.request_pull();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let snap = rx.borrow().clone();
            let observed_cycles = *cycles_rx.borrow();
            if snap.pull_count > before_pull
                && snap.state == DriverState::Idle
                && observed_cycles >= snap.pull_count
            {
                self.events.publish(&[DomainEvent {
                    seq: 0,
                    account_id: account_id.clone(),
                    topic: EVENT_TOPIC_SYNC_COMPLETED.to_string(),
                    occurred_at: posthaste_domain_model::timestamp_now(),
                    mailbox_id: None,
                    message_id: None,
                    payload: serde_json::json!({ "mode": mode.as_str() }),
                }]);
                return Ok(());
            }
            if let DriverState::Offline { last_error, .. } = snap.state {
                return Err(ServiceError::from(GatewayError::Network(
                    last_error.unwrap_or_else(|| "account offline".to_string()),
                )));
            }
            let wait = tokio::time::timeout_at(deadline, async {
                tokio::select! {
                    r = rx.changed() => r.is_ok(),
                    r = cycles_rx.changed() => r.is_ok(),
                }
            })
            .await;
            match wait {
                Ok(true) => {}
                Ok(false) => {
                    return Err(ServiceError::from(GatewayError::Network(
                        "account stopped during sync".to_string(),
                    )));
                }
                Err(_) => {
                    return Err(ServiceError::from(GatewayError::Network(
                        "sync timed out".to_string(),
                    )));
                }
            }
        }
    }

    /// Number of completed pull cycles observed for `account_id`.
    pub async fn sync_cycle_count(&self, account_id: &AccountId) -> u64 {
        self.runtimes
            .lock()
            .await
            .get(account_id)
            .map(|rt| *rt.sync_cycles.borrow())
            .unwrap_or(0)
    }

    /// Runtime health overview for one account, derived directly from its
    /// driver snapshot (`L1-backend §5`).
    pub async fn runtime_overview(&self, account_id: &AccountId) -> AccountRuntimeOverview {
        let runtimes = self.runtimes.lock().await;
        match runtimes.get(account_id) {
            Some(rt) => derive_overview(
                &rt.handle.snapshot(),
                rt.push_status.load(Ordering::Acquire),
            ),
            None => AccountRuntimeOverview::default(),
        }
    }

    /// Runtime health overviews for all running accounts.
    pub async fn runtime_overviews(&self) -> BTreeMap<String, AccountRuntimeOverview> {
        let runtimes = self.runtimes.lock().await;
        runtimes
            .iter()
            .map(|(id, rt)| {
                (
                    id.as_str().to_string(),
                    derive_overview(
                        &rt.handle.snapshot(),
                        rt.push_status.load(Ordering::Acquire),
                    ),
                )
            })
            .collect()
    }
}

fn derive_overview(snap: &DriverSnapshot, push_code: u8) -> AccountRuntimeOverview {
    let status = match &snap.state {
        DriverState::Starting | DriverState::Pulling => AccountStatus::Syncing,
        DriverState::Executing | DriverState::Idle => {
            if snap.last_pull.is_some() {
                AccountStatus::Ready
            } else {
                AccountStatus::Syncing
            }
        }
        DriverState::Offline { last_error, .. } => {
            if last_error
                .as_deref()
                .is_some_and(|e| e.contains("401") || e.contains("403") || e.contains("auth"))
            {
                AccountStatus::AuthError
            } else if snap.last_pull.is_some() {
                AccountStatus::Degraded
            } else {
                AccountStatus::Offline
            }
        }
        DriverState::Stopped => AccountStatus::Offline,
    };
    let push = match push_code {
        PUSH_CONNECTED => PushStatus::Connected,
        PUSH_RECONNECTING => PushStatus::Reconnecting,
        PUSH_UNSUPPORTED => PushStatus::Unsupported,
        _ => PushStatus::Disabled,
    };
    let sync_progress = match &snap.state {
        DriverState::Starting => Some(SyncProgress {
            sync_id: format!("gen-{}", snap.generation),
            trigger: SyncTrigger::Startup,
            started_at: posthaste_domain_model::timestamp_now(),
            stage: SyncProgressStage::Connecting,
            detail: "Connecting".to_string(),
            mailbox_name: None,
            mailbox_index: None,
            mailbox_count: None,
            message_count: None,
            total_count: None,
        }),
        DriverState::Pulling => Some(SyncProgress {
            sync_id: format!("gen-{}", snap.generation),
            trigger: SyncTrigger::Manual,
            started_at: posthaste_domain_model::timestamp_now(),
            stage: SyncProgressStage::Fetching,
            detail: "Syncing mail".to_string(),
            mailbox_name: None,
            mailbox_index: None,
            mailbox_count: None,
            message_count: None,
            total_count: None,
        }),
        _ => None,
    };
    AccountRuntimeOverview {
        status,
        push,
        last_sync_at: snap.last_pull,
        last_sync_error: snap.last_error.clone(),
        last_sync_error_code: None,
        sync_progress,
    }
}

async fn stop_runtime(rt: AccountRuntime, deadline: Duration) {
    let _ = rt.shutdown_tx.send(true);
    rt.handle.shutdown();
    rt.push_task.abort();
    let _ = tokio::time::timeout(deadline, rt.driver_task.join()).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), rt.observer_task).await;
}

struct ObserverArgs {
    account: AccountSettings,
    handle: DriverHandle,
    kernel_store: Arc<KernelStore>,
    app_store: Arc<AppStore>,
    config: Arc<dyn ConfigRepository>,
    events: EventBus,
    sync_cycles: watch::Sender<u64>,
    shutdown: watch::Receiver<bool>,
}

fn spawn_snapshot_observer(args: ObserverArgs) -> JoinHandle<()> {
    let ObserverArgs {
        account,
        handle,
        kernel_store,
        app_store,
        config,
        events,
        sync_cycles,
        mut shutdown,
    } = args;
    tokio::spawn(async move {
        let mut rx = handle.subscribe();
        let mut last_gen = 0u64;
        let mut last_pull_count = 0u64;
        let mut known_ids: BTreeSet<posthaste_vocab::ProviderId> = kernel_store
            .base_message_ids(&account.id)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut optimized = false;
        let mut first_pass = true;

        loop {
            if !first_pass {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
            first_pass = false;

            let snap = rx.borrow().clone();
            let pull_advanced = snap.pull_count > last_pull_count;
            if pull_advanced {
                last_pull_count = snap.pull_count;
                let store = app_store.clone();
                let kstore = kernel_store.clone();
                let aid = account.id.clone();
                let should_opt = !optimized;
                let current_ids = tokio::task::spawn_blocking(move || {
                    let _ = store.sync_fts(&aid);
                    let _ = store.sync_addresses_from_base(&aid);
                    if should_opt {
                        let _ = store.optimize();
                    }
                    kstore.base_message_ids(&aid).unwrap_or_default()
                })
                .await
                .unwrap_or_default();
                optimized = true;

                let current_set: BTreeSet<_> = current_ids.into_iter().collect();
                let arrived: BTreeSet<_> = current_set.difference(&known_ids).cloned().collect();
                let had_initial = !known_ids.is_empty();
                known_ids = current_set;
                sync_cycles.send_replace(last_pull_count);

                if had_initial && !arrived.is_empty() {
                    if let Ok(settings) = config.get_app_settings() {
                        backfill::run_arrival_rules(
                            &account.id,
                            &account.name,
                            &arrived,
                            &settings.automation_rules,
                            &app_store,
                            &handle,
                            &events,
                        )
                        .await;
                    }
                }
            }

            if snap.generation > last_gen {
                last_gen = snap.generation;
                events.publish(&[DomainEvent {
                    seq: 0,
                    account_id: account.id.clone(),
                    topic: if pull_advanced {
                        EVENT_TOPIC_MESSAGE_UPDATED.to_string()
                    } else {
                        EVENT_TOPIC_ACCOUNT_UPDATED.to_string()
                    },
                    occurred_at: posthaste_domain_model::timestamp_now(),
                    mailbox_id: None,
                    message_id: None,
                    payload: serde_json::json!({ "generation": snap.generation }),
                }]);
            }
        }
    })
}

fn spawn_push_listener(
    account_id: AccountId,
    handle: DriverHandle,
    reader_slot: ReaderSlot,
    push_status: Arc<AtomicU8>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            if *shutdown.borrow() {
                break;
            }
            let reader = reader_slot.lock().ok().and_then(|g| g.clone());
            let Some(reader) = reader else {
                push_status.store(PUSH_RECONNECTING, Ordering::Release);
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
                }
            };
            if !reader.supports_push() {
                push_status.store(PUSH_UNSUPPORTED, Ordering::Release);
                let _ = shutdown.changed().await;
                break;
            }
            push_status.store(PUSH_CONNECTED, Ordering::Release);
            tokio::select! {
                _ = shutdown.changed() => break,
                res = reader.wait_push() => {
                    match res {
                        Ok(PushWait::Changed) => {
                            backoff = Duration::from_secs(1);
                            handle.request_pull();
                        }
                        Ok(PushWait::Continue) => {
                            backoff = Duration::from_secs(1);
                        }
                        Ok(PushWait::Unsupported) => {
                            push_status.store(PUSH_UNSUPPORTED, Ordering::Release);
                            let _ = shutdown.changed().await;
                            break;
                        }
                        Err(err) => {
                            push_status.store(PUSH_RECONNECTING, Ordering::Release);
                            ph_warn!(
                                events::SUPERVISOR_SYNC_FAILED,
                                account_id = %account_id,
                                error = %err,
                                "push listener disconnected; backing off"
                            );
                            tokio::select! {
                                _ = shutdown.changed() => break,
                                _ = tokio::time::sleep(backoff) => {}
                            }
                            backoff = (backoff * 2).min(Duration::from_secs(60));
                        }
                    }
                }
            }
        }
        push_status.store(PUSH_DISABLED, Ordering::Release);
    })
}

async fn run_background_scheduler(
    supervisor: Arc<AccountSupervisor>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {}
        }
        if *shutdown.borrow() {
            break;
        }
        drain_due_snoozes(&supervisor).await;
        drain_backfills(&supervisor).await;
    }
}

async fn drain_due_snoozes(supervisor: &AccountSupervisor) {
    let now_unix = posthaste_domain_model::timestamp_now().unix_timestamp();
    let app_store = supervisor.app_store.clone();
    let due = tokio::task::spawn_blocking(move || app_store.due_snoozes(now_unix))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    for item in due {
        let app_store = supervisor.app_store.clone();
        let aid = item.account_id.clone();
        let mailboxes = tokio::task::spawn_blocking(move || app_store.query_mailbox_counts(&aid))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let inbox = mailboxes
            .iter()
            .find(|m| m.role == Some(MailboxRole::Inbox))
            .map(|m| m.id.clone());
        let snooze = mailboxes
            .iter()
            .find(|m| m.role == Some(MailboxRole::Snooze))
            .map(|m| m.id.clone());
        let Some(inbox_id) = inbox else {
            continue;
        };
        let add_boxes = BTreeSet::from([inbox_id]);
        let mut rem_boxes = BTreeSet::new();
        if let Some(snooze_id) = snooze {
            if !add_boxes.contains(&snooze_id) {
                rem_boxes.insert(snooze_id);
            }
        }
        let Ok(delta) = Delta::new(
            MessageState {
                mailboxes: add_boxes,
                keywords: BTreeSet::new(),
            },
            MessageState {
                mailboxes: rem_boxes,
                keywords: BTreeSet::new(),
            },
        ) else {
            continue;
        };
        if supervisor
            .submit_user(
                &item.account_id,
                UserEvent::Change(UserChange::Change {
                    targets: vec![MessageRef::Remote(item.provider_id.clone())],
                    delta,
                }),
            )
            .await
            .is_ok()
        {
            let store = supervisor.app_store.clone();
            let aid = item.account_id.clone();
            let pid = item.provider_id.clone();
            let _ = tokio::task::spawn_blocking(move || store.clear_snooze(&aid, &pid)).await;
        }
    }
}

async fn drain_backfills(supervisor: &AccountSupervisor) {
    let config = supervisor.config.clone();
    let (sources, rules) = match tokio::task::spawn_blocking(move || {
        let sources = config.list_sources()?;
        let rules = config.get_app_settings()?.automation_rules;
        Ok::<_, posthaste_domain_model::ConfigError>((sources, rules))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => return,
    };
    if rules.is_empty() {
        return;
    }
    for source in sources.into_iter().filter(|s| s.enabled) {
        if supervisor.sync_cycle_count(&source.id).await == 0 {
            continue;
        }
        let _ = backfill::process_account_backfill(
            &source.id,
            &source.name,
            &rules,
            &supervisor.app_store,
            supervisor,
            &supervisor.events,
        )
        .await;
    }
}
