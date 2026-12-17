//! Read-only queries evaluated directly over the stateless SQL views
//! (`view_messages`, `view_message_mailboxes`, `view_message_keywords`,
//! `view_mailboxes`, `view_sent_copies`).
//!
//! @spec docs/kernel/L1-kernel#2-the-planes
//! @spec docs/backend/L1-backend#8-query-evaluation

use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::MessageState;
use posthaste_port::{MailboxRequestId, Notice};
use posthaste_vocab::{AccountId, MailboxId, MailboxRole, ProviderId};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::i64_to_u64;
use crate::load::{parse_keyword, parse_mailbox_id, parse_provider_id, parse_role};
use crate::StoreError;

/// Pending state of a mailbox row in `view_mailboxes` (L2-planner §6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxPending {
    Synced,
    Creating,
    Renaming,
    Deleting,
}

/// One row of `view_mailboxes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewMailbox {
    pub mailbox_id: Option<MailboxId>,
    pub request_id: Option<MailboxRequestId>,
    pub name: String,
    pub parent: Option<MailboxId>,
    pub role: Option<MailboxRole>,
    pub pending: MailboxPending,
    pub targetable: bool,
}

/// One stored notice with its monotonic row id (for dismissal).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredNotice {
    pub id: i64,
    pub notice: Notice,
}

pub(crate) fn view_message(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Option<MessageState>, StoreError> {
    let visible: Option<i64> = conn
        .prepare_cached("SELECT 1 FROM view_messages WHERE account_id = ?1 AND provider_id = ?2")?
        .query_row(params![account.as_str(), id.as_str()], |row| row.get(0))
        .optional()?;
    if visible.is_none() {
        return Ok(None);
    }
    let mut mailboxes = BTreeSet::new();
    let mut mb_stmt = conn.prepare_cached(
        "SELECT mailbox_id FROM view_message_mailboxes
         WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut mb_rows = mb_stmt.query(params![account.as_str(), id.as_str()])?;
    while let Some(row) = mb_rows.next()? {
        mailboxes.insert(parse_mailbox_id(&row.get::<_, String>(0)?)?);
    }
    let mut keywords = BTreeSet::new();
    let mut kw_stmt = conn.prepare_cached(
        "SELECT keyword FROM view_message_keywords
         WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut kw_rows = kw_stmt.query(params![account.as_str(), id.as_str()])?;
    while let Some(row) = kw_rows.next()? {
        keywords.insert(parse_keyword(&row.get::<_, String>(0)?)?);
    }
    Ok(Some(MessageState {
        mailboxes,
        keywords,
    }))
}

pub(crate) fn view_all_messages(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<ProviderId, MessageState>, StoreError> {
    let mut out = BTreeMap::new();
    let mut msg_stmt = conn.prepare_cached(
        "SELECT provider_id FROM view_messages WHERE account_id = ?1 ORDER BY provider_id ASC",
    )?;
    let mut msg_rows = msg_stmt.query(params![account.as_str()])?;
    while let Some(row) = msg_rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        out.insert(id, MessageState::default());
    }
    let mut mb_stmt = conn.prepare_cached(
        "SELECT provider_id, mailbox_id FROM view_message_mailboxes WHERE account_id = ?1",
    )?;
    let mut mb_rows = mb_stmt.query(params![account.as_str()])?;
    while let Some(row) = mb_rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        let mb = parse_mailbox_id(&row.get::<_, String>(1)?)?;
        if let Some(state) = out.get_mut(&id) {
            state.mailboxes.insert(mb);
        }
    }
    let mut kw_stmt = conn.prepare_cached(
        "SELECT provider_id, keyword FROM view_message_keywords WHERE account_id = ?1",
    )?;
    let mut kw_rows = kw_stmt.query(params![account.as_str()])?;
    while let Some(row) = kw_rows.next()? {
        let id = parse_provider_id(&row.get::<_, String>(0)?)?;
        let kw = parse_keyword(&row.get::<_, String>(1)?)?;
        if let Some(state) = out.get_mut(&id) {
            state.keywords.insert(kw);
        }
    }
    Ok(out)
}

pub(crate) fn view_mailbox_counts(
    conn: &Connection,
    account: &AccountId,
) -> Result<BTreeMap<MailboxId, u64>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT mailbox_id, COUNT(*) FROM view_message_mailboxes
         WHERE account_id = ?1 GROUP BY mailbox_id",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let mb = parse_mailbox_id(&row.get::<_, String>(0)?)?;
        let count = i64_to_u64(row.get(1)?, "mailbox_count")?;
        out.insert(mb, count);
    }
    Ok(out)
}

pub(crate) fn view_mailboxes(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<ViewMailbox>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT mailbox_id, request_id, name, parent_id, role, pending_state, targetable
         FROM view_mailboxes WHERE account_id = ?1
         ORDER BY mailbox_id IS NULL, mailbox_id ASC, request_id ASC",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mailbox_id = row
            .get::<_, Option<String>>(0)?
            .map(|s| parse_mailbox_id(&s))
            .transpose()?;
        let request_id = row
            .get::<_, Option<i64>>(1)?
            .map(|n| i64_to_u64(n, "view_mailboxes.request_id").map(MailboxRequestId))
            .transpose()?;
        let name: String = row.get(2)?;
        let parent = row
            .get::<_, Option<String>>(3)?
            .map(|s| parse_mailbox_id(&s))
            .transpose()?;
        let role = row
            .get::<_, Option<String>>(4)?
            .map(|s| parse_role(&s))
            .transpose()?;
        let pending = match row.get::<_, String>(5)?.as_str() {
            "synced" => MailboxPending::Synced,
            "creating" => MailboxPending::Creating,
            "renaming" => MailboxPending::Renaming,
            "deleting" => MailboxPending::Deleting,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown pending_state {other:?}"
                )))
            }
        };
        let targetable: i64 = row.get(6)?;
        out.push(ViewMailbox {
            mailbox_id,
            request_id,
            name,
            parent,
            role,
            pending,
            targetable: targetable != 0,
        });
    }
    Ok(out)
}

pub(crate) fn view_notices(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<StoredNotice>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, notice_json FROM notices WHERE account_id = ?1 ORDER BY id ASC",
    )?;
    let mut rows = stmt.query(params![account.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let notice: Notice = serde_json::from_str(&row.get::<_, String>(1)?)?;
        out.push(StoredNotice { id, notice });
    }
    Ok(out)
}
