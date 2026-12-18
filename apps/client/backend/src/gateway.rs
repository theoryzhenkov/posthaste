//! Per-account provider connector and off-pipeline read helper.
//!
//! Bridges `AccountSettings` + `SecretStore` onto the mail kernel's stateless
//! adapters (`posthaste-jmap`, `posthaste-gmail`, and the in-memory mock port).
//! Non-Gmail IMAP accounts are explicitly refused per `docs/kernel/L1-kernel §8`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use posthaste_domain_model::{
    AccountDriver, AccountSettings, GatewayError, ProviderAuthKind, ProviderKind, ServiceError,
    TransportSecurity as DomainSecurity,
};
use posthaste_domain_service::{SecretResolver, SecretStore};
use posthaste_driver::Connector;
use posthaste_gmail::{
    GmailAdapter, GmailAuth, GmailConfig, GmailIdleSignal, GmailReader,
    TransportSecurity as GmailSecurity,
};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig, JmapPushEvent, JmapReader};
use posthaste_observability::{events, ph_info};
use posthaste_port::{
    Checkpoint, Chunk, Command, FetchedBody, Outcome, Port, Promises, PullError, Unsent,
};
use posthaste_vocab::{BlobId, ProviderId};

use crate::mock_port::{MockBackend, MockPort, MockReader};
use crate::oauth_refresh::RefreshingSecretResolver;

/// Closed sum of provider adapters managed by the backend supervisor.
pub(crate) enum AccountPort {
    Jmap(JmapAdapter),
    Gmail(GmailAdapter),
    Mock(MockPort),
}

impl Port for AccountPort {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        match self {
            Self::Jmap(adapter) => adapter.pull(from).await,
            Self::Gmail(adapter) => adapter.pull(from).await,
            Self::Mock(adapter) => adapter.pull(from).await,
        }
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        match self {
            Self::Jmap(adapter) => adapter.execute(command).await,
            Self::Gmail(adapter) => adapter.execute(command).await,
            Self::Mock(adapter) => adapter.execute(command).await,
        }
    }

    fn promises(&self) -> Promises {
        match self {
            Self::Jmap(adapter) => adapter.promises(),
            Self::Gmail(adapter) => adapter.promises(),
            Self::Mock(adapter) => adapter.promises(),
        }
    }
}

/// Outcome of one push-listener wait (`L2-driver §1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PushWait {
    /// Server reported a state change; caller wakes the driver via `request_pull()`.
    Changed,
    /// Idle / ping interval elapsed or stream closed cleanly; caller loops.
    Continue,
    /// Provider advertises no push transport (stop pushing, rely on sync timer).
    Unsupported,
}

/// Read-only off-pipeline helper for body/blob fetches, compose uploads, and
/// push notifications (`docs/kernel/L2-driver §1`). Never writes base state.
#[derive(Clone)]
pub(crate) enum AccountReader {
    Jmap(Box<JmapReader>),
    Gmail(Arc<tokio::sync::Mutex<GmailReader>>),
    Mock(MockReader),
}

impl AccountReader {
    pub(crate) async fn fetch_body(
        &self,
        provider_id: &ProviderId,
        blob_id: &BlobId,
    ) -> Result<FetchedBody, GatewayError> {
        match self {
            Self::Jmap(reader) => reader
                .fetch_body(provider_id, blob_id)
                .await
                .map_err(|err| GatewayError::Network(err.to_string())),
            Self::Gmail(reader) => reader
                .lock()
                .await
                .fetch_body(provider_id)
                .await
                .map_err(|err| GatewayError::Network(err.to_string())),
            Self::Mock(reader) => reader
                .fetch_body(provider_id)
                .ok_or_else(|| GatewayError::Rejected("mock message not found".to_string())),
        }
    }

    pub(crate) async fn download_blob(&self, blob_id: &BlobId) -> Result<Vec<u8>, GatewayError> {
        match self {
            Self::Jmap(reader) => reader
                .download_blob(blob_id)
                .await
                .map_err(|err| GatewayError::Network(err.to_string())),
            Self::Gmail(_) => Err(GatewayError::Rejected(
                "Gmail attachments are served from cached MIME parts".to_string(),
            )),
            Self::Mock(reader) => reader
                .download_blob(blob_id)
                .ok_or_else(|| GatewayError::Rejected("mock blob not found".to_string())),
        }
    }

    pub(crate) async fn upload_blob(
        &self,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<BlobId, GatewayError> {
        match self {
            Self::Jmap(reader) => reader
                .upload_blob(content_type, bytes)
                .await
                .map_err(|err| GatewayError::Network(err.to_string())),
            Self::Gmail(_) => Err(GatewayError::Rejected(
                "blob upload is only supported for JMAP accounts".to_string(),
            )),
            Self::Mock(reader) => reader
                .upload_blob(bytes)
                .ok_or_else(|| GatewayError::Internal("mock blob upload failed".to_string())),
        }
    }

    pub(crate) async fn wait_push(&self) -> Result<PushWait, String> {
        match self {
            Self::Jmap(reader) => {
                if reader.session().event_source_url.is_none() {
                    return Ok(PushWait::Unsupported);
                }
                match reader
                    .wait_push_event(&["Email", "Mailbox"], 60, Duration::from_secs(90))
                    .await
                {
                    Ok(JmapPushEvent::StateChanged) => Ok(PushWait::Changed),
                    Ok(JmapPushEvent::Eof) => Ok(PushWait::Continue),
                    Err(err) => Err(err.to_string()),
                }
            }
            Self::Gmail(reader) => match reader
                .lock()
                .await
                .idle_once(Duration::from_secs(240))
                .await
            {
                Ok(GmailIdleSignal::Changed) => Ok(PushWait::Changed),
                Ok(GmailIdleSignal::TimedOut) => Ok(PushWait::Continue),
                Err(err) => Err(err.to_string()),
            },
            Self::Mock(reader) => {
                reader.wait_change().await;
                Ok(PushWait::Changed)
            }
        }
    }

    pub(crate) fn supports_push(&self) -> bool {
        match self {
            Self::Jmap(reader) => reader.session().event_source_url.is_some(),
            Self::Gmail(_) | Self::Mock(_) => true,
        }
    }
}

/// Shared slot holding the latest connected [`AccountReader`] for an account.
pub(crate) type ReaderSlot = Arc<Mutex<Option<AccountReader>>>;

/// [`Connector`] used by `posthaste_driver::Driver`: resolves fresh credentials
/// on every reconnect and updates the shared [`ReaderSlot`] for off-pipeline
/// body fetches and push listening.
pub(crate) struct AccountConnector {
    account: AccountSettings,
    secret_store: Arc<dyn SecretStore>,
    reader_slot: ReaderSlot,
    mock_backend: Option<MockBackend>,
}

impl AccountConnector {
    pub(crate) fn new(
        account: AccountSettings,
        secret_store: Arc<dyn SecretStore>,
        reader_slot: ReaderSlot,
    ) -> Self {
        let mock_backend = (account.driver == AccountDriver::Mock).then(MockBackend::new);
        if let Some(mock) = &mock_backend {
            if let Ok(mut guard) = reader_slot.lock() {
                *guard = Some(AccountReader::Mock(mock.reader()));
            }
        }
        Self {
            account,
            secret_store,
            reader_slot,
            mock_backend,
        }
    }
}

impl Connector for AccountConnector {
    type Port = AccountPort;

    async fn connect(&mut self) -> Result<AccountPort, String> {
        match self.account.driver {
            AccountDriver::Mock => {
                let backend = self
                    .mock_backend
                    .get_or_insert_with(MockBackend::new)
                    .clone();
                if let Ok(mut guard) = self.reader_slot.lock() {
                    *guard = Some(AccountReader::Mock(backend.reader()));
                }
                Ok(AccountPort::Mock(backend.port()))
            }
            AccountDriver::Jmap => {
                let cfg = build_jmap_config(&self.account, &self.secret_store)
                    .await
                    .map_err(|err| err.to_string())?;
                ph_info!(
                    events::SUPERVISOR_GATEWAY_CONNECTING,
                    account_id = %self.account.id,
                    driver = "jmap",
                    target_url = cfg.url.as_str(),
                    "connecting JMAP adapter"
                );
                let adapter = JmapAdapter::connect(cfg)
                    .await
                    .map_err(|err| err.to_string())?;
                if let Ok(mut guard) = self.reader_slot.lock() {
                    *guard = Some(AccountReader::Jmap(Box::new(adapter.reader())));
                }
                Ok(AccountPort::Jmap(adapter))
            }
            AccountDriver::ImapSmtp => {
                let cfg = build_gmail_config(&self.account, &self.secret_store)
                    .await
                    .map_err(|err| err.to_string())?;
                ph_info!(
                    events::SUPERVISOR_GATEWAY_CONNECTING,
                    account_id = %self.account.id,
                    driver = "gmail",
                    imap_host = cfg.imap_host.as_str(),
                    "connecting Gmail adapter"
                );
                let reader_cfg = cfg.clone();
                let adapter = GmailAdapter::connect(cfg)
                    .await
                    .map_err(|err| err.to_string())?;
                if let Ok(mut guard) = self.reader_slot.lock() {
                    *guard = Some(AccountReader::Gmail(Arc::new(tokio::sync::Mutex::new(
                        GmailReader::new(reader_cfg),
                    ))));
                }
                Ok(AccountPort::Gmail(adapter))
            }
        }
    }
}

/// Result of a one-shot verification probe (`verifyAccount` query).
pub(crate) struct VerifyProbe {
    pub(crate) identity_email: Option<String>,
    pub(crate) push_supported: bool,
}

/// Connects once with the account's transport and secret, verifies
/// authentication, and drops the connection.
pub(crate) async fn verify_account_connection(
    account: &AccountSettings,
    secret_store: &Arc<dyn SecretStore>,
) -> Result<VerifyProbe, ServiceError> {
    match account.driver {
        AccountDriver::Mock => Ok(VerifyProbe {
            identity_email: Some("mock@example.com".to_string()),
            push_supported: false,
        }),
        AccountDriver::Jmap => {
            let cfg = build_jmap_config(account, secret_store).await?;
            let adapter = JmapAdapter::connect(cfg)
                .await
                .map_err(|err| ServiceError::from(GatewayError::Network(err.to_string())))?;
            let identity_email = account
                .email_patterns
                .first()
                .cloned()
                .or_else(|| account.transport.username.clone());
            let push_supported = adapter.session().event_source_url.is_some();
            Ok(VerifyProbe {
                identity_email,
                push_supported,
            })
        }
        AccountDriver::ImapSmtp => {
            let cfg = build_gmail_config(account, secret_store).await?;
            let identity_email = Some(cfg.sender_email.clone());
            GmailAdapter::connect(cfg)
                .await
                .map_err(|err| ServiceError::from(GatewayError::Network(err.to_string())))?;
            Ok(VerifyProbe {
                identity_email,
                push_supported: true,
            })
        }
    }
}

/// Resolves the account's secret (refreshing OAuth2 access tokens as needed).
async fn resolve_secret(
    account: &AccountSettings,
    secret_store: &Arc<dyn SecretStore>,
) -> Result<String, ServiceError> {
    let secret_ref = account.transport.secret_ref.clone().ok_or_else(|| {
        ServiceError::from(GatewayError::Rejected(
            "missing account secret reference".to_string(),
        ))
    })?;
    let resolver = RefreshingSecretResolver::for_account(
        account.transport.auth.clone(),
        secret_ref,
        Arc::clone(secret_store),
    );
    resolver.resolve_secret().await.map_err(ServiceError::from)
}

async fn build_jmap_config(
    account: &AccountSettings,
    secret_store: &Arc<dyn SecretStore>,
) -> Result<JmapConfig, ServiceError> {
    let url = account
        .transport
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            ServiceError::from(GatewayError::Rejected("missing JMAP base URL".into()))
        })?;
    let secret = resolve_secret(account, secret_store).await?;
    let username = account
        .transport
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let auth = match username {
        Some(user) => JmapAuth::Basic {
            username: user.to_string(),
            password: secret,
        },
        None => JmapAuth::Bearer(secret),
    };
    let mut cfg = JmapConfig::new(url, auth);
    cfg.sender_email = account.email_patterns.first().cloned();
    cfg.sender_name.clone_from(&account.full_name);
    Ok(cfg)
}

async fn build_gmail_config(
    account: &AccountSettings,
    secret_store: &Arc<dyn SecretStore>,
) -> Result<GmailConfig, ServiceError> {
    if !is_gmail_account(account) {
        return Err(ServiceError::from(GatewayError::Rejected(
            "non-Gmail IMAP accounts are not supported yet (only JMAP and Gmail IMAP/SMTP are supported by the mail kernel)"
                .to_string(),
        )));
    }
    let secret = resolve_secret(account, secret_store).await?;
    let username = account
        .transport
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            ServiceError::from(GatewayError::Rejected("missing IMAP username".to_string()))
        })?
        .to_string();
    let auth = match account.transport.auth {
        ProviderAuthKind::OAuth2 => GmailAuth::OAuth2,
        ProviderAuthKind::Password | ProviderAuthKind::AppPassword => GmailAuth::Password,
    };
    let mut cfg = GmailConfig::gmail(username.clone(), secret, auth);
    cfg.sender_email = account.email_patterns.first().cloned().unwrap_or(username);
    cfg.sender_name.clone_from(&account.full_name);
    if let Some(imap) = &account.transport.imap {
        cfg.imap_host.clone_from(&imap.host);
        cfg.imap_port = imap.port;
        cfg.imap_security = map_security(&imap.security);
    }
    if let Some(smtp) = &account.transport.smtp {
        cfg.smtp_host.clone_from(&smtp.host);
        cfg.smtp_port = smtp.port;
        cfg.smtp_security = map_security(&smtp.security);
    }
    Ok(cfg)
}

fn is_gmail_account(account: &AccountSettings) -> bool {
    if account.transport.provider_kind() == ProviderKind::Gmail {
        return true;
    }
    account
        .transport
        .imap
        .as_ref()
        .is_some_and(|imap| imap.host.to_ascii_lowercase().contains("gmail"))
}

fn map_security(security: &DomainSecurity) -> GmailSecurity {
    match security {
        DomainSecurity::Tls => GmailSecurity::Tls,
        DomainSecurity::StartTls => GmailSecurity::StartTls,
        DomainSecurity::Plain => GmailSecurity::Plain,
    }
}
