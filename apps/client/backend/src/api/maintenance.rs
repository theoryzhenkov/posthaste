//! The maintenance family: user-requested local-store repairs.

use posthaste_client_models::RederiveMessageMetadataIntent;
use posthaste_observability::{events, ph_info};

use super::ApiFailure;
use crate::AppState;

/// Refreshes derived app-plane indices (FTS + address book) for all configured
/// accounts from the kernel base and body cache.
pub(crate) async fn rederive_message_metadata(
    app: &AppState,
    _intent: RederiveMessageMetadataIntent,
) -> Result<u64, ApiFailure> {
    let config = app.config.clone();
    let app_store = app.app_store.clone();
    let indexed = tokio::task::spawn_blocking(move || -> Result<usize, ApiFailure> {
        let mut total = 0usize;
        for source in config.list_sources()? {
            let sync = app_store.sync_fts(&source.id)?;
            total += sync.indexed;
            let _ = app_store.sync_addresses_from_base(&source.id);
        }
        Ok(total)
    })
    .await
    .map_err(|error| ApiFailure::internal(format!("re-derive task failed: {error}")))??;
    ph_info!(
        events::STORE_METADATA_REDERIVE_REQUESTED,
        examined = indexed,
        filled = indexed,
        unreadable = 0u64,
        "manual message-metadata re-derive completed"
    );
    if indexed > 0 {
        return Ok(app.events.bump());
    }
    Ok(app.events.generation())
}
