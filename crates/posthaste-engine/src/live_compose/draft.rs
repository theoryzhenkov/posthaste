use jmap_client::mailbox;
use posthaste_domain_model::{
    AccountId, GatewayError, MessageId, SendMessageRequest, SystemKeyword,
};

use crate::compose::{recipient_to_address, render_markdown};
use crate::live::{map_gateway_error, required_method_response, LiveJmapGateway};
use crate::live_compose::attachments::upload_send_attachments;
use crate::live_compose::identity::fetch_draft_sender;

/// Derive the JMAP `Email/set` create-id for a draft from the outbox operation
/// id, so every retry of the same save carries the *same* create identity. A
/// redelivered `DraftCreate`/`DraftUpdate` whose create+destroy committed but
/// whose response was lost then re-issues the create with this same id: an
/// idempotent server-side create-with-id no-ops the second create rather than
/// minting a twin draft (DS2 — the draft analogue of `send`'s deterministic
/// `EmailSubmission` create-id). Sanitized to the JMAP creation-id charset with
/// a leading letter so it stays a valid id on strict servers.
///
/// @spec docs/eph/RFC-L2-provider-reliability#32-send-exactly-once
fn draft_create_id(idempotency_key: &str) -> String {
    let sanitized: String = idempotency_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    format!("phdraft-{sanitized}-email")
}

/// Persist a draft to the Drafts mailbox via `Email/set` create, returning the
/// created provider Email id.
///
/// Mirrors [`send_message`](super::send::send_message)'s `Email/set` create but
/// (a) sets the `$draft` keyword, (b) omits the `EmailSubmission/set`, and
/// (c) when `replace` is set, destroys the prior draft in the same `Email/set`
/// call -- JMAP emails are immutable, so an update is create-new + destroy-old.
///
/// @spec docs/L1-outbox#operation-model
/// @spec docs/L1-jmap#methods-used
pub(crate) async fn save_draft(
    gateway: &LiveJmapGateway,
    request_data: &SendMessageRequest,
    replace: Option<&MessageId>,
    idempotent_redelivery: bool,
    idempotency_key: &str,
) -> Result<MessageId, GatewayError> {
    // A draft create carries no `identityId`, only the `from` address, so resolve
    // the sender tolerantly: a provider with an empty `Identity/get` must not
    // block saving a draft.
    let identity = fetch_draft_sender(gateway, request_data.from.as_ref()).await?;
    let drafts_mailbox_id = gateway
        .fetch_mailbox_id_by_role(mailbox::Role::Drafts)
        .await?;
    let html_body = render_markdown(&request_data.body);
    let uploaded_attachments = upload_send_attachments(gateway, &request_data.attachments).await?;

    // A deterministic create-id derived from the outbox op id makes a
    // lost-response retry idempotent server-side (DS2): re-issuing the create
    // under the same id no-ops rather than orphaning a twin draft.
    let email_create_id = draft_create_id(idempotency_key);

    let mut request = gateway.client().build();
    let email_set = request.set_email();
    {
        let email_obj = email_set.create_with_id(email_create_id.as_str());
        email_obj.mailbox_ids([drafts_mailbox_id.as_str()]);
        email_obj.keyword(SystemKeyword::Draft.as_str(), true);
        // Your own draft is not "unread" to you (IMAP/JMAP convention: drafts
        // carry \Seen). Without it the draft syncs back as unread.
        email_obj.keyword(SystemKeyword::Seen.as_str(), true);
        email_obj.from([(identity.name.as_str(), identity.email.as_str())]);
        // Stamp the stable draft identity so a resumed edit replaces this draft
        // in place across provider id rotation (read back on sync).
        if let Some(draft_id) = request_data
            .draft_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            email_obj.header(
                jmap_client::email::Header::as_text(posthaste_domain_model::DRAFT_ID_HEADER, false),
                jmap_client::email::HeaderValue::AsText(draft_id.to_string()),
            );
        }
        if !request_data.to.is_empty() {
            email_obj.to(request_data.to.iter().map(recipient_to_address));
        }
        if !request_data.cc.is_empty() {
            email_obj.cc(request_data.cc.iter().map(recipient_to_address));
        }
        if !request_data.bcc.is_empty() {
            email_obj.bcc(request_data.bcc.iter().map(recipient_to_address));
        }
        email_obj.subject(request_data.subject.as_str());
        email_obj.text_body(
            jmap_client::email::EmailBodyPart::new()
                .content_type("text/plain")
                .part_id("text_part"),
        );
        email_obj.body_value("text_part".to_string(), request_data.body.as_str());
        email_obj.html_body(
            jmap_client::email::EmailBodyPart::new()
                .content_type("text/html")
                .part_id("html_part"),
        );
        email_obj.body_value("html_part".to_string(), html_body.as_str());
        if let Some(in_reply_to) = &request_data.in_reply_to {
            email_obj.in_reply_to([in_reply_to.as_str()]);
        }
        if let Some(references) = &request_data.references {
            email_obj.references(references.split_whitespace());
        }
        for attachment in uploaded_attachments {
            email_obj.attachment(
                jmap_client::email::EmailBodyPart::new()
                    .blob_id(attachment.blob_id)
                    .name(attachment.filename)
                    .content_type(attachment.mime_type),
            );
        }
    }
    // The borrow of `email_set` from `create()` has ended; the old draft can now
    // be destroyed in the same `Email/set` call.
    if let Some(replace) = replace {
        email_set.destroy([replace.as_str()]);
    }

    let mut response = gateway.send_request(request).await?;
    let mut email_set_response =
        required_method_response(response.pop_method_response(), "Email/set create")?
            .unwrap_set_email()
            .map_err(map_gateway_error)?;
    let created = email_set_response
        .created(email_create_id.as_str())
        .map_err(map_gateway_error)?;
    let new_id = created
        .id()
        .ok_or_else(|| GatewayError::Rejected("draft create returned no id".to_string()))?
        .to_string();
    // DS3: the replace is a create-new + destroy-old in the SAME `Email/set`. The
    // create outcome was checked above but the destroy outcome was not — a
    // rejected/`notFound` replace-destroy would leave the OLD draft alongside the
    // new one (the twin) while the save still reported success. Inspect it, with
    // the same D133 discrimination `delete_draft` uses: a `notFound` is a benign
    // already-gone ONLY for an idempotent redelivery (the prior-draft destroy
    // already committed on an earlier delivery of this save); a first delivery's
    // failed destroy surfaces as a retryable failure so the save is retried
    // instead of silently leaving two drafts.
    if let Some(replace) = replace {
        match email_set_response.destroyed(replace.as_str()) {
            Ok(()) => {}
            Err(jmap_client::Error::Set(error))
                if idempotent_redelivery
                    && matches!(
                        error.error(),
                        jmap_client::core::set::SetErrorType::NotFound
                    ) => {}
            Err(error) => return Err(map_gateway_error(error)),
        }
    }
    Ok(MessageId::new(new_id)?)
}

/// Destroy a draft message from the Drafts mailbox via `Email/set` destroy.
///
/// Idempotent (D126): a `notFound` destroy means the draft is already gone —
/// counted as destroyed, so a redelivered send settlement (whose
/// consume-the-draft effect re-enqueues the delete) settles clean instead of
/// erroring.
///
/// @spec docs/L1-outbox#operation-model
/// @spec docs/L1-jmap#methods-used
/// @spec docs/eph/RFC-L2-drafts#3-decisions-proposed
pub(crate) async fn delete_draft(
    gateway: &LiveJmapGateway,
    _account_id: &AccountId,
    message_id: &MessageId,
    idempotent_redelivery: bool,
) -> Result<(), GatewayError> {
    let mut request = gateway.client().build();
    request.set_email().destroy([message_id.as_str()]);
    let mut response = gateway.send_request(request).await?;
    let mut email_set_response =
        required_method_response(response.pop_method_response(), "Email/set destroy")?
            .unwrap_set_email()
            .map_err(map_gateway_error)?;
    match email_set_response.destroyed(message_id.as_str()) {
        Ok(()) => Ok(()),
        // D133: a `notFound` is a benign already-gone ONLY for an idempotent
        // redelivery (the send-consume settlement effect re-enqueues the
        // delete). A user-initiated discard's `notFound` surfaces as a
        // retryable failure so the client reverts the optimistic fold + shows
        // the error, rather than silently "succeeding" (the M60 regression).
        Err(jmap_client::Error::Set(error))
            if idempotent_redelivery
                && matches!(
                    error.error(),
                    jmap_client::core::set::SetErrorType::NotFound
                ) =>
        {
            Ok(())
        }
        Err(error) => Err(map_gateway_error(error)),
    }
}
