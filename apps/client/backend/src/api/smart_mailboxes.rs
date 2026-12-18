//! The smart-mailboxes family: the list with live counts, and the
//! create/update/delete/reset commands over the config-backed saved queries.

use posthaste_client_models::{
    CreateSmartMailboxIntent, DeleteSmartMailboxIntent, FieldPatch, ResetSmartMailboxesIntent,
    SmartMailboxRow, SmartMailboxesQuery, SmartMailboxesResult, UpdateSmartMailboxIntent,
};
use posthaste_domain_model::{
    validate_query, DomainEvent, Id, MailQueryRule, MailboxRole, SmartMailbox, SmartMailboxId,
    SmartMailboxKind, EVENT_TOPIC_SMART_MAILBOX_CREATED, EVENT_TOPIC_SMART_MAILBOX_DELETED,
    EVENT_TOPIC_SMART_MAILBOX_RESET, EVENT_TOPIC_SMART_MAILBOX_UPDATED,
};

use super::{account_names_map, app_event_account_id, offload_read, ApiFailure};
use crate::AppState;

pub(crate) fn evaluate_smart_mailboxes(
    app: &AppState,
    _query: SmartMailboxesQuery,
) -> Result<SmartMailboxesResult, ApiFailure> {
    let mailboxes = app.config.list_smart_mailboxes()?;
    let names = account_names_map(app)?;
    let mut rows = Vec::with_capacity(mailboxes.len());
    for mailbox in mailboxes {
        let (unread_messages, total_messages) = app
            .app_store
            .count_messages_by_rule(&mailbox.rule, &names)?;
        rows.push(SmartMailboxRow {
            id: mailbox.id,
            name: mailbox.name,
            kind: mailbox.kind,
            default_key: mailbox.default_key,
            role: mailbox.role,
            parent_id: mailbox.parent_id,
            rule: mailbox.rule,
            unread_messages,
            total_messages,
            created_at: mailbox.created_at,
            updated_at: mailbox.updated_at,
        });
    }
    Ok(SmartMailboxesResult { rows })
}

pub(crate) async fn create_smart_mailbox(
    app: &AppState,
    intent: CreateSmartMailboxIntent,
) -> Result<u64, ApiFailure> {
    let name = intent.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiFailure::malformed(
            "smart mailbox name must not be empty",
        ));
    }
    validate_rule(&intent.rule)?;
    let now = posthaste_domain_model::timestamp_now();
    let smart_mailbox = SmartMailbox {
        id: SmartMailboxId::from(Id::generate()),
        name,
        kind: SmartMailboxKind::User,
        default_key: None,
        role: assignable_view_role(intent.role)?,
        parent_id: None,
        rule: intent.rule,
        created_at: now,
        updated_at: now,
    };
    let saved_id = smart_mailbox.id.clone();
    let config = app.config.clone();
    offload_read(move || Ok(config.save_smart_mailbox(&smart_mailbox)?)).await?;
    Ok(publish_smart_mailbox_event(
        app,
        EVENT_TOPIC_SMART_MAILBOX_CREATED,
        Some(&saved_id),
    ))
}

pub(crate) async fn update_smart_mailbox(
    app: &AppState,
    intent: UpdateSmartMailboxIntent,
) -> Result<u64, ApiFailure> {
    if let Some(name) = &intent.name {
        if name.trim().is_empty() {
            return Err(ApiFailure::malformed(
                "smart mailbox name must not be empty",
            ));
        }
    }
    let role_update = match intent.role {
        FieldPatch::Keep => None,
        FieldPatch::Set { value } => Some(assignable_view_role(Some(value))?),
        FieldPatch::Clear => Some(None),
    };
    if let Some(rule) = &intent.rule {
        validate_rule(rule)?;
    }
    let config = app.config.clone();
    let updated_at = posthaste_domain_model::timestamp_now();
    let saved_id = offload_read(move || {
        let mut smart_mailbox = config
            .get_smart_mailbox(&intent.smart_mailbox_id)?
            .ok_or_else(|| {
                ApiFailure::unknown_id(format!(
                    "smart mailbox {}",
                    intent.smart_mailbox_id.as_str()
                ))
            })?;
        if let Some(name) = intent.name {
            smart_mailbox.name = name.trim().to_string();
        }
        if let Some(role) = role_update {
            smart_mailbox.role = role;
        }
        if let Some(rule) = intent.rule {
            smart_mailbox.rule = rule;
        }
        smart_mailbox.updated_at = updated_at;
        config.save_smart_mailbox(&smart_mailbox)?;
        Ok(smart_mailbox.id)
    })
    .await?;
    Ok(publish_smart_mailbox_event(
        app,
        EVENT_TOPIC_SMART_MAILBOX_UPDATED,
        Some(&saved_id),
    ))
}

pub(crate) async fn delete_smart_mailbox(
    app: &AppState,
    intent: DeleteSmartMailboxIntent,
) -> Result<u64, ApiFailure> {
    let config = app.config.clone();
    let saved_id = offload_read(move || {
        let smart_mailbox = config
            .get_smart_mailbox(&intent.smart_mailbox_id)?
            .ok_or_else(|| {
                ApiFailure::unknown_id(format!(
                    "smart mailbox {}",
                    intent.smart_mailbox_id.as_str()
                ))
            })?;
        config.delete_smart_mailbox(&smart_mailbox.id)?;
        Ok(smart_mailbox.id)
    })
    .await?;
    Ok(publish_smart_mailbox_event(
        app,
        EVENT_TOPIC_SMART_MAILBOX_DELETED,
        Some(&saved_id),
    ))
}

pub(crate) async fn reset_smart_mailboxes(
    app: &AppState,
    _intent: ResetSmartMailboxesIntent,
) -> Result<u64, ApiFailure> {
    let config = app.config.clone();
    offload_read(move || Ok(config.reset_default_smart_mailboxes().map(|_| ())?)).await?;
    Ok(publish_smart_mailbox_event(
        app,
        EVENT_TOPIC_SMART_MAILBOX_RESET,
        None,
    ))
}

fn validate_rule(rule: &MailQueryRule) -> Result<(), ApiFailure> {
    validate_query(rule)
        .map_err(|error| ApiFailure::malformed(format!("invalid smart-mailbox rule: {error}")))
}

fn assignable_view_role(role: Option<MailboxRole>) -> Result<Option<MailboxRole>, ApiFailure> {
    match role {
        Some(MailboxRole::Snooze) => Err(ApiFailure::malformed(format!(
            "'{}' is not an assignable smart-mailbox role",
            MailboxRole::Snooze.as_str()
        ))),
        other => Ok(other),
    }
}

fn publish_smart_mailbox_event(
    app: &AppState,
    topic: &str,
    smart_mailbox_id: Option<&SmartMailboxId>,
) -> u64 {
    app.events.publish(&[DomainEvent {
        seq: 0,
        account_id: app_event_account_id(),
        topic: topic.to_string(),
        occurred_at: posthaste_domain_model::timestamp_now(),
        mailbox_id: None,
        message_id: None,
        payload: match smart_mailbox_id {
            Some(id) => serde_json::json!({ "smartMailboxId": id.as_str() }),
            None => serde_json::Value::Null,
        },
    }]);
    app.events.generation()
}
