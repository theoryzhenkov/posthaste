//! The pending-work family: direct typed read over the kernel's authored,
//! patch, mailbox-request, and notice planes, plus `retrySend`, `cancelSend`,
//! and `dismissNotice` (`L1-backend §6, §8`).

use axum::http::StatusCode;
use posthaste_algebra::Patch;
use posthaste_client_models::{
    ApiErrorKind, AuthoredSendState, CancelSendIntent, DismissNoticeIntent, MailboxRequestKind,
    NoticeRow, PatchTargetKind, PendingAuthoredRow, PendingMailboxRequestRow, PendingPatchKind,
    PendingPatchRow, PendingWorkQuery, PendingWorkResult, RetrySendIntent,
};
use posthaste_kernel::UserEvent;
use posthaste_planner::mailbox::MailboxOp;
use posthaste_port::Notice;
use posthaste_send::{Event as SendEvent, FailReason, Hold, SendState};
use posthaste_vocab::{LocalId, MessageRef};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

pub(crate) fn evaluate_pending_work(
    app: &AppState,
    query: PendingWorkQuery,
) -> Result<PendingWorkResult, ApiFailure> {
    let mut result = PendingWorkResult::default();
    for account_id in scoped_accounts(app, query.account_id.as_ref())? {
        for authored in app.kernel_store.authored_messages(&account_id)? {
            let (state, attempts, last_error, send_at) = match &authored.send {
                SendState::Composing | SendState::Delivered => continue,
                SendState::Held { due, attempt } => {
                    let send_at = match due {
                        Hold::Wall(ts) => Some(*ts),
                        Hold::Monotonic(_) => None,
                    };
                    (AuthoredSendState::Held, *attempt, None, send_at)
                }
                SendState::Sending { attempt } => {
                    (AuthoredSendState::Sending, *attempt, None, None)
                }
                SendState::Uncertain => (
                    AuthoredSendState::Uncertain,
                    1,
                    Some("delivery outcome uncertain; confirm or retry".to_string()),
                    None,
                ),
                SendState::Failed { reason } => {
                    let msg = match reason {
                        FailReason::Rejected(r) => format!("send rejected: {}", r.0),
                        FailReason::AttemptsExhausted => "send attempts exhausted".to_string(),
                    };
                    (AuthoredSendState::Failed, 1, Some(msg), None)
                }
            };
            result.authored.push(PendingAuthoredRow {
                local_id: authored.local.as_str().to_string(),
                account_id: account_id.clone(),
                state,
                subject: authored.content.subject,
                to: authored.content.to,
                attempts,
                last_error,
                send_at,
            });
        }

        for (target, patch) in app.kernel_store.pending_patches(&account_id)? {
            let (target_kind, target_id) = match &target {
                MessageRef::Remote(pid) => (PatchTargetKind::Remote, pid.as_str().to_string()),
                MessageRef::Authored(lid) => (PatchTargetKind::Authored, lid.as_str().to_string()),
            };
            let kind = match &patch.patch {
                Patch::Destroy => PendingPatchKind::Destroy,
                Patch::Change(delta) => {
                    let has_mb =
                        !delta.add().mailboxes.is_empty() || !delta.remove().mailboxes.is_empty();
                    let has_kw =
                        !delta.add().keywords.is_empty() || !delta.remove().keywords.is_empty();
                    match (has_mb, has_kw) {
                        (true, true) => PendingPatchKind::Change,
                        (true, false) => PendingPatchKind::ChangeMailboxes,
                        _ => PendingPatchKind::ChangeKeywords,
                    }
                }
            };
            result.patches.push(PendingPatchRow {
                account_id: account_id.clone(),
                target_kind,
                target_id,
                kind,
                attempts: patch.attempts,
            });
        }

        for (req_id, req) in app.kernel_store.pending_mailbox_requests(&account_id)? {
            let (kind, name, mailbox_id) = match &req.op {
                MailboxOp::Create { name, .. } => {
                    (MailboxRequestKind::Create, Some(name.clone()), None)
                }
                MailboxOp::Rename { id, name } => (
                    MailboxRequestKind::Rename,
                    Some(name.clone()),
                    Some(id.clone()),
                ),
                MailboxOp::Delete { id } => (MailboxRequestKind::Delete, None, Some(id.clone())),
            };
            result.mailbox_requests.push(PendingMailboxRequestRow {
                account_id: account_id.clone(),
                request_id: req_id.0,
                kind,
                name,
                mailbox_id,
                attempts: req.attempts,
            });
        }

        for stored in app.kernel_store.notices(&account_id)? {
            let (kind, message) = describe_notice(&stored.notice);
            result.notices.push(NoticeRow {
                id: stored.id,
                account_id: account_id.clone(),
                kind: kind.to_string(),
                message,
            });
        }
    }
    Ok(result)
}

pub(crate) async fn retry_send(app: &AppState, intent: RetrySendIntent) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let local = LocalId::new(intent.local_id.as_str())?;
    let authored = load_authored(app, &intent.account_id, &local).await?;
    let Some(row) = authored else {
        return Err(ApiFailure::unknown_id(format!(
            "authored {}",
            local.as_str()
        )));
    };
    if !matches!(row.send, SendState::Failed { .. } | SendState::Uncertain) {
        return Err(ApiFailure::new(
            StatusCode::CONFLICT,
            ApiErrorKind::Conflict,
            "only a failed or uncertain send can be retried",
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
    Ok(generation)
}

pub(crate) async fn cancel_send(
    app: &AppState,
    intent: CancelSendIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let local = LocalId::new(intent.local_id.as_str())?;
    let authored = load_authored(app, &intent.account_id, &local).await?;
    let Some(row) = authored else {
        return Err(ApiFailure::unknown_id(format!(
            "authored {}",
            local.as_str()
        )));
    };
    let event = match row.send {
        SendState::Held { .. } | SendState::Sending { .. } => SendEvent::CancelSend,
        SendState::Failed { .. } | SendState::Uncertain => SendEvent::Discard,
        SendState::Composing | SendState::Delivered => {
            return Err(ApiFailure::unknown_id(format!(
                "pending send {}",
                local.as_str()
            )));
        }
    };
    let (_, generation) = app
        .supervisor
        .submit_user(&intent.account_id, UserEvent::Send { local, event })
        .await?;
    Ok(generation)
}

pub(crate) async fn dismiss_notice(
    app: &AppState,
    intent: DismissNoticeIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let kstore = app.kernel_store.clone();
    let aid = intent.account_id.clone();
    let notice_id = intent.notice_id;
    offload_read(move || {
        kstore.dismiss_notice(&aid, notice_id)?;
        Ok(())
    })
    .await?;
    Ok(app.events.bump())
}

async fn load_authored(
    app: &AppState,
    account_id: &posthaste_domain_model::AccountId,
    local: &LocalId,
) -> Result<Option<posthaste_send::Authored>, ApiFailure> {
    let kstore = app.kernel_store.clone();
    let aid = account_id.clone();
    let local_c = local.clone();
    offload_read(move || {
        Ok(kstore
            .authored_messages(&aid)?
            .into_iter()
            .find(|row| row.local == local_c))
    })
    .await
}

fn describe_notice(notice: &Notice) -> (&'static str, String) {
    match notice {
        Notice::ChangeRejected { reason, .. } => (
            "changeRejected",
            format!("Change rejected by provider: {}", reason.0),
        ),
        Notice::ChangeExhausted { .. } => (
            "changeExhausted",
            "Change could not be applied after repeated attempts".to_string(),
        ),
        Notice::SendRejected { reason, .. } => (
            "sendRejected",
            format!("Send rejected by provider: {}", reason.0),
        ),
        Notice::SendExhausted { .. } => (
            "sendExhausted",
            "Send failed after repeated attempts".to_string(),
        ),
        Notice::SendUncertain { .. } => (
            "sendUncertain",
            "Send outcome is uncertain — retry or discard in Outbox".to_string(),
        ),
        Notice::MailboxRejected { reason, .. } => (
            "mailboxRejected",
            format!("Mailbox change rejected: {}", reason.0),
        ),
        Notice::MailboxExhausted { .. } => (
            "mailboxExhausted",
            "Mailbox change failed after repeated attempts".to_string(),
        ),
    }
}
