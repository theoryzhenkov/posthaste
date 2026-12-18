//! `GET /blobs/{blob_id}`: immutable binary resources.

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use posthaste_domain_model::BlobId;

use super::{offload_read, ApiFailure, ApiState};

/// `GET /blobs/{blob_id}`: serve an attachment blob through the owning
/// account's off-pipeline reader (cached bytes short-circuit the provider
/// call). Blobs are immutable, so the response carries long-lived caching
/// headers.
pub(crate) async fn handle_blob_download(
    State(state): State<ApiState>,
    Path(blob_id): Path<String>,
) -> Result<Response, ApiFailure> {
    let blob = BlobId::new(blob_id.as_str())?;
    let store = state.app.app_store.clone();
    let lookup = blob.clone();
    let Some((account_id, cached)) =
        offload_read(move || Ok(store.find_attachment_by_blob_any(&lookup)?)).await?
    else {
        return Err(ApiFailure::unknown_id(format!("blob {blob_id}")));
    };
    if let Some(bytes) = cached.bytes {
        return Ok(blob_response(bytes, &cached.attachment.mime_type));
    }
    let reader = state
        .app
        .supervisor
        .reader(&account_id)
        .await
        .map_err(|_| {
            ApiFailure::unavailable(format!(
                "account {} is not connected; the attachment cannot be fetched right now",
                account_id.as_str()
            ))
        })?;
    let bytes = reader.download_blob(&blob).await?;
    {
        let store = state.app.app_store.clone();
        let aid = account_id.clone();
        let blob_c = blob.clone();
        let bytes_c = bytes.clone();
        let _ = offload_read(move || {
            store.set_attachment_bytes(&aid, &blob_c, &bytes_c)?;
            Ok(())
        })
        .await;
    }
    Ok(blob_response(bytes, &cached.attachment.mime_type))
}

fn blob_response(bytes: Vec<u8>, mime_type: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, mime_type.to_string()),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable".to_string(),
            ),
        ],
        bytes,
    )
        .into_response()
}
