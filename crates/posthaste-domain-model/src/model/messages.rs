use super::*;

/// Metadata for a locally-cached raw MIME message file.
///
/// @spec docs/L1-sync#sync-loop
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RawMessageRef {
    pub path: String,
    pub sha256: String,
    pub size: i64,
    pub mime_type: String,
    pub fetched_at: Timestamp,
}

/// Lightweight mailbox view for sidebar and list endpoints.
///
/// @spec docs/L1-api#navigation
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MailboxSummary {
    pub id: MailboxId,
    pub name: String,
    pub role: Option<MailboxRole>,
    pub unread_emails: i64,
    pub total_emails: i64,
}

/// Message metadata for list views (no body content).
///
/// @spec docs/L1-api#conversations-and-messages
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageSummary {
    pub id: MessageId,
    pub source_id: AccountId,
    pub source_name: String,
    pub source_thread_id: ThreadId,
    pub conversation_id: ConversationId,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_email: Option<String>,
    pub to: Vec<Recipient>,
    /// Carbon-copy recipients. Kept beside [`to`] on the SUMMARY rather than
    /// the detail so the message list and the detail pane project ONE
    /// recipient field set: a field can be shown as a list column or as a
    /// detail row without two divergent derivations.
    ///
    /// Empty for most mail, and omitted from the wire when empty, so a
    /// list-query page pays nothing for the rows that have none.
    ///
    /// [`to`]: Self::to
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<Recipient>,
    /// Blind-carbon-copy recipients. Almost always EMPTY on received mail:
    /// delivering MTAs strip `Bcc` by design, so a value here means the
    /// message is one the user sent (with a provider that preserved the
    /// header on the Sent copy) or an unsent draft. Consumers must treat
    /// permanent absence as normal, never as missing data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bcc: Vec<Recipient>,
    /// `Reply-To` addresses, when the sender nominated somewhere other than
    /// `From` for replies (mailing lists; no-reply senders naming a real
    /// contact). Empty when the header is absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<Recipient>,
    pub preview: Option<String>,
    pub received_at: Timestamp,
    pub has_attachment: bool,
    pub is_read: bool,
    pub is_flagged: bool,
    pub mailbox_ids: Vec<MailboxId>,
    pub keywords: BTreeSet<Keyword>,
    /// Per-message authority-state version (IMAP per-message `max(modseq)`);
    /// `None` for providers without a per-message version (JMAP, mock/local).
    /// The client replica uses it as a staleness guard on base ingest: a base
    /// whose `version` is strictly older than the held one is rejected, so a
    /// late provider re-serve can't clobber a confirmed optimistic mutation
    /// (flicker Bug 1b). Absent ⇒ unguarded.
    /// @spec docs/eph/DESIGN-L2-message-authority-version
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    /// This message's RFC822 `Message-ID`, when known. With [`in_reply_to`] it
    /// lets the conversation view build a real reply tree (match a reply's
    /// `in_reply_to` to its parent's `rfc_message_id`). `None` for providers/
    /// messages without one.
    ///
    /// [`in_reply_to`]: Self::in_reply_to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rfc_message_id: Option<String>,
    /// The `Message-ID` this message is a reply to (its `In-Reply-To` header),
    /// i.e. the parent in the reply tree. `None` for thread roots / messages
    /// without the header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    /// Stable `X-Posthaste-Draft-Id` when this list row is a draft this client
    /// saved; `None` otherwise. Surfaced on the summary (not just the detail) so
    /// a list-row discard carries the stable id (D131) — the id survives the
    /// provider id rotation a JMAP autosave causes, so the discard never targets
    /// a stale rotating Email id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
}

/// Column by which message lists can be sorted.
///
/// @spec docs/L1-api#cursor-pagination
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum MessageSortField {
    #[default]
    Date,
    From,
    Subject,
    Source,
    Flagged,
    Attachment,
}

/// Opaque seek-pagination cursor for message lists.
///
/// @spec docs/L1-api#cursor-pagination
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageCursor {
    pub sort_value: String,
    pub source_id: AccountId,
    pub message_id: MessageId,
}

/// A single page of message summaries with an optional cursor for the next page.
///
/// @spec docs/L1-api#cursor-pagination
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessagePage {
    pub items: Vec<MessageSummary>,
    pub next_cursor: Option<MessageCursor>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConversationRef {
    pub conversation_id: ConversationId,
    pub conversation_token: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageSummaryState {
    #[serde(flatten)]
    pub summary: MessageSummary,
    pub conversation_ref: ConversationRef,
    pub body_token: Option<String>,
    pub attachment_token: Option<String>,
}

impl MessageSummaryState {
    pub fn from_summary(summary: MessageSummary) -> Self {
        let conversation_token = format!("conversation:{}", summary.conversation_id.as_str());
        Self {
            conversation_ref: ConversationRef {
                conversation_id: summary.conversation_id.clone(),
                conversation_token,
            },
            summary,
            body_token: None,
            attachment_token: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageChangeAssertion {
    pub before: Option<MessageSummaryState>,
    pub after: Option<MessageSummaryState>,
}

impl MessageChangeAssertion {
    pub fn after(summary: MessageSummary) -> Self {
        Self {
            before: None,
            after: Some(MessageSummaryState::from_summary(summary)),
        }
    }
}

/// Full message including sanitized body content, returned by message detail endpoint.
///
/// @spec docs/L1-api#message-body-sanitization
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageAttachment {
    pub id: String,
    pub blob_id: BlobId,
    pub part_id: Option<String>,
    pub filename: Option<String>,
    pub mime_type: String,
    pub size: i64,
    pub disposition: Option<String>,
    pub cid: Option<String>,
    pub is_inline: bool,
}

/// Full message including sanitized body content, returned by message detail endpoint.
///
/// @spec docs/L1-api#message-body-sanitization
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageDetail {
    #[serde(flatten)]
    pub summary: MessageSummary,
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    pub raw_message: Option<RawMessageRef>,
    pub attachments: Vec<MessageAttachment>,
    /// Parsed `List-Unsubscribe` targets (RFC 2369/8058), when present.
    /// Carried on the detail only — the affordance renders in the detail
    /// header, so list summaries stay untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_unsubscribe: Option<ListUnsubscribe>,
}

/// All messages belonging to a single JMAP thread, ordered by `receivedAt`.
///
/// @spec docs/L1-search#thread-view
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadView {
    pub id: ThreadId,
    pub messages: Vec<MessageSummary>,
}

/// Which dimensions of a message a `message.updated` diff event touched.
///
/// @spec docs/L1-sync#event-propagation
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageChangeFlags {
    pub keywords: bool,
    pub mailboxes: bool,
    /// The message gained membership in at least one mailbox it was not in
    /// before. With [`MessageUpdatedPayload::created`] it distinguishes a NEW
    /// arrival from a move of an existing message.
    pub arrived: bool,
}

/// Payload of the sync-projection `message.updated` diff event — the shape
/// the store emits when applying provider state (the only `message.updated`
/// emitter that states `created`). Other `message.updated` emitters (command
/// echoes, settle reverts, deletions) carry their own narrower shapes and
/// never claim an arrival.
///
/// @spec docs/L1-sync#event-propagation
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MessageUpdatedPayload {
    pub message_id: MessageId,
    pub source_thread_id: ThreadId,
    pub conversation_id: ConversationId,
    /// The message did not exist in the store before this apply.
    pub created: bool,
    pub changes: MessageChangeFlags,
    pub keywords: BTreeSet<Keyword>,
    pub mailbox_ids: Vec<MailboxId>,
    /// The mailboxes the message just gained membership in.
    pub arrived_mailbox_ids: Vec<MailboxId>,
    /// The full list-row projection — enough for a reactive store to
    /// materialize a never-held message without a promotion round-trip
    /// (`firehose-carries-rows`). Byte-identical to a served row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<MessageSummary>,
}
