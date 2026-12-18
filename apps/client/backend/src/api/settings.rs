//! The settings family: the global settings document, read and written
//! whole. The document carries presentation and policy only; no credential
//! is representable in it.

use posthaste_client_models::{AppSettingsQuery, AppSettingsResult, UpdateSettingsIntent};
use posthaste_domain_model::{
    AppSettings, ComposeSettings, DomainEvent, EVENT_TOPIC_SETTINGS_UPDATED,
};
use posthaste_domain_service::{validate_automation_drafts, validate_automation_rules};

use super::{app_event_account_id, offload_read, ApiFailure};
use crate::AppState;

pub(crate) fn evaluate_app_settings(
    app: &AppState,
    _query: AppSettingsQuery,
) -> Result<AppSettingsResult, ApiFailure> {
    Ok(AppSettingsResult {
        settings: app.config.get_app_settings()?,
    })
}

pub(crate) async fn update_settings(
    app: &AppState,
    intent: UpdateSettingsIntent,
) -> Result<u64, ApiFailure> {
    let UpdateSettingsIntent {
        settings,
        force_backfill,
    } = intent;
    let offloaded = app.clone();
    offload_read(move || {
        validate_settings_document(&offloaded, &settings)?;
        let previous = offloaded.config.get_app_settings()?;
        offloaded.config.put_app_settings(&settings)?;
        if force_backfill {
            crate::backfill::reset_backfill_jobs(offloaded.config.as_ref(), &offloaded.app_store)
                .map_err(ApiFailure::internal)?;
        } else if previous.automation_rules != settings.automation_rules {
            crate::backfill::ensure_backfill_jobs(offloaded.config.as_ref(), &offloaded.app_store)
                .map_err(ApiFailure::internal)?;
        }
        Ok(())
    })
    .await?;
    Ok(publish_settings_event(app))
}

fn validate_settings_document(app: &AppState, settings: &AppSettings) -> Result<(), ApiFailure> {
    if let Some(default_account_id) = &settings.default_account_id {
        if app.config.get_source(default_account_id)?.is_none() {
            return Err(ApiFailure::malformed(format!(
                "defaultAccountId {} does not name a configured account",
                default_account_id.as_str()
            )));
        }
    }
    validate_automation_rules(&settings.automation_rules)
        .map_err(|error| ApiFailure::malformed(error.message().to_string()))?;
    validate_automation_drafts(&settings.automation_rules, &settings.automation_drafts)
        .map_err(|error| ApiFailure::malformed(error.message().to_string()))?;
    if let Some(compose) = &settings.compose {
        if let Some(delay) = compose.undo_send_delay_seconds {
            if delay > ComposeSettings::MAX_UNDO_SEND_DELAY_SECONDS {
                return Err(ApiFailure::malformed(format!(
                    "undoSendDelaySeconds must be at most {}",
                    ComposeSettings::MAX_UNDO_SEND_DELAY_SECONDS
                )));
            }
        }
    }
    Ok(())
}

fn publish_settings_event(app: &AppState) -> u64 {
    app.events.publish(&[DomainEvent {
        seq: 0,
        account_id: app_event_account_id(),
        topic: EVENT_TOPIC_SETTINGS_UPDATED.to_string(),
        occurred_at: posthaste_domain_model::timestamp_now(),
        mailbox_id: None,
        message_id: None,
        payload: serde_json::json!({ "scope": "app" }),
    }]);
    app.events.generation()
}
