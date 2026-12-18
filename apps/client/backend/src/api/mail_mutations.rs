//! Mail-mutation commands: keywords, net mailbox membership deltas, destroy.
//!
//! Every mutation compiles directly to a net [`Delta`] or
//! [`UserChange::Destroy`] submitted through the account's kernel driver —
//! never a whole-set mailbox replacement (`K8`). Reversible mutations record
//! their effective delta in the per-account rev-log (`AppStore::append_rev_step`),
//! which `undo`/`redo` replay.

use std::collections::BTreeSet;

use posthaste_algebra::{Delta, MessageState};
use posthaste_client_models::{ChangeMailboxesIntent, DestroyMessageIntent, SetKeywordsIntent};
use posthaste_domain_model::{AccountId, Keyword, MailboxId, MailboxRole, MessageId};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_vocab::{LocalId, MessageRef, ProviderId};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::store::NewRevStep;
use crate::AppState;

pub(crate) async fn set_keywords(
    app: &AppState,
    intent: SetKeywordsIntent,
) -> Result<u64, ApiFailure> {
    if let Some(keyword) = intent.change.conflicting_keyword() {
        return Err(ApiFailure::malformed(format!(
            "keyword {keyword} is in both add and remove"
        )));
    }
    scoped_accounts(app, Some(&intent.account_id))?;
    let before = effective_state(app, &intent.account_id, &intent.message_id).await?;
    let target = resolve_message_ref(app, &intent.account_id, &intent.message_id).await?;

    let delta = Delta::new(
        MessageState {
            mailboxes: BTreeSet::new(),
            keywords: intent.change.add.iter().cloned().collect(),
        },
        MessageState {
            mailboxes: BTreeSet::new(),
            keywords: intent.change.remove.iter().cloned().collect(),
        },
    )
    .map_err(|err| ApiFailure::malformed(format!("invalid keyword delta: {err:?}")))?;

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Change {
                targets: vec![target],
                delta,
            }),
        )
        .await?;

    if intent.record_undo.unwrap_or(true) {
        if let Some((current_keywords, _)) = before {
            let added: Vec<&Keyword> = intent
                .change
                .add
                .iter()
                .filter(|keyword| !current_keywords.contains(keyword))
                .collect();
            let removed: Vec<&Keyword> = intent
                .change
                .remove
                .iter()
                .filter(|keyword| current_keywords.contains(keyword))
                .collect();
            record_step(
                app,
                &intent.account_id,
                &intent.message_id,
                serde_json::json!({
                    "keywords": { "added": added, "removed": removed },
                    "mailboxes": { "added": [], "removed": [] },
                }),
                added.is_empty() && removed.is_empty(),
            )
            .await;
        }
    }
    Ok(generation)
}

pub(crate) async fn change_mailboxes(
    app: &AppState,
    intent: ChangeMailboxesIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let add_boxes: BTreeSet<MailboxId> = intent.add.into_iter().collect();
    let rem_boxes: BTreeSet<MailboxId> = intent.remove.into_iter().collect();
    if let Some(conflict) = add_boxes.intersection(&rem_boxes).next() {
        return Err(ApiFailure::malformed(format!(
            "mailbox {} is in both add and remove",
            conflict.as_str()
        )));
    }
    if add_boxes.is_empty() && rem_boxes.is_empty() {
        return Ok(app.events.generation());
    }

    let before = effective_state(app, &intent.account_id, &intent.message_id).await?;
    let target = resolve_message_ref(app, &intent.account_id, &intent.message_id).await?;

    let delta = Delta::new(
        MessageState {
            mailboxes: add_boxes.clone(),
            keywords: BTreeSet::new(),
        },
        MessageState {
            mailboxes: rem_boxes.clone(),
            keywords: BTreeSet::new(),
        },
    )
    .map_err(|err| ApiFailure::malformed(format!("invalid mailbox delta: {err:?}")))?;

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Change {
                targets: vec![target],
                delta,
            }),
        )
        .await?;

    // Preserve snooze invariant: removing a snooze-role mailbox clears the
    // snooze schedule.
    if let Ok(pid) = ProviderId::new(intent.message_id.as_str()) {
        let store = app.app_store.clone();
        let aid = intent.account_id.clone();
        let rem_c = rem_boxes.clone();
        let _ = offload_read(move || {
            let snooze_box = store
                .query_mailbox_counts(&aid)?
                .into_iter()
                .find(|m| m.role == Some(MailboxRole::Snooze))
                .map(|m| m.id);
            if snooze_box.is_some_and(|id| rem_c.contains(&id)) {
                store.clear_snooze(&aid, &pid)?;
            }
            Ok(())
        })
        .await;
    }

    if let Some((_, current_mailboxes)) = before {
        let current_set: BTreeSet<MailboxId> = current_mailboxes.into_iter().collect();
        let added: Vec<&str> = add_boxes
            .iter()
            .filter(|id| !current_set.contains(*id))
            .map(MailboxId::as_str)
            .collect();
        let removed: Vec<&str> = rem_boxes
            .iter()
            .filter(|id| current_set.contains(*id))
            .map(MailboxId::as_str)
            .collect();
        record_step(
            app,
            &intent.account_id,
            &intent.message_id,
            serde_json::json!({
                "keywords": { "added": [], "removed": [] },
                "mailboxes": { "added": added, "removed": removed },
            }),
            added.is_empty() && removed.is_empty(),
        )
        .await;
    }

    Ok(generation)
}

pub(crate) async fn destroy(
    app: &AppState,
    intent: DestroyMessageIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let target = resolve_message_ref(app, &intent.account_id, &intent.message_id).await?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Destroy {
                targets: vec![target],
            }),
        )
        .await?;
    Ok(generation)
}

/// Resolves an API [`MessageId`] to a kernel [`MessageRef`], recognizing local
/// authored rows first and falling back to remote provider ids.
pub(crate) async fn resolve_message_ref(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
) -> Result<MessageRef, ApiFailure> {
    let kstore = app.kernel_store.clone();
    let aid = account_id.clone();
    let raw = message_id.as_str().to_string();
    offload_read(move || {
        if let Ok(local) = LocalId::new(raw.as_str()) {
            let authored = kstore.authored_messages(&aid)?;
            if authored.iter().any(|row| row.local == local) {
                return Ok(MessageRef::Authored(local));
            }
        }
        Ok(MessageRef::Remote(ProviderId::new(raw.as_str())?))
    })
    .await
}

/// The message's pre-apply effective `(keywords, mailboxes)`.
async fn effective_state(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
) -> Result<Option<(BTreeSet<Keyword>, Vec<MailboxId>)>, ApiFailure> {
    let store = app.app_store.clone();
    let aid = account_id.clone();
    let mid = message_id.clone();
    offload_read(move || {
        let Some(detail) = store.query_message_detail(&aid, &mid, aid.as_str())? else {
            return Ok(None);
        };
        Ok(Some((detail.summary.keywords, detail.summary.mailbox_ids)))
    })
    .await
}

/// Append the applied mutation to the rev-log (cursor auto-advances, redo
/// tail truncates in the same store transaction).
async fn record_step(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
    diff: serde_json::Value,
    is_empty: bool,
) {
    if is_empty {
        return;
    }
    let store = app.app_store.clone();
    let owned_account = account_id.clone();
    let owned_message = message_id.clone();
    let created_at = posthaste_domain_model::timestamp_now();
    let result = offload_read(move || {
        let step = NewRevStep {
            message_id: owned_message.as_str(),
            source_id: owned_account.as_str(),
            diff: &diff,
        };
        store.append_rev_step(&owned_account, &step, created_at)?;
        Ok(())
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(
            account_id = %account_id,
            message_id = %message_id,
            error = %error.error.message,
            "rev-log step append failed; the action will not be undoable"
        );
    }
}
