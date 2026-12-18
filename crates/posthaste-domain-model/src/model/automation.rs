use super::*;

/// Account-level automation rule evaluated on arrival/change or manual backfill.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub triggers: Vec<AutomationTrigger>,
    pub condition: MailQueryRule,
    pub actions: Vec<AutomationAction>,
    pub backfill: bool,
}

/// Event types that can cause an automation rule to run.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationTrigger {
    MessageArrived,
    MessageChanged,
    Manual,
}

/// Supported effects for automation rules.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum AutomationAction {
    ApplyTag { tag: String },
    RemoveTag { tag: String },
    MarkRead,
    MarkUnread,
    Flag,
    Unflag,
    MoveToMailbox { mailbox_id: MailboxId },
}
