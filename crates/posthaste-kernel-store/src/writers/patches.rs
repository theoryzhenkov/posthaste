//! The sole writer of `patch_rows`, `patch_mailboxes`, and `patch_keywords`.

use posthaste_algebra::Patch;
use posthaste_planner::{PatchRow, PatchWrite};
use posthaste_vocab::{AccountId, MessageRef};
use rusqlite::{params, Transaction};

use crate::error::{instant_to_i64, u64_to_i64};
use crate::StoreError;

pub(crate) fn target_key(target: &MessageRef) -> (&'static str, &str) {
    match target {
        MessageRef::Remote(id) => ("remote", id.as_str()),
        MessageRef::Authored(id) => ("authored", id.as_str()),
    }
}

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    writes: &[PatchWrite],
) -> Result<(), StoreError> {
    for patch_write in writes {
        match patch_write {
            PatchWrite::Upsert(row) => upsert(tx, account, row)?,
            PatchWrite::Delete(target, _) => delete(tx, account, target)?,
        }
    }
    Ok(())
}

fn upsert(tx: &Transaction<'_>, account: &AccountId, row: &PatchRow) -> Result<(), StoreError> {
    let (kind, id) = target_key(&row.target);
    let patch_kind = match &row.patch {
        Patch::Change(_) => "change",
        Patch::Destroy => "destroy",
    };
    let mut upsert_row = tx.prepare_cached(
        "INSERT INTO patch_rows (
            account_id, target_kind, target_id, patch_kind,
            attempts, not_before_ns, seq_order, unconfirmed
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (account_id, target_kind, target_id) DO UPDATE SET
             patch_kind = excluded.patch_kind,
             attempts = excluded.attempts,
             not_before_ns = excluded.not_before_ns,
             seq_order = excluded.seq_order,
             unconfirmed = excluded.unconfirmed",
    )?;
    upsert_row.execute(params![
        account.as_str(),
        kind,
        id,
        patch_kind,
        i64::from(row.attempts),
        row.not_before.map(instant_to_i64),
        u64_to_i64(row.order)?,
        i64::from(row.unconfirmed),
    ])?;

    tx.prepare_cached(
        "DELETE FROM patch_mailboxes WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
    )?
    .execute(params![account.as_str(), kind, id])?;
    tx.prepare_cached(
        "DELETE FROM patch_keywords WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
    )?
    .execute(params![account.as_str(), kind, id])?;

    if let Patch::Change(delta) = &row.patch {
        insert_delta_sets(tx, account, kind, id, delta)?;
    }
    Ok(())
}

fn insert_delta_sets(
    tx: &Transaction<'_>,
    account: &AccountId,
    kind: &str,
    id: &str,
    delta: &posthaste_algebra::Delta,
) -> Result<(), StoreError> {
    let mut insert_mb = tx.prepare_cached(
        "INSERT INTO patch_mailboxes (account_id, target_kind, target_id, mailbox_id, op)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for mb in &delta.add().mailboxes {
        insert_mb.execute(params![account.as_str(), kind, id, mb.as_str(), "add"])?;
    }
    for mb in &delta.remove().mailboxes {
        insert_mb.execute(params![account.as_str(), kind, id, mb.as_str(), "remove"])?;
    }
    let mut insert_kw = tx.prepare_cached(
        "INSERT INTO patch_keywords (account_id, target_kind, target_id, keyword, op)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for kw in &delta.add().keywords {
        insert_kw.execute(params![account.as_str(), kind, id, kw.as_str(), "add"])?;
    }
    for kw in &delta.remove().keywords {
        insert_kw.execute(params![account.as_str(), kind, id, kw.as_str(), "remove"])?;
    }
    Ok(())
}

fn delete(
    tx: &Transaction<'_>,
    account: &AccountId,
    target: &MessageRef,
) -> Result<(), StoreError> {
    let (kind, id) = target_key(target);
    // Child rows in patch_mailboxes / patch_keywords cascade via foreign keys.
    tx.prepare_cached(
        "DELETE FROM patch_rows WHERE account_id = ?1 AND target_kind = ?2 AND target_id = ?3",
    )?
    .execute(params![account.as_str(), kind, id])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    let a = account.as_str();
    tx.execute(
        "DELETE FROM patch_mailboxes WHERE account_id = ?1",
        params![a],
    )?;
    tx.execute(
        "DELETE FROM patch_keywords WHERE account_id = ?1",
        params![a],
    )?;
    tx.execute("DELETE FROM patch_rows WHERE account_id = ?1", params![a])?;
    Ok(())
}
