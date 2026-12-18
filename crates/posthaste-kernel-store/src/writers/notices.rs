//! The sole writer of `notices`.

use posthaste_port::Notice;
use posthaste_vocab::AccountId;
use rusqlite::{params, Transaction};

use crate::StoreError;

pub(crate) fn append(
    tx: &Transaction<'_>,
    account: &AccountId,
    notices: &[Notice],
) -> Result<(), StoreError> {
    if notices.is_empty() {
        return Ok(());
    }
    let mut stmt =
        tx.prepare_cached("INSERT INTO notices (account_id, notice_json) VALUES (?1, ?2)")?;
    for notice in notices {
        stmt.execute(params![account.as_str(), serde_json::to_string(notice)?])?;
    }
    Ok(())
}

pub(crate) fn dismiss(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: i64,
) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM notices WHERE account_id = ?1 AND id = ?2")?
        .execute(params![account.as_str(), id])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM notices WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
