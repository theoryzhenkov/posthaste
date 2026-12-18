//! `POST /command`: idempotency and dispatch to the family appliers.

use axum::body::Bytes;
use axum::extract::State;
use axum::Json;
use posthaste_client_models::{Command, CommandAccepted, CommandEnvelope};
use posthaste_vocab::LocalId;

use super::{
    accounts, automation, compose, decode_json, mail_mutations, mailboxes, maintenance,
    offload_read, pending_work, rev_log, settings, smart_mailboxes, snooze, sync, unsubscribe,
    ApiFailure, ApiState, CommandOutcome, COMMAND_OUTCOME_CAP,
};
use crate::AppState;

fn accepted(generation: u64) -> CommandAccepted {
    CommandAccepted {
        generation,
        local_id: None,
    }
}

/// `POST /command`: apply one typed intent. Replaying an id returns the
/// original outcome without re-applying: concurrent and in-run retries
/// serialize on the per-id outcome cell, and a direct send retry that outlives
/// the process deduplicates against the authored plane (where a direct send's
/// `LocalId` is its command id).
pub(crate) async fn handle_command(
    State(state): State<ApiState>,
    body: Bytes,
) -> Result<Json<CommandAccepted>, ApiFailure> {
    let envelope: CommandEnvelope = decode_json(&body)?;
    if envelope.id.trim().is_empty() {
        return Err(ApiFailure::malformed("command id must not be empty"));
    }
    let cell = command_outcome_cell(&state, &envelope.id);
    let mut outcome = cell.lock().await;
    if let Some(prev) = outcome.clone() {
        return Ok(Json(prev));
    }
    if let Some(replayed) = replay_durable_outcome(&state, &envelope).await? {
        *outcome = Some(replayed.clone());
        return Ok(Json(replayed));
    }
    let result = apply_command(&state.app, &envelope.id, envelope.command).await?;
    *outcome = Some(result.clone());
    Ok(Json(result))
}

fn command_outcome_cell(state: &ApiState, id: &str) -> CommandOutcome {
    let mut outcomes = state
        .command_outcomes
        .lock()
        .expect("command-outcome map lock poisoned");
    if outcomes.len() >= COMMAND_OUTCOME_CAP && !outcomes.contains_key(id) {
        outcomes.retain(|_, cell| std::sync::Arc::strong_count(cell) > 1);
    }
    outcomes.entry(id.to_string()).or_default().clone()
}

/// Durable replay detection for a direct send (one without an existing
/// `localId`): its backend-minted `LocalId` is the command id, so a replay
/// after restart whose authored row still exists returns the original identity
/// without enqueueing a second send.
async fn replay_durable_outcome(
    state: &ApiState,
    envelope: &CommandEnvelope,
) -> Result<Option<CommandAccepted>, ApiFailure> {
    let Command::Send(intent) = &envelope.command else {
        return Ok(None);
    };
    if intent.local_id.is_some() {
        return Ok(None);
    }
    let account_id = intent.account_id.clone();
    let local_id = LocalId::new(envelope.id.as_str())?;
    let kstore = state.app.kernel_store.clone();
    let existing = offload_read(move || {
        let rows = kstore.authored_messages(&account_id)?;
        Ok(rows.into_iter().any(|row| row.local == local_id))
    })
    .await?;
    Ok(existing.then(|| CommandAccepted {
        generation: state.app.events.generation(),
        local_id: Some(envelope.id.clone()),
    }))
}

/// One arm per family; every arm delegates to its family module.
async fn apply_command(
    app: &AppState,
    command_id: &str,
    command: Command,
) -> Result<CommandAccepted, ApiFailure> {
    match command {
        Command::SetKeywords(intent) => {
            Ok(accepted(mail_mutations::set_keywords(app, intent).await?))
        }
        Command::ChangeMailboxes(intent) => Ok(accepted(
            mail_mutations::change_mailboxes(app, intent).await?,
        )),
        Command::Destroy(intent) => Ok(accepted(mail_mutations::destroy(app, intent).await?)),
        Command::Compose(intent) => compose::compose(app, intent).await,
        Command::EditAuthored(intent) => compose::edit_authored(app, intent).await,
        Command::DiscardAuthored(intent) => {
            Ok(accepted(compose::discard_authored(app, intent).await?))
        }
        Command::Send(intent) => compose::send(app, command_id, intent).await,
        Command::CreateAccount(intent) => {
            Ok(accepted(accounts::create_account(app, intent).await?))
        }
        Command::UpdateAccount(intent) => {
            Ok(accepted(accounts::update_account(app, intent).await?))
        }
        Command::UpdateAccountTransport(intent) => Ok(accepted(
            accounts::update_account_transport(app, intent).await?,
        )),
        Command::SetAccountSecret(intent) => {
            Ok(accepted(accounts::set_account_secret(app, intent).await?))
        }
        Command::DeleteAccount(intent) => {
            Ok(accepted(accounts::delete_account(app, intent).await?))
        }
        Command::SetAccountLogo(intent) => {
            Ok(accepted(accounts::set_account_logo(app, intent).await?))
        }
        Command::CompleteOauth(intent) => {
            Ok(accepted(accounts::complete_oauth(app, intent).await?))
        }
        Command::UpdateSettings(intent) => {
            Ok(accepted(settings::update_settings(app, intent).await?))
        }
        Command::CreateSmartMailbox(intent) => Ok(accepted(
            smart_mailboxes::create_smart_mailbox(app, intent).await?,
        )),
        Command::UpdateSmartMailbox(intent) => Ok(accepted(
            smart_mailboxes::update_smart_mailbox(app, intent).await?,
        )),
        Command::DeleteSmartMailbox(intent) => Ok(accepted(
            smart_mailboxes::delete_smart_mailbox(app, intent).await?,
        )),
        Command::ResetSmartMailboxes(intent) => Ok(accepted(
            smart_mailboxes::reset_smart_mailboxes(app, intent).await?,
        )),
        Command::CreateMailbox(intent) => {
            Ok(accepted(mailboxes::create_mailbox(app, intent).await?))
        }
        Command::RenameMailbox(intent) => {
            Ok(accepted(mailboxes::rename_mailbox(app, intent).await?))
        }
        Command::DeleteMailbox(intent) => {
            Ok(accepted(mailboxes::delete_mailbox(app, intent).await?))
        }
        Command::SetMailboxRole(intent) => {
            Ok(accepted(mailboxes::set_mailbox_role(app, intent).await?))
        }
        Command::CreateAutomationRule(intent) => {
            Ok(accepted(automation::create_rule(app, intent).await?))
        }
        Command::UpdateAutomationRule(intent) => {
            Ok(accepted(automation::update_rule(app, intent).await?))
        }
        Command::DeleteAutomationRule(intent) => {
            Ok(accepted(automation::delete_rule(app, intent).await?))
        }
        Command::Snooze(intent) => Ok(accepted(snooze::snooze(app, intent).await?)),
        Command::Unsnooze(intent) => Ok(accepted(snooze::unsnooze(app, intent).await?)),
        Command::Undo(intent) => Ok(accepted(rev_log::undo(app, intent).await?)),
        Command::Redo(intent) => Ok(accepted(rev_log::redo(app, intent).await?)),
        Command::SyncNow(intent) => Ok(accepted(sync::sync_now(app, intent)?)),
        Command::RetrySend(intent) => Ok(accepted(pending_work::retry_send(app, intent).await?)),
        Command::CancelSend(intent) => Ok(accepted(pending_work::cancel_send(app, intent).await?)),
        Command::DismissNotice(intent) => {
            Ok(accepted(pending_work::dismiss_notice(app, intent).await?))
        }
        Command::Unsubscribe(intent) => Ok(accepted(unsubscribe::unsubscribe(app, intent)?)),
        Command::RederiveMessageMetadata(intent) => Ok(accepted(
            maintenance::rederive_message_metadata(app, intent).await?,
        )),
    }
}
