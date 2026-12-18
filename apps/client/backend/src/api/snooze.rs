//! The snooze family: park a message in the snooze-role mailbox with a
//! return time, or bring it back to the inbox now. Both commands emit net
//! [`Delta`]s through the account's kernel driver.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use posthaste_algebra::{Delta, MessageState};
use posthaste_client_models::{ApiErrorKind, SnoozeIntent, UnsnoozeIntent};
use posthaste_domain_model::{AccountId, MailboxId, MailboxRole};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_vocab::{MessageRef, ProviderId};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

pub(crate) async fn snooze(app: &AppState, intent: SnoozeIntent) -> Result<u64, ApiFailure> {
    let until = intent.until.unix_timestamp();
    let snooze_box = mailbox_with_role(app, &intent.account_id, MailboxRole::Snooze).await?;
    let inbox_box = find_mailbox_with_role(app, &intent.account_id, MailboxRole::Inbox).await?;
    let pid = ProviderId::new(intent.message_id.as_str())?;

    let add_boxes = BTreeSet::from([snooze_box.clone()]);
    let mut rem_boxes = BTreeSet::new();
    if let Some(inbox) = inbox_box {
        if inbox != snooze_box {
            rem_boxes.insert(inbox);
        }
    }
    let delta = Delta::new(
        MessageState {
            mailboxes: add_boxes,
            keywords: BTreeSet::new(),
        },
        MessageState {
            mailboxes: rem_boxes,
            keywords: BTreeSet::new(),
        },
    )
    .map_err(|err| ApiFailure::malformed(format!("invalid snooze delta: {err:?}")))?;

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Remote(pid.clone())],
                delta,
            }),
        )
        .await?;

    let store = app.app_store.clone();
    let aid = intent.account_id.clone();
    offload_read(move || {
        store.snooze(&aid, &pid, until)?;
        Ok(())
    })
    .await?;
    Ok(generation)
}

pub(crate) async fn unsnooze(app: &AppState, intent: UnsnoozeIntent) -> Result<u64, ApiFailure> {
    let inbox_box = mailbox_with_role(app, &intent.account_id, MailboxRole::Inbox).await?;
    let snooze_box = find_mailbox_with_role(app, &intent.account_id, MailboxRole::Snooze).await?;
    let pid = ProviderId::new(intent.message_id.as_str())?;

    let add_boxes = BTreeSet::from([inbox_box.clone()]);
    let mut rem_boxes = BTreeSet::new();
    if let Some(snooze) = snooze_box {
        if snooze != inbox_box {
            rem_boxes.insert(snooze);
        }
    }
    let delta = Delta::new(
        MessageState {
            mailboxes: add_boxes,
            keywords: BTreeSet::new(),
        },
        MessageState {
            mailboxes: rem_boxes,
            keywords: BTreeSet::new(),
        },
    )
    .map_err(|err| ApiFailure::malformed(format!("invalid unsnooze delta: {err:?}")))?;

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Remote(pid.clone())],
                delta,
            }),
        )
        .await?;

    let store = app.app_store.clone();
    let aid = intent.account_id.clone();
    offload_read(move || {
        store.clear_snooze(&aid, &pid)?;
        Ok(())
    })
    .await?;
    Ok(generation)
}

async fn find_mailbox_with_role(
    app: &AppState,
    account_id: &AccountId,
    role: MailboxRole,
) -> Result<Option<MailboxId>, ApiFailure> {
    scoped_accounts(app, Some(account_id))?;
    let store = app.app_store.clone();
    let aid = account_id.clone();
    offload_read(move || {
        Ok(store
            .query_mailbox_counts(&aid)?
            .into_iter()
            .find(|mailbox| mailbox.role == Some(role))
            .map(|mailbox| mailbox.id))
    })
    .await
}

async fn mailbox_with_role(
    app: &AppState,
    account_id: &AccountId,
    role: MailboxRole,
) -> Result<MailboxId, ApiFailure> {
    find_mailbox_with_role(app, account_id, role)
        .await?
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::CONFLICT,
                ApiErrorKind::Conflict,
                format!("no mailbox has the {} role", role.as_str()),
                false,
            )
        })
}
