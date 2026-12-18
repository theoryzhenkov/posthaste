//! Mail-mutation intents: keywords, net mailbox membership deltas, destroy.

use posthaste_domain_model as domain;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Target + keyword change for [`crate::Command::SetKeywords`].
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SetKeywordsIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(as = "crate::mirror::MessageId")]
    pub message_id: domain::MessageId,
    #[ts(as = "crate::mirror::SetKeywordsCommand")]
    pub change: domain::SetKeywordsCommand,
    /// Whether the change joins the account's undo history (absent = true).
    /// The client sends `false` for IMPLICIT gestures — the auto-mark-read on
    /// opening a message — so a deliberate action's toast/shell Undo is never
    /// hijacked by the read-state side effect that follows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub record_undo: Option<bool>,
}

/// Target + net mailbox delta for [`crate::Command::ChangeMailboxes`].
///
/// Only the named additions and removals are applied; untouched mailboxes and
/// labels are preserved across concurrent remote edits (`L2-algebra §1`).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ChangeMailboxesIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(as = "crate::mirror::MessageId")]
    pub message_id: domain::MessageId,
    #[serde(default)]
    #[ts(as = "Vec<crate::mirror::MailboxId>")]
    pub add: Vec<domain::MailboxId>,
    #[serde(default)]
    #[ts(as = "Vec<crate::mirror::MailboxId>")]
    pub remove: Vec<domain::MailboxId>,
}

/// Target for [`crate::Command::Destroy`].
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DestroyMessageIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(as = "crate::mirror::MessageId")]
    pub message_id: domain::MessageId,
}
