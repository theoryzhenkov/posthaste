use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_port::{ItemOutcome, MailboxMeta, MessageMeta, Reason, SendOutcome};
use posthaste_vocab::{
    BlobId, Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId, ThreadId,
    Timestamp,
};
use pulldown_cmark::{html, Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::session::MethodResponse;

/// The `Email/get` property list requested during pulls.
pub(crate) const EMAIL_PROPERTIES: &[&str] = &[
    "id",
    "blobId",
    "threadId",
    "mailboxIds",
    "keywords",
    "size",
    "receivedAt",
    "messageId",
    "inReplyTo",
    "subject",
    "from",
    "to",
    "cc",
    "bcc",
    "replyTo",
    "preview",
    "hasAttachment",
    "header:X-Posthaste-Draft-Id:asText",
];

/// The `Mailbox/get` property list requested during pulls and ensure checks.
pub(crate) const MAILBOX_PROPERTIES: &[&str] = &["id", "name", "parentId", "role"];

/// Escapes a single JSON Pointer token per RFC 6901 §3 (`~` -> `~0`, `/` -> `~1`)
/// and prefixes it with `prefix/` for RFC 8621 `PatchObject` paths.
pub(crate) fn patch_key(prefix: &str, token: &str) -> String {
    let escaped = token.replace('~', "~0").replace('/', "~1");
    format!("{prefix}/{escaped}")
}

/// Builds an RFC 8621 `Email/set` `PatchObject` for a [`Delta`].
///
/// Always emits individual `mailboxIds/<id>` and `keywords/<k>` patch paths,
/// never whole `mailboxIds` or `keywords` objects (`patch-paths`).
pub(crate) fn delta_patch(delta: &Delta) -> Map<String, Value> {
    let mut patch = Map::new();
    for mailbox in &delta.add().mailboxes {
        patch.insert(patch_key("mailboxIds", mailbox.as_str()), Value::Bool(true));
    }
    for mailbox in &delta.remove().mailboxes {
        patch.insert(patch_key("mailboxIds", mailbox.as_str()), Value::Null);
    }
    for keyword in &delta.add().keywords {
        patch.insert(patch_key("keywords", keyword.as_str()), Value::Bool(true));
    }
    for keyword in &delta.remove().keywords {
        patch.insert(patch_key("keywords", keyword.as_str()), Value::Null);
    }
    patch
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RawMailbox {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "parentId", default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

impl RawMailbox {
    pub(crate) fn role(&self) -> Option<MailboxRole> {
        self.role
            .as_deref()
            .and_then(MailboxRole::parse)
            .filter(|role| role.is_provider_role())
    }

    pub(crate) fn into_fact(self) -> Option<Fact<MailboxId, MailboxMeta>> {
        let id = MailboxId::new(self.id.clone()).ok()?;
        let parent = self
            .parent_id
            .as_deref()
            .and_then(|raw| MailboxId::new(raw).ok());
        let role = self.role();
        Some(Fact::Present {
            id,
            value: MailboxMeta {
                name: self.name,
                parent,
                role,
            },
            version: Version(0),
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RawAddress {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: String,
}

impl RawAddress {
    fn format_display(&self) -> Option<String> {
        let email = self.email.trim();
        let name = self.name.as_deref().map(str::trim).unwrap_or("");
        match (name.is_empty(), email.is_empty()) {
            (true, true) => None,
            (true, false) => Some(email.to_string()),
            (false, true) => Some(name.to_string()),
            (false, false) => Some(format!("{name} <{email}>")),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RawEmail {
    pub id: String,
    #[serde(rename = "blobId", default)]
    pub blob_id: Option<String>,
    #[serde(rename = "threadId", default)]
    pub thread_id: Option<String>,
    #[serde(rename = "mailboxIds", default)]
    pub mailbox_ids: BTreeMap<String, bool>,
    #[serde(default)]
    pub keywords: BTreeMap<String, bool>,
    #[serde(default)]
    pub size: u64,
    #[serde(rename = "receivedAt", default)]
    pub received_at: Option<String>,
    #[serde(rename = "messageId", default)]
    pub message_id: Option<Vec<String>>,
    #[serde(rename = "inReplyTo", default)]
    pub in_reply_to: Option<Vec<String>>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub from: Option<Vec<RawAddress>>,
    #[serde(default)]
    pub to: Option<Vec<RawAddress>>,
    #[serde(default)]
    pub cc: Option<Vec<RawAddress>>,
    #[serde(default)]
    pub bcc: Option<Vec<RawAddress>>,
    #[serde(rename = "replyTo", default)]
    pub reply_to: Option<Vec<RawAddress>>,
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(rename = "hasAttachment", default)]
    pub has_attachment: bool,
    #[serde(rename = "header:X-Posthaste-Draft-Id:asText", default)]
    pub draft_id_header: Option<String>,
}

impl RawEmail {
    pub(crate) fn into_fact_and_meta(
        self,
    ) -> Option<(Fact<ProviderId, MessageState>, (ProviderId, MessageMeta))> {
        let id = ProviderId::new(self.id.clone()).ok()?;
        let mailboxes: BTreeSet<MailboxId> = self
            .mailbox_ids
            .into_iter()
            .filter_map(|(mb, present)| present.then(|| MailboxId::new(mb).ok()).flatten())
            .collect();
        let keywords: BTreeSet<Keyword> = self
            .keywords
            .into_iter()
            .filter_map(|(kw, present)| present.then(|| Keyword::new(kw).ok()).flatten())
            .collect();
        let thread_id = self
            .thread_id
            .as_deref()
            .and_then(|raw| ThreadId::new(raw).ok())
            .or_else(|| ThreadId::new(self.id.as_str()).ok())?;
        let blob_id = self
            .blob_id
            .as_deref()
            .and_then(|raw| BlobId::new(raw).ok())
            .or_else(|| BlobId::new(self.id.as_str()).ok())?;
        let date = self
            .received_at
            .as_deref()
            .and_then(|raw| raw.parse::<Timestamp>().ok())
            .unwrap_or(Timestamp::UNIX_EPOCH);
        let message_id = self.message_id.and_then(|ids| {
            ids.into_iter()
                .map(|raw| MessageIdHeader::normalize(&raw).to_string())
                .find(|norm| !norm.is_empty())
        });
        let in_reply_to = self.in_reply_to.and_then(|ids| {
            ids.into_iter()
                .map(|raw| MessageIdHeader::normalize(&raw).to_string())
                .find(|norm| !norm.is_empty())
        });
        let authored_local_id = self
            .draft_id_header
            .as_deref()
            .map(str::trim)
            .and_then(|raw| LocalId::new(raw).ok());

        let meta = MessageMeta {
            subject: self.subject.unwrap_or_default(),
            from: format_addresses(self.from),
            to: format_addresses(self.to),
            cc: format_addresses(self.cc),
            bcc: format_addresses(self.bcc),
            reply_to: format_addresses(self.reply_to),
            date,
            preview: self.preview.unwrap_or_default(),
            size: self.size,
            has_attachment: self.has_attachment,
            thread_id,
            blob_id,
            message_id,
            in_reply_to,
            authored_local_id,
        };
        let fact = Fact::Present {
            id: id.clone(),
            value: MessageState {
                mailboxes,
                keywords,
            },
            version: Version(0),
        };
        Some((fact, (id, meta)))
    }
}

fn format_addresses(list: Option<Vec<RawAddress>>) -> Vec<String> {
    list.unwrap_or_default()
        .into_iter()
        .filter_map(|addr| addr.format_display())
        .collect()
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct SetError {
    #[serde(rename = "type")]
    pub error_type: String,
    #[serde(default)]
    pub description: Option<String>,
}

impl SetError {
    pub(crate) fn reason(&self) -> Reason {
        match &self.description {
            Some(desc) if !desc.trim().is_empty() => {
                Reason(format!("{}: {}", self.error_type, desc.trim()))
            }
            _ => Reason(self.error_type.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ErrorClass {
    Transient,
    Permanent,
    Unknown,
}

/// Classifies a JMAP method error or `SetError` type string.
///
/// `serverFail` is classified `Unknown` (promise A3: never report refusal when
/// the server may have partially or fully applied the change).
pub(crate) fn classify_jmap_error_type(error_type: &str) -> ErrorClass {
    match error_type {
        "serverFail" => ErrorClass::Unknown,
        "rateLimit"
        | "serverUnavailable"
        | "overQuota"
        | "stateMismatch"
        | "cannotCalculateChanges"
        | "requestTooLarge"
        | "tryAgain" => ErrorClass::Transient,
        _ => ErrorClass::Permanent,
    }
}

pub(crate) fn item_outcome_for_set_error(error: &SetError) -> ItemOutcome {
    match classify_jmap_error_type(&error.error_type) {
        ErrorClass::Transient => ItemOutcome::NotApplied(error.reason()),
        ErrorClass::Permanent => ItemOutcome::Rejected(error.reason()),
        ErrorClass::Unknown => ItemOutcome::Unknown,
    }
}

pub(crate) fn send_outcome_for_set_error(error: &SetError) -> SendOutcome {
    match classify_jmap_error_type(&error.error_type) {
        ErrorClass::Transient => SendOutcome::NotDispatched(error.reason()),
        ErrorClass::Permanent => SendOutcome::Rejected(error.reason()),
        ErrorClass::Unknown => SendOutcome::Unknown,
    }
}

pub(crate) fn find_response<'a>(
    responses: &'a [MethodResponse],
    call_id: &str,
) -> Option<&'a MethodResponse> {
    responses.iter().find(|resp| resp.call_id == call_id)
}

pub(crate) fn method_error_info(resp: &MethodResponse) -> Option<(String, Reason)> {
    if resp.name != "error" {
        return None;
    }
    let error_type = resp
        .args
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknownError")
        .to_string();
    let description = resp
        .args
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let reason = SetError {
        error_type: error_type.clone(),
        description,
    }
    .reason();
    Some((error_type, reason))
}

/// Parses `"Display Name <user@host>"` or `"user@host"` into a JMAP
/// `EmailAddress` JSON object.
pub(crate) fn address_to_json(raw: &str) -> Value {
    let trimmed = raw.trim();
    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if lt < gt {
            let name = trimmed[..lt].trim().trim_matches('"').trim();
            let email = trimmed[lt + 1..gt].trim();
            return serde_json::json!({
                "name": (!name.is_empty()).then_some(name),
                "email": email,
            });
        }
    }
    serde_json::json!({
        "name": Value::Null,
        "email": trimmed,
    })
}

/// Renders Markdown to a clean HTML document for the HTML alternative part of
/// outgoing mail.
pub(crate) fn render_markdown(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(markdown, options).filter_map(|event| match event {
        Event::Html(html) | Event::InlineHtml(html) => Some(Event::Text(html)),
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        event => Some(event),
    });
    let mut body = String::new();
    html::push_html(&mut body, parser);
    format!("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>{body}</body></html>")
}
