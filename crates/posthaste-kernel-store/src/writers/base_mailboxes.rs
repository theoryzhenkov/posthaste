//! The sole writer of `base_mailboxes`.

use std::collections::BTreeMap;

use posthaste_algebra::{Entry, Origin};
use posthaste_port::MailboxMeta;
use posthaste_vocab::{AccountId, MailboxId};
use rusqlite::{params, Transaction};

use crate::error::u64_to_i64;
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    mailboxes: &BTreeMap<MailboxId, Entry<MailboxMeta>>,
) -> Result<(), StoreError> {
    if mailboxes.is_empty() {
        return Ok(());
    }
    let mut upsert = tx.prepare_cached(
        "INSERT INTO base_mailboxes (
            account_id, mailbox_id, gone, version, origin, name, parent_id, role
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (account_id, mailbox_id) DO UPDATE SET
             gone = excluded.gone,
             version = excluded.version,
             origin = excluded.origin,
             name = excluded.name,
             parent_id = excluded.parent_id,
             role = excluded.role",
    )?;
    for (id, entry) in mailboxes {
        let (gone, version, origin, meta) = match entry {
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
        upsert.execute(params![
            account.as_str(),
            id.as_str(),
            gone,
            u64_to_i64(version.0)?,
            origin_str,
            meta.map(|m| m.name.as_str()),
            meta.and_then(|m| m.parent.as_ref().map(|p| p.as_str())),
            meta.and_then(|m| m.role.map(|r| r.as_str())),
        ])?;
    }
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM base_mailboxes WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
