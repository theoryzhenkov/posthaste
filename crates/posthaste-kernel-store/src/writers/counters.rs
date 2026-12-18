//! The sole writer of `account_counters` (monotonic per-account sequence
//! numbers for patch order and mailbox request ids).

use posthaste_vocab::AccountId;
use rusqlite::{params, Transaction};

use crate::error::u64_to_i64;
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    next_patch_order: u64,
    next_mailbox_request: u64,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO account_counters (account_id, next_patch_order, next_mailbox_request)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id) DO UPDATE SET
             next_patch_order = excluded.next_patch_order,
             next_mailbox_request = excluded.next_mailbox_request",
    )?;
    stmt.execute(params![
        account.as_str(),
        u64_to_i64(next_patch_order)?,
        u64_to_i64(next_mailbox_request)?,
    ])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM account_counters WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
