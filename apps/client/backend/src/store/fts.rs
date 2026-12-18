//! The full-text index: the sole writer of `app_message_fts` and its document
//! map `app_message_fts_doc`, and the builder of safe MATCH expressions.
//!
//! A message's document is built from its immutable data in base and its
//! cached body, when there is one. The map gives every document a rowid, so
//! re-indexing or dropping one message never scans the index.

use posthaste_vocab::{AccountId, ProviderId};
use rusqlite::{params, OptionalExtension, Transaction};

use super::AppStoreError;

/// What one [`sync_account`] pass changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FtsSync {
    /// Messages that had no document and got one.
    pub indexed: usize,
    /// Documents dropped because base no longer shows their message.
    pub removed: usize,
}

/// The document of every mapped message matching the `WHERE` clause appended
/// to it. Recipient lists are flattened to their display strings.
const DOCUMENT_SELECT: &str = "SELECT doc.doc_id, doc.account_id, doc.provider_id, meta.subject,
            (SELECT group_concat(entry.value, ' ') FROM json_each(meta.from_json) entry),
            (SELECT group_concat(entry.value, ' ') FROM json_each(meta.to_json) entry),
            COALESCE(body.body_text, '')
     FROM app_message_fts_doc doc
     JOIN base_message_metas meta
       ON meta.account_id = doc.account_id
      AND meta.provider_id = doc.provider_id
     LEFT JOIN app_message_body body
       ON body.account_id = doc.account_id
      AND body.provider_id = doc.provider_id";

/// A message base still shows: present, with its immutable data. A patch does
/// not unindex a message, since a destroy that the provider refuses comes back.
const LIVE_MESSAGE: &str = "EXISTS (
        SELECT 1 FROM base_messages bm
        WHERE bm.account_id = {row}.account_id
          AND bm.provider_id = {row}.provider_id
          AND bm.gone = 0
    )";

/// Indexes the account's messages that have no document and drops the
/// documents of messages base no longer shows.
pub(super) fn sync_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<FtsSync, AppStoreError> {
    let removed = remove_gone(tx, account)?;
    let indexed = index_missing(tx, account)?;
    Ok(FtsSync { indexed, removed })
}

/// Rebuilds one message's document, picking up a body cached since. Does
/// nothing for a message base has no data for.
pub(super) fn index_message(
    tx: &Transaction<'_>,
    account: &AccountId,
    id: &ProviderId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO app_message_fts_doc (account_id, provider_id)
         SELECT meta.account_id, meta.provider_id FROM base_message_metas meta
         WHERE meta.account_id = ?1 AND meta.provider_id = ?2",
    )?
    .execute(params![account.as_str(), id.as_str()])?;
    let doc_id: Option<i64> = tx
        .prepare_cached(
            "SELECT doc_id FROM app_message_fts_doc WHERE account_id = ?1 AND provider_id = ?2",
        )?
        .query_row(params![account.as_str(), id.as_str()], |row| row.get(0))
        .optional()?;
    let Some(doc_id) = doc_id else {
        return Ok(());
    };
    tx.prepare_cached("DELETE FROM app_message_fts WHERE rowid = ?1")?
        .execute(params![doc_id])?;
    tx.prepare_cached(&format!(
        "INSERT INTO app_message_fts (rowid, account_id, provider_id, subject, from_text, to_text, body_text)
         {DOCUMENT_SELECT} WHERE doc.doc_id = ?1"
    ))?
    .execute(params![doc_id])?;
    Ok(())
}

fn index_missing(tx: &Transaction<'_>, account: &AccountId) -> Result<usize, AppStoreError> {
    // Document ids only grow, so the documents mapped by this pass are the
    // ones above the highest id seen before it.
    let last_doc_id: i64 = tx
        .prepare_cached("SELECT COALESCE(MAX(doc_id), 0) FROM app_message_fts_doc")?
        .query_row([], |row| row.get(0))?;
    let live = LIVE_MESSAGE.replace("{row}", "meta");
    let mapped = tx
        .prepare_cached(&format!(
            "INSERT INTO app_message_fts_doc (account_id, provider_id)
             SELECT meta.account_id, meta.provider_id FROM base_message_metas meta
             WHERE meta.account_id = ?1
               AND {live}
               AND NOT EXISTS (
                   SELECT 1 FROM app_message_fts_doc doc
                   WHERE doc.account_id = meta.account_id
                     AND doc.provider_id = meta.provider_id
               )"
        ))?
        .execute(params![account.as_str()])?;
    if mapped > 0 {
        tx.prepare_cached(&format!(
            "INSERT INTO app_message_fts (rowid, account_id, provider_id, subject, from_text, to_text, body_text)
             {DOCUMENT_SELECT} WHERE doc.doc_id > ?1 AND doc.account_id = ?2"
        ))?
        .execute(params![last_doc_id, account.as_str()])?;
    }
    Ok(mapped)
}

fn remove_gone(tx: &Transaction<'_>, account: &AccountId) -> Result<usize, AppStoreError> {
    let live = LIVE_MESSAGE.replace("{row}", "doc");
    tx.prepare_cached(&format!(
        "DELETE FROM app_message_fts WHERE rowid IN (
             SELECT doc.doc_id FROM app_message_fts_doc doc
             WHERE doc.account_id = ?1 AND NOT {live}
         )"
    ))?
    .execute(params![account.as_str()])?;
    Ok(tx
        .prepare_cached(&format!(
            "DELETE FROM app_message_fts_doc AS doc WHERE doc.account_id = ?1 AND NOT {live}"
        ))?
        .execute(params![account.as_str()])?)
}

pub(super) fn delete_account(
    tx: &Transaction<'_>,
    account: &AccountId,
) -> Result<(), AppStoreError> {
    tx.prepare_cached(
        "DELETE FROM app_message_fts WHERE rowid IN (
             SELECT doc_id FROM app_message_fts_doc WHERE account_id = ?1
         )",
    )?
    .execute(params![account.as_str()])?;
    tx.prepare_cached("DELETE FROM app_message_fts_doc WHERE account_id = ?1")?
        .execute(params![account.as_str()])?;
    Ok(())
}

/// Builds the MATCH expression for "`column` contains `value`": a phrase of
/// the value's tokens, the last one matched as a prefix.
///
/// The value is cut into runs of alphanumeric characters, as the index's
/// tokenizer cuts text, so no character of it reaches FTS5 as query syntax.
/// `None` when the value has no token: nothing can match, and an empty phrase
/// is a syntax error.
pub(super) fn match_phrase(column: &str, value: &str) -> Option<String> {
    let tokens: Vec<&str> = value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(format!("{column}:\"{}\"*", tokens.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::match_phrase;

    #[test]
    fn a_phrase_keeps_only_tokens() {
        assert_eq!(
            match_phrase("body_text", "quarterly invoi").as_deref(),
            Some("body_text:\"quarterly invoi\"*")
        );
        assert_eq!(
            match_phrase("body_text", "\"don't\" OR (x) -y body_text:z*").as_deref(),
            Some("body_text:\"don t OR x y body text z\"*")
        );
    }

    #[test]
    fn a_value_without_tokens_matches_nothing() {
        assert_eq!(match_phrase("body_text", ""), None);
        assert_eq!(match_phrase("body_text", " \"*\" -- () "), None);
    }
}
