//! The sole writer of `base_checkpoints`.

use posthaste_port::Checkpoint;
use posthaste_vocab::AccountId;
use rusqlite::{params, Transaction};

use crate::error::u64_to_i64;
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    checkpoint: Option<&Checkpoint>,
) -> Result<(), StoreError> {
    let Some(checkpoint) = checkpoint else {
        return Ok(());
    };
    let mut upsert = tx.prepare_cached(
        "INSERT INTO base_checkpoints (account_id, provider_opaque, seq)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id) DO UPDATE SET
             provider_opaque = excluded.provider_opaque,
             seq = excluded.seq",
    )?;
    upsert.execute(params![
        account.as_str(),
        checkpoint.provider.0,
        u64_to_i64(checkpoint.seq)?,
    ])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM base_checkpoints WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
