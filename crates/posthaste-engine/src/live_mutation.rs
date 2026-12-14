mod outcome;
mod requests;

use jmap_client::mailbox;
use posthaste_domain_model::{
    GatewayError, MailboxId, MailboxRole, MessageId, MessageReadback, MutationOutcome,
    SetKeywordsCommand,
};

use crate::live::{map_gateway_error, required_method_response, LiveJmapGateway};
use crate::live_mutation::outcome::{
    created_mailbox_id, destroyed_mailbox, mailbox_mutation_outcome, message_mutation_outcome,
    set_keywords_mutation_outcome,
};
use crate::live_mutation::requests::{
    create_mailbox_request_body, destroy_mailbox_request_body, rename_mailbox_request_body,
    send_json_request, set_keywords_request_body, set_mailbox_role_request_body,
    CREATE_MAILBOX_CREATE_ID,
};

/// Add or remove keywords (flags) on a message via `Email/set`.
///
/// Uses `ifInState` for optimistic concurrency when `expected_state` is provided.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/L1-sync#conflict-model
pub(crate) async fn set_keywords(
    gateway: &LiveJmapGateway,
    message_id: &MessageId,
    expected_state: Option<&str>,
    command: &SetKeywordsCommand,
) -> Result<MutationOutcome, GatewayError> {
    let request = set_keywords_request_body(
        gateway.server_account_id(),
        expected_state,
        message_id,
        command,
    );
    let mut response = send_json_request(gateway, request).await?;
    let response = required_method_response(response.pop_method_response(), "Email/set")?
        .unwrap_set_email()
        .map_err(map_gateway_error)?;
    match set_keywords_mutation_outcome(response, message_id) {
        Ok(mut outcome) => {
            // The `get` half of set+get: read the message back so settlement has
            // the provider's authoritative record.
            outcome.message = crate::live_message::fetch_message_record(gateway, message_id)
                .await
                .ok()
                .map(MessageReadback::Present);
            Ok(outcome)
        }
        // Provider rejected the set: still `get` the (unchanged) state so the
        // settle write reverts, and surface it as a typed rejection.
        Err(GatewayError::Rejected(reason)) => {
            Err(message_rejected(gateway, message_id, reason).await)
        }
        Err(other) => Err(other),
    }
}

/// Build a `MutationRejected` carrying the message's current state as the
/// readback (the `get` of set+get on a rejected set). If the read-back itself
/// fails (transport), surface that error so the op retries rather than reverting.
async fn message_rejected(
    gateway: &LiveJmapGateway,
    message_id: &MessageId,
    reason: String,
) -> GatewayError {
    match crate::live_message::fetch_message_record(gateway, message_id).await {
        Ok(record) => GatewayError::MutationRejected {
            readback: Box::new(MessageReadback::Present(record)),
            reason,
        },
        Err(error) => error,
    }
}

/// Update a mailbox role via `Mailbox/set`.
///
/// Uses raw JSON requests so clearing a role can send an explicit JSON `null`.
/// When another mailbox already owns the requested role, clears that mailbox
/// first and then assigns the role using the returned mailbox state. This
/// ordering matches servers that validate role uniqueness during each update.
///
/// Refuses (before any write) when a mailbox it would touch carries a server
/// role outside [`MailboxRole`] (`important`, `all`, ...): the user cannot see
/// that role, so assigning or clearing here would silently destroy it. Also
/// refuses the Posthaste-local `snooze` role, which no server accepts.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/L1-sync#conflict-model
pub(crate) async fn set_mailbox_role(
    gateway: &LiveJmapGateway,
    mailbox_id: &MailboxId,
    expected_state: Option<&str>,
    role: Option<MailboxRole>,
    clear_role_from: Option<&MailboxId>,
) -> Result<MutationOutcome, GatewayError> {
    if let Some(role) = role.filter(|role| !role.is_provider_role()) {
        return Err(GatewayError::Rejected(format!(
            "the '{}' role is local to Posthaste and cannot be set on a JMAP server",
            role.as_str()
        )));
    }
    let clear_role_from = clear_role_from.filter(|id| *id != mailbox_id);
    ensure_server_role_is_writable(gateway, mailbox_id).await?;
    if let Some(clear_role_from) = clear_role_from {
        ensure_server_role_is_writable(gateway, clear_role_from).await?;
    }
    let mut assignment_expected_state = expected_state.map(str::to_string);
    if let Some(clear_role_from) = clear_role_from {
        let request = set_mailbox_role_request_body(
            gateway.server_account_id(),
            assignment_expected_state.as_deref(),
            clear_role_from,
            None,
        );
        let mut response = send_json_request(gateway, request).await?;
        let response = required_method_response(response.pop_method_response(), "Mailbox/set")?
            .unwrap_set_mailbox()
            .map_err(map_gateway_error)?;
        let outcome = mailbox_mutation_outcome(response, clear_role_from)?;
        assignment_expected_state = outcome.cursor.map(|cursor| cursor.state);
    }

    let request = set_mailbox_role_request_body(
        gateway.server_account_id(),
        assignment_expected_state.as_deref(),
        mailbox_id,
        role,
    );
    let mut response = send_json_request(gateway, request).await?;
    let response = required_method_response(response.pop_method_response(), "Mailbox/set")?
        .unwrap_set_mailbox()
        .map_err(map_gateway_error)?;
    mailbox_mutation_outcome(response, mailbox_id)
}

/// Reads the mailbox's current server role and refuses when it is one Posthaste
/// cannot represent. Posthaste reads such roles as "no role", so a write here
/// would overwrite or null a role the user never saw.
async fn ensure_server_role_is_writable(
    gateway: &LiveJmapGateway,
    mailbox_id: &MailboxId,
) -> Result<(), GatewayError> {
    let mut request = gateway.client().build();
    request
        .get_mailbox()
        .ids([mailbox_id.as_str()])
        .properties([mailbox::Property::Id, mailbox::Property::Role]);
    let mut response = gateway.send_request(request).await?;
    let mut mailboxes = required_method_response(response.pop_method_response(), "Mailbox/get")?
        .unwrap_get_mailbox()
        .map_err(map_gateway_error)?
        .take_list();
    let mailbox = mailboxes.pop().ok_or_else(|| {
        GatewayError::Rejected(format!("mailbox {mailbox_id} was not found on the server"))
    })?;
    match unrepresentable_server_role(&mailbox.role()) {
        Some(role) => Err(GatewayError::Rejected(format!(
            "mailbox {mailbox_id} has the server role '{role}', which Posthaste does not manage; \
             changing its role here would overwrite it"
        ))),
        None => Ok(()),
    }
}

/// The server role's name when it lies outside [`MailboxRole`]'s provider
/// vocabulary; `None` for no role or one Posthaste models.
fn unrepresentable_server_role(role: &mailbox::Role) -> Option<String> {
    match role {
        mailbox::Role::None
        | mailbox::Role::Inbox
        | mailbox::Role::Drafts
        | mailbox::Role::Sent
        | mailbox::Role::Trash
        | mailbox::Role::Junk
        | mailbox::Role::Archive => None,
        mailbox::Role::Important => Some("important".to_string()),
        mailbox::Role::Other(name) => Some(name.clone()),
    }
}

/// Create a new top-level mailbox via a hand-rolled `Mailbox/set` create.
///
/// Flat create — `name` only, no `parentId`. Returns the server-assigned id of
/// the new mailbox (parsed from the response's `created` map).
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/eph/RFC-L2-mailbox-management
pub(crate) async fn create_mailbox(
    gateway: &LiveJmapGateway,
    name: &str,
) -> Result<MailboxId, GatewayError> {
    let request = create_mailbox_request_body(gateway.server_account_id(), name);
    let mut response = send_json_request(gateway, request).await?;
    let response = required_method_response(response.pop_method_response(), "Mailbox/set")?
        .unwrap_set_mailbox()
        .map_err(map_gateway_error)?;
    created_mailbox_id(response, CREATE_MAILBOX_CREATE_ID)
}

/// Rename a mailbox via a hand-rolled `Mailbox/set` update.
///
/// A name-only patch: the mailbox's id, role, and contents are untouched.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/L1-sync#conflict-model
pub(crate) async fn rename_mailbox(
    gateway: &LiveJmapGateway,
    mailbox_id: &MailboxId,
    expected_state: Option<&str>,
    name: &str,
) -> Result<MutationOutcome, GatewayError> {
    let request = rename_mailbox_request_body(
        gateway.server_account_id(),
        expected_state,
        mailbox_id,
        name,
    );
    let mut response = send_json_request(gateway, request).await?;
    let response = required_method_response(response.pop_method_response(), "Mailbox/set")?
        .unwrap_set_mailbox()
        .map_err(map_gateway_error)?;
    mailbox_mutation_outcome(response, mailbox_id)
}

/// Destroy a mailbox via a hand-rolled `Mailbox/set` destroy.
///
/// `remove_emails` is JMAP's `onDestroyRemoveEmails`. When `false`, a non-empty
/// mailbox is rejected server-side (`mailboxHasEmail`) and surfaces as
/// [`GatewayError::MailboxNotEmpty`]; the service gate already enforces the same
/// invariant locally, so this is a provider-side backstop.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/eph/RFC-L2-mailbox-management
pub(crate) async fn destroy_mailbox(
    gateway: &LiveJmapGateway,
    mailbox_id: &MailboxId,
    remove_emails: bool,
) -> Result<(), GatewayError> {
    let request =
        destroy_mailbox_request_body(gateway.server_account_id(), mailbox_id, remove_emails);
    let mut response = send_json_request(gateway, request).await?;
    let response = required_method_response(response.pop_method_response(), "Mailbox/set")?
        .unwrap_set_mailbox()
        .map_err(map_gateway_error)?;
    destroyed_mailbox(response, mailbox_id)
}

/// Replace a message's mailbox membership via `Email/set`.
///
/// Used for move and archive operations. Supports optimistic concurrency.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/L1-sync#conflict-model
pub(crate) async fn replace_mailboxes(
    gateway: &LiveJmapGateway,
    message_id: &MessageId,
    expected_state: Option<&str>,
    mailbox_ids: &[MailboxId],
) -> Result<MutationOutcome, GatewayError> {
    let mut request = gateway.client().build();
    let set = request.set_email();
    if let Some(expected_state) = expected_state {
        set.if_in_state(expected_state);
    }
    set.update(message_id.as_str())
        .mailbox_ids(mailbox_ids.iter().map(MailboxId::as_str));
    let mut response = gateway.send_request(request).await?;
    let mut set_response = required_method_response(response.pop_method_response(), "Email/set")?
        .unwrap_set_email()
        .map_err(map_gateway_error)?;
    if let Err(error) = set_response.updated(message_id.as_str()) {
        return Err(
            message_rejected(gateway, message_id, map_gateway_error(error).to_string()).await,
        );
    }
    let mut outcome = message_mutation_outcome(set_response.new_state().to_string())?;
    outcome.message = crate::live_message::fetch_message_record(gateway, message_id)
        .await
        .ok()
        .map(MessageReadback::Present);
    Ok(outcome)
}

/// Permanently destroy a message via `Email/set`.
///
/// @spec docs/L1-jmap#methods-used
/// @spec docs/L1-sync#conflict-model
pub(crate) async fn destroy_message(
    gateway: &LiveJmapGateway,
    message_id: &MessageId,
    expected_state: Option<&str>,
) -> Result<MutationOutcome, GatewayError> {
    let mut request = gateway.client().build();
    let set = request.set_email();
    if let Some(expected_state) = expected_state {
        set.if_in_state(expected_state);
    }
    set.destroy([message_id.as_str()]);
    let mut response = gateway.send_request(request).await?;
    let mut set_response = required_method_response(response.pop_method_response(), "Email/set")?
        .unwrap_set_email()
        .map_err(map_gateway_error)?;
    let new_state = set_response.new_state().to_string();
    if let Err(error) = set_response.destroyed(message_id.as_str()) {
        return Err(
            message_rejected(gateway, message_id, map_gateway_error(error).to_string()).await,
        );
    }
    let mut outcome = message_mutation_outcome(new_state)?;
    outcome.message = Some(MessageReadback::Removed);
    Ok(outcome)
}

#[cfg(test)]
mod tests;
