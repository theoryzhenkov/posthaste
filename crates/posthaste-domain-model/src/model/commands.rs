use super::*;

/// Command to add and/or remove keywords on a message.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetKeywordsCommand {
    pub add: BTreeSet<Keyword>,
    pub remove: BTreeSet<Keyword>,
}

impl SetKeywordsCommand {
    /// A keyword named by both `add` and `remove`: the command is
    /// self-contradictory and must be rejected at the boundary.
    pub fn conflicting_keyword(&self) -> Option<&Keyword> {
        self.add.intersection(&self.remove).next()
    }
}

/// Email address with optional display name.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipient {
    pub name: Option<String>,
    pub email: String,
}

/// File attachment payload for an outgoing compose request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageAttachment {
    pub filename: String,
    pub mime_type: String,
    pub content_base64: String,
}

/// Request payload for composing/sending an email.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    pub from: Option<Recipient>,
    pub to: Vec<Recipient>,
    pub cc: Vec<Recipient>,
    pub bcc: Vec<Recipient>,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    #[serde(default)]
    pub attachments: Vec<SendMessageAttachment>,
    /// Originating draft identifier when sending or updating a draft.
    #[serde(default)]
    pub draft_id: Option<String>,
    /// Earliest submission time (RFC 3339) for scheduled/held sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_at: Option<Timestamp>,
    /// Undo-send hold duration in seconds; takes precedence over `send_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_window_seconds: Option<u32>,
}
