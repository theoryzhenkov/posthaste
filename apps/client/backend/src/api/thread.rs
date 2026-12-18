//! The thread family.

use posthaste_client_models::ThreadQuery;
use posthaste_domain_model::ThreadView;

use super::{offload_read, ApiFailure};
use crate::AppState;

pub(crate) async fn evaluate_thread(
    app: &AppState,
    query: ThreadQuery,
) -> Result<ThreadView, ApiFailure> {
    let app = app.clone();
    offload_read(move || {
        let account = app.config.get_source(&query.account_id)?.ok_or_else(|| {
            ApiFailure::unknown_id(format!("account {}", query.account_id.as_str()))
        })?;
        Ok(app
            .app_store
            .query_thread(&query.account_id, &query.thread_id, &account.name)?)
    })
    .await
}
