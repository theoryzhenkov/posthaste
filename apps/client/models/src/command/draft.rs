//! Authored-message draft intents: compose, edit, discard (`L2-authored-mail`).
//!
//! The backend mints `localId` on `compose` and returns it in
//! [`crate::CommandAccepted::local_id`]; edits, sends, and discards address
//! that same `localId` end to end.

use posthaste_domain_model as domain;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Content for [`crate::Command::Compose`]: starts a new local authored draft
/// and returns its backend-minted `localId` in [`crate::CommandAccepted`].
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ComposeIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(as = "crate::mirror::SendMessageRequest")]
    pub content: domain::SendMessageRequest,
}

/// Target + content for [`crate::Command::EditAuthored`]: updates a `Composing`
/// authored draft in place.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct EditAuthoredIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub local_id: String,
    #[ts(as = "crate::mirror::SendMessageRequest")]
    pub content: domain::SendMessageRequest,
}

/// Target for [`crate::Command::DiscardAuthored`]: discards a local authored
/// message (or a remote server-synced draft).
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DiscardAuthoredIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub local_id: String,
}
