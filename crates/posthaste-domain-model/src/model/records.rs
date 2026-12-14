use super::*;

/// Mailbox state from a JMAP sync response, used in [`SyncBatch`].
///
/// @spec docs/L1-sync#syncbatch-and-apply_sync_batch
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxRecord {
    pub id: MailboxId,
    pub name: String,
    pub role: Option<MailboxRole>,
    pub unread_emails: i64,
    pub total_emails: i64,
}

/// Full email record from a JMAP sync response, used in [`SyncBatch`].
///
/// @spec docs/L1-sync#syncbatch-and-apply_sync_batch
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageRecord {
    pub id: MessageId,
    pub source_thread_id: ThreadId,
    pub remote_blob_id: Option<BlobId>,
    pub subject: Option<String>,
    pub from_name: Option<String>,
    pub from_email: Option<String>,
    #[serde(default)]
    pub to: Vec<Recipient>,
    /// Carbon-copy recipients, projected onto the list row beside [`to`].
    ///
    /// [`to`]: Self::to
    #[serde(default)]
    pub cc: Vec<Recipient>,
    /// Blind-carbon-copy recipients — present only on sent copies and drafts;
    /// delivering MTAs strip the header from received mail.
    #[serde(default)]
    pub bcc: Vec<Recipient>,
    /// `Reply-To` addresses, when the sender nominated any.
    #[serde(default)]
    pub reply_to: Vec<Recipient>,
    pub preview: Option<String>,
    pub received_at: String,
    pub has_attachment: bool,
    pub size: i64,
    pub mailbox_ids: Vec<MailboxId>,
    pub keywords: BTreeSet<Keyword>,
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    pub raw_mime: Option<String>,
    /// RFC 2822 `Message-ID` header, used for threading.
    pub rfc_message_id: Option<String>,
    /// RFC 2822 `In-Reply-To` header, used for threading.
    pub in_reply_to: Option<String>,
    /// RFC 2822 `References` header chain, used for threading.
    pub references: Vec<String>,
    /// Stable client-assigned draft identity (`X-Posthaste-Draft-Id`), present
    /// only on drafts this client saved. Survives the provider id rotation that
    /// JMAP's immutable-draft update (create-new + destroy-old) causes, so a
    /// resumed draft is keyed by this instead of the rotating provider id.
    ///
    /// @spec docs/L1-outbox#temp-id-reconciliation
    #[serde(default)]
    pub draft_id: Option<String>,
    /// Parsed `List-Unsubscribe` (+ `List-Unsubscribe-Post`) targets, when the
    /// provider served the headers and they carried a valid target. `None`
    /// means "no valid target known", never an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_unsubscribe: Option<ListUnsubscribe>,
}

impl MessageRecord {
    /// An otherwise-empty record for the given (already checked) identity, to be
    /// filled in with struct-update syntax (`..MessageRecord::blank(id, thread)`).
    pub fn blank(id: MessageId, source_thread_id: ThreadId) -> Self {
        Self {
            id,
            source_thread_id,
            remote_blob_id: None,
            subject: None,
            from_name: None,
            from_email: None,
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            preview: None,
            received_at: String::new(),
            has_attachment: false,
            size: 0,
            mailbox_ids: Vec::new(),
            keywords: BTreeSet::new(),
            body_html: None,
            body_text: None,
            raw_mime: None,
            rfc_message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            draft_id: None,
            list_unsubscribe: None,
        }
    }
}

/// The address headers a synthesized message carries.
///
/// Grouped rather than passed as four same-typed slices: `(&to, &cc, &bcc,
/// &reply_to)` transposes silently at a call site, and these values land in the
/// cached `.eml` that `rederive_message_metadata` later reads back as truth — so
/// a swap would be durable, invisible corruption rather than a compile error.
/// Defaults to no addresses, for callers (draft storage) that have only a
/// `From`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AddressHeaders<'a> {
    /// Pre-formatted `From` value; omitted when absent or blank.
    pub from: Option<&'a str>,
    pub to: &'a [Recipient],
    pub cc: &'a [Recipient],
    pub bcc: &'a [Recipient],
    pub reply_to: &'a [Recipient],
}

/// Builds a minimal RFC 2822 message from constituent parts.
///
/// Used for draft storage, and for provider APIs (notably JMAP) that fetch
/// structured body fields but do not provide raw RFC822 bytes. Preserving the
/// address headers lets draft resumption reconstruct the compose form from the
/// cached raw MIME — and, since the synthesized bytes are the ONLY local source
/// those messages have, it is also what `rederive_message_metadata` can recover
/// later. A header omitted here is unrecoverable for every message synthesized
/// while it was missing, so carry everything the derivation reads.
///
/// @spec docs/L1-compose#mime-structures
pub fn synthesize_plain_text_raw_mime(
    addresses: AddressHeaders<'_>,
    subject: &str,
    body_text: Option<&str>,
) -> String {
    let AddressHeaders {
        from,
        to,
        cc,
        bcc,
        reply_to,
    } = addresses;
    let mut headers = String::new();
    if let Some(from_header) = from.filter(|value| !value.trim().is_empty()) {
        headers.push_str(&format!("From: {from_header}\r\n"));
    }
    if let Some(value) = recipients_to_header(to) {
        headers.push_str(&format!("To: {value}\r\n"));
    }
    if let Some(value) = recipients_to_header(cc) {
        headers.push_str(&format!("Cc: {value}\r\n"));
    }
    if let Some(value) = recipients_to_header(bcc) {
        headers.push_str(&format!("Bcc: {value}\r\n"));
    }
    if let Some(value) = recipients_to_header(reply_to) {
        headers.push_str(&format!("Reply-To: {value}\r\n"));
    }
    headers.push_str(&format!(
        "Subject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
        body_text.unwrap_or("")
    ));
    headers
}

/// Returns the current UTC time formatted as an RFC 3339 string.
pub fn now_iso8601() -> Result<String, String> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|err| err.to_string())
}

/// Atomic unit of sync data applied within a single SQLite transaction.
///
/// When a `replace_all_*` flag is true, the store treats that object list as a
/// full snapshot and prunes any local objects not present in the batch.
///
/// @spec docs/L1-sync#syncbatch-and-apply_sync_batch
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncBatch {
    pub mailboxes: Vec<MailboxRecord>,
    pub messages: Vec<MessageRecord>,
    pub imap_mailbox_states: Vec<ImapMailboxSyncState>,
    pub imap_message_locations: Vec<ImapMessageLocation>,
    /// IMAP location keys that disappeared from a mailbox-scoped delta.
    ///
    /// This is distinct from `deleted_message_ids`: one vanished IMAP UID can
    /// mean a Gmail label was removed while the canonical message still exists
    /// in another mailbox location.
    ///
    /// DS1/DP-C4 mail-loss: this field carries only AUTHORITATIVE (server-
    /// asserted) removals — QRESYNC `VANISHED (EARLIER)` — which the store
    /// applies unconditionally. Removals INFERRED from a possibly-truncated
    /// `UID SEARCH UNDELETED` / header listing (a message is "in local, not in
    /// the remote result") are absence-derived and go in
    /// [`Self::absence_deleted_imap_message_locations`] so the store can route
    /// them through the DS1 floor guard.
    pub deleted_imap_message_locations: Vec<ImapMessageLocationKey>,
    pub deleted_mailbox_ids: Vec<MailboxId>,
    /// Messages whose complete disappearance is AUTHORITATIVE (every removed
    /// location was a server-asserted VANISHED), applied unconditionally.
    pub deleted_message_ids: Vec<MessageId>,
    /// DP-C4 mail-loss floor guard: IMAP location removals INFERRED from a
    /// `UID SEARCH UNDELETED` / header snapshot being smaller than the local
    /// set. A truncated/empty-but-`Ok` search makes the whole local set look
    /// "absent", so the store routes these through the DS1 floor guard rather
    /// than deleting them unconditionally.
    #[serde(default)]
    pub absence_deleted_imap_message_locations: Vec<ImapMessageLocationKey>,
    /// Messages whose complete disappearance depends on at least one absence-
    /// derived (inferred) location removal. Floor-guarded by the store.
    #[serde(default)]
    pub absence_deleted_message_ids: Vec<MessageId>,
    /// When true, mailboxes are a full snapshot (from full resync fallback).
    pub replace_all_mailboxes: bool,
    /// When true, messages are a full snapshot (from full resync fallback).
    pub replace_all_messages: bool,
    pub cursors: Vec<SyncCursor>,
}

/// Lazily-fetched message body content returned by the gateway.
///
/// @spec docs/L1-sync#sync-loop
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchedBody {
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    pub raw_mime: Option<String>,
    pub attachments: Vec<MessageAttachment>,
    /// `List-Unsubscribe` targets re-extracted from the fetched headers, when
    /// the provider exposes them at body-fetch time. Lets a message stored
    /// before the unsubscribe column existed be backfilled at message-open
    /// without a provider-wide resync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_unsubscribe: Option<ListUnsubscribe>,
    /// `Cc`/`Bcc`/`Reply-To` re-extracted from the fetched message, same
    /// old-mail backfill role as [`list_unsubscribe`]: rows synced before
    /// these columns existed gain them at message-open instead of forcing a
    /// provider-wide resync. Empty means "nothing to contribute" — the store
    /// side only ever fills a column that is still empty, so a re-fetch can
    /// never blank a value the ingest path already parsed.
    ///
    /// [`list_unsubscribe`]: Self::list_unsubscribe
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<Recipient>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bcc: Vec<Recipient>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<Recipient>,
}

/// An ordered domain event stored in `event_log` and published via SSE.
///
/// `PartialEq` (no `Eq` — the payload is a [`Value`], and JSON numbers are not
/// `Eq`) so wire envelopes that carry a whole event (the link down-channel's
/// `BaseAssertion.event`) stay comparable in round-trip tests.
///
/// @spec docs/L1-sync#event-propagation
/// @spec docs/L1-api#sse-event-stream
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DomainEvent {
    pub seq: i64,
    pub account_id: AccountId,
    pub topic: String,
    pub occurred_at: String,
    pub mailbox_id: Option<MailboxId>,
    pub message_id: Option<MessageId>,
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub payload: Value,
}

/// Query parameters for filtering the event log, used by `GET /v1/events`.
///
/// @spec docs/L1-api#sse-event-stream
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventFilter {
    pub account_id: Option<AccountId>,
    pub topic: Option<String>,
    pub mailbox_id: Option<MailboxId>,
    pub after_seq: Option<i64>,
}

/// The seq bounds of the durable `event_log` — the oldest still-retained seq and
/// the highest assigned seq. Answers "where does replay start, and where is the
/// live head" in one cheap query (`MIN(seq)`/`MAX(seq)`), so the fact-carrying
/// tap resolves its gap frame and fresh-attach cursor without scanning the log
/// (RFC-L2-scripting D52 / S2: the cheap head query behind
/// `FactLog::highest_seq`/`truncation_point`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventLogBounds {
    /// The oldest seq still retained (the truncation point). A resume from before
    /// it cannot be served from durable history.
    pub oldest: i64,
    /// The highest seq assigned (the live head a fresh subscriber attaches at).
    pub newest: i64,
}

/// What caused a sync cycle to run.
///
/// @spec docs/L1-sync#sync-loop
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum SyncTrigger {
    Startup,
    Poll,
    Push,
    Manual,
}

impl SyncTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Poll => "poll",
            Self::Push => "push",
            Self::Manual => "manual",
        }
    }
}

/// A JMAP `StateChange` notification delivered over WebSocket or SSE.
///
/// @spec docs/L1-jmap#push
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushNotification {
    pub account_id: AccountId,
    pub changed: Vec<String>,
    pub received_at: String,
    /// Last-event-ID or push state for reconnection catch-up.
    pub checkpoint: Option<String>,
}

/// Async stream of push notifications from a single transport connection.
///
/// @spec docs/L1-jmap#push
pub type PushStream = Pin<Box<dyn Stream<Item = Result<PushNotification, GatewayError>> + Send>>;
