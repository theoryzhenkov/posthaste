use std::collections::BTreeMap;

use posthaste_algebra::{Delta, Fact, Version};
use posthaste_port::{
    Command, Content, ItemOutcome, MailboxMeta, MailboxOutcome, Outcome, Reason, SendOutcome,
    Unsent,
};
use posthaste_vocab::{MailboxId, MailboxRole, MessageIdHeader, ProviderId, SystemKeyword};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::session::{CallError, JmapClient, MethodResponse, CAP_CORE, CAP_MAIL, CAP_SUBMISSION};
use crate::wire::{
    address_to_json, classify_jmap_error_type, delta_patch, find_response,
    item_outcome_for_set_error, method_error_info, patch_key, render_markdown,
    send_outcome_for_set_error, ErrorClass, RawMailbox, SetError, MAILBOX_PROPERTIES,
};

pub(crate) async fn execute(
    client: &JmapClient,
    command: Command,
    sender_email: Option<&str>,
    sender_name: Option<&str>,
) -> Result<Outcome, Unsent> {
    match command {
        Command::Change { messages, delta } => execute_change(client, messages, &delta).await,
        Command::Destroy { messages } => execute_destroy(client, messages).await,
        Command::Send {
            message_id,
            content,
            ..
        } => execute_send(client, &message_id, &content, sender_email, sender_name).await,
        Command::CreateMailbox { parent, name, .. } => {
            execute_create_mailbox(client, parent, name).await
        }
        Command::RenameMailbox { id, name, .. } => execute_rename_mailbox(client, id, name).await,
        Command::DeleteMailbox { id, .. } => execute_delete_mailbox(client, id).await,
    }
}

#[derive(Deserialize)]
struct EmailSetResponse {
    #[serde(default)]
    created: BTreeMap<String, CreatedObject>,
    #[serde(rename = "notCreated", default)]
    not_created: BTreeMap<String, SetError>,
    #[serde(default)]
    updated: BTreeMap<String, Value>,
    #[serde(rename = "notUpdated", default)]
    not_updated: BTreeMap<String, SetError>,
    #[serde(default)]
    destroyed: Vec<String>,
    #[serde(rename = "notDestroyed", default)]
    not_destroyed: BTreeMap<String, SetError>,
}

#[derive(Deserialize)]
struct CreatedObject {
    id: String,
}

async fn execute_change(
    client: &JmapClient,
    messages: Vec<ProviderId>,
    delta: &Delta,
) -> Result<Outcome, Unsent> {
    if messages.is_empty() {
        return Ok(Outcome::Items(Vec::new()));
    }
    let patch = Value::Object(delta_patch(delta));
    let mut update = Map::new();
    for id in &messages {
        update.insert(id.as_str().to_string(), patch.clone());
    }
    let calls = vec![json!(["Email/set", {
        "accountId": client.account_id(),
        "update": update,
    }, "s0"])];

    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(all_items(
                messages,
                ItemOutcome::Rejected(Reason(format!("authentication failed (HTTP {code})"))),
            ));
        }
        Err(CallError::PostSend(_)) => return Ok(all_items(messages, ItemOutcome::Unknown)),
    };

    let Some(resp) = find_response(&responses, "s0") else {
        return Ok(all_items(messages, ItemOutcome::Unknown));
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Ok(all_items(
            messages,
            item_for_method_error(&err_type, reason),
        ));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Ok(all_items(messages, ItemOutcome::Unknown));
    };

    let items = messages
        .into_iter()
        .map(|id| {
            let outcome = if parsed.updated.contains_key(id.as_str()) {
                ItemOutcome::Applied { version: None }
            } else if let Some(err) = parsed.not_updated.get(id.as_str()) {
                item_outcome_for_set_error(err)
            } else {
                ItemOutcome::Unknown
            };
            (id, outcome)
        })
        .collect();
    Ok(Outcome::Items(items))
}

async fn execute_destroy(
    client: &JmapClient,
    messages: Vec<ProviderId>,
) -> Result<Outcome, Unsent> {
    if messages.is_empty() {
        return Ok(Outcome::Items(Vec::new()));
    }
    let destroy: Vec<&str> = messages.iter().map(ProviderId::as_str).collect();
    let calls = vec![json!(["Email/set", {
        "accountId": client.account_id(),
        "destroy": destroy,
    }, "d0"])];

    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(all_items(
                messages,
                ItemOutcome::Rejected(Reason(format!("authentication failed (HTTP {code})"))),
            ));
        }
        Err(CallError::PostSend(_)) => return Ok(all_items(messages, ItemOutcome::Unknown)),
    };

    let Some(resp) = find_response(&responses, "d0") else {
        return Ok(all_items(messages, ItemOutcome::Unknown));
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Ok(all_items(
            messages,
            item_for_method_error(&err_type, reason),
        ));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Ok(all_items(messages, ItemOutcome::Unknown));
    };

    let items = messages
        .into_iter()
        .map(|id| {
            let outcome = if parsed.destroyed.iter().any(|d| d == id.as_str()) {
                ItemOutcome::Applied { version: None }
            } else if let Some(err) = parsed.not_destroyed.get(id.as_str()) {
                if err.error_type == "notFound" {
                    // Destroy is idempotent: already gone on the server.
                    ItemOutcome::Applied { version: None }
                } else {
                    item_outcome_for_set_error(err)
                }
            } else {
                ItemOutcome::Unknown
            };
            (id, outcome)
        })
        .collect();
    Ok(Outcome::Items(items))
}

#[derive(Deserialize)]
struct RawIdentity {
    id: String,
    #[serde(default)]
    name: Option<String>,
    email: String,
}

#[derive(Deserialize)]
struct IdentityGetResponse {
    #[serde(default)]
    list: Vec<RawIdentity>,
}

#[derive(Deserialize)]
struct MailboxListResponse {
    #[serde(default)]
    list: Vec<RawMailbox>,
    #[serde(rename = "notFound", default)]
    not_found: Vec<String>,
}

#[derive(Deserialize)]
struct EnsureEmail {
    id: String,
    #[serde(rename = "messageId", default)]
    message_id: Option<Vec<String>>,
    #[serde(default)]
    keywords: BTreeMap<String, bool>,
}

#[derive(Deserialize)]
struct EnsureEmailGet {
    #[serde(default)]
    list: Vec<EnsureEmail>,
}

struct SendContext {
    drafts_id: String,
    sent_id: String,
    identity: RawIdentity,
}

enum SendEnsure {
    AlreadySent,
    ExistingDraft(String),
    NotFound,
}

async fn execute_send(
    client: &JmapClient,
    message_id: &MessageIdHeader,
    content: &Content,
    sender_email: Option<&str>,
    sender_name: Option<&str>,
) -> Result<Outcome, Unsent> {
    let ctx = match resolve_send_context(client, sender_email).await {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(outcome)) => return Ok(Outcome::Send(outcome)),
        Err(unsent) => return Err(unsent),
    };

    let ensure = match ensure_sent_or_draft(client, &ctx, message_id).await {
        Ok(Ok(ensure)) => ensure,
        Ok(Err(outcome)) => return Ok(Outcome::Send(outcome)),
        Err(unsent) => return Err(unsent),
    };

    match ensure {
        SendEnsure::AlreadySent => Ok(Outcome::Send(SendOutcome::Accepted)),
        SendEnsure::ExistingDraft(draft_id) => submit_existing_draft(client, &ctx, &draft_id).await,
        SendEnsure::NotFound => {
            create_and_submit(client, &ctx, message_id, content, sender_name).await
        }
    }
}

async fn resolve_send_context(
    client: &JmapClient,
    sender_email: Option<&str>,
) -> Result<Result<SendContext, SendOutcome>, Unsent> {
    let account = client.account_id();
    let calls = vec![
        json!(["Mailbox/get", {
            "accountId": account,
            "properties": MAILBOX_PROPERTIES,
        }, "mb"]),
        json!(["Identity/get", { "accountId": account }, "id"]),
    ];
    let responses = match client
        .call(&[CAP_CORE, CAP_MAIL, CAP_SUBMISSION], calls)
        .await
    {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Err(SendOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(msg)) => {
            // Read-only lookup before any submission: nothing was sent.
            return Ok(Err(SendOutcome::NotDispatched(Reason(msg))));
        }
    };

    let mb_list: MailboxListResponse = match decode_args(&responses, "mb", "Mailbox/get") {
        Ok(list) => list,
        Err(reason) => return Ok(Err(SendOutcome::NotDispatched(reason))),
    };
    let id_list: IdentityGetResponse = match decode_args(&responses, "id", "Identity/get") {
        Ok(list) => list,
        Err(reason) => return Ok(Err(SendOutcome::NotDispatched(reason))),
    };

    let drafts_id = mb_list
        .list
        .iter()
        .find(|m| m.role() == Some(MailboxRole::Drafts))
        .map(|m| m.id.clone());
    let sent_id = mb_list
        .list
        .iter()
        .find(|m| m.role() == Some(MailboxRole::Sent))
        .map(|m| m.id.clone());
    let identity = match sender_email {
        Some(wanted) => id_list
            .list
            .into_iter()
            .find(|id| id.email.eq_ignore_ascii_case(wanted)),
        None => id_list.list.into_iter().next(),
    };

    let (Some(drafts_id), Some(sent_id), Some(identity)) = (drafts_id, sent_id, identity) else {
        return Ok(Err(SendOutcome::Rejected(Reason(
            "JMAP account is missing Drafts, Sent, or sender Identity".to_string(),
        ))));
    };
    Ok(Ok(SendContext {
        drafts_id,
        sent_id,
        identity,
    }))
}

async fn ensure_sent_or_draft(
    client: &JmapClient,
    ctx: &SendContext,
    message_id: &MessageIdHeader,
) -> Result<Result<SendEnsure, SendOutcome>, Unsent> {
    let account = client.account_id();
    let needle = message_id.normalized();
    let calls = vec![
        json!(["Email/query", {
            "accountId": account,
            "filter": { "inMailbox": ctx.sent_id, "header": ["Message-ID", needle] },
            "limit": 10,
        }, "sq"]),
        json!(["Email/get", {
            "accountId": account,
            "#ids": { "resultOf": "sq", "name": "Email/query", "path": "/ids" },
            "properties": ["id", "messageId", "keywords"],
        }, "sg"]),
        json!(["Email/query", {
            "accountId": account,
            "filter": { "inMailbox": ctx.drafts_id, "header": ["Message-ID", needle] },
            "limit": 10,
        }, "dq"]),
        json!(["Email/get", {
            "accountId": account,
            "#ids": { "resultOf": "dq", "name": "Email/query", "path": "/ids" },
            "properties": ["id", "messageId", "keywords"],
        }, "dg"]),
    ];
    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Err(SendOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(msg)) => {
            return Ok(Err(SendOutcome::NotDispatched(Reason(msg))));
        }
    };

    let sent: EnsureEmailGet = match decode_args(&responses, "sg", "Email/get") {
        Ok(v) => v,
        Err(reason) => return Ok(Err(SendOutcome::NotDispatched(reason))),
    };
    if sent
        .list
        .iter()
        .any(|email| email_matches_message_id(email, message_id) && !email_is_draft(email))
    {
        return Ok(Ok(SendEnsure::AlreadySent));
    }

    let drafts: EnsureEmailGet = match decode_args(&responses, "dg", "Email/get") {
        Ok(v) => v,
        Err(reason) => return Ok(Err(SendOutcome::NotDispatched(reason))),
    };
    if let Some(existing) = drafts
        .list
        .iter()
        .find(|email| email_matches_message_id(email, message_id))
    {
        return Ok(Ok(SendEnsure::ExistingDraft(existing.id.clone())));
    }

    Ok(Ok(SendEnsure::NotFound))
}

fn email_matches_message_id(email: &EnsureEmail, expected: &MessageIdHeader) -> bool {
    email
        .message_id
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .any(|raw| expected.matches(raw))
}

fn email_is_draft(email: &EnsureEmail) -> bool {
    email
        .keywords
        .get(SystemKeyword::Draft.as_str())
        .copied()
        .unwrap_or(false)
}

async fn submit_existing_draft(
    client: &JmapClient,
    ctx: &SendContext,
    draft_id: &str,
) -> Result<Outcome, Unsent> {
    let calls = vec![json!(["EmailSubmission/set", {
        "accountId": client.account_id(),
        "create": {
            "sub0": {
                "identityId": ctx.identity.id,
                "emailId": draft_id,
            }
        },
        "onSuccessUpdateEmail": on_success_update_email(ctx),
    }, "sub"])];

    let responses = match client
        .call(&[CAP_CORE, CAP_MAIL, CAP_SUBMISSION], calls)
        .await
    {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Send(SendOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(_)) => return Ok(Outcome::Send(SendOutcome::Unknown)),
    };

    let outcome = interpret_submission_response(&responses, "sub");
    if matches!(
        outcome,
        SendOutcome::NotDispatched(_) | SendOutcome::Rejected(_)
    ) {
        cleanup_draft(client, draft_id).await;
    }
    Ok(Outcome::Send(outcome))
}

async fn create_and_submit(
    client: &JmapClient,
    ctx: &SendContext,
    message_id: &MessageIdHeader,
    content: &Content,
    sender_name: Option<&str>,
) -> Result<Outcome, Unsent> {
    let email_obj = build_send_email_json(ctx, message_id, content, sender_name);
    let calls = vec![
        json!(["Email/set", {
            "accountId": client.account_id(),
            "create": { "e0": email_obj },
        }, "em"]),
        json!(["EmailSubmission/set", {
            "accountId": client.account_id(),
            "create": {
                "sub0": {
                    "identityId": ctx.identity.id,
                    "emailId": "#e0",
                }
            },
            "onSuccessUpdateEmail": on_success_update_email(ctx),
        }, "sub"]),
    ];

    let responses = match client
        .call(&[CAP_CORE, CAP_MAIL, CAP_SUBMISSION], calls)
        .await
    {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Send(SendOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(_)) => return Ok(Outcome::Send(SendOutcome::Unknown)),
    };

    let created_id = match inspect_email_create(&responses, "em") {
        Ok(id) => id,
        Err(outcome) => return Ok(Outcome::Send(outcome)),
    };

    let outcome = interpret_submission_response(&responses, "sub");
    if matches!(
        outcome,
        SendOutcome::NotDispatched(_) | SendOutcome::Rejected(_)
    ) {
        cleanup_draft(client, &created_id).await;
    }
    Ok(Outcome::Send(outcome))
}

fn inspect_email_create(
    responses: &[MethodResponse],
    call_id: &str,
) -> Result<String, SendOutcome> {
    let Some(resp) = find_response(responses, call_id) else {
        return Err(SendOutcome::Unknown);
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Err(send_for_method_error(&err_type, reason));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Err(SendOutcome::Unknown);
    };
    if let Some(created) = parsed.created.get("e0") {
        return Ok(created.id.clone());
    }
    if let Some(err) = parsed.not_created.get("e0") {
        return Err(send_outcome_for_set_error(err));
    }
    Err(SendOutcome::Unknown)
}

fn interpret_submission_response(responses: &[MethodResponse], call_id: &str) -> SendOutcome {
    let Some(resp) = find_response(responses, call_id) else {
        return SendOutcome::Unknown;
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return send_for_method_error(&err_type, reason);
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return SendOutcome::Unknown;
    };
    if parsed.created.contains_key("sub0") {
        return SendOutcome::Accepted;
    }
    if let Some(err) = parsed.not_created.get("sub0") {
        return send_outcome_for_set_error(err);
    }
    SendOutcome::Unknown
}

fn on_success_update_email(ctx: &SendContext) -> Value {
    let mut patch = Map::new();
    patch.insert(patch_key("mailboxIds", &ctx.drafts_id), Value::Null);
    patch.insert(patch_key("mailboxIds", &ctx.sent_id), Value::Bool(true));
    patch.insert(
        patch_key("keywords", SystemKeyword::Draft.as_str()),
        Value::Null,
    );
    patch.insert(
        patch_key("keywords", SystemKeyword::Seen.as_str()),
        Value::Bool(true),
    );
    json!({ "#sub0": Value::Object(patch) })
}

fn build_send_email_json(
    ctx: &SendContext,
    message_id: &MessageIdHeader,
    content: &Content,
    sender_name: Option<&str>,
) -> Value {
    let from_name = sender_name
        .or(ctx.identity.name.as_deref())
        .filter(|s| !s.trim().is_empty());
    let html_body = render_markdown(&content.body);
    let mut obj = Map::new();
    obj.insert("mailboxIds".to_string(), json!({ &ctx.drafts_id: true }));
    obj.insert(
        "keywords".to_string(),
        json!({
            SystemKeyword::Draft.as_str(): true,
            SystemKeyword::Seen.as_str(): true,
        }),
    );
    obj.insert("messageId".to_string(), json!([message_id.normalized()]));
    obj.insert(
        "from".to_string(),
        json!([{ "name": from_name, "email": ctx.identity.email }]),
    );
    if !content.to.is_empty() {
        obj.insert(
            "to".to_string(),
            Value::Array(content.to.iter().map(|s| address_to_json(s)).collect()),
        );
    }
    if !content.cc.is_empty() {
        obj.insert(
            "cc".to_string(),
            Value::Array(content.cc.iter().map(|s| address_to_json(s)).collect()),
        );
    }
    if !content.bcc.is_empty() {
        obj.insert(
            "bcc".to_string(),
            Value::Array(content.bcc.iter().map(|s| address_to_json(s)).collect()),
        );
    }
    obj.insert(
        "subject".to_string(),
        Value::String(content.subject.clone()),
    );
    obj.insert(
        "textBody".to_string(),
        json!([{ "partId": "text_part", "type": "text/plain" }]),
    );
    obj.insert(
        "htmlBody".to_string(),
        json!([{ "partId": "html_part", "type": "text/html" }]),
    );
    obj.insert(
        "bodyValues".to_string(),
        json!({
            "text_part": { "value": content.body },
            "html_part": { "value": html_body },
        }),
    );
    if !content.attachments.is_empty() {
        let parts: Vec<Value> = content
            .attachments
            .iter()
            .map(|blob| {
                json!({
                    "blobId": blob.as_str(),
                    "type": "application/octet-stream",
                    "disposition": "attachment",
                })
            })
            .collect();
        obj.insert("attachments".to_string(), Value::Array(parts));
    }
    Value::Object(obj)
}

async fn cleanup_draft(client: &JmapClient, draft_id: &str) {
    let calls = vec![json!(["Email/set", {
        "accountId": client.account_id(),
        "destroy": [draft_id],
    }, "clean"])];
    let _ = client.call(&[CAP_CORE, CAP_MAIL], calls).await;
}

async fn execute_create_mailbox(
    client: &JmapClient,
    parent: Option<MailboxId>,
    name: String,
) -> Result<Outcome, Unsent> {
    // Ensure check on server (promise A8): return existing mailbox if present.
    let list_calls = vec![json!(["Mailbox/get", {
        "accountId": client.account_id(),
        "properties": MAILBOX_PROPERTIES,
    }, "mg"])];
    let responses = match client.call(&[CAP_CORE, CAP_MAIL], list_calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(msg)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::NotApplied(Reason(msg))));
        }
    };

    if let Ok(mb_list) = decode_args::<MailboxListResponse>(&responses, "mg", "Mailbox/get") {
        let wanted_parent = parent.as_ref().map(MailboxId::as_str);
        if let Some(existing) = mb_list
            .list
            .into_iter()
            .find(|mb| mb.name == name && mb.parent_id.as_deref() == wanted_parent)
        {
            if let Some(fact) = existing.into_fact() {
                return Ok(Outcome::Mailbox(MailboxOutcome::Applied(fact)));
            }
        }
    }

    let create_obj = json!({
        "name": name,
        "parentId": parent.as_ref().map(MailboxId::as_str),
    });
    let calls = vec![json!(["Mailbox/set", {
        "accountId": client.account_id(),
        "create": { "m0": create_obj },
    }, "ms"])];

    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(_)) => return Ok(Outcome::Mailbox(MailboxOutcome::Unknown)),
    };

    let Some(resp) = find_response(&responses, "ms") else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Ok(Outcome::Mailbox(mailbox_for_method_error(
            &err_type, reason,
        )));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if let Some(created) = parsed.created.get("m0") {
        let Ok(id) = MailboxId::new(created.id.clone()) else {
            return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
        };
        return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
            id,
            value: MailboxMeta {
                name,
                parent,
                role: None,
            },
            version: Version(0),
        })));
    }
    if let Some(err) = parsed.not_created.get("m0") {
        return Ok(Outcome::Mailbox(mailbox_outcome_for_set_error(err)));
    }
    Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
}

async fn execute_rename_mailbox(
    client: &JmapClient,
    id: MailboxId,
    name: String,
) -> Result<Outcome, Unsent> {
    let calls = vec![
        json!(["Mailbox/set", {
            "accountId": client.account_id(),
            "update": { id.as_str(): { "name": name } },
        }, "ms"]),
        json!(["Mailbox/get", {
            "accountId": client.account_id(),
            "ids": [id.as_str()],
            "properties": MAILBOX_PROPERTIES,
        }, "mg"]),
    ];

    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(_)) => return Ok(Outcome::Mailbox(MailboxOutcome::Unknown)),
    };

    let Some(resp) = find_response(&responses, "ms") else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Ok(Outcome::Mailbox(mailbox_for_method_error(
            &err_type, reason,
        )));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if parsed.updated.contains_key(id.as_str()) {
        let fetched = decode_args::<MailboxListResponse>(&responses, "mg", "Mailbox/get")
            .ok()
            .and_then(|mut list| list.list.pop())
            .and_then(RawMailbox::into_fact);
        let fact = fetched.unwrap_or(Fact::Present {
            id,
            value: MailboxMeta {
                name,
                parent: None,
                role: None,
            },
            version: Version(0),
        });
        return Ok(Outcome::Mailbox(MailboxOutcome::Applied(fact)));
    }
    if let Some(err) = parsed.not_updated.get(id.as_str()) {
        return Ok(Outcome::Mailbox(mailbox_outcome_for_set_error(err)));
    }
    Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
}

async fn execute_delete_mailbox(client: &JmapClient, id: MailboxId) -> Result<Outcome, Unsent> {
    // Ensure check on server (promise A8): already gone -> Applied(Gone).
    let check_calls = vec![json!(["Mailbox/get", {
        "accountId": client.account_id(),
        "ids": [id.as_str()],
        "properties": ["id"],
    }, "mg"])];
    let responses = match client.call(&[CAP_CORE, CAP_MAIL], check_calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(msg)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::NotApplied(Reason(msg))));
        }
    };

    if let Ok(mb_list) = decode_args::<MailboxListResponse>(&responses, "mg", "Mailbox/get") {
        if mb_list
            .not_found
            .iter()
            .any(|missing| missing == id.as_str())
            || mb_list.list.is_empty()
        {
            return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
                id,
                version: Version(0),
            })));
        }
    }

    let calls = vec![json!(["Mailbox/set", {
        "accountId": client.account_id(),
        "destroy": [id.as_str()],
        "onDestroyRemoveEmails": false,
    }, "ms"])];
    let responses = match client.call(&[CAP_CORE, CAP_MAIL], calls).await {
        Ok(responses) => responses,
        Err(CallError::PreSend) => return Err(Unsent),
        Err(CallError::Auth(code)) => {
            return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(format!(
                "authentication failed (HTTP {code})"
            )))));
        }
        Err(CallError::PostSend(_)) => return Ok(Outcome::Mailbox(MailboxOutcome::Unknown)),
    };

    let Some(resp) = find_response(&responses, "ms") else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if let Some((err_type, reason)) = method_error_info(resp) {
        return Ok(Outcome::Mailbox(mailbox_for_method_error(
            &err_type, reason,
        )));
    }
    let Ok(parsed) = serde_json::from_value::<EmailSetResponse>(resp.args.clone()) else {
        return Ok(Outcome::Mailbox(MailboxOutcome::Unknown));
    };
    if parsed.destroyed.iter().any(|d| d == id.as_str()) {
        return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
            id,
            version: Version(0),
        })));
    }
    if let Some(err) = parsed.not_destroyed.get(id.as_str()) {
        if err.error_type == "notFound" {
            return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
                id,
                version: Version(0),
            })));
        }
        return Ok(Outcome::Mailbox(mailbox_outcome_for_set_error(err)));
    }
    Ok(Outcome::Mailbox(MailboxOutcome::Unknown))
}

fn all_items(messages: Vec<ProviderId>, outcome: ItemOutcome) -> Outcome {
    Outcome::Items(
        messages
            .into_iter()
            .map(|id| (id, outcome.clone()))
            .collect(),
    )
}

fn item_for_method_error(err_type: &str, reason: Reason) -> ItemOutcome {
    match classify_jmap_error_type(err_type) {
        ErrorClass::Transient => ItemOutcome::NotApplied(reason),
        ErrorClass::Permanent => ItemOutcome::Rejected(reason),
        ErrorClass::Unknown => ItemOutcome::Unknown,
    }
}

fn send_for_method_error(err_type: &str, reason: Reason) -> SendOutcome {
    match classify_jmap_error_type(err_type) {
        ErrorClass::Transient => SendOutcome::NotDispatched(reason),
        ErrorClass::Permanent => SendOutcome::Rejected(reason),
        ErrorClass::Unknown => SendOutcome::Unknown,
    }
}

fn mailbox_for_method_error(err_type: &str, reason: Reason) -> MailboxOutcome {
    match classify_jmap_error_type(err_type) {
        ErrorClass::Transient => MailboxOutcome::NotApplied(reason),
        ErrorClass::Permanent => MailboxOutcome::Rejected(reason),
        ErrorClass::Unknown => MailboxOutcome::Unknown,
    }
}

fn mailbox_outcome_for_set_error(error: &SetError) -> MailboxOutcome {
    match classify_jmap_error_type(&error.error_type) {
        ErrorClass::Transient => MailboxOutcome::NotApplied(error.reason()),
        ErrorClass::Permanent => MailboxOutcome::Rejected(error.reason()),
        ErrorClass::Unknown => MailboxOutcome::Unknown,
    }
}

fn decode_args<T: serde::de::DeserializeOwned>(
    responses: &[MethodResponse],
    call_id: &str,
    expected_name: &str,
) -> Result<T, Reason> {
    let resp = find_response(responses, call_id)
        .ok_or_else(|| Reason(format!("missing {expected_name} response")))?;
    if let Some((_, reason)) = method_error_info(resp) {
        return Err(reason);
    }
    if resp.name != expected_name {
        return Err(Reason(format!(
            "expected {expected_name}, got {}",
            resp.name
        )));
    }
    serde_json::from_value(resp.args.clone())
        .map_err(|err| Reason(format!("malformed {expected_name}: {err}")))
}
