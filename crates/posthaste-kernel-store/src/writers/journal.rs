//! The sole writer of `journal` (one row per account, enforcing `one-in-flight`).

use posthaste_kernel::JournalWrite;
use posthaste_vocab::AccountId;
use rusqlite::{params, Transaction};

use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    write: &JournalWrite,
) -> Result<(), StoreError> {
    match write {
        JournalWrite::Keep => Ok(()),
        JournalWrite::Claim(command) => {
            // Plain INSERT (not OR REPLACE): SQLite's PRIMARY KEY (account_id)
            // structurally rejects a second concurrent claim.
            let mut stmt = tx
                .prepare_cached("INSERT INTO journal (account_id, command_json) VALUES (?1, ?2)")?;
            stmt.execute(params![account.as_str(), serde_json::to_string(command)?])?;
            Ok(())
        }
        JournalWrite::Clear => {
            tx.prepare_cached("DELETE FROM journal WHERE account_id = ?1")?
                .execute(params![account.as_str()])?;
            Ok(())
        }
    }
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM journal WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
