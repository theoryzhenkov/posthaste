//! The compose family: draft commands, send, and the sender-address
//! autocomplete corpus (`L2-authored-mail`).

use base64::Engine as _;
use posthaste_client_models::{
    CreateDraftIntent, DiscardDraftIntent, SendIntent, SenderAddressRow, SenderAddressesQuery,
    SenderAddressesResult, UpdateDraftIntent,
};
use posthaste_domain_model::{AccountId, Id, Recipient, SendMessageRequest, Timestamp};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_port::{AttachmentRef, Content, ContentHeaders};
use posthaste_send::{Event as SendEvent, SendState, When};
use posthaste_vocab::{LocalId, MessageRef, ProviderId};

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

const DEFAULT_UNDO_WINDOW_SECS: u32 = 5;

pub(crate) async fn create_draft(
    app: &AppState,
    intent: CreateDraftIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let local = match intent
        .draft
        .draft_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(key) => LocalId::new(key)?,
        None => LocalId::new(Id::generate().to_string())?,
    };
    let content = request_to_content(app, &intent.account_id, &intent.draft).await?;
    upsert_draft(app, &intent.account_id, local, content).await
}

pub(crate) async fn update_draft(
    app: &AppState,
    intent: UpdateDraftIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let local = LocalId::new(intent.draft_id.as_str())?;
    let content = request_to_content(app, &intent.account_id, &intent.draft).await?;
    upsert_draft(app, &intent.account_id, local, content).await
}

pub(crate) async fn discard_draft(
    app: &AppState,
    intent: DiscardDraftIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let mid = posthaste_domain_model::MessageId::new(intent.draft_id.as_str())?;
    let local = LocalId::new(mid.as_str())?;
    let existing = find_authored(app, &intent.account_id, &local).await?;
    if existing.is_some() {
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
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    // Use `command_id` as the send's LocalId so the Slice 8b frontend's Undo
    // Send toast can cancel by command_id (and cross-restart retries dedup on
    // the same LocalId). If an originating local draft exists under `draft_id`,
    // consume it in-place first so no duplicate draft row survives.
    let local = LocalId::new(command_id)?;

    let content = request_to_content(app, &intent.account_id, &intent.request).await?;
    let when = resolve_when(&intent.request);

    if let Some(draft_key) = intent
        .request
        .draft_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != command_id)
    {
        if let Ok(draft_local) = LocalId::new(draft_key) {
            if let Some(prior) = find_authored(app, &intent.account_id, &draft_local).await? {
                if prior.send == SendState::Composing {
                    let _ = app
                        .supervisor
                        .submit_user(
                            &intent.account_id,
                            UserEvent::Send {
                                local: draft_local,
                                event: SendEvent::Discard,
                            },
                        )
                        .await;
                }
            }
        }
    }

    let existing = find_authored(app, &intent.account_id, &local).await?;
    match existing {
        Some(authored) if authored.send == SendState::Composing => {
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
        Some(_) => {
            // Already held, sending, delivered, failed, or uncertain: treat
            // duplicate send command idempotently.
            return Ok(app.events.generation());
        }
        None => {
            app.supervisor
                .submit_user(
                    &intent.account_id,
                    UserEvent::Compose {
                        local: local.clone(),
                        content,
                    },
                )
                .await?;
        }
    }

    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Send {
                local,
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

    Ok(generation)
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

async fn upsert_draft(
    app: &AppState,
    account_id: &AccountId,
    local: LocalId,
    content: Content,
) -> Result<u64, ApiFailure> {
    let event = match find_authored(app, account_id, &local).await? {
        Some(authored) => UserEvent::Send {
            local,
            event: SendEvent::Edit {
                content,
                rev: authored.rev,
            },
        },
        None => UserEvent::Compose { local, content },
    };
    let (_, generation) = app.supervisor.submit_user(account_id, event).await?;
    Ok(generation)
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
