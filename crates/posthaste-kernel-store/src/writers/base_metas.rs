//! The sole writer of `base_message_metas` (immutable data, stored once).

use posthaste_port::MessageMeta;
use posthaste_vocab::{AccountId, ProviderId};
use rusqlite::{params, Transaction};

use crate::error::u64_to_i64;
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    metas: &[(ProviderId, MessageMeta)],
) -> Result<(), StoreError> {
    if metas.is_empty() {
        return Ok(());
    }
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO base_message_metas (
            account_id, provider_id, subject, from_json, to_json, cc_json,
            bcc_json, reply_to_json, date, preview, size, has_attachment,
            thread_id, blob_id, message_id, in_reply_to, authored_local_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?;
    for (id, meta) in metas {
        insert.execute(params![
            account.as_str(),
            id.as_str(),
            meta.subject,
            serde_json::to_string(&meta.from)?,
            serde_json::to_string(&meta.to)?,
            serde_json::to_string(&meta.cc)?,
            serde_json::to_string(&meta.bcc)?,
            serde_json::to_string(&meta.reply_to)?,
            meta.date.to_string(),
            meta.preview,
            u64_to_i64(meta.size)?,
            i64::from(meta.has_attachment),
            meta.thread_id.as_str(),
            meta.blob_id.as_str(),
            meta.message_id.as_deref(),
            meta.in_reply_to.as_deref(),
            meta.authored_local_id.as_ref().map(|l| l.as_str()),
        ])?;
    }
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM base_message_metas WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
