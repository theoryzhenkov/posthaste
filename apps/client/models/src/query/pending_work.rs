//! The pending-work family: typed view of the kernel's local planes —
//! authored sends in flight/held/failed/uncertain, pending message patches,
//! pending mailbox requests, and dismissible notices (`L1-backend §6, §8`).

use posthaste_domain_model as domain;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Read all pending kernel work and notices — optionally scoped to one account.
#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingWorkQuery {
    #[serde(default)]
    #[ts(optional = nullable, as = "Option<crate::mirror::AccountId>")]
    pub account_id: Option<domain::AccountId>,
}

/// State of an active authored send (excluding `Composing` drafts and
/// `Delivered` sends awaiting Sent-copy retirement).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum AuthoredSendState {
    Held,
    Sending,
    Uncertain,
    Failed,
}

/// One active authored send in the outbox.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingAuthoredRow {
    pub local_id: String,
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub state: AuthoredSendState,
    pub subject: String,
    pub to: Vec<String>,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Scheduled wall-clock send time (RFC 3339), when the hold is wall-clock
    /// based (`When::At`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(as = "Option<String>")]
    pub send_at: Option<domain::Timestamp>,
}

/// Whether a pending patch targets a remote provider message or an authored
/// message awaiting Sent-copy adoption.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum PatchTargetKind {
    Remote,
    Authored,
}

/// Coarse description of what a pending message patch changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum PendingPatchKind {
    ChangeKeywords,
    ChangeMailboxes,
    Change,
    Destroy,
}

/// One pending message patch awaiting provider convergence.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingPatchRow {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub target_kind: PatchTargetKind,
    pub target_id: String,
    pub kind: PendingPatchKind,
    pub attempts: u32,
}

/// Kind of a pending mailbox mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum MailboxRequestKind {
    Create,
    Rename,
    Delete,
}

/// One pending mailbox create/rename/delete request.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingMailboxRequestRow {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(type = "number")]
    pub request_id: u64,
    pub kind: MailboxRequestKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<crate::mirror::MailboxId>")]
    pub mailbox_id: Option<domain::MailboxId>,
    pub attempts: u32,
}

/// One user-facing kernel notice (rejected/exhausted change, send, or mailbox
/// request), dismissible via [`crate::Command::DismissNotice`].
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct NoticeRow {
    #[ts(type = "number")]
    pub id: i64,
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub kind: String,
    pub message: String,
}

/// Typed pending work and notices across all scoped accounts.
#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PendingWorkResult {
    pub authored: Vec<PendingAuthoredRow>,
    pub patches: Vec<PendingPatchRow>,
    pub mailbox_requests: Vec<PendingMailboxRequestRow>,
    pub notices: Vec<NoticeRow>,
}
