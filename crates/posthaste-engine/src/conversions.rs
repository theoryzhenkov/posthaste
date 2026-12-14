use std::collections::BTreeSet;

use jmap_client::mailbox;
use posthaste_domain_model::{
    BlobId, GatewayError, Keyword, MailboxId, MailboxRecord, MailboxRole, MessageId, MessageRecord,
    Recipient, RFC3339_EPOCH,
};
use posthaste_observability::{events, ph_warn};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Convert a `jmap_client::mailbox::Mailbox` to the domain `MailboxRecord`.
///
/// Maps the JMAP mailbox roles Posthaste knows (`inbox`, `drafts`, `sent`,
/// `trash`, `junk`, `archive`) to [`MailboxRole`]; any other role reads as
/// `None`.
///
/// @spec docs/L1-jmap#core-types
pub(crate) fn to_mailbox_record(
    mailbox: &jmap_client::mailbox::Mailbox,
) -> Result<MailboxRecord, GatewayError> {
    let role = match mailbox.role() {
        mailbox::Role::Inbox => Some(MailboxRole::Inbox),
        mailbox::Role::Drafts => Some(MailboxRole::Drafts),
        mailbox::Role::Sent => Some(MailboxRole::Sent),
        mailbox::Role::Trash => Some(MailboxRole::Trash),
        mailbox::Role::Junk => Some(MailboxRole::Junk),
        mailbox::Role::Archive => Some(MailboxRole::Archive),
        // Server roles outside Posthaste's vocabulary (`all`, `flagged`,
        // `important`, `subscribed`, ...) carry no meaning here; they are never
        // written back, so they read as role-less.
        mailbox::Role::Important | mailbox::Role::Other(_) | mailbox::Role::None => None,
    };
    Ok(MailboxRecord {
        id: MailboxId::new(mailbox.id().unwrap_or_default())?,
        name: mailbox.name().unwrap_or("(unnamed)").to_string(),
        role,
        unread_emails: mailbox.unread_emails() as i64,
        total_emails: mailbox.total_emails() as i64,
    })
}

/// The message's keywords, canonicalized. A keyword that is not valid per RFC
/// 8621 §4.1.1 is dropped with a warning rather than rejecting the record: a
/// keyword is advisory metadata, and failing the record would wedge sync on a
/// message the server re-serves unchanged.
fn provider_keywords(email: &jmap_client::email::Email) -> BTreeSet<Keyword> {
    email
        .keywords()
        .into_iter()
        .filter_map(|raw| match Keyword::new(raw) {
            Ok(keyword) => Some(keyword),
            Err(error) => {
                ph_warn!(
                    events::JMAP_EMAIL_KEYWORD_DROPPED,
                    keyword = %raw,
                    error = %error,
                    "dropping JMAP keyword that is not valid"
                );
                None
            }
        })
        .collect()
}

/// Convert a `jmap_client::email::Email` to the domain `MessageRecord`.
///
/// Extracts metadata-only properties (subject, sender, recipients, preview,
/// keywords, mailbox membership, threading headers). Body fields are left as `None`
/// because bodies are fetched lazily on first view.
///
/// @spec docs/L1-jmap#core-types
/// @spec docs/L1-sync#sync-granularity
pub(crate) fn to_message_record(
    email: &jmap_client::email::Email,
) -> Result<MessageRecord, GatewayError> {
    let (from_name, from_email) = email
        .from()
        .and_then(|addresses| addresses.first())
        .map(|address| {
            (
                address.name().map(String::from),
                Some(address.email().to_string()),
            )
        })
        .unwrap_or((None, None));
    Ok(MessageRecord {
        id: MessageId::new(email.id().unwrap_or_default())?,
        source_thread_id: posthaste_domain_model::ThreadId::new(
            email.thread_id().unwrap_or_default(),
        )?,
        remote_blob_id: email.blob_id().map(BlobId::new).transpose()?,
        subject: email.subject().map(String::from),
        from_name,
        from_email,
        to: recipients_from(email.to()),
        cc: recipients_from(email.cc()),
        bcc: recipients_from(email.bcc()),
        reply_to: recipients_from(email.reply_to()),
        preview: email.preview().map(String::from),
        received_at: message_display_timestamp(email)
            .and_then(timestamp_to_iso8601)
            .unwrap_or_else(|| RFC3339_EPOCH.to_string()),
        has_attachment: email.has_attachment(),
        size: email.size() as i64,
        mailbox_ids: email
            .mailbox_ids()
            .into_iter()
            .map(MailboxId::new)
            .collect::<Result<_, _>>()?,
        keywords: provider_keywords(email),
        body_html: None,
        body_text: None,
        raw_mime: None,
        rfc_message_id: email.message_id().and_then(|ids| ids.first()).cloned(),
        in_reply_to: email.in_reply_to().and_then(|ids| ids.first()).cloned(),
        references: email
            .references()
            .map(|references| references.to_vec())
            .unwrap_or_default(),
        draft_id: email
            .header(&jmap_client::email::Header::as_text(
                posthaste_domain_model::DRAFT_ID_HEADER,
                false,
            ))
            .and_then(header_text_value),
        list_unsubscribe: list_unsubscribe_from_email(email),
    })
}

/// Projects one of JMAP's structured address properties (`to`, `cc`, `bcc`,
/// `replyTo`) into the domain recipient shape. An absent property and an empty
/// one collapse to the same empty vector — for these headers the distinction
/// carries no meaning.
pub(crate) fn recipients_from(
    addresses: Option<&[jmap_client::email::EmailAddress]>,
) -> Vec<Recipient> {
    addresses
        .map(|addresses| {
            addresses
                .iter()
                .map(|address| Recipient {
                    name: address.name().map(String::from),
                    email: address.email().to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Extracts and parses the RFC 2369/8058 unsubscribe headers from a JMAP
/// email's raw header properties. `None` when absent or without a valid
/// target.
pub(crate) fn list_unsubscribe_from_email(
    email: &jmap_client::email::Email,
) -> Option<posthaste_domain_model::ListUnsubscribe> {
    let header = email
        .header(&jmap_client::email::Header::as_raw(
            "List-Unsubscribe",
            false,
        ))
        .and_then(header_text_value)?;
    let post = email
        .header(&jmap_client::email::Header::as_raw(
            "List-Unsubscribe-Post",
            false,
        ))
        .and_then(header_text_value);
    posthaste_domain_model::parse_list_unsubscribe(&header, post.as_deref())
}

/// Extract a single text value from a JMAP `asText` header.
fn header_text_value(value: &jmap_client::email::HeaderValue) -> Option<String> {
    match value {
        jmap_client::email::HeaderValue::AsText(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        _ => None,
    }
}

/// Choose the user-visible message date.
///
/// JMAP `receivedAt` is when the server received or imported the message. For
/// imported mail that can collapse many old messages onto a single import time,
/// so prefer the message's `sentAt` header date when the server provides it.
fn message_display_timestamp(email: &jmap_client::email::Email) -> Option<i64> {
    email.sent_at().or_else(|| email.received_at())
}

/// Convert a Unix timestamp (seconds) to an RFC 3339 string.
fn timestamp_to_iso8601(timestamp: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(timestamp)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
}

#[cfg(test)]
mod tests;
