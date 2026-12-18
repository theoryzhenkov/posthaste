//! The sole writer of `authored_messages`.

use posthaste_send::{Authored, FailReason, Hold, SendState, Write};
use posthaste_vocab::{AccountId, MessageIdHeader};
use rusqlite::{params, Transaction};

use crate::error::{instant_to_i64, u64_to_i64};
use crate::StoreError;

pub(crate) fn write(
    tx: &Transaction<'_>,
    account: &AccountId,
    writes: &[Write],
) -> Result<(), StoreError> {
    for authored_write in writes {
        match authored_write {
            Write::Upsert(authored) => upsert(tx, account, authored)?,
            Write::Remove { local, .. } => {
                tx.prepare_cached(
                    "DELETE FROM authored_messages WHERE account_id = ?1 AND local_id = ?2",
                )?
                .execute(params![account.as_str(), local.as_str()])?;
            }
        }
    }
    Ok(())
}

struct SendColumns<'a> {
    kind: &'static str,
    hold_kind: Option<&'static str>,
    hold_mono_ns: Option<i64>,
    hold_wall: Option<String>,
    attempt: Option<i64>,
    fail_kind: Option<&'static str>,
    fail_reason: Option<&'a str>,
}

fn decompose_send(state: &SendState) -> SendColumns<'_> {
    match state {
        SendState::Composing => SendColumns {
            kind: "composing",
            hold_kind: None,
            hold_mono_ns: None,
            hold_wall: None,
            attempt: None,
            fail_kind: None,
            fail_reason: None,
        },
        SendState::Held { due, attempt } => {
            let (hold_kind, hold_mono_ns, hold_wall) = match due {
                Hold::Monotonic(at) => (Some("monotonic"), Some(instant_to_i64(*at)), None),
                Hold::Wall(at) => (Some("wall"), None, Some(at.to_string())),
            };
            SendColumns {
                kind: "held",
                hold_kind,
                hold_mono_ns,
                hold_wall,
                attempt: Some(i64::from(*attempt)),
                fail_kind: None,
                fail_reason: None,
            }
        }
        SendState::Sending { attempt } => SendColumns {
            kind: "sending",
            hold_kind: None,
            hold_mono_ns: None,
            hold_wall: None,
            attempt: Some(i64::from(*attempt)),
            fail_kind: None,
            fail_reason: None,
        },
        SendState::Uncertain => SendColumns {
            kind: "uncertain",
            hold_kind: None,
            hold_mono_ns: None,
            hold_wall: None,
            attempt: None,
            fail_kind: None,
            fail_reason: None,
        },
        SendState::Failed { reason } => {
            let (fail_kind, fail_reason) = match reason {
                FailReason::Rejected(r) => (Some("rejected"), Some(r.0.as_str())),
                FailReason::AttemptsExhausted => (Some("attempts_exhausted"), None),
            };
            SendColumns {
                kind: "failed",
                hold_kind: None,
                hold_mono_ns: None,
                hold_wall: None,
                attempt: None,
                fail_kind,
                fail_reason,
            }
        }
        SendState::Delivered => SendColumns {
            kind: "delivered",
            hold_kind: None,
            hold_mono_ns: None,
            hold_wall: None,
            attempt: None,
            fail_kind: None,
            fail_reason: None,
        },
    }
}

fn upsert(
    tx: &Transaction<'_>,
    account: &AccountId,
    authored: &Authored,
) -> Result<(), StoreError> {
    let message_id = MessageIdHeader::from_local(&authored.local);
    let cols = decompose_send(&authored.send);
    let mut stmt = tx.prepare_cached(
        "INSERT INTO authored_messages (
            account_id, local_id, message_id, content_json, rev,
            send_kind, hold_kind, hold_mono_ns, hold_wall, attempt,
            fail_kind, fail_reason
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (account_id, local_id) DO UPDATE SET
             message_id = excluded.message_id,
             content_json = excluded.content_json,
             rev = excluded.rev,
             send_kind = excluded.send_kind,
             hold_kind = excluded.hold_kind,
             hold_mono_ns = excluded.hold_mono_ns,
             hold_wall = excluded.hold_wall,
             attempt = excluded.attempt,
             fail_kind = excluded.fail_kind,
             fail_reason = excluded.fail_reason",
    )?;
    stmt.execute(params![
        account.as_str(),
        authored.local.as_str(),
        message_id.normalized(),
        serde_json::to_string(&authored.content)?,
        u64_to_i64(authored.rev.0)?,
        cols.kind,
        cols.hold_kind,
        cols.hold_mono_ns,
        cols.hold_wall.as_deref(),
        cols.attempt,
        cols.fail_kind,
        cols.fail_reason,
    ])?;
    Ok(())
}

pub(crate) fn delete_account(tx: &Transaction<'_>, account: &AccountId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM authored_messages WHERE account_id = ?1",
        params![account.as_str()],
    )?;
    Ok(())
}
