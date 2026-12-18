//! The body cache: the sole writer of `app_message_body` and
//! `app_message_attachment`, and their readers.

use posthaste_domain_model::{parse_list_unsubscribe, ListUnsubscribe, MessageAttachment};
use posthaste_port::{FetchedAttachment, FetchedBody};
use posthaste_vocab::{AccountId, BlobId, ProviderId, Timestamp};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};

use super::{corrupt, AppStoreError};

/// A message's cached body.
#[derive(Clone, Debug)]
pub struct CachedBody {
    /// The blob of the whole message, as base records it.
    pub blob_id: Option<BlobId>,
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    /// Whether the raw MIME is cached too.
    pub has_raw_mime: bool,
    pub list_unsubscribe: Option<ListUnsubscribe>,
    pub attachments: Vec<MessageAttachment>,
    pub fetched_at: Timestamp,
}

/// One cached attachment and the message it belongs to.
#[derive(Clone, Debug)]
pub struct CachedAttachment {
    pub provider_id: ProviderId,
    pub attachment: MessageAttachment,
    /// The attachment's bytes, when they were fetched.
    pub bytes: Option<Vec<u8>>,
}

const ATTACHMENT_COLUMNS: &str = "part_index, blob_id, filename, mime_type, size, cid, is_inline";

/// Upserts the body and replaces the attachment list. A column the new fetch
/// leaves empty keeps its cached value, and an attachment keeps its cached
/// bytes while its blob is unchanged.
pub(super) fn store(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: &ProviderId,
    body: &FetchedBody,
    fetched_at: Timestamp,
) -> Result<(), AppStoreError> {
    let list_unsubscribe = body
        .list_unsubscribe
        .as_deref()
        .and_then(|header| parse_list_unsubscribe(header, body.list_unsubscribe_post.as_deref()))
        .map(|parsed| serde_json::to_string(&parsed))
        .transpose()?;
    tx.prepare_cached(
        "INSERT INTO app_message_body (
            account_id, provider_id, blob_id, body_html, body_text, raw_mime,
            list_unsubscribe_json, fetched_at
         ) VALUES (
            ?1, ?2,
            (SELECT meta.blob_id FROM base_message_metas meta
             WHERE meta.account_id = ?1 AND meta.provider_id = ?2),
            ?3, ?4, ?5, ?6, ?7
         )
         ON CONFLICT (account_id, provider_id) DO UPDATE SET
            blob_id = COALESCE(excluded.blob_id, app_message_body.blob_id),
            body_html = COALESCE(excluded.body_html, app_message_body.body_html),
            body_text = COALESCE(excluded.body_text, app_message_body.body_text),
            raw_mime = COALESCE(excluded.raw_mime, app_message_body.raw_mime),
            list_unsubscribe_json =
                COALESCE(excluded.list_unsubscribe_json, app_message_body.list_unsubscribe_json),
            fetched_at = excluded.fetched_at",
    )?
    .execute(params![
        account.as_str(),
        id.as_str(),
        body.body_html,
        body.body_text,
        body.raw_mime,
        list_unsubscribe,
        fetched_at.to_string(),
    ])?;
    store_attachments(tx, account, id, &body.attachments)
}

fn store_attachments(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: &ProviderId,
    attachments: &[FetchedAttachment],
) -> Result<(), AppStoreError> {
    let mut upsert = tx.prepare_cached(
        "INSERT INTO app_message_attachment (
            account_id, provider_id, part_index, blob_id, filename, mime_type,
            size, cid, is_inline, raw_bytes
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (account_id, provider_id, part_index) DO UPDATE SET
            blob_id = excluded.blob_id,
            filename = excluded.filename,
            mime_type = excluded.mime_type,
            size = excluded.size,
            cid = excluded.cid,
            is_inline = excluded.is_inline,
            raw_bytes = CASE
                WHEN excluded.raw_bytes IS NOT NULL THEN excluded.raw_bytes
                WHEN app_message_attachment.blob_id = excluded.blob_id
                    THEN app_message_attachment.raw_bytes
                ELSE NULL
            END",
    )?;
    for (part_index, attachment) in attachments.iter().enumerate() {
        upsert.execute(params![
            account.as_str(),
            id.as_str(),
            to_i64(part_index, "attachment index")?,
            attachment.blob_id.as_str(),
            attachment.name,
            attachment.mime_type,
            to_i64(attachment.size, "attachment size")?,
            attachment.cid,
            i64::from(attachment.is_inline),
            attachment.bytes,
        ])?;
    }
    tx.prepare_cached(
        "DELETE FROM app_message_attachment
         WHERE account_id = ?1 AND provider_id = ?2 AND part_index >= ?3",
    )?
    .execute(params![
        account.as_str(),
        id.as_str(),
        to_i64(attachments.len(), "attachment count")?,
    ])?;
    Ok(())
}

pub(super) fn set_attachment_bytes(
    tx: &Transaction<'_>,
    account: &AccountId,
    blob: &BlobId,
    bytes: &[u8],
) -> Result<usize, AppStoreError> {
    Ok(tx
        .prepare_cached(
            "UPDATE app_message_attachment SET raw_bytes = ?3
             WHERE blob_id = ?2 AND account_id = ?1",
        )?
        .execute(params![account.as_str(), blob.as_str(), bytes])?)
}

pub(super) fn read(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Option<CachedBody>, AppStoreError> {
    type BodyRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        String,
    );
    let row: Option<BodyRow> = conn
        .prepare_cached(
            "SELECT blob_id, body_html, body_text, raw_mime IS NOT NULL,
                    list_unsubscribe_json, fetched_at
             FROM app_message_body WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .query_row(params![account.as_str(), id.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .optional()?;
    let Some((blob_id, body_html, body_text, has_raw_mime, list_unsubscribe, fetched_at)) = row
    else {
        return Ok(None);
    };
    Ok(Some(CachedBody {
        blob_id: blob_id
            .map(BlobId::new)
            .transpose()
            .map_err(|error| corrupt("app_message_body.blob_id", error))?,
        body_html,
        body_text,
        has_raw_mime,
        list_unsubscribe: list_unsubscribe
            .map(|json| serde_json::from_str(&json))
            .transpose()?,
        attachments: read_attachments(conn, account, id)?,
        fetched_at: fetched_at
            .parse()
            .map_err(|error| corrupt("app_message_body.fetched_at", error))?,
    }))
}

pub(super) fn read_raw_mime(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Option<Vec<u8>>, AppStoreError> {
    let raw: Option<Option<Vec<u8>>> = conn
        .prepare_cached(
            "SELECT raw_mime FROM app_message_body WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .query_row(params![account.as_str(), id.as_str()], |row| row.get(0))
        .optional()?;
    Ok(raw.flatten())
}

pub(super) fn find_attachment_by_blob(
    conn: &Connection,
    account: &AccountId,
    blob: &BlobId,
) -> Result<Option<CachedAttachment>, AppStoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {ATTACHMENT_COLUMNS}, provider_id, raw_bytes
         FROM app_message_attachment
         WHERE blob_id = ?2 AND account_id = ?1
         ORDER BY provider_id ASC, part_index ASC
         LIMIT 1"
    ))?;
    let mut rows = statement.query(params![account.as_str(), blob.as_str()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let provider_id: String = row.get(7)?;
    Ok(Some(CachedAttachment {
        provider_id: ProviderId::new(provider_id)
            .map_err(|error| corrupt("app_message_attachment.provider_id", error))?,
        attachment: attachment_from_row(row)?,
        bytes: row.get(8)?,
    }))
}

pub(super) fn find_attachment_by_blob_any(
    conn: &Connection,
    blob: &BlobId,
) -> Result<Option<(AccountId, CachedAttachment)>, AppStoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {ATTACHMENT_COLUMNS}, account_id, provider_id, raw_bytes
         FROM app_message_attachment
         WHERE blob_id = ?1
         ORDER BY account_id ASC, provider_id ASC, part_index ASC
         LIMIT 1"
    ))?;
    let mut rows = statement.query(params![blob.as_str()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let account_id: String = row.get(7)?;
    let provider_id: String = row.get(8)?;
    Ok(Some((
        AccountId::new(account_id)
            .map_err(|error| corrupt("app_message_attachment.account_id", error))?,
        CachedAttachment {
            provider_id: ProviderId::new(provider_id)
                .map_err(|error| corrupt("app_message_attachment.provider_id", error))?,
            attachment: attachment_from_row(row)?,
            bytes: row.get(9)?,
        },
    )))
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached("DELETE FROM app_message_attachment WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    tx.prepare_cached("DELETE FROM app_message_body WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}

fn read_attachments(
    conn: &Connection,
    account: &AccountId,
    id: &ProviderId,
) -> Result<Vec<MessageAttachment>, AppStoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {ATTACHMENT_COLUMNS} FROM app_message_attachment
         WHERE account_id = ?1 AND provider_id = ?2
         ORDER BY part_index ASC"
    ))?;
    let mut rows = statement.query(params![account.as_str(), id.as_str()])?;
    let mut attachments = Vec::new();
    while let Some(row) = rows.next()? {
        attachments.push(attachment_from_row(row)?);
    }
    Ok(attachments)
}

/// Reads [`ATTACHMENT_COLUMNS`] from the start of `row`.
fn attachment_from_row(row: &Row<'_>) -> Result<MessageAttachment, AppStoreError> {
    let part_index: i64 = row.get(0)?;
    let blob_id: String = row.get(1)?;
    let is_inline: bool = row.get(6)?;
    Ok(MessageAttachment {
        id: part_index.to_string(),
        blob_id: BlobId::new(blob_id)
            .map_err(|error| corrupt("app_message_attachment.blob_id", error))?,
        part_id: None,
        filename: row.get(2)?,
        mime_type: row.get(3)?,
        size: row.get(4)?,
        disposition: Some(if is_inline { "inline" } else { "attachment" }.to_string()),
        cid: row.get(5)?,
        is_inline,
    })
}

fn to_i64<T>(value: T, what: &str) -> Result<i64, AppStoreError>
where
    i64: TryFrom<T>,
{
    i64::try_from(value).map_err(|_| {
        AppStoreError::InvalidQuery(format!("{what} exceeds the SQLite integer range"))
    })
}
