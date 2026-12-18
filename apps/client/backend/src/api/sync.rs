//! The sync family: trigger one account's sync cycle on demand.

use posthaste_client_models::SyncNowIntent;

use super::ApiFailure;
use crate::AppState;

pub(crate) fn sync_now(app: &AppState, intent: SyncNowIntent) -> Result<u64, ApiFailure> {
    let account = app
        .config
        .get_source(&intent.account_id)?
        .ok_or_else(|| ApiFailure::unknown_id(format!("account {}", intent.account_id.as_str())))?;
    if !account.enabled {
        return Err(ApiFailure::unavailable(format!(
            "account {} is disabled; enable it before syncing",
            account.id.as_str()
        )));
    }
    let mode = intent.mode.unwrap_or_default();
    let supervisor = app.supervisor.clone();
    let account_id = account.id;
    tokio::spawn(async move {
        let _ = supervisor.sync_account_with_mode(&account_id, mode).await;
    });
    Ok(app.events.generation())
}
