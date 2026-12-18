//! The sole writer of `base_messages`, `base_message_mailboxes`, and
//! `base_message_keywords`.

use std::collections::BTreeMap;

use posthaste_algebra::{Entry, MessageState, Origin};
use posthaste_vocab::{AccountId, ProviderId};
use rusqlite::{params, Transaction};

use crate::error::u64_to_i64;
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    messages: &BTreeMap<ProviderId, Entry<MessageState>>,
) -> Result<(), StoreError> {
    if messages.is_empty() {
        return Ok(());
    }
    let mut upsert_msg = tx.prepare_cached(
        "INSERT INTO base_messages (account_id, provider_id, gone, version, origin)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (account_id, provider_id) DO UPDATE SET
             gone = excluded.gone,
             version = excluded.version,
             origin = excluded.origin",
    )?;
    let mut clear_mb = tx.prepare_cached(
        "DELETE FROM base_message_mailboxes WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut insert_mb = tx.prepare_cached(
        "INSERT INTO base_message_mailboxes (account_id, provider_id, mailbox_id)
         VALUES (?1, ?2, ?3)",
    )?;
    let mut clear_kw = tx.prepare_cached(
        "DELETE FROM base_message_keywords WHERE account_id = ?1 AND provider_id = ?2",
    )?;
    let mut insert_kw = tx.prepare_cached(
        "INSERT INTO base_message_keywords (account_id, provider_id, keyword)
         VALUES (?1, ?2, ?3)",
    )?;

    for (id, entry) in messages {
        let (gone, version, origin, state) = match entry {
            Entry::Present {
                value,
                version,
                origin,
            } => (0_i64, *version, *origin, Some(value)),
            Entry::Gone { version } => (1_i64, *version, Origin::Fact, None),
        };
        let origin_str = match origin {
            Origin::Fact => "fact",
            Origin::WriteThrough => "write_through",
        };
        upsert_msg.execute(params![
            account.as_str(),
            id.as_str(),
            gone,
            u64_to_i64(version.0)?,
            origin_str,
        ])?;
        clear_mb.execute(params![account.as_str(), id.as_str()])?;
        clear_kw.execute(params![account.as_str(), id.as_str()])?;
        if let Some(state) = state {
            for mailbox in &state.mailboxes {
                insert_mb.execute(params![account.as_str(), id.as_str(), mailbox.as_str()])?;
            }
            for keyword in &state.keywords {
                insert_kw.execute(params![account.as_str(), id.as_str(), keyword.as_str()])?;
            }
        }
    }
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    let a = account.as_str();
    tx.execute(
        "DELETE FROM base_message_mailboxes WHERE account_id = ?1",
        params![a],
    )?;
    tx.execute(
        "DELETE FROM base_message_keywords WHERE account_id = ?1",
        params![a],
    )?;
    tx.execute(
        "DELETE FROM base_messages WHERE account_id = ?1",
        params![a],
    )?;
    Ok(())
}
