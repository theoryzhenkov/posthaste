//! The rev-log family: the per-account undo/redo history read, and the
//! cursor-move commands. `undo` reverts the step at the cursor by applying
//! the inverse of its recorded diff as one net [`Delta`] through the kernel
//! driver, then moves the cursor down; `redo` re-applies the head of the redo
//! tail and moves the cursor up.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use posthaste_algebra::{Delta, MessageState};
use posthaste_client_models::{ApiErrorKind, RedoIntent, RevLogQuery, RevLogResult, UndoIntent};
use posthaste_domain_model::{
    AccountId, Keyword, MailboxId, MessageId, RevLogSnapshot, RevLogStep,
};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use serde::Deserialize;

use super::mail_mutations::resolve_message_ref;
use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

/// The two-facet change a rev-log step records (`MessageChangeDiff` JSON):
/// what the forward action added and removed, per facet.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct StepDiff {
    keywords: FacetDelta<Keyword>,
    mailboxes: FacetDelta<MailboxId>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct FacetDelta<T> {
    added: Vec<T>,
    removed: Vec<T>,
}

impl<T> Default for FacetDelta<T> {
    fn default() -> Self {
        Self {
            added: Vec::new(),
            removed: Vec::new(),
        }
    }
}

impl StepDiff {
    /// The diff that reverses this one: added and removed swap, per facet.
    fn inverse(&self) -> Self {
        Self {
            keywords: self.keywords.inverse(),
            mailboxes: self.mailboxes.inverse(),
        }
    }
}

impl<T: Clone> FacetDelta<T> {
    fn inverse(&self) -> Self {
        Self {
            added: self.removed.clone(),
            removed: self.added.clone(),
        }
    }

    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

pub(crate) fn evaluate_rev_log(
    app: &AppState,
    query: RevLogQuery,
) -> Result<RevLogResult, ApiFailure> {
    scoped_accounts(app, Some(&query.account_id))?;
    let snapshot = app.app_store.rev_log_snapshot(&query.account_id)?;
    Ok(RevLogResult {
        steps: snapshot.steps,
        cursor: snapshot.cursor,
    })
}

pub(crate) async fn undo(app: &AppState, intent: UndoIntent) -> Result<u64, ApiFailure> {
    let snapshot = read_snapshot(app, &intent.account_id).await?;
    let Some(cursor_step_id) = snapshot.cursor.cursor_step_id.clone() else {
        return Err(cursor_conflict("nothing to undo"));
    };
    let step = find_step(&snapshot, &cursor_step_id)?;
    let (message_id, diff) = decode_step(step)?;
    apply_diff(app, &intent.account_id, &message_id, &diff.inverse()).await?;
    let store = app.app_store.clone();
    let aid = intent.account_id.clone();
    offload_read(move || {
        store.rev_step_back(&aid)?;
        Ok(())
    })
    .await?;
    Ok(app.events.bump())
}

pub(crate) async fn redo(app: &AppState, intent: RedoIntent) -> Result<u64, ApiFailure> {
    let snapshot = read_snapshot(app, &intent.account_id).await?;
    let Some(next_step_id) = snapshot.cursor.redo_tail.first().cloned() else {
        return Err(cursor_conflict("nothing to redo"));
    };
    let step = find_step(&snapshot, &next_step_id)?;
    let (message_id, diff) = decode_step(step)?;
    apply_diff(app, &intent.account_id, &message_id, &diff).await?;
    let store = app.app_store.clone();
    let aid = intent.account_id.clone();
    offload_read(move || {
        store.rev_step_forward(&aid)?;
        Ok(())
    })
    .await?;
    Ok(app.events.bump())
}

/// Apply one diff as a single net [`Delta`] through the kernel driver.
async fn apply_diff(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
    diff: &StepDiff,
) -> Result<(), ApiFailure> {
    if diff.keywords.is_empty() && diff.mailboxes.is_empty() {
        return Ok(());
    }
    let add_kw: BTreeSet<Keyword> = diff.keywords.added.iter().cloned().collect();
    let rem_kw: BTreeSet<Keyword> = diff
        .keywords
        .removed
        .iter()
        .filter(|k| !add_kw.contains(*k))
        .cloned()
        .collect();
    let add_mb: BTreeSet<MailboxId> = diff.mailboxes.added.iter().cloned().collect();
    let rem_mb: BTreeSet<MailboxId> = diff
        .mailboxes
        .removed
        .iter()
        .filter(|m| !add_mb.contains(*m))
        .cloned()
        .collect();

    let delta = Delta::new(
        MessageState {
            mailboxes: add_mb,
            keywords: add_kw,
        },
        MessageState {
            mailboxes: rem_mb,
            keywords: rem_kw,
        },
    )
    .map_err(|err| ApiFailure::internal(format!("rev-log delta conflict: {err:?}")))?;

    let target = resolve_message_ref(app, account_id, message_id).await?;
    app.supervisor
        .submit_user(
            account_id,
            UserEvent::Change(UserChange::Change {
                targets: vec![target],
                delta,
            }),
        )
        .await?;
    Ok(())
}

async fn read_snapshot(
    app: &AppState,
    account_id: &AccountId,
) -> Result<RevLogSnapshot, ApiFailure> {
    scoped_accounts(app, Some(account_id))?;
    let store = app.app_store.clone();
    let account_id = account_id.clone();
    offload_read(move || Ok(store.rev_log_snapshot(&account_id)?)).await
}

fn find_step<'snapshot>(
    snapshot: &'snapshot RevLogSnapshot,
    step_id: &str,
) -> Result<&'snapshot RevLogStep, ApiFailure> {
    snapshot
        .steps
        .iter()
        .find(|step| step.step_id == step_id)
        .ok_or_else(|| {
            ApiFailure::internal(format!("rev-log cursor references missing step {step_id}"))
        })
}

fn decode_step(step: &RevLogStep) -> Result<(MessageId, StepDiff), ApiFailure> {
    let undecodable = |error: &dyn std::fmt::Display| {
        ApiFailure::internal(format!(
            "rev-log step {} holds an undecodable value: {error}",
            step.step_id
        ))
    };
    let message_id = MessageId::new(step.message_id.as_str()).map_err(|e| undecodable(&e))?;
    let diff = serde_json::from_value(step.diff.clone()).map_err(|e| undecodable(&e))?;
    Ok((message_id, diff))
}

fn cursor_conflict(message: &str) -> ApiFailure {
    ApiFailure::new(StatusCode::CONFLICT, ApiErrorKind::Conflict, message, false)
}
