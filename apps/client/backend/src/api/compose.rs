//! The compose family: authored-message lifecycle (`compose`, `editAuthored`,
//! `discardAuthored`, `send`) with backend-minted `LocalId`s (`L2-authored-mail`),
//! plus the sender-address autocomplete corpus.

use base64::Engine as _;
use posthaste_client_models::{
    CommandAccepted, ComposeIntent, DiscardAuthoredIntent, EditAuthoredIntent, SendIntent,
    SenderAddressRow, SenderAddressesQuery, SenderAddressesResult,
};
use posthaste_domain_model::{AccountId, Id, MessageId, Recipient, SendMessageRequest, Timestamp};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_port::{AttachmentRef, Content, ContentHeaders};
use posthaste_send::{Event as SendEvent, SendState, When};
use posthaste_vocab::{LocalId, MessageRef, ProviderId};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

const DEFAULT_UNDO_WINDOW_SECS: u32 = 5;

pub(crate) async fn compose(
    app: &AppState,
    intent: ComposeIntent,
) -> Result<CommandAccepted, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let local = LocalId::new(Id::generate().to_string())?;
    let content = request_to_content(app, &intent.account_id, &intent.content).await?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Compose {
                local: local.clone(),
                content,
            },
        )
        .await?;
    Ok(CommandAccepted {
        generation,
        local_id: Some(local.as_str().to_string()),
    })
}

pub(crate) async fn edit_authored(
    app: &AppState,
    intent: EditAuthoredIntent,
) -> Result<CommandAccepted, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let mid = MessageId::new(intent.local_id.as_str())?;
    let local = LocalId::new(mid.as_str())?;
    let authored = find_authored(app, &intent.account_id, &local)
        .await?
        .ok_or_else(|| ApiFailure::unknown_id(format!("authored {}", local.as_str())))?;
    let content = request_to_content(app, &intent.account_id, &intent.content).await?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Send {
                local: local.clone(),
                event: SendEvent::Edit {
                    content,
                    rev: authored.rev,
                },
            },
        )
        .await?;
    Ok(CommandAccepted {
        generation,
        local_id: Some(local.as_str().to_string()),
    })
}

pub(crate) async fn discard_authored(
    app: &AppState,
    intent: DiscardAuthoredIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let mid = MessageId::new(intent.local_id.as_str())?;
    let local = LocalId::new(mid.as_str())?;
    if find_authored(app, &intent.account_id, &local)
        .await?
        .is_some()
    {
        let (_, generation) = app
            .supervisor
            .submit_user(
                &intent.account_id,
                UserEvent::Send {
                    local,
                    event: SendEvent::Discard,
                },
            )
            .await?;
        return Ok(generation);
    }
    // Fallback for remote server-synced drafts outside the authored plane.
    let pid = ProviderId::new(mid.as_str())?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Change(UserChange::Destroy {
                targets: vec![MessageRef::Remote(pid)],
            }),
        )
        .await?;
    Ok(generation)
}

pub(crate) async fn send(
    app: &AppState,
    command_id: &str,
    intent: SendIntent,
) -> Result<CommandAccepted, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let content = request_to_content(app, &intent.account_id, &intent.request).await?;
    let when = resolve_when(&intent.request);

    let local = match intent
        .local_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing_id) => {
            let local = LocalId::new(existing_id)?;
            let authored = find_authored(app, &intent.account_id, &local)
                .await?
                .ok_or_else(|| ApiFailure::unknown_id(format!("authored {}", local.as_str())))?;
            if authored.send == SendState::Composing {
                app.supervisor
                    .submit_user(
                        &intent.account_id,
                        UserEvent::Send {
                            local: local.clone(),
                            event: SendEvent::Edit {
                                content,
                                rev: authored.rev,
                            },
                        },
                    )
                    .await?;
            }
            local
        }
        None => {
            let local = LocalId::new(command_id)?;
            app.supervisor
                .submit_user(
                    &intent.account_id,
                    UserEvent::Compose {
                        local: local.clone(),
                        content,
                    },
                )
                .await?;
            local
        }
    };

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Send {
                local: local.clone(),
                event: SendEvent::Send { when },
            },
        )
        .await?;

    // Record recipients into the autocomplete corpus.
    let mut contacts: Vec<Recipient> = Vec::new();
    if let Some(from) = &intent.request.from {
        contacts.push(from.clone());
    }
    contacts.extend(intent.request.to.iter().cloned());
    contacts.extend(intent.request.cc.iter().cloned());
    contacts.extend(intent.request.bcc.iter().cloned());
    if !contacts.is_empty() {
        let store = app.app_store.clone();
        let aid = intent.account_id.clone();
        let now = posthaste_domain_model::timestamp_now();
        let _ = offload_read(move || {
            store.record_addresses(&aid, &contacts, now)?;
            Ok(())
        })
        .await;
    }

    Ok(CommandAccepted {
        generation,
        local_id: Some(local.as_str().to_string()),
    })
}

pub(crate) fn evaluate_sender_addresses(
    app: &AppState,
    query: SenderAddressesQuery,
) -> Result<SenderAddressesResult, ApiFailure> {
    let accounts = scoped_accounts(app, query.account_id.as_ref())?;
    let rows = app
        .app_store
        .list_addresses_for_accounts(&accounts, 500)?
        .into_iter()
        .map(|(account_id, entry)| SenderAddressRow {
            account_id,
            name: entry.name,
            email: entry.email,
            last_used_at: entry.last_used_at,
        })
        .collect();
    Ok(SenderAddressesResult { rows })
}

async fn find_authored(
    app: &AppState,
    account_id: &AccountId,
    local: &LocalId,
) -> Result<Option<posthaste_send::Authored>, ApiFailure> {
    let kstore = app.kernel_store.clone();
    let aid = account_id.clone();
    let local_c = local.clone();
    offload_read(move || {
        Ok(kstore
            .authored_messages(&aid)?
            .into_iter()
            .find(|row| row.local == local_c))
    })
    .await
}

async fn request_to_content(
    app: &AppState,
    account_id: &AccountId,
    request: &SendMessageRequest,
) -> Result<Content, ApiFailure> {
    let mut attachments = Vec::with_capacity(request.attachments.len());
    if !request.attachments.is_empty() {
        let reader = app.supervisor.reader(account_id).await.map_err(|_| {
            ApiFailure::unavailable(format!(
                "account {} is not connected; attachments cannot be uploaded right now",
                account_id.as_str()
            ))
        })?;
        for att in &request.attachments {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(att.content_base64.trim())
                .map_err(|err| {
                    ApiFailure::malformed(format!("invalid attachment base64: {err}"))
                })?;
            let blob_id = reader.upload_blob(&att.mime_type, bytes).await?;
            attachments.push(AttachmentRef {
                blob_id,
                name: Some(att.filename.clone()),
                mime_type: Some(att.mime_type.clone()),
            });
        }
    }
    Ok(Content {
        to: request.to.iter().map(format_recipient).collect(),
        cc: request.cc.iter().map(format_recipient).collect(),
        bcc: request.bcc.iter().map(format_recipient).collect(),
        subject: request.subject.clone(),
        body: request.body.clone(),
        attachments,
        headers: Box::new(ContentHeaders {
            from: request.from.as_ref().map(format_recipient),
            in_reply_to: request.in_reply_to.clone(),
            references: request.references.clone(),
        }),
    })
}

fn format_recipient(r: &Recipient) -> String {
    match r.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => format!("{name} <{}>", r.email),
        None => r.email.clone(),
    }
}

fn resolve_when(request: &SendMessageRequest) -> When {
    if let Some(secs) = request.undo_window_seconds {
        return match secs {
            0 => When::Now,
            DEFAULT_UNDO_WINDOW_SECS => When::UndoWindow,
            other => {
                let target =
                    posthaste_domain_model::timestamp_now().unix_timestamp() + i64::from(other);
                Timestamp::from_unix_timestamp(target)
                    .map(When::At)
                    .unwrap_or(When::UndoWindow)
            }
        };
    }
    if let Some(at) = request.send_at {
        return When::At(at);
    }
    When::Now
}
