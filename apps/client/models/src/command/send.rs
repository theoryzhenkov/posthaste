//! The send intent (`L2-authored-mail`).

use posthaste_domain_model as domain;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Content for [`crate::Command::Send`].
///
/// When `localId` names an existing `Composing` draft, the backend updates its
/// content and transitions that same entity to `Held` (never leaving a twin
/// draft). When `localId` is absent, the backend mints one and returns it in
/// [`crate::CommandAccepted::local_id`] so the caller can cancel or retry the
/// send by that `localId`.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SendIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub local_id: Option<String>,
    #[ts(as = "crate::mirror::SendMessageRequest")]
    pub request: domain::SendMessageRequest,
}
