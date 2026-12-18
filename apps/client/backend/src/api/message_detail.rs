//! The message-detail family: one message opened for reading, and the raw
//! RFC 822 source.

use posthaste_client_models::{
    MessageDetailQuery, MessageDetailResult, MessageRawSourceQuery, MessageRawSourceResult,
};
use posthaste_domain_model::{AccountId, MessageDetail, MessageId};
use posthaste_vocab::ProviderId;

use super::{offload_read, ApiFailure};
use crate::AppState;

pub(crate) async fn evaluate_message_detail(
    app: &AppState,
    query: MessageDetailQuery,
) -> Result<MessageDetailResult, ApiFailure> {
    let detail = load_detail_with_lazy_fetch(app, &query.account_id, &query.message_id).await?;
    Ok(MessageDetailResult {
        summary: detail.summary,
        body_html: detail.body_html,
        body_text: detail.body_text,
        attachments: detail.attachments,
        list_unsubscribe: detail.list_unsubscribe,
    })
}

pub(crate) async fn evaluate_message_raw_source(
    app: &AppState,
    query: MessageRawSourceQuery,
) -> Result<MessageRawSourceResult, ApiFailure> {
    if let Some(bytes) = read_cached_raw(app, &query.account_id, &query.message_id).await? {
        return Ok(MessageRawSourceResult {
            raw: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    // Not cached yet: trigger the detail lazy fetch (which also verifies the
    // message exists and caches raw MIME when a reader is reachable).
    let _ = load_detail_with_lazy_fetch(app, &query.account_id, &query.message_id).await?;
    let bytes = read_cached_raw(app, &query.account_id, &query.message_id)
        .await?
        .ok_or_else(|| {
            ApiFailure::unavailable(
                "the message's raw source is not cached and cannot be fetched now",
            )
        })?;
    Ok(MessageRawSourceResult {
        raw: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

pub(crate) async fn load_detail_with_lazy_fetch(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
) -> Result<MessageDetail, ApiFailure> {
    let account_name = {
        let config = app.config.clone();
        let aid = account_id.clone();
        offload_read(move || {
            Ok(config
                .get_source(&aid)?
                .map(|s| s.name)
                .unwrap_or_else(|| aid.as_str().to_string()))
        })
        .await?
    };

    let detail = read_detail(app, account_id, message_id, &account_name)
        .await?
        .ok_or_else(|| ApiFailure::unknown_id(format!("message {}", message_id.as_str())))?;

    if detail.body_html.is_some() || detail.body_text.is_some() {
        return Ok(detail);
    }

    let Ok(pid) = ProviderId::new(message_id.as_str()) else {
        return Ok(detail);
    };
    let blob_id = {
        let kstore = app.kernel_store.clone();
        let aid = account_id.clone();
        let pid_c = pid.clone();
        offload_read(move || Ok(kstore.message_blob_id(&aid, &pid_c)?)).await?
    };
    let Some(blob_id) = blob_id else {
        return Ok(detail);
    };
    let Ok(reader) = app.supervisor.reader(account_id).await else {
        return Ok(detail);
    };
    let Ok(fetched) = reader.fetch_body(&pid, &blob_id).await else {
        return Ok(detail);
    };
    {
        let store = app.app_store.clone();
        let aid = account_id.clone();
        let pid_c = pid.clone();
        offload_read(move || {
            store.store_body(
                &aid,
                &pid_c,
                &fetched,
                posthaste_domain_model::timestamp_now(),
            )?;
            Ok(())
        })
        .await?;
    }
    app.events.bump();
    read_detail(app, account_id, message_id, &account_name)
        .await?
        .ok_or_else(|| ApiFailure::unknown_id(format!("message {}", message_id.as_str())))
}

async fn read_detail(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
    account_name: &str,
) -> Result<Option<MessageDetail>, ApiFailure> {
    let store = app.app_store.clone();
    let aid = account_id.clone();
    let mid = message_id.clone();
    let name = account_name.to_string();
    offload_read(move || Ok(store.query_message_detail(&aid, &mid, &name)?)).await
}

async fn read_cached_raw(
    app: &AppState,
    account_id: &AccountId,
    message_id: &MessageId,
) -> Result<Option<Vec<u8>>, ApiFailure> {
    let Ok(pid) = ProviderId::new(message_id.as_str()) else {
        return Ok(None);
    };
    let store = app.app_store.clone();
    let aid = account_id.clone();
    offload_read(move || Ok(store.raw_mime(&aid, &pid)?)).await
}
