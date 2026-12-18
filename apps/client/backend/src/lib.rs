//! The client's backend service core: the mail kernel store and companion app
//! store over one WAL SQLite database, per-account kernel drivers, the
//! domain-event bus with the store generation, and the assembly that wires them
//! together. The API layer (queries, commands, SSE, blobs) mounts on
//! [`AppState`] via [`serve`].

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use posthaste_config::TomlConfigRepository;
use posthaste_domain_model::{ConfigError, ServiceError};
use posthaste_domain_service::{ConfigRepository, SecretStore};
use posthaste_kernel_store::{KernelStore, StoreError as KernelStoreError};
use posthaste_observability::{events, ph_info, ph_warn};

mod api;
mod backfill;
mod event_bus;
mod gateway;
mod mock_port;
mod oauth_refresh;
mod paths;
mod secret;
pub mod store;
mod supervisor;

pub use event_bus::{EventBus, DEFAULT_EVENT_CAPACITY};
pub use mock_port::{clear_sync_delay_for_tests, set_sync_delay_for_tests};
pub use paths::{AppPaths, ConnectionInfo, StoreLock};
pub use secret::{keyring_entry_location, SystemSecretStore};
pub use store::{AppStore, AppStoreError};
pub use supervisor::{AccountSupervisor, DEFAULT_POLL_INTERVAL};

/// Marker file name (inside the state root) that requests a quarantine-and-
/// rebuild of the database on the next open; embedding shells write it.
pub const REPAIR_MARKER_FILE: &str = ".repair-requested";

/// Deadline for stopping all account runtimes during shutdown.
pub const SUPERVISOR_STOP_DEADLINE: Duration = Duration::from_secs(5);

/// Summary produced when an unreadable or repair-marked database was
/// quarantined and recreated on open.
#[derive(Clone, Debug)]
pub struct RepairReport {
    pub quarantined_path: PathBuf,
    pub reason: String,
    pub salvaged_accounts: usize,
}

/// Everything the API layer needs: the kernel store, companion app store,
/// config repository, secret store, event bus + generation, and account
/// supervisor. Cheap to clone (all shared handles).
#[derive(Clone)]
pub struct AppState {
    /// The mail kernel SQLite store (four planes + stateless SQL views).
    pub kernel_store: Arc<KernelStore>,
    /// The companion app-plane SQLite store (bodies, FTS5, snooze, rev_log,
    /// role overrides, address book, backfill jobs, read queries).
    pub app_store: Arc<AppStore>,
    /// The TOML config repository (accounts, smart mailboxes, settings).
    pub config: Arc<dyn ConfigRepository>,
    /// OS-keychain-backed secret store.
    pub secret_store: Arc<dyn SecretStore>,
    /// The domain-event bus, store generation, and run id.
    pub events: EventBus,
    /// Per-account kernel drivers: sync scheduling, push, health.
    pub supervisor: Arc<AccountSupervisor>,
    /// Resolved filesystem roots.
    pub paths: AppPaths,
    /// Exclusive advisory lock on the state root, held while the state is
    /// live so no second backend can open the same store. Released by
    /// [`AppState::shutdown`] (or when the last state handle drops).
    pub store_lock: Arc<StoreLock>,
    /// Repair report when the database was quarantined and rebuilt on open.
    pub repair: Option<Arc<RepairReport>>,
}

/// Assembly options. `Default` resolves paths from the environment and uses
/// production intervals and the OS keychain.
pub struct BuildOptions {
    pub paths: AppPaths,
    /// Provider poll interval (the safety net under push).
    pub poll_interval: Duration,
    /// Domain-event broadcast capacity.
    pub event_capacity: usize,
    /// Secret store override (tests inject an in-memory store).
    pub secret_store: Option<Arc<dyn SecretStore>>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            paths: AppPaths::resolve(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            secret_store: None,
        }
    }
}

impl BuildOptions {
    /// Options rooted at explicit directories (tests, embedding hosts).
    pub fn at(paths: AppPaths) -> Self {
        Self {
            paths,
            ..Default::default()
        }
    }
}

/// Assembly failure: config could not load, the store could not open, or the
/// state root is already locked.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("kernel store error: {0}")]
    KernelStore(#[from] KernelStoreError),
    #[error("app store error: {0}")]
    AppStore(#[from] AppStoreError),
    #[error("service error: {0}")]
    Service(#[from] ServiceError),
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the mail store at {path} is in use by another running Posthaste instance")]
    StoreLocked { path: PathBuf },
}

impl AppState {
    /// Assemble the backend service core: acquire the state-root lock, load
    /// config, open the shared SQLite store (kernel + app planes), start
    /// enabled account drivers, and return the live state.
    pub async fn assemble(options: BuildOptions) -> Result<Self, BuildError> {
        let BuildOptions {
            paths,
            poll_interval,
            event_capacity,
            secret_store,
        } = options;

        for dir in [&paths.config_root, &paths.state_root] {
            std::fs::create_dir_all(dir).map_err(|source| BuildError::Io {
                path: dir.clone(),
                source,
            })?;
        }

        let lock_path = paths.lock_path();
        let store_lock = StoreLock::acquire(&lock_path)
            .map_err(|source| BuildError::Io {
                path: lock_path.clone(),
                source,
            })?
            .ok_or_else(|| BuildError::StoreLocked { path: lock_path })?;
        let store_lock = Arc::new(store_lock);

        let config_repo = TomlConfigRepository::open(&paths.config_root)?;
        if config_repo.is_empty() {
            config_repo.initialize_defaults()?;
        }
        let config: Arc<dyn ConfigRepository> = Arc::new(config_repo);

        let (kernel_store, repair) =
            open_kernel_store_with_repair(&paths.db_path(), &paths.state_root)?;
        let kernel_store = Arc::new(kernel_store);
        let app_store = Arc::new(AppStore::open(&kernel_store)?);

        let sources = config.list_sources()?;
        let _ = backfill::ensure_backfill_jobs(config.as_ref(), &app_store);

        let events = EventBus::new(event_capacity);
        let secret_store: Arc<dyn SecretStore> =
            secret_store.unwrap_or_else(|| Arc::new(SystemSecretStore));

        let supervisor = AccountSupervisor::new(
            kernel_store.clone(),
            app_store.clone(),
            config.clone(),
            secret_store.clone(),
            events.clone(),
            poll_interval,
        );
        for source in sources {
            supervisor.start_account(&source).await;
        }

        ph_info!(
            events::DATABASE_OPENED,
            state_root = %paths.state_root.display(),
            account_count = supervisor.account_count(),
            run_id = events.run_id(),
            "backend service core assembled"
        );

        Ok(Self {
            kernel_store,
            app_store,
            config,
            secret_store,
            events,
            supervisor,
            paths,
            store_lock,
            repair: repair.map(Arc::new),
        })
    }

    /// Ordered teardown: stop account runtimes (cooperative, bounded) and
    /// release the state-root lock so a successor can open the store. Idempotent.
    pub async fn shutdown(&self) {
        self.supervisor.stop_all(SUPERVISOR_STOP_DEADLINE).await;
        self.store_lock.release();
    }
}

/// Opens [`KernelStore`], honoring an explicit `.repair-requested` marker or
/// quarantining an unreadable database file and salvaging local planes
/// (`authored_messages`, `patch_*`, `mailbox_requests`) into the fresh store.
fn open_kernel_store_with_repair(
    db_path: &Path,
    state_root: &Path,
) -> Result<(KernelStore, Option<RepairReport>), BuildError> {
    let marker = state_root.join(REPAIR_MARKER_FILE);
    let marker_requested = marker.exists();
    if marker_requested {
        let _ = std::fs::remove_file(&marker);
        if db_path.exists() {
            let report = quarantine_and_reopen(db_path, "repair marker requested")?;
            return Ok(report);
        }
    }

    match KernelStore::open(db_path) {
        Ok((store, _outcome)) => Ok((store, None)),
        Err(KernelStoreError::NewerSchema { found, supported }) => {
            Err(BuildError::KernelStore(KernelStoreError::NewerSchema {
                found,
                supported,
            }))
        }
        Err(err) if db_path.exists() => {
            ph_warn!(
                events::STORE_STARTUP_BODY_CACHE_REPAIR_FAILED,
                error = %err,
                "kernel store failed to open; quarantining and rebuilding"
            );
            quarantine_and_reopen(db_path, &err.to_string())
        }
        Err(err) => Err(BuildError::KernelStore(err)),
    }
}

fn quarantine_and_reopen(
    db_path: &Path,
    reason: &str,
) -> Result<(KernelStore, Option<RepairReport>), BuildError> {
    let stamp = posthaste_domain_model::timestamp_now().unix_timestamp();
    let quarantine_path = db_path.with_extension(format!("sqlite.quarantine-{stamp}"));
    // Attempt best-effort read-only salvage of local work before moving aside.
    let salvaged = KernelStore::salvage_local_planes(db_path).unwrap_or_default();
    if db_path.exists() {
        std::fs::rename(db_path, &quarantine_path).map_err(|source| BuildError::Io {
            path: db_path.to_path_buf(),
            source,
        })?;
    }
    for suffix in ["-wal", "-shm"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let sidecar = PathBuf::from(os);
        if sidecar.exists() {
            let _ = std::fs::remove_file(sidecar);
        }
    }
    let (store, _) = KernelStore::open(db_path)?;
    let mut salvaged_accounts = 0;
    for (account, writes) in salvaged {
        if store.apply_writes(&account, &writes).is_ok() {
            salvaged_accounts += 1;
        }
    }
    Ok((
        store,
        Some(RepairReport {
            quarantined_path: quarantine_path,
            reason: reason.to_string(),
            salvaged_accounts,
        }),
    ))
}

/// A bound API server: the loopback address actually bound (so an ephemeral
/// port request resolves to the real port for the connection-info file) and
/// the serving task.
pub struct ServerHandle {
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    /// Stop serving.
    pub fn abort(&self) {
        self.task.abort();
    }

    /// Wait for the serving task to finish without consuming the handle, so
    /// the caller can still `abort` afterwards.
    pub async fn wait(&mut self) {
        let _ = (&mut self.task).await;
    }

    /// Wait for the serving task to finish.
    pub async fn join(self) {
        let _ = self.task.await;
    }
}

/// Bind the API on loopback and serve `app` over it. `port` 0 requests an
/// ephemeral port; the bound address is on the returned handle.
pub async fn serve_router(app: axum::Router, port: u16) -> std::io::Result<ServerHandle> {
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "API server exited with an error");
        }
    });
    Ok(ServerHandle { addr, task })
}

/// Bind the API on loopback and serve [`router`] over it. `port` 0 requests
/// an ephemeral port; the bound address is on the returned handle. `token`
/// is the session secret every request must present — the caller publishes
/// it through the connection-info file.
pub async fn serve(state: AppState, port: u16, token: String) -> std::io::Result<ServerHandle> {
    serve_router(router(state, token), port).await
}

/// The API router over [`AppState`]: queries, commands, the event stream,
/// and blobs, guarded by the session `token`. Routes are mounted at the root
/// and under `/api`.
pub fn router(state: AppState, token: String) -> axum::Router {
    api::build_router(state, token)
}
