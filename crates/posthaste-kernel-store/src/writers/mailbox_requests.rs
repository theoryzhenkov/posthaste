//! The sole writer of `mailbox_requests`.

use posthaste_planner::mailbox::{MailboxOp, MailboxRequest, MailboxWrite};
use posthaste_vocab::AccountId;
use rusqlite::{params, Transaction};

use crate::error::{instant_to_i64, u64_to_i64};
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    writes: &[MailboxWrite],
) -> Result<(), StoreError> {
    for req_write in writes {
        match req_write {
            MailboxWrite::Upsert(req) => upsert(tx, account, req)?,
            MailboxWrite::Delete(id) => {
                tx.prepare_cached(
                    "DELETE FROM mailbox_requests WHERE account_id = ?1 AND request_id = ?2",
                )?
                .execute(params![account.as_str(), u64_to_i64(id.0)?])?;
            }
        }
    }
    Ok(())
}

fn upsert(
    tx: &Transaction<'_>,
    account: &AccountId,
    req: &MailboxRequest,
) -> Result<(), StoreError> {
    let (op_kind, parent_id, target_id, name) = match &req.op {
        MailboxOp::Create { parent, name } => (
            "create",
            parent.as_ref().map(|p| p.as_str()),
            None,
            Some(name.as_str()),
        ),
        MailboxOp::Rename { id, name } => ("rename", None, Some(id.as_str()), Some(name.as_str())),
        MailboxOp::Delete { id } => ("delete", None, Some(id.as_str()), None),
    };
    let mut stmt = tx.prepare_cached(
        "INSERT INTO mailbox_requests (
            account_id, request_id, op_kind, parent_id, target_id, name,
            attempts, not_before_ns
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (account_id, request_id) DO UPDATE SET
             op_kind = excluded.op_kind,
             parent_id = excluded.parent_id,
             target_id = excluded.target_id,
             name = excluded.name,
             attempts = excluded.attempts,
             not_before_ns = excluded.not_before_ns",
    )?;
    stmt.execute(params![
        account.as_str(),
        u64_to_i64(req.request.0)?,
        op_kind,
        parent_id,
        target_id,
        name,
        i64::from(req.attempts),
        req.not_before.map(instant_to_i64),
    ])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM mailbox_requests WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
