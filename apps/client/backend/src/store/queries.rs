//! The API's read queries, evaluated fresh over the app views
//! (docs/backend/L1-backend §8). Nothing here writes or caches: local work
//! shows the moment the kernel commits it, because the views fold it in.

use std::collections::BTreeMap;

use posthaste_domain_model::{
    MailQueryRule, MailboxSummary, MessageAttachment, MessageCursor, MessageDetail, MessagePage,
    MessageSortField, MessageSummary, SortDirection, TagSummary, ThreadView,
};
use posthaste_port::Content;
use posthaste_vocab::{
    AccountId, LocalId, MailboxId, MailboxRole, MessageId, ProviderId, ThreadId, Timestamp,
};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use super::rows::{self, Kind, MessageRow};
use super::rule_sql::{self, SqlParams};
use super::{bodies, corrupt, AppStoreError};

/// The most messages one mail-list window returns.
pub const MAX_PAGE_LIMIT: usize = 500;

/// One mail-list request.
pub(super) struct MailList<'a> {
    pub(super) rule: &'a MailQueryRule,
    pub(super) account_names: &'a BTreeMap<AccountId, String>,
    pub(super) limit: usize,
    pub(super) cursor: Option<&'a MessageCursor>,
    pub(super) sort_field: MessageSortField,
    pub(super) direction: SortDirection,
}

/// Keyset pagination over `(sort key, account id, message id)`: the cursor is
/// the key of the last row served, and the next window starts strictly after
/// it. One row past the window is fetched to learn whether more follow.
pub(super) fn mail_list(
    conn: &Connection,
    list: &MailList<'_>,
) -> Result<MessagePage, AppStoreError> {
    let limit = list.limit.clamp(1, MAX_PAGE_LIMIT);
    let mut params = SqlParams::default();
    let names: serde_json::Map<String, serde_json::Value> = list
        .account_names
        .iter()
        .map(|(id, name)| (id.to_string(), name.clone().into()))
        .collect();
    let names = params.bind(serde_json::Value::Object(names).to_string());
    let rule = rule_sql::compile_rule(list.rule, &names, &mut params)?;
    let condition = rule.condition;
    let sort_key = sort_key_sql(list.sort_field, &names, rule.account.as_deref());
    let (seek, order) = match list.direction {
        SortDirection::Desc => ("<", "DESC"),
        SortDirection::Asc => (">", "ASC"),
    };
    let after_cursor = match list.cursor {
        Some(cursor) => {
            let sort_value = params.bind(cursor_sort_value(list.sort_field, &cursor.sort_value)?);
            let tie = params.bind(tie_key(
                cursor.source_id.as_str(),
                cursor.message_id.as_str(),
            ));
            format!("WHERE (sort_key, tie_key) {seek} ({sort_value}, {tie})")
        }
        None => String::new(),
    };
    let fetch = params.bind(limit as i64 + 1);
    let columns = rows::COLUMNS;
    let sql = format!(
        "SELECT * FROM (
             SELECT {columns}, {sort_key} AS sort_key,
                    m.account_id || char(31) || m.message_id AS tie_key
             FROM app_view_messages m
             WHERE {condition}
         )
         {after_cursor}
         ORDER BY sort_key {order}, tie_key {order}
         LIMIT {fetch}"
    );

    let mut window: Vec<(MessageRow, Value)> = Vec::with_capacity(limit + 1);
    {
        let mut statement = conn.prepare_cached(&sql)?;
        let mut found = statement.query(params_from_iter(params.into_values()))?;
        while let Some(row) = found.next()? {
            window.push((rows::read(row)?, row.get(rows::COLUMN_COUNT)?));
        }
    }
    let has_more = window.len() > limit;
    window.truncate(limit);
    let next_cursor = match window.last() {
        Some((row, sort_value)) if has_more => Some(MessageCursor {
            sort_value: cursor_string(sort_value),
            source_id: AccountId::new(row.account_id.as_str())
                .map_err(|error| corrupt("account id", error))?,
            message_id: MessageId::new(row.message_id.as_str())
                .map_err(|error| corrupt("message id", error))?,
        }),
        _ => None,
    };
    let names: BTreeMap<&str, &str> = list
        .account_names
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();
    let mut items = Vec::with_capacity(window.len());
    for (row, _) in window {
        let source_name = names
            .get(row.account_id.as_str())
            .map_or_else(|| row.account_id.clone(), ToString::to_string);
        items.push(rows::summary(conn, row, &source_name)?);
    }
    Ok(MessagePage { items, next_cursor })
}

fn sort_key_sql(sort_field: MessageSortField, names: &str, account: Option<&str>) -> String {
    match sort_field {
        MessageSortField::Date => "m.date".to_string(),
        MessageSortField::From => rule_sql::FROM_SORT_KEY.to_string(),
        MessageSortField::Subject => "LOWER(m.subject)".to_string(),
        MessageSortField::Source => format!("LOWER({})", rule_sql::source_name_sql(names)),
        MessageSortField::Flagged => rule_sql::has_keyword_sql("$flagged", account),
        MessageSortField::Attachment => "m.has_attachment".to_string(),
    }
}

/// A cursor's sort value in the type and form its sort key has in SQL. A
/// value that is not of that form is a malformed cursor: the caller restarts
/// paging rather than seek against a key that orders arbitrarily.
fn cursor_sort_value(sort_field: MessageSortField, raw: &str) -> Result<Value, AppStoreError> {
    let malformed = || AppStoreError::InvalidQuery(format!("malformed cursor sort value {raw:?}"));
    match sort_field {
        MessageSortField::Flagged | MessageSortField::Attachment => raw
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| malformed()),
        MessageSortField::Date => raw
            .parse::<Timestamp>()
            .map(|instant| Value::Text(instant.to_string()))
            .map_err(|_| malformed()),
        MessageSortField::From | MessageSortField::Subject | MessageSortField::Source => {
            Ok(Value::Text(raw.to_string()))
        }
    }
}

fn cursor_string(sort_value: &Value) -> String {
    match sort_value {
        Value::Integer(number) => number.to_string(),
        Value::Text(text) => text.clone(),
        Value::Real(number) => number.to_string(),
        Value::Null | Value::Blob(_) => String::new(),
    }
}

fn tie_key(account_id: &str, message_id: &str) -> String {
    format!("{account_id}\u{1f}{message_id}")
}

pub(super) fn thread(
    conn: &Connection,
    account: &AccountId,
    thread: &ThreadId,
    account_name: &str,
) -> Result<ThreadView, AppStoreError> {
    let columns = rows::COLUMNS;
    let mut found = Vec::new();
    {
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {columns} FROM app_view_messages m
             WHERE m.account_id = ?1 AND m.thread_id = ?2
             ORDER BY m.date ASC, m.message_id ASC"
        ))?;
        let mut matched = statement.query(params![account.as_str(), thread.as_str()])?;
        while let Some(row) = matched.next()? {
            found.push(rows::read(row)?);
        }
    }
    let messages = found
        .into_iter()
        .map(|row| rows::summary(conn, row, account_name))
        .collect::<Result<Vec<MessageSummary>, _>>()?;
    Ok(ThreadView {
        id: thread.clone(),
        messages,
    })
}

/// Counts are derived live from the effective memberships, so a move, a read,
/// or a destroy shifts them in the transaction that records it. Authored
/// messages count in the mailbox their scope maps to.
///
/// The read test is a `CASE` over `IN` so that a miss does not rescan the
/// list of read messages (see `rule_sql::member_sql`).
pub(super) fn mailbox_counts(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<MailboxSummary>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT mb.mailbox_id, COALESCE(mb.name, ''), mb.role,
                COALESCE(counts.total, 0), COALESCE(counts.unread, 0)
         FROM app_view_mailboxes mb
         LEFT JOIN (
             SELECT mm.mailbox_id AS mailbox_id,
                    COUNT(*) AS total,
                    SUM(CASE WHEN (mm.account_id, mm.message_id, mm.kind) IN (
                        SELECT account_id, message_id, kind FROM app_view_message_keywords
                        WHERE account_id = ?1 AND keyword = '$seen'
                    ) THEN 0 ELSE 1 END) AS unread
             FROM app_view_message_mailboxes mm
             WHERE mm.account_id = ?1 AND mm.mailbox_id IS NOT NULL
             GROUP BY mm.mailbox_id
         ) counts ON counts.mailbox_id = mb.mailbox_id
         WHERE mb.account_id = ?1
         ORDER BY COALESCE(mb.role, ''), mb.name, mb.mailbox_id",
    )?;
    let mut rows = statement.query(params![account.as_str()])?;
    let mut mailboxes = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let role: Option<String> = row.get(2)?;
        mailboxes.push(MailboxSummary {
            id: MailboxId::new(id).map_err(|error| corrupt("mailbox id", error))?,
            name: row.get(1)?,
            role: role
                .map(|role| {
                    MailboxRole::parse(&role).ok_or_else(|| {
                        AppStoreError::Corrupt(format!("unknown mailbox role {role:?}"))
                    })
                })
                .transpose()?,
            total_emails: row.get(3)?,
            unread_emails: row.get(4)?,
        });
    }
    Ok(mailboxes)
}

/// A remote message answers before an authored one, should the two ever
/// share an id. A remote body comes from the body cache and is absent until
/// it is fetched; an authored body is the message's own content.
pub(super) fn message_detail(
    conn: &Connection,
    account: &AccountId,
    id: &MessageId,
    account_name: &str,
) -> Result<Option<MessageDetail>, AppStoreError> {
    let columns = rows::COLUMNS;
    let row = {
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {columns} FROM app_view_messages m
             WHERE m.account_id = ?1 AND m.message_id = ?2
             ORDER BY m.kind DESC
             LIMIT 1"
        ))?;
        let mut matched = statement.query(params![account.as_str(), id.as_str()])?;
        matched.next()?.map(rows::read).transpose()?
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let kind = row.kind;
    let mut detail = MessageDetail {
        summary: rows::summary(conn, row, account_name)?,
        body_html: None,
        body_text: None,
        // Raw MIME is cached in the database, not in a file to point at.
        raw_message: None,
        attachments: Vec::new(),
        list_unsubscribe: None,
    };
    match kind {
        Kind::Remote => {
            let provider_id =
                ProviderId::new(id.as_str()).map_err(|error| corrupt("provider id", error))?;
            if let Some(body) = bodies::read(conn, account, &provider_id)? {
                detail.body_html = body.body_html;
                detail.body_text = body.body_text;
                detail.attachments = body.attachments;
                detail.list_unsubscribe = body.list_unsubscribe;
            }
        }
        Kind::Authored => {
            let local = LocalId::new(id.as_str()).map_err(|error| corrupt("local id", error))?;
            if let Some(content) = authored_content(conn, account, &local)? {
                detail.attachments = authored_attachments(&content);
                detail.body_text = Some(content.body);
            }
        }
    }
    Ok(Some(detail))
}

fn authored_content(
    conn: &Connection,
    account: &AccountId,
    local: &LocalId,
) -> Result<Option<Content>, AppStoreError> {
    let json: Option<String> = conn
        .prepare_cached(
            "SELECT content_json FROM authored_messages WHERE account_id = ?1 AND local_id = ?2",
        )?
        .query_row(params![account.as_str(), local.as_str()], |row| row.get(0))
        .optional()?;
    Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
}

/// An authored message names its attachments by blob; their sizes are not
/// recorded with the message.
fn authored_attachments(content: &Content) -> Vec<MessageAttachment> {
    content
        .attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| MessageAttachment {
            id: index.to_string(),
            blob_id: attachment.blob_id.clone(),
            part_id: None,
            filename: attachment.name.clone(),
            mime_type: attachment
                .mime_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".to_string()),
            size: 0,
            disposition: Some("attachment".to_string()),
            cid: None,
            is_inline: false,
        })
        .collect()
}

pub(super) fn tags(conn: &Connection, account: &AccountId) -> Result<Vec<String>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT DISTINCT keyword FROM view_message_keywords
         WHERE account_id = ?1 AND keyword NOT LIKE '$%'
         ORDER BY keyword ASC",
    )?;
    let mut rows = statement.query(params![account.as_str()])?;
    let mut tags = Vec::new();
    while let Some(row) = rows.next()? {
        tags.push(row.get(0)?);
    }
    Ok(tags)
}

/// Counts `(unread_messages, total_messages)` matching `rule` over the live
/// effective app views.
pub(super) fn count_by_rule(
    conn: &Connection,
    rule: &MailQueryRule,
    account_names: &BTreeMap<AccountId, String>,
) -> Result<(i64, i64), AppStoreError> {
    let mut params = SqlParams::default();
    let names: serde_json::Map<String, serde_json::Value> = account_names
        .iter()
        .map(|(id, name)| (id.to_string(), name.clone().into()))
        .collect();
    let names = params.bind(serde_json::Value::Object(names).to_string());
    let compiled = rule_sql::compile_rule(rule, &names, &mut params)?;
    let seen = rule_sql::has_keyword_sql("$seen", compiled.account.as_deref());
    let sql = format!(
        "SELECT
             COALESCE(SUM(CASE WHEN {seen} = 0 THEN 1 ELSE 0 END), 0),
             COUNT(*)
         FROM app_view_messages m
         WHERE ({}) AND ({names} IS NOT NULL)",
        compiled.condition
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let (unread, total) = statement.query_row(params_from_iter(params.into_values()), |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok((unread, total))
}

/// Non-system keywords for `account` with live unread and total counts.
pub(super) fn tags_with_counts(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<TagSummary>, AppStoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT
             kw.keyword,
             SUM(CASE WHEN NOT EXISTS (
                 SELECT 1 FROM app_view_message_keywords seen
                 WHERE seen.account_id = kw.account_id
                   AND seen.message_id = kw.message_id
                   AND seen.kind = kw.kind
                   AND seen.keyword = '$seen'
             ) THEN 1 ELSE 0 END) AS unread_count,
             COUNT(*) AS total_count
         FROM app_view_message_keywords kw
         WHERE kw.account_id = ?1 AND kw.keyword NOT LIKE '$%'
         GROUP BY kw.keyword
         ORDER BY LOWER(kw.keyword) ASC, kw.keyword ASC",
    )?;
    let mut rows = statement.query(params![account.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(TagSummary {
            name: row.get(0)?,
            unread_messages: row.get(1)?,
            total_messages: row.get(2)?,
        });
    }
    Ok(out)
}

/// Merged non-system tags across `accounts`, summing counts for shared names.
pub(super) fn merged_tags(
    conn: &Connection,
    accounts: &[AccountId],
) -> Result<Vec<TagSummary>, AppStoreError> {
    let mut by_name: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for account in accounts {
        for tag in tags_with_counts(conn, account)? {
            let entry = by_name.entry(tag.name).or_insert((0, 0));
            entry.0 += tag.unread_messages;
            entry.1 += tag.total_messages;
        }
    }
    let mut out: Vec<TagSummary> = by_name
        .into_iter()
        .map(|(name, (unread_messages, total_messages))| TagSummary {
            name,
            unread_messages,
            total_messages,
        })
        .collect();
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}
