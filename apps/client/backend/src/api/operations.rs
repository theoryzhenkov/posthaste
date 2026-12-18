//! The pending-operations family (Slice 8b compatibility projection over the
//! kernel's authored, patch, and mailbox-request planes; replaced by typed
//! kernel queries in Slice 8c).

use axum::http::StatusCode;
use posthaste_algebra::Patch;
use posthaste_client_models::{
    ApiErrorKind, CancelOperationIntent, PendingOperationRow, PendingOperationsQuery,
    PendingOperationsResult, RetryOperationIntent,
};
use posthaste_domain_model::{OperationEntityKind, OperationId, OperationKind, OperationState};
use posthaste_kernel::UserEvent;
use posthaste_send::{Event as SendEvent, FailReason, Hold, SendState};
use posthaste_vocab::{LocalId, MessageRef};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

pub(crate) fn evaluate_pending_operations(
    app: &AppState,
    query: PendingOperationsQuery,
) -> Result<PendingOperationsResult, ApiFailure> {
    let now = posthaste_domain_model::timestamp_now();
    let mut rows = Vec::new();
    for account_id in scoped_accounts(app, query.account_id.as_ref())? {
        for authored in app.kernel_store.authored_messages(&account_id)? {
            let (state, attempts, last_error, send_at) = match &authored.send {
                SendState::Composing | SendState::Delivered => continue,
                SendState::Held { due, attempt } => {
                    let send_at = match due {
                        Hold::Wall(ts) => Some(*ts),
                        Hold::Monotonic(_) => None,
                    };
                    (OperationState::Pending, *attempt, None, send_at)
                }
                SendState::Sending { attempt } => (OperationState::Inflight, *attempt, None, None),
                SendState::Uncertain => (
                    OperationState::DispatchUncertain,
                    1,
                    Some("delivery outcome uncertain; confirm or retry".to_string()),
                    None,
                ),
                SendState::Failed { reason } => {
                    let msg = match reason {
                        FailReason::Rejected(r) => format!("send rejected: {r:?}"),
                        FailReason::AttemptsExhausted => "send attempts exhausted".to_string(),
                    };
                    (OperationState::Failed, 1, Some(msg), None)
                }
            };
            rows.push(PendingOperationRow {
                id: OperationId::new(authored.local.as_str())?,
                account_id: account_id.clone(),
                kind: OperationKind::Send,
                state,
                entity_kind: OperationEntityKind::Draft,
                entity_id: authored.local.as_str().to_string(),
                attempts,
                last_error,
                send_at,
                created_at: now,
                updated_at: now,
            });
        }

        for (target, patch) in app.kernel_store.pending_patches(&account_id)? {
            let (entity_kind, entity_id) = match &target {
                MessageRef::Remote(pid) => (OperationEntityKind::Message, pid.as_str().to_string()),
                MessageRef::Authored(lid) => (OperationEntityKind::Draft, lid.as_str().to_string()),
            };
            let kind = match &patch.patch {
                Patch::Destroy => OperationKind::Destroy,
                Patch::Change(delta) => {
                    if !delta.add().mailboxes.is_empty() || !delta.remove().mailboxes.is_empty() {
                        OperationKind::ReplaceMailboxes
                    } else {
                        OperationKind::SetKeywords
                    }
                }
            };
            rows.push(PendingOperationRow {
                id: OperationId::new(format!("patch:{entity_id}"))?,
                account_id: account_id.clone(),
                kind,
                state: OperationState::Pending,
                entity_kind,
                entity_id,
                attempts: patch.attempts,
                last_error: None,
                send_at: None,
                created_at: now,
                updated_at: now,
            });
        }

        for (req_id, req) in app.kernel_store.pending_mailbox_requests(&account_id)? {
            let entity_id = format!("mailbox:{}", req_id.0);
            rows.push(PendingOperationRow {
                id: OperationId::new(format!("mb:{}", req_id.0))?,
                account_id: account_id.clone(),
                kind: OperationKind::ReplaceMailboxes,
                state: OperationState::Pending,
                entity_kind: OperationEntityKind::Message,
                entity_id,
                attempts: req.attempts,
                last_error: None,
                send_at: None,
                created_at: now,
                updated_at: now,
            });
        }
    }
    rows.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
    Ok(PendingOperationsResult { rows })
}

pub(crate) async fn retry_operation(
    app: &AppState,
    intent: RetryOperationIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let op_str = intent.operation_id.as_str();
    let local = LocalId::new(op_str)?;

    let authored = {
        let kstore = app.kernel_store.clone();
        let aid = intent.account_id.clone();
        let local_c = local.clone();
        offload_read(move || {
            Ok(kstore
                .authored_messages(&aid)?
                .into_iter()
                .find(|row| row.local == local_c))
        })
        .await?
    };

    if let Some(row) = authored {
        if !matches!(row.send, SendState::Failed { .. } | SendState::Uncertain) {
            return Err(ApiFailure::new(
                StatusCode::CONFLICT,
                ApiErrorKind::Conflict,
                "only a failed or dispatch-uncertain operation can be retried",
                false,
            ));
        }
        let (_, generation) = app
            .supervisor
            .submit_user(
                &intent.account_id,
                UserEvent::Send {
                    local,
                    event: SendEvent::RetrySend,
                },
            )
            .await?;
        return Ok(generation);
    }

    Err(ApiFailure::unknown_id(format!("operation {op_str}")))
}

pub(crate) async fn cancel_operation(
    app: &AppState,
    intent: CancelOperationIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let op_str = intent.operation_id.as_str();
    let local = LocalId::new(op_str)?;

    let authored = {
        let kstore = app.kernel_store.clone();
        let aid = intent.account_id.clone();
        let local_c = local.clone();
        offload_read(move || {
            Ok(kstore
                .authored_messages(&aid)?
                .into_iter()
                .find(|row| row.local == local_c))
        })
        .await?
    };

    let Some(row) = authored else {
        return Err(ApiFailure::unknown_id(format!("operation {op_str}")));
    };

    let event = match row.send {
        SendState::Held { .. } => SendEvent::CancelSend,
        SendState::Failed { .. } | SendState::Uncertain => SendEvent::Discard,
        SendState::Sending { .. } => SendEvent::CancelSend,
        SendState::Composing | SendState::Delivered => {
            return Err(ApiFailure::unknown_id(format!("operation {op_str}")));
        }
    };

    let (_, generation) = app
        .supervisor
        .submit_user(&intent.account_id, UserEvent::Send { local, event })
        .await?;
    Ok(generation)
}
