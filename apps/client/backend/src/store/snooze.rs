//! Snooze return times: the sole writer of `app_message_snooze`. The table is
//! Posthaste-local; the snoozed message itself moves through the kernel.

use posthaste_vocab::{AccountId, ProviderId};
use rusqlite::{params, Connection, Transaction};

use super::{corrupt, AppStoreError};

/// The most snoozes one [`due`] call returns. The scheduler clears each row
/// as it returns the message and asks again, so a backlog drains in batches.
pub const DUE_SNOOZE_BATCH_LIMIT: usize = 500;

/// A snoozed message whose return time has come.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DueSnooze {
    pub account_id: AccountId,
    pub provider_id: ProviderId,
    /// Unix seconds.
    pub until_unix: i64,
}

pub(super) fn upsert(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: &ProviderId,
    until_unix: i64,
) -> Result<(), AppStoreError> {
    tx.prepare_cached(
        "INSERT INTO app_message_snooze (account_id, provider_id, until_unix)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id, provider_id) DO UPDATE SET until_unix = excluded.until_unix",
    )?
    .execute(params![account.as_str(), id.as_str(), until_unix])?;
    Ok(())
}

pub(super) fn clear(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: &ProviderId,
) -> Result<bool, AppStoreError> {
    let removed = tx
        .prepare_cached(
            "DELETE FROM app_message_snooze WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .execute(params![account.as_str(), id.as_str()])?;
    Ok(removed > 0)
}

pub(super) fn due(conn: &Connection, now_unix: i64) -> Result<Vec<DueSnooze>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT account_id, provider_id, until_unix FROM app_message_snooze
         WHERE until_unix <= ?1
         ORDER BY until_unix ASC, account_id ASC, provider_id ASC
         LIMIT ?2",
    )?;
    let mut rows = statement.query(params![now_unix, DUE_SNOOZE_BATCH_LIMIT as i64])?;
    let mut due = Vec::new();
    while let Some(row) = rows.next()? {
        let account_id: String = row.get(0)?;
        let provider_id: String = row.get(1)?;
        due.push(DueSnooze {
            account_id: AccountId::new(account_id)
                .map_err(|error| corrupt("app_message_snooze.account_id", error))?,
            provider_id: ProviderId::new(provider_id)
                .map_err(|error| corrupt("app_message_snooze.provider_id", error))?,
            until_unix: row.get(2)?,
        });
    }
    Ok(due)
}

pub(super) fn due_for_account(
    conn: &Connection,
    account: &AccountId,
    up_to_unix: i64,
) -> Result<Vec<(ProviderId, i64)>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT provider_id, until_unix FROM app_message_snooze
         WHERE account_id = ?1 AND until_unix <= ?2
         ORDER BY until_unix ASC, provider_id ASC
         LIMIT ?3",
    )?;
    let mut rows = statement.query(params![
        account.as_str(),
        up_to_unix,
        DUE_SNOOZE_BATCH_LIMIT as i64
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let provider_id: String = row.get(0)?;
        out.push((
            ProviderId::new(provider_id)
                .map_err(|error| corrupt("app_message_snooze.provider_id", error))?,
            row.get(1)?,
        ));
    }
    Ok(out)
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached("DELETE FROM app_message_snooze WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}
