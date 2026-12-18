//! The address book behind compose autocomplete: the sole writer of
//! `app_address_book`. One row per account and address, keyed by the
//! lowercased email, carrying the last name seen and the last time it was used.

use posthaste_domain_model::Recipient;
use posthaste_vocab::{AccountId, Timestamp};
use rusqlite::{params, Connection, Transaction};

use super::{corrupt, AppStoreError};

/// The most entries one [`list`] call returns.
const MAX_LIST_LIMIT: usize = 500;

/// One remembered address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressBookEntry {
    /// Lowercased.
    pub email: String,
    pub name: Option<String>,
    pub last_used_at: Timestamp,
}

/// Upserts each address. A blank email is skipped; a missing name keeps the
/// stored one; `last_used_at` never moves backwards, so recording older mail
/// after newer mail changes nothing.
pub(super) fn record(
    tx: &Transaction<'_>,
    account: &AccountId,
    addresses: &[Recipient],
    used_at: Timestamp,
) -> Result<(), AppStoreError> {
    let mut upsert = tx.prepare_cached(
        "INSERT INTO app_address_book (account_id, email, name, last_used_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (account_id, email) DO UPDATE SET
            name = COALESCE(excluded.name, app_address_book.name),
            last_used_at = MAX(app_address_book.last_used_at, excluded.last_used_at)",
    )?;
    let used_at = used_at.to_string();
    for address in addresses {
        let email = address.email.trim().to_lowercase();
        if email.is_empty() {
            continue;
        }
        let name = address
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        upsert.execute(params![account.as_str(), email, name, used_at])?;
    }
    Ok(())
}

pub(super) fn list(
    conn: &Connection,
    account: &AccountId,
    limit: usize,
) -> Result<Vec<AddressBookEntry>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT email, name, last_used_at FROM app_address_book
         WHERE account_id = ?1
         ORDER BY last_used_at DESC, email ASC
         LIMIT ?2",
    )?;
    let limit = limit.min(MAX_LIST_LIMIT) as i64;
    let mut rows = statement.query(params![account.as_str(), limit])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let last_used_at: String = row.get(2)?;
        entries.push(AddressBookEntry {
            email: row.get(0)?,
            name: row.get(1)?,
            last_used_at: last_used_at
                .parse()
                .map_err(|error| corrupt("app_address_book.last_used_at", error))?,
        });
    }
    Ok(entries)
}
