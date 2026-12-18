use super::*;

/// User-requested sync mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncMode {
    #[default]
    Incremental,
    FullMetadata,
}

impl SyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incremental => "incremental",
            Self::FullMetadata => "fullMetadata",
        }
    }
}

/// One resource touched by a sync cycle, listed on the `sync.completed` payload.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResourceRef {
    /// Resource family, e.g. `sync`, `mailbox`, `message`.
    pub kind: String,
    /// What happened to it, e.g. `completed`, `refreshed`.
    pub operation: String,
    pub account_id: AccountId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SyncMode>,
}

/// Payload of the `sync.completed` event: the cycle's counters plus the
/// resources it touched.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCompletedPayload {
    pub mailbox_count: usize,
    pub message_count: usize,
    pub deleted_imap_location_count: usize,
    pub deleted_message_count: usize,
    /// Automation events recorded while applying this cycle's batches.
    pub automation_event_count: usize,
    pub trigger: SyncTrigger,
    pub mode: SyncMode,
    pub resources: Vec<SyncResourceRef>,
    /// Error codes from post-commit work that failed after the sync batch
    /// itself committed.
    pub post_commit_errors: Vec<String>,
}
