//! Automation backfill jobs: the sole writer of `app_automation_backfill_job`.
//! A job records one rule being applied to mail that arrived before the rule
//! existed, so an interrupted backfill is visible after a restart.

use posthaste_vocab::{AccountId, Timestamp};
use rusqlite::{params, Connection, Row, Transaction};

use super::{corrupt, AppStoreError};

/// Where a backfill job stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackfillStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

impl BackfillStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Whether the job has stopped for good.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// One backfill job.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackfillJob {
    pub id: i64,
    pub account_id: AccountId,
    pub rule_id: String,
    pub status: BackfillStatus,
    /// Messages the rule's condition has matched so far.
    pub matched: u64,
    /// Matched messages the rule's actions have been applied to.
    pub applied: u64,
    pub started_at: Timestamp,
    /// Set while the status is finished.
    pub finished_at: Option<Timestamp>,
    pub last_error: Option<String>,
}

/// A job's progress, as the worker reports it. The counts are totals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackfillProgress {
    pub status: BackfillStatus,
    pub matched: u64,
    pub applied: u64,
    pub last_error: Option<String>,
}

const JOB_COLUMNS: &str =
    "id, account_id, rule_id, status, matched, applied, started_at, finished_at, last_error";

pub(super) fn create(
    tx: &Transaction<'_>,
    account: &AccountId,
    rule_id: &str,
    started_at: Timestamp,
) -> Result<BackfillJob, AppStoreError> {
    tx.prepare_cached(
        "INSERT INTO app_automation_backfill_job (
            account_id, rule_id, status, matched, applied, started_at
         ) VALUES (?1, ?2, ?3, 0, 0, ?4)",
    )?
    .execute(params![
        account.as_str(),
        rule_id,
        BackfillStatus::Pending.as_str(),
        started_at.to_string(),
    ])?;
    Ok(BackfillJob {
        id: tx.last_insert_rowid(),
        account_id: account.clone(),
        rule_id: rule_id.to_string(),
        status: BackfillStatus::Pending,
        matched: 0,
        applied: 0,
        started_at,
        finished_at: None,
        last_error: None,
    })
}

pub(super) fn update(
    tx: &Transaction<'_>,
    id: i64,
    progress: &BackfillProgress,
    now: Timestamp,
) -> Result<Option<BackfillJob>, AppStoreError> {
    let finished_at = progress.status.is_finished().then(|| now.to_string());
    tx.prepare_cached(
        "UPDATE app_automation_backfill_job
         SET status = ?2, matched = ?3, applied = ?4, finished_at = ?5, last_error = ?6
         WHERE id = ?1",
    )?
    .execute(params![
        id,
        progress.status.as_str(),
        count_to_i64(progress.matched)?,
        count_to_i64(progress.applied)?,
        finished_at,
        progress.last_error,
    ])?;
    let mut statement = tx.prepare_cached(&format!(
        "SELECT {JOB_COLUMNS} FROM app_automation_backfill_job WHERE id = ?1"
    ))?;
    let mut rows = statement.query(params![id])?;
    rows.next()?.map(job_from_row).transpose()
}

pub(super) fn list(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<BackfillJob>, AppStoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {JOB_COLUMNS} FROM app_automation_backfill_job
         WHERE account_id = ?1 ORDER BY id ASC"
    ))?;
    let mut rows = statement.query(params![account.as_str()])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        jobs.push(job_from_row(row)?);
    }
    Ok(jobs)
}

pub(super) fn ensure_for_rule(
    tx: &Transaction<'_>,
    account: &AccountId,
    rule_id: &str,
    now: Timestamp,
) -> Result<BackfillJob, AppStoreError> {
    let existing = {
        let mut statement = tx.prepare_cached(&format!(
            "SELECT {JOB_COLUMNS} FROM app_automation_backfill_job
             WHERE account_id = ?1 AND rule_id = ?2
             ORDER BY id DESC LIMIT 1"
        ))?;
        let mut rows = statement.query(params![account.as_str(), rule_id])?;
        rows.next()?.map(job_from_row).transpose()?
    };
    if let Some(job) = existing {
        return Ok(job);
    }
    create(tx, account, rule_id, now)
}

pub(super) fn reset_for_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached("DELETE FROM app_automation_backfill_job WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    reset_for_account(tx, account)
}

fn job_from_row(row: &Row<'_>) -> Result<BackfillJob, AppStoreError> {
    let account_id: String = row.get(1)?;
    let status: String = row.get(3)?;
    let started_at: String = row.get(6)?;
    let finished_at: Option<String> = row.get(7)?;
    let timestamp = |value: String| {
        value
            .parse::<Timestamp>()
            .map_err(|error| corrupt("app_automation_backfill_job timestamp", error))
    };
    Ok(BackfillJob {
        id: row.get(0)?,
        account_id: AccountId::new(account_id)
            .map_err(|error| corrupt("app_automation_backfill_job.account_id", error))?,
        rule_id: row.get(2)?,
        status: BackfillStatus::parse(&status)
            .ok_or_else(|| AppStoreError::Corrupt(format!("unknown backfill status {status:?}")))?,
        matched: count_from_i64(row.get(4)?)?,
        applied: count_from_i64(row.get(5)?)?,
        started_at: timestamp(started_at)?,
        finished_at: finished_at.map(timestamp).transpose()?,
        last_error: row.get(8)?,
    })
}

fn count_to_i64(count: u64) -> Result<i64, AppStoreError> {
    i64::try_from(count).map_err(|_| {
        AppStoreError::InvalidQuery(format!("count {count} exceeds the SQLite integer range"))
    })
}

fn count_from_i64(count: i64) -> Result<u64, AppStoreError> {
    u64::try_from(count).map_err(|error| corrupt("app_automation_backfill_job count", error))
}
