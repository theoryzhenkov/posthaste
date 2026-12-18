//! Authored-send control and notice dismissal intents (`L2-authored-mail`,
//! `L2-driver`).

use posthaste_domain_model as domain;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Target for [`crate::Command::RetrySend`]: re-arms a `Failed` or `Uncertain`
/// authored send.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RetrySendIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub local_id: String,
}

/// Target for [`crate::Command::CancelSend`]: cancels a `Held` send back to
/// `Composing` (restoring the draft in place) or discards a `Failed` /
/// `Uncertain` send.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CancelSendIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    pub local_id: String,
}

/// Target for [`crate::Command::DismissNotice`]: deletes one kernel notice.
#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DismissNoticeIntent {
    #[ts(as = "crate::mirror::AccountId")]
    pub account_id: domain::AccountId,
    #[ts(type = "number")]
    pub notice_id: i64,
}
