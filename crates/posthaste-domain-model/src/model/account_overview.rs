use super::*;

/// Full persisted configuration for a mail account.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSettings {
    pub id: AccountId,
    pub name: String,
    pub full_name: Option<String>,
    pub signature: Option<String>,
    pub email_patterns: Vec<String>,
    pub driver: AccountDriver,
    pub enabled: bool,
    pub appearance: Option<AccountAppearance>,
    pub transport: AccountTransportSettings,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Runtime health status of a mail account.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountStatus {
    Ready,
    Syncing,
    Degraded,
    AuthError,
    Offline,
    Disabled,
}

/// Current state of the push notification transport for an account.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PushStatus {
    Connected,
    Reconnecting,
    Unsupported,
    Disabled,
}

/// Coarse user-facing phase for a running sync cycle.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncProgressStage {
    Connecting,
    Discovering,
    Planning,
    Fetching,
    Storing,
    Waiting,
}

/// Current user-facing progress for an account sync.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgress {
    pub sync_id: String,
    pub trigger: SyncTrigger,
    pub started_at: Timestamp,
    pub stage: SyncProgressStage,
    pub detail: String,
    pub mailbox_name: Option<String>,
    pub mailbox_index: Option<usize>,
    pub mailbox_count: Option<usize>,
    pub message_count: Option<usize>,
    pub total_count: Option<usize>,
}

/// Volatile runtime state for an account (sync status, push status, last error).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRuntimeOverview {
    pub status: AccountStatus,
    pub push: PushStatus,
    pub last_sync_at: Option<Timestamp>,
    pub last_sync_error: Option<String>,
    pub last_sync_error_code: Option<String>,
    pub sync_progress: Option<SyncProgress>,
}

impl Default for AccountRuntimeOverview {
    fn default() -> Self {
        Self {
            status: AccountStatus::Offline,
            push: PushStatus::Disabled,
            last_sync_at: None,
            last_sync_error: None,
            last_sync_error_code: None,
            sync_progress: None,
        }
    }
}
