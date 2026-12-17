use std::collections::BTreeSet;

use posthaste_algebra::{CompleteIdSet, Fact, MessageState, RemoveAbsent, Version};
use posthaste_port::{Checkpoint, Chunk, Listing, MailboxMeta, MessageMeta, Opaque, PullError};
use posthaste_vocab::{MailboxId, ProviderId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::session::{JmapClient, CAP_CORE, CAP_MAIL};
use crate::wire::{
    find_response, method_error_info, RawEmail, RawMailbox, EMAIL_PROPERTIES, MAILBOX_PROPERTIES,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum JmapCursor {
    Synced {
        mailbox_state: String,
        email_state: String,
    },
    Full {
        query_state: String,
        mailbox_state: String,
        mailbox_ids: Vec<String>,
        position: u64,
        email_ids: Vec<String>,
    },
}

#[derive(Deserialize)]
struct MailboxGetResponse {
    state: String,
    #[serde(default)]
    list: Vec<RawMailbox>,
    #[serde(rename = "notFound", default)]
    not_found: Vec<String>,
}

#[derive(Deserialize)]
struct EmailQueryResponse {
    #[serde(rename = "queryState")]
    query_state: String,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Deserialize)]
struct EmailGetResponse {
    state: String,
    #[serde(default)]
    list: Vec<RawEmail>,
    #[serde(rename = "notFound", default)]
    not_found: Vec<String>,
}

#[derive(Deserialize)]
struct ChangesResponse {
    #[serde(rename = "newState")]
    new_state: String,
    #[serde(rename = "hasMoreChanges", default)]
    has_more_changes: bool,
    #[serde(default)]
    created: Vec<String>,
    #[serde(default)]
    updated: Vec<String>,
    #[serde(default)]
    destroyed: Vec<String>,
}

/// Runs one stateless JMAP pull step from `from`.
pub(crate) async fn pull(
    client: &JmapClient,
    from: Option<Checkpoint>,
    page_size: usize,
) -> Result<Chunk, PullError> {
    let next_seq = from.as_ref().map_or(1, |c| c.seq.saturating_add(1));
    let Some(checkpoint) = from else {
        return pull_full_first(client, page_size, next_seq).await;
    };
    let cursor: JmapCursor =
        serde_json::from_str(&checkpoint.provider.0).map_err(|_| PullError::Reset)?;
    match cursor {
        JmapCursor::Synced {
            mailbox_state,
            email_state,
        } => pull_delta(client, &mailbox_state, &email_state, page_size, next_seq).await,
        JmapCursor::Full {
            query_state,
            mailbox_state,
            mailbox_ids,
            position,
            email_ids,
        } => {
            pull_full_next(
                client,
                FullState {
                    query_state,
                    mailbox_state,
                    mailbox_ids,
                    position,
                    email_ids,
                },
                page_size,
                next_seq,
            )
            .await
        }
    }
}

struct FullState {
    query_state: String,
    mailbox_state: String,
    mailbox_ids: Vec<String>,
    position: u64,
    email_ids: Vec<String>,
}

async fn pull_full_first(
    client: &JmapClient,
    page_size: usize,
    next_seq: u64,
) -> Result<Chunk, PullError> {
    let account = client.account_id();
    let calls = vec![
        json!(["Mailbox/get", {
            "accountId": account,
            "properties": MAILBOX_PROPERTIES,
        }, "mb"]),
        email_query_call(account, 0, page_size),
        email_get_backref_call(account),
    ];
    let responses = client
        .call(&[CAP_CORE, CAP_MAIL], calls)
        .await
        .map_err(|_| PullError::Unreachable)?;

    let mb_get: MailboxGetResponse = decode_method(&responses, "mb", "Mailbox/get")?;
    let query: EmailQueryResponse = decode_method(&responses, "eq", "Email/query")?;
    let email_get: EmailGetResponse = decode_method(&responses, "eg", "Email/get")?;

    let mut mailboxes = Vec::with_capacity(mb_get.list.len());
    let mut mailbox_ids = Vec::with_capacity(mb_get.list.len());
    for raw in mb_get.list {
        mailbox_ids.push(raw.id.clone());
        if let Some(fact) = raw.into_fact() {
            mailboxes.push(fact);
        }
    }

    let state = FullState {
        query_state: query.query_state,
        mailbox_state: mb_get.state,
        mailbox_ids,
        position: 0,
        email_ids: Vec::new(),
    };
    finish_full_page(
        state,
        mailboxes,
        query.ids,
        query.total,
        email_get,
        page_size,
        next_seq,
    )
}

async fn pull_full_next(
    client: &JmapClient,
    state: FullState,
    page_size: usize,
    next_seq: u64,
) -> Result<Chunk, PullError> {
    let account = client.account_id();
    let calls = vec![
        email_query_call(account, state.position, page_size),
        email_get_backref_call(account),
    ];
    let responses = client
        .call(&[CAP_CORE, CAP_MAIL], calls)
        .await
        .map_err(|_| PullError::Unreachable)?;

    let query: EmailQueryResponse = decode_method(&responses, "eq", "Email/query")?;
    if query.query_state != state.query_state {
        // The server's query changed mid-listing; reset so we never emit an
        // incomplete RemoveAbsent (promise A5).
        return Err(PullError::Reset);
    }
    let email_get: EmailGetResponse = decode_method(&responses, "eg", "Email/get")?;
    finish_full_page(
        state,
        Vec::new(),
        query.ids,
        query.total,
        email_get,
        page_size,
        next_seq,
    )
}

fn finish_full_page(
    mut state: FullState,
    mailboxes: Vec<Fact<MailboxId, MailboxMeta>>,
    page_ids: Vec<String>,
    total: Option<u64>,
    email_get: EmailGetResponse,
    page_size: usize,
    next_seq: u64,
) -> Result<Chunk, PullError> {
    let page_len = page_ids.len();
    state.email_ids.extend(page_ids);
    state.position = state.position.saturating_add(page_len as u64);

    let (messages, metas) = split_emails(email_get.list);
    let done = page_len < page_size || total.is_some_and(|t| state.position >= t);

    let (listing, cursor, more) = if done {
        let keep_messages = state
            .email_ids
            .into_iter()
            .filter_map(|id| ProviderId::new(id).ok())
            .collect::<BTreeSet<_>>();
        let keep_mailboxes = state
            .mailbox_ids
            .into_iter()
            .filter_map(|id| MailboxId::new(id).ok())
            .collect::<BTreeSet<_>>();
        let listing = Listing {
            messages: RemoveAbsent {
                keep: CompleteIdSet::new(keep_messages),
                as_of: Version(0),
            },
            mailboxes: RemoveAbsent {
                keep: CompleteIdSet::new(keep_mailboxes),
                as_of: Version(0),
            },
        };
        let cursor = JmapCursor::Synced {
            mailbox_state: state.mailbox_state,
            email_state: email_get.state,
        };
        (Some(listing), cursor, false)
    } else {
        let cursor = JmapCursor::Full {
            query_state: state.query_state,
            mailbox_state: state.mailbox_state,
            mailbox_ids: state.mailbox_ids,
            position: state.position,
            email_ids: state.email_ids,
        };
        (None, cursor, true)
    };

    Ok(Chunk {
        messages,
        mailboxes,
        metas,
        listing,
        checkpoint: encode_checkpoint(&cursor, next_seq)?,
        more,
    })
}

async fn pull_delta(
    client: &JmapClient,
    mailbox_state: &str,
    email_state: &str,
    page_size: usize,
    next_seq: u64,
) -> Result<Chunk, PullError> {
    let account = client.account_id();
    let calls = vec![
        json!(["Mailbox/changes", {
            "accountId": account,
            "sinceState": mailbox_state,
            "maxChanges": page_size,
        }, "mc"]),
        json!(["Email/changes", {
            "accountId": account,
            "sinceState": email_state,
            "maxChanges": page_size,
        }, "ec"]),
    ];
    let responses = client
        .call(&[CAP_CORE, CAP_MAIL], calls)
        .await
        .map_err(|_| PullError::Unreachable)?;

    let mb_changes: ChangesResponse = decode_changes(&responses, "mc", "Mailbox/changes")?;
    let email_changes: ChangesResponse = decode_changes(&responses, "ec", "Email/changes")?;

    let mb_fetch = dedup_ids(&mb_changes.created, &mb_changes.updated);
    let email_fetch = dedup_ids(&email_changes.created, &email_changes.updated);

    let ChangedObjects {
        mut mailboxes,
        mut messages,
        metas,
    } = fetch_changed_objects(client, &mb_fetch, &email_fetch, page_size).await?;

    for id in mb_changes.destroyed {
        if let Ok(mb_id) = MailboxId::new(id) {
            mailboxes.push(Fact::Gone {
                id: mb_id,
                version: Version(0),
            });
        }
    }
    for id in email_changes.destroyed {
        if let Ok(msg_id) = ProviderId::new(id) {
            messages.push(Fact::Gone {
                id: msg_id,
                version: Version(0),
            });
        }
    }

    let cursor = JmapCursor::Synced {
        mailbox_state: mb_changes.new_state,
        email_state: email_changes.new_state,
    };
    let more = mb_changes.has_more_changes || email_changes.has_more_changes;
    Ok(Chunk {
        messages,
        mailboxes,
        metas,
        listing: None,
        checkpoint: encode_checkpoint(&cursor, next_seq)?,
        more,
    })
}

struct ChangedObjects {
    mailboxes: Vec<Fact<MailboxId, MailboxMeta>>,
    messages: Vec<Fact<ProviderId, MessageState>>,
    metas: Vec<(ProviderId, MessageMeta)>,
}

type EmailBatch = (
    Vec<Fact<ProviderId, MessageState>>,
    Vec<(ProviderId, MessageMeta)>,
);

async fn fetch_changed_objects(
    client: &JmapClient,
    mb_ids: &[String],
    email_ids: &[String],
    page_size: usize,
) -> Result<ChangedObjects, PullError> {
    let mut mailboxes = Vec::new();
    let mut messages = Vec::new();
    let mut metas = Vec::new();
    let account = client.account_id();

    if !mb_ids.is_empty() {
        let calls = vec![json!(["Mailbox/get", {
            "accountId": account,
            "ids": mb_ids,
            "properties": MAILBOX_PROPERTIES,
        }, "mg"])];
        let responses = client
            .call(&[CAP_CORE, CAP_MAIL], calls)
            .await
            .map_err(|_| PullError::Unreachable)?;
        let mb_get: MailboxGetResponse = decode_method(&responses, "mg", "Mailbox/get")?;
        for raw in mb_get.list {
            if let Some(fact) = raw.into_fact() {
                mailboxes.push(fact);
            }
        }
        for missing in mb_get.not_found {
            if let Ok(id) = MailboxId::new(missing) {
                mailboxes.push(Fact::Gone {
                    id,
                    version: Version(0),
                });
            }
        }
    }

    for slice in email_ids.chunks(page_size.max(1)) {
        let calls = vec![json!(["Email/get", {
            "accountId": account,
            "ids": slice,
            "properties": EMAIL_PROPERTIES,
        }, "eg"])];
        let responses = client
            .call(&[CAP_CORE, CAP_MAIL], calls)
            .await
            .map_err(|_| PullError::Unreachable)?;
        let email_get: EmailGetResponse = decode_method(&responses, "eg", "Email/get")?;
        let (batch_facts, batch_metas) = split_emails(email_get.list);
        messages.extend(batch_facts);
        metas.extend(batch_metas);
        for missing in email_get.not_found {
            if let Ok(id) = ProviderId::new(missing) {
                messages.push(Fact::Gone {
                    id,
                    version: Version(0),
                });
            }
        }
    }

    Ok(ChangedObjects {
        mailboxes,
        messages,
        metas,
    })
}

fn email_query_call(account: &str, position: u64, limit: usize) -> serde_json::Value {
    json!(["Email/query", {
        "accountId": account,
        "position": position,
        "limit": limit,
        "calculateTotal": true,
        "sort": [{ "property": "receivedAt", "isAscending": false }],
    }, "eq"])
}

fn email_get_backref_call(account: &str) -> serde_json::Value {
    json!(["Email/get", {
        "accountId": account,
        "#ids": {
            "resultOf": "eq",
            "name": "Email/query",
            "path": "/ids",
        },
        "properties": EMAIL_PROPERTIES,
    }, "eg"])
}

fn split_emails(list: Vec<RawEmail>) -> EmailBatch {
    let mut facts = Vec::with_capacity(list.len());
    let mut metas = Vec::with_capacity(list.len());
    for raw in list {
        if let Some((fact, meta)) = raw.into_fact_and_meta() {
            facts.push(fact);
            metas.push(meta);
        }
    }
    (facts, metas)
}

fn dedup_ids(first: &[String], second: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for id in first.iter().chain(second.iter()) {
        if seen.insert(id.as_str()) {
            out.push(id.clone());
        }
    }
    out
}

fn decode_changes(
    responses: &[crate::session::MethodResponse],
    call_id: &str,
    expected_name: &str,
) -> Result<ChangesResponse, PullError> {
    let resp = find_response(responses, call_id).ok_or(PullError::Unreachable)?;
    if let Some((err_type, _)) = method_error_info(resp) {
        if err_type == "cannotCalculateChanges" {
            return Err(PullError::Reset);
        }
        return Err(PullError::Unreachable);
    }
    if resp.name != expected_name {
        return Err(PullError::Unreachable);
    }
    serde_json::from_value(resp.args.clone()).map_err(|_| PullError::Unreachable)
}

fn decode_method<T: serde::de::DeserializeOwned>(
    responses: &[crate::session::MethodResponse],
    call_id: &str,
    expected_name: &str,
) -> Result<T, PullError> {
    let resp = find_response(responses, call_id).ok_or(PullError::Unreachable)?;
    if resp.name != expected_name {
        return Err(PullError::Unreachable);
    }
    serde_json::from_value(resp.args.clone()).map_err(|_| PullError::Unreachable)
}

fn encode_checkpoint(cursor: &JmapCursor, seq: u64) -> Result<Checkpoint, PullError> {
    let provider = serde_json::to_string(cursor).map_err(|_| PullError::Unreachable)?;
    Ok(Checkpoint {
        provider: Opaque(provider),
        seq,
    })
}
