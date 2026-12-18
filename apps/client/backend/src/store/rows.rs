//! Conversion of `app_view_messages` rows into [`MessageSummary`], shared by
//! every query that returns messages.

use std::collections::BTreeSet;

use posthaste_domain_model::{MessageSummary, Recipient};
use posthaste_vocab::{
    AccountId, ConversationId, Keyword, MailboxId, MessageId, ThreadId, Timestamp,
};
use rusqlite::{params, Connection, Row};

use super::address::parse_address_list;
use super::{corrupt, AppStoreError};

/// The columns [`read`] takes from `app_view_messages m`, in order.
pub(super) const COLUMNS: &str = "m.account_id, m.message_id, m.kind, m.thread_id, m.subject, \
     m.from_json, m.to_json, m.cc_json, m.bcc_json, m.reply_to_json, m.date, m.preview, \
     m.has_attachment, m.rfc_message_id, m.in_reply_to, m.draft_id, m.version";

/// How many columns [`COLUMNS`] names; a query's own columns start here.
pub(super) const COLUMN_COUNT: usize = 17;

/// Which plane a message row comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Remote,
    Authored,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Authored => "authored",
        }
    }
}

/// One `app_view_messages` row, as stored.
pub(super) struct MessageRow {
    pub(super) account_id: String,
    pub(super) message_id: String,
    pub(super) kind: Kind,
    thread_id: String,
    subject: String,
    from_json: String,
    to_json: String,
    cc_json: String,
    bcc_json: String,
    reply_to_json: String,
    date: String,
    preview: String,
    has_attachment: bool,
    rfc_message_id: Option<String>,
    in_reply_to: Option<String>,
    draft_id: Option<String>,
    version: Option<i64>,
}

/// Reads [`COLUMNS`] from the start of `row`.
pub(super) fn read(row: &Row<'_>) -> Result<MessageRow, AppStoreError> {
    let kind: String = row.get(2)?;
    Ok(MessageRow {
        account_id: row.get(0)?,
        message_id: row.get(1)?,
        kind: match kind.as_str() {
            "remote" => Kind::Remote,
            "authored" => Kind::Authored,
            other => {
                return Err(AppStoreError::Corrupt(format!(
                    "unknown message kind {other:?}"
                )))
            }
        },
        thread_id: row.get(3)?,
        subject: row.get(4)?,
        from_json: row.get(5)?,
        to_json: row.get(6)?,
        cc_json: row.get(7)?,
        bcc_json: row.get(8)?,
        reply_to_json: row.get(9)?,
        date: row.get(10)?,
        preview: row.get(11)?,
        has_attachment: row.get(12)?,
        rfc_message_id: row.get(13)?,
        in_reply_to: row.get(14)?,
        draft_id: row.get(15)?,
        version: row.get(16)?,
    })
}

/// Builds the summary of `row`, loading its effective mailboxes and keywords.
/// The read and flagged states are derived from the keywords.
pub(super) fn summary(
    conn: &Connection,
    row: MessageRow,
    source_name: &str,
) -> Result<MessageSummary, AppStoreError> {
    let keywords = keywords(conn, &row)?;
    let mailbox_ids = mailbox_ids(conn, &row)?;
    let from = addresses(&row.from_json)?.into_iter().next();
    let (from_name, from_email) = match from {
        Some(sender) => (sender.name, Some(sender.email)),
        None => (None, None),
    };
    Ok(MessageSummary {
        id: MessageId::new(row.message_id).map_err(|error| corrupt("message id", error))?,
        source_id: AccountId::new(row.account_id).map_err(|error| corrupt("account id", error))?,
        source_name: source_name.to_string(),
        conversation_id: ConversationId::new(row.thread_id.as_str())
            .map_err(|error| corrupt("thread id", error))?,
        source_thread_id: ThreadId::new(row.thread_id)
            .map_err(|error| corrupt("thread id", error))?,
        subject: Some(row.subject).filter(|subject| !subject.is_empty()),
        from_name,
        from_email,
        to: addresses(&row.to_json)?,
        cc: addresses(&row.cc_json)?,
        bcc: addresses(&row.bcc_json)?,
        reply_to: addresses(&row.reply_to_json)?,
        preview: Some(row.preview).filter(|preview| !preview.is_empty()),
        received_at: row
            .date
            .parse::<Timestamp>()
            .map_err(|error| corrupt("message date", error))?,
        has_attachment: row.has_attachment,
        is_read: keywords.contains(&Keyword::SEEN),
        is_flagged: keywords.contains(&Keyword::FLAGGED),
        mailbox_ids,
        keywords,
        version: row
            .version
            .map(u64::try_from)
            .transpose()
            .map_err(|error| corrupt("message version", error))?,
        rfc_message_id: row.rfc_message_id,
        in_reply_to: row.in_reply_to,
        draft_id: row.draft_id,
    })
}

fn addresses(json: &str) -> Result<Vec<Recipient>, AppStoreError> {
    parse_address_list(json).map_err(|error| corrupt("address list", error))
}

fn keywords(conn: &Connection, row: &MessageRow) -> Result<BTreeSet<Keyword>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT keyword FROM app_view_message_keywords
         WHERE account_id = ?1 AND message_id = ?2 AND kind = ?3",
    )?;
    let mut rows = statement.query(params![row.account_id, row.message_id, row.kind.as_str()])?;
    let mut keywords = BTreeSet::new();
    while let Some(found) = rows.next()? {
        let keyword: String = found.get(0)?;
        keywords.insert(Keyword::new(&keyword).map_err(|error| corrupt("keyword", error))?);
    }
    Ok(keywords)
}

fn mailbox_ids(conn: &Connection, row: &MessageRow) -> Result<Vec<MailboxId>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT DISTINCT mailbox_id FROM app_view_message_mailboxes
         WHERE account_id = ?1 AND message_id = ?2 AND kind = ?3 AND mailbox_id IS NOT NULL
         ORDER BY mailbox_id ASC",
    )?;
    let mut rows = statement.query(params![row.account_id, row.message_id, row.kind.as_str()])?;
    let mut mailbox_ids = Vec::new();
    while let Some(found) = rows.next()? {
        let mailbox_id: String = found.get(0)?;
        mailbox_ids.push(MailboxId::new(mailbox_id).map_err(|error| corrupt("mailbox id", error))?);
    }
    Ok(mailbox_ids)
}
