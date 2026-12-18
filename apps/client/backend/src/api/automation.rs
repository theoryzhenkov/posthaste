//! The automation family: rule CRUD against the global settings document
//! (the rule list is read through the `appSettings` query) and the
//! rule-condition preview over today's mail.

use axum::http::StatusCode;
use posthaste_client_models::{
    ApiErrorKind, AutomationRulePreviewQuery, AutomationRulePreviewResult,
    CreateAutomationRuleIntent, DeleteAutomationRuleIntent, UpdateAutomationRuleIntent,
};
use posthaste_domain_model::{
    AppSettings, DomainEvent, MessageSortField, SortDirection, EVENT_TOPIC_SETTINGS_UPDATED,
};
use posthaste_domain_service::{validate_automation_drafts, validate_automation_rules};

use super::{
    account_names_map, app_event_account_id, offload_read, ApiFailure, DEFAULT_LIST_LIMIT,
    MAX_LIST_LIMIT,
};
use crate::AppState;

pub(crate) fn evaluate_rule_preview(
    app: &AppState,
    query: AutomationRulePreviewQuery,
) -> Result<AutomationRulePreviewResult, ApiFailure> {
    let limit = query
        .limit
        .map(|limit| limit as usize)
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .min(MAX_LIST_LIMIT);
    let names = account_names_map(app)?;
    let (_, total) = app
        .app_store
        .count_messages_by_rule(&query.condition, &names)?;
    let page = app.app_store.query_mail_list(
        &query.condition,
        &names,
        limit,
        None,
        MessageSortField::Date,
        SortDirection::Desc,
    )?;
    Ok(AutomationRulePreviewResult {
        total,
        rows: page.items,
    })
}

pub(crate) async fn create_rule(
    app: &AppState,
    intent: CreateAutomationRuleIntent,
) -> Result<u64, ApiFailure> {
    if intent.rule.id.trim().is_empty() {
        return Err(ApiFailure::malformed(
            "automation rule id must not be empty",
        ));
    }
    mutate_rules(app, move |settings| {
        if settings
            .automation_rules
            .iter()
            .any(|existing| existing.id == intent.rule.id)
        {
            return Err(ApiFailure::new(
                StatusCode::CONFLICT,
                ApiErrorKind::Conflict,
                format!("automation rule {} already exists", intent.rule.id),
                false,
            ));
        }
        settings.automation_rules.push(intent.rule);
        Ok(true)
    })
    .await
}

pub(crate) async fn update_rule(
    app: &AppState,
    intent: UpdateAutomationRuleIntent,
) -> Result<u64, ApiFailure> {
    mutate_rules(app, move |settings| {
        let slot = settings
            .automation_rules
            .iter_mut()
            .find(|existing| existing.id == intent.rule.id)
            .ok_or_else(|| ApiFailure::unknown_id(format!("automation rule {}", intent.rule.id)))?;
        *slot = intent.rule;
        Ok(true)
    })
    .await
}

pub(crate) async fn delete_rule(
    app: &AppState,
    intent: DeleteAutomationRuleIntent,
) -> Result<u64, ApiFailure> {
    mutate_rules(app, move |settings| {
        let before = settings.automation_rules.len();
        settings
            .automation_rules
            .retain(|existing| existing.id != intent.rule_id);
        Ok(settings.automation_rules.len() != before)
    })
    .await
}

async fn mutate_rules<F>(app: &AppState, transform: F) -> Result<u64, ApiFailure>
where
    F: FnOnce(&mut AppSettings) -> Result<bool, ApiFailure> + Send + 'static,
{
    let config = app.config.clone();
    let app_store = app.app_store.clone();
    let changed = offload_read(move || {
        let mut settings = config.get_app_settings()?;
        if !transform(&mut settings)? {
            return Ok(false);
        }
        validate_automation_rules(&settings.automation_rules)
            .map_err(|error| ApiFailure::malformed(error.to_string()))?;
        validate_automation_drafts(&settings.automation_rules, &settings.automation_drafts)
            .map_err(|error| ApiFailure::malformed(error.to_string()))?;
        config.put_app_settings(&settings)?;
        crate::backfill::ensure_backfill_jobs(config.as_ref(), &app_store)
            .map_err(ApiFailure::internal)?;
        Ok(true)
    })
    .await?;
    if !changed {
        return Ok(app.events.generation());
    }
    app.events.publish(&[DomainEvent {
        seq: 0,
        account_id: app_event_account_id(),
        topic: EVENT_TOPIC_SETTINGS_UPDATED.to_string(),
        occurred_at: posthaste_domain_model::timestamp_now(),
        mailbox_id: None,
        message_id: None,
        payload: serde_json::json!({ "changed": ["automationRules"] }),
    }]);
    Ok(app.events.generation())
}
