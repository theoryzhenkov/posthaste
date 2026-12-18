//! Local mailbox roles: the sole writer of `app_mailbox_role_override`.
//!
//! An override gives a mailbox a role the provider does not record, such as
//! the Posthaste-local `snooze` role. `app_view_mailboxes` folds it over the
//! provider's roles; the unique index keeps one mailbox per role.

use posthaste_vocab::{AccountId, MailboxId, MailboxRole};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use super::AppStoreError;

pub(super) fn get(
    conn: &Connection,
    account: &AccountId,
    mailbox: &MailboxId,
) -> Result<Option<MailboxRole>, AppStoreError> {
    let role: Option<String> = conn
        .prepare_cached(
            "SELECT role FROM app_mailbox_role_override
             WHERE account_id = ?1 AND mailbox_id = ?2",
        )?
        .query_row(params![account.as_str(), mailbox.as_str()], |row| {
            row.get(0)
        })
        .optional()?;
    role.map(|role| {
        MailboxRole::parse(&role)
            .ok_or_else(|| AppStoreError::Corrupt(format!("unknown mailbox role {role:?}")))
    })
    .transpose()
}

/// Moves the role to `mailbox`: an override that gave it to another mailbox
/// is removed in the same transaction.
pub(super) fn set(
    tx: &Transaction<'_>,
    account: &AccountId,
    mailbox: &MailboxId,
    role: MailboxRole,
) -> Result<(), AppStoreError> {
    tx.prepare_cached(
        "DELETE FROM app_mailbox_role_override
         WHERE account_id = ?1 AND role = ?3 AND mailbox_id <> ?2",
    )?
    .execute(params![account.as_str(), mailbox.as_str(), role.as_str()])?;
    tx.prepare_cached(
        "INSERT INTO app_mailbox_role_override (account_id, mailbox_id, role)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (account_id, mailbox_id) DO UPDATE SET role = excluded.role",
    )?
    .execute(params![account.as_str(), mailbox.as_str(), role.as_str()])?;
    Ok(())
}

pub(super) fn clear(
    tx: &Transaction<'_>,
    account: &AccountId,
    mailbox: &MailboxId,
) -> Result<bool, AppStoreError> {
    let removed = tx
        .prepare_cached(
            "DELETE FROM app_mailbox_role_override WHERE account_id = ?1 AND mailbox_id = ?2",
        )?
        .execute(params![account.as_str(), mailbox.as_str()])?;
    Ok(removed > 0)
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached("DELETE FROM app_mailbox_role_override WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}
