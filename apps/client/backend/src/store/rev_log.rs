//! The per-account undo/redo history: the sole writer of `app_rev_log` and
//! `app_rev_cursor`.
//!
//! Steps are ordered by `seq`. The cursor holds the `seq` of the topmost
//! applied step (0 when all are undone); the steps above it are the redo
//! tail. A forward action appends above everything and drops the redo tail,
//! undo moves the cursor down one step, and redo moves it up one. The `diff`
//! is opaque here: the caller applies it, or its inverse.
//!
//! @spec docs/eph/DESIGN-L2-undo-redo-revlog-contract

use posthaste_domain_model::{RevCursor, RevLogSnapshot, RevLogStep};
use posthaste_vocab::{AccountId, Timestamp};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde_json::Value;

use super::{corrupt, AppStoreError};

/// The most steps kept per account; an append drops the oldest beyond it.
pub const MAX_REV_LOG_HISTORY: usize = 50;

/// A forward action to record.
#[derive(Clone, Copy, Debug)]
pub struct NewRevStep<'a> {
    pub message_id: &'a str,
    pub source_id: &'a str,
    /// `MessageChangeDiff` JSON.
    pub diff: &'a Value,
}

const STEP_COLUMNS: &str = "id, seq, message_id, source_id, diff_json, created_at";

pub(super) fn append(
    tx: &Transaction<'_>,
    account: &AccountId,
    step: &NewRevStep<'_>,
    created_at: Timestamp,
) -> Result<RevLogStep, AppStoreError> {
    let cursor = cursor_seq(tx, account)?;
    // Taken before the redo tail is dropped, so a `seq` is never reused.
    let seq: i64 = tx
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) + 1 FROM app_rev_log WHERE account_id = ?1")?
        .query_row(params![account.as_str()], |row| row.get(0))?;
    tx.prepare_cached("DELETE FROM app_rev_log WHERE account_id = ?1 AND seq > ?2")?
        .execute(params![account.as_str(), cursor])?;
    tx.prepare_cached(
        "INSERT INTO app_rev_log (account_id, seq, message_id, source_id, diff_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        account.as_str(),
        seq,
        step.message_id,
        step.source_id,
        serde_json::to_string(step.diff)?,
        created_at.to_string(),
    ])?;
    let id = tx.last_insert_rowid();
    set_cursor(tx, account, seq)?;
    // Every step left is at or below the new one: drop the oldest beyond the cap.
    tx.prepare_cached(
        "DELETE FROM app_rev_log WHERE account_id = ?1 AND seq <= (
             SELECT seq FROM app_rev_log WHERE account_id = ?1
             ORDER BY seq DESC LIMIT 1 OFFSET ?2
         )",
    )?
    .execute(params![account.as_str(), MAX_REV_LOG_HISTORY as i64])?;
    Ok(RevLogStep {
        step_id: id.to_string(),
        seq: seq_to_u32(seq)?,
        message_id: step.message_id.to_string(),
        source_id: step.source_id.to_string(),
        diff: step.diff.clone(),
        created_at,
    })
}

pub(super) fn step_back(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<Option<RevLogStep>, AppStoreError> {
    let cursor = cursor_seq(tx, account)?;
    let Some(applied) = neighbour(tx, account, "seq <= ?2 ORDER BY seq DESC", cursor)? else {
        return Ok(None);
    };
    let below = neighbour(
        tx,
        account,
        "seq < ?2 ORDER BY seq DESC",
        i64::from(applied.seq),
    )?;
    set_cursor(tx, account, below.map_or(0, |step| i64::from(step.seq)))?;
    Ok(Some(applied))
}

pub(super) fn step_forward(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<Option<RevLogStep>, AppStoreError> {
    let cursor = cursor_seq(tx, account)?;
    let Some(undone) = neighbour(tx, account, "seq > ?2 ORDER BY seq ASC", cursor)? else {
        return Ok(None);
    };
    set_cursor(tx, account, i64::from(undone.seq))?;
    Ok(Some(undone))
}

pub(super) fn snapshot(
    conn: &Connection,
    account: &AccountId,
) -> Result<RevLogSnapshot, AppStoreError> {
    let cursor = cursor_seq(conn, account)?;
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {STEP_COLUMNS} FROM app_rev_log WHERE account_id = ?1 ORDER BY seq ASC"
    ))?;
    let mut rows = statement.query(params![account.as_str()])?;
    let mut steps = Vec::new();
    while let Some(row) = rows.next()? {
        steps.push(step_from_row(row)?);
    }
    let applied = |step: &&RevLogStep| i64::from(step.seq) <= cursor;
    Ok(RevLogSnapshot {
        cursor: RevCursor {
            cursor_step_id: steps.iter().rfind(applied).map(|step| step.step_id.clone()),
            redo_tail: steps
                .iter()
                .filter(|step| !applied(step))
                .map(|step| step.step_id.clone())
                .collect(),
        },
        steps,
    })
}

fn cursor_seq(conn: &Connection, account: &AccountId) -> Result<i64, AppStoreError> {
    let cursor: Option<i64> = conn
        .prepare_cached("SELECT cursor_seq FROM app_rev_cursor WHERE account_id = ?1")?
        .query_row(params![account.as_str()], |row| row.get(0))
        .optional()?;
    Ok(cursor.unwrap_or(0))
}

fn set_cursor(tx: &Transaction<'_>, account: &AccountId, seq: i64) -> Result<(), AppStoreError> {
    tx.prepare_cached(
        "INSERT INTO app_rev_cursor (account_id, cursor_seq) VALUES (?1, ?2)
         ON CONFLICT (account_id) DO UPDATE SET cursor_seq = excluded.cursor_seq",
    )?
    .execute(params![account.as_str(), seq])?;
    Ok(())
}

/// The first step matching `filter`, a fixed `seq` comparison against `?2`
/// with its ordering.
fn neighbour(
    conn: &Connection,
    account: &AccountId,
    filter: &'static str,
    seq: i64,
) -> Result<Option<RevLogStep>, AppStoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {STEP_COLUMNS} FROM app_rev_log WHERE account_id = ?1 AND {filter} LIMIT 1"
    ))?;
    let mut rows = statement.query(params![account.as_str(), seq])?;
    rows.next()?.map(step_from_row).transpose()
}

fn step_from_row(row: &Row<'_>) -> Result<RevLogStep, AppStoreError> {
    let id: i64 = row.get(0)?;
    let diff: String = row.get(4)?;
    let created_at: String = row.get(5)?;
    Ok(RevLogStep {
        step_id: id.to_string(),
        seq: seq_to_u32(row.get(1)?)?,
        message_id: row.get(2)?,
        source_id: row.get(3)?,
        diff: serde_json::from_str(&diff)?,
        created_at: created_at
            .parse()
            .map_err(|error| corrupt("app_rev_log.created_at", error))?,
    })
}

fn seq_to_u32(seq: i64) -> Result<u32, AppStoreError> {
    u32::try_from(seq).map_err(|error| corrupt("app_rev_log.seq", error))
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached("DELETE FROM app_rev_log WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    tx.prepare_cached("DELETE FROM app_rev_cursor WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}
