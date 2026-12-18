use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use posthaste_algebra::{Delta, Entry, Fact, MessageState, Version};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig, JmapError, JmapPushEvent, JmapSession};
use posthaste_kernel::{ingest, IngestInput};
use posthaste_port::{
    AttachmentRef, Checkpoint, Command, Content, ItemOutcome, MailboxOutcome, Opaque, Outcome,
    Port, PullError, SendOutcome, Tier, Unsent,
};
use posthaste_vocab::{
    BlobId, Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockEmail {
    id: String,
    blob_id: String,
    thread_id: String,
    mailboxes: BTreeSet<String>,
    keywords: BTreeSet<String>,
    subject: String,
    message_id: Option<String>,
    draft_header: Option<String>,
    /// Extra `Email/get` properties merged into this email's JSON.
    extra: Value,
}

#[derive(Clone)]
struct MockMailbox {
    id: String,
    name: String,
    parent_id: Option<String>,
    role: Option<String>,
}

enum NextFault {
    Http401,
    Http403,
    Http500,
    CannotCalculateChanges,
    QueryStateBumpOnNext,
    SubmissionReject { error_type: &'static str },
    PartialEmailSetErrors,
}

struct MockState {
    mailboxes: BTreeMap<String, MockMailbox>,
    emails: BTreeMap<String, MockEmail>,
    mailbox_state: u64,
    email_state: u64,
    query_state: u64,
    next_id: u64,
    mailbox_created: Vec<String>,
    mailbox_updated: Vec<String>,
    mailbox_destroyed: Vec<String>,
    email_created: Vec<String>,
    email_updated: Vec<String>,
    email_destroyed: Vec<String>,
    submissions: Vec<String>,
    recorded_requests: Vec<Value>,
    fault: Option<NextFault>,
    max_objects_in_set: usize,
    blobs: BTreeMap<String, Vec<u8>>,
    uploads: Vec<(String, Vec<u8>)>,
    sse_push: bool,
    sse_queries: Vec<String>,
}

impl MockState {
    fn seeded() -> Self {
        let mut mailboxes = BTreeMap::new();
        for (id, name, role) in [
            ("mb-inbox", "Inbox", Some("inbox")),
            ("mb-sent", "Sent", Some("sent")),
            ("mb-drafts", "Drafts", Some("drafts")),
            ("mb-archive", "Archive", Some("archive")),
        ] {
            mailboxes.insert(
                id.to_string(),
                MockMailbox {
                    id: id.to_string(),
                    name: name.to_string(),
                    parent_id: None,
                    role: role.map(str::to_string),
                },
            );
        }

        let mut emails = BTreeMap::new();
        for idx in 1..=3 {
            let id = format!("m{idx}");
            emails.insert(
                id.clone(),
                MockEmail {
                    id: id.clone(),
                    blob_id: format!("blob-{idx}"),
                    thread_id: format!("thr-{idx}"),
                    mailboxes: BTreeSet::from(["mb-inbox".to_string()]),
                    keywords: if idx == 1 {
                        BTreeSet::from(["$seen".to_string()])
                    } else {
                        BTreeSet::new()
                    },
                    subject: format!("Subject {idx}"),
                    message_id: Some(format!("seed-{idx}@example.test")),
                    draft_header: (idx == 2).then(|| "local-draft-2".to_string()),
                    extra: json!({}),
                },
            );
        }

        Self {
            mailboxes,
            emails,
            mailbox_state: 1,
            email_state: 1,
            query_state: 1,
            next_id: 100,
            mailbox_created: Vec::new(),
            mailbox_updated: Vec::new(),
            mailbox_destroyed: Vec::new(),
            email_created: Vec::new(),
            email_updated: Vec::new(),
            email_destroyed: Vec::new(),
            submissions: Vec::new(),
            recorded_requests: Vec::new(),
            fault: None,
            max_objects_in_set: 16,
            blobs: BTreeMap::new(),
            uploads: Vec::new(),
            sse_push: false,
            sse_queries: Vec::new(),
        }
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }
}

struct MockServer {
    base_url: String,
    state: Arc<Mutex<MockState>>,
}

impl MockServer {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockState::seeded()));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_url = format!("http://{addr}");

        let router = Router::new()
            .route(
                "/.well-known/jmap",
                get(|| async { Redirect::temporary("/jmap/session") }),
            )
            .route("/jmap/session", get(handle_session))
            .route("/jmap/api", post(handle_api))
            .route(
                "/jmap/download/{account}/{blob}/{name}",
                get(handle_download),
            )
            .route("/jmap/upload/{account}/", post(handle_upload))
            .route("/jmap/events", get(handle_events))
            .with_state((base_url.clone(), state.clone()));

        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self { base_url, state }
    }

    async fn connect(&self, page_size: usize) -> JmapAdapter {
        let mut config = JmapConfig::new(
            &self.base_url,
            JmapAuth::Basic {
                username: "alice".to_string(),
                password: "secret".to_string(),
            },
        );
        config.pull_page_size = page_size;
        JmapAdapter::connect(config).await.expect("connect")
    }
}

async fn handle_session(
    State((base_url, state)): State<(String, Arc<Mutex<MockState>>)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !headers.contains_key("authorization") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "no auth" })),
        )
            .into_response();
    }
    let max_objects = state.lock().unwrap().max_objects_in_set;
    Json(json!({
        "apiUrl": format!("{base_url}/jmap/api"),
        "downloadUrl": format!("{base_url}/jmap/download/{{accountId}}/{{blobId}}/{{name}}?type={{type}}"),
        "uploadUrl": format!("{base_url}/jmap/upload/{{accountId}}/"),
        "eventSourceUrl": format!("{base_url}/jmap/events?types={{types}}&closeafter={{closeafter}}&ping={{ping}}"),
        "primaryAccounts": { "urn:ietf:params:jmap:mail": "acc-1" },
        "accounts": { "acc-1": {} },
        "capabilities": {
            "urn:ietf:params:jmap:core": { "maxObjectsInSet": max_objects },
            "urn:ietf:params:jmap:mail": {},
            "urn:ietf:params:jmap:submission": {},
        }
    }))
    .into_response()
}

async fn handle_download(
    State((_, state)): State<(String, Arc<Mutex<MockState>>)>,
    Path((account, blob, _name)): Path<(String, String, String)>,
) -> impl IntoResponse {
    let bytes = state.lock().unwrap().blobs.get(&blob).cloned();
    match bytes {
        Some(bytes) if account == "acc-1" => (StatusCode::OK, bytes).into_response(),
        _ => (StatusCode::NOT_FOUND, "blob not found").into_response(),
    }
}

async fn handle_upload(
    State((_, state)): State<(String, Arc<Mutex<MockState>>)>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let mut guard = state.lock().unwrap();
    let blob_id = format!("up-{}", guard.uploads.len() + 1);
    guard.blobs.insert(blob_id.clone(), body.to_vec());
    guard.uploads.push((content_type.clone(), body.to_vec()));
    Json(json!({
        "accountId": "acc-1",
        "blobId": blob_id,
        "type": content_type,
        "size": body.len(),
    }))
}

async fn handle_events(
    State((_, state)): State<(String, Arc<Mutex<MockState>>)>,
    RawQuery(query): RawQuery,
) -> impl IntoResponse {
    let mut guard = state.lock().unwrap();
    guard.sse_queries.push(query.unwrap_or_default());
    let body = if guard.sse_push {
        ": ping\n\nevent: state\ndata: {\"@type\":\"StateChange\",\"changed\":{\"acc-1\":{\"Email\":\"es-9\"}}}\n\n"
    } else {
        ": ping\n\n"
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

async fn handle_api(
    State((_, state)): State<(String, Arc<Mutex<MockState>>)>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let mut guard = state.lock().unwrap();
    guard.recorded_requests.push(req.clone());

    if matches!(guard.fault, Some(NextFault::Http401)) {
        guard.fault = None;
        return (StatusCode::UNAUTHORIZED, "token expired").into_response();
    }
    if matches!(guard.fault, Some(NextFault::Http403)) {
        guard.fault = None;
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    if matches!(guard.fault, Some(NextFault::Http500)) {
        guard.fault = None;
        return (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response();
    }

    let calls = req["methodCalls"].as_array().cloned().unwrap_or_default();
    let mut responses: Vec<Value> = Vec::new();
    let mut created_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut query_results: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for call in calls {
        let arr = call.as_array().unwrap();
        let name = arr[0].as_str().unwrap();
        let args = &arr[1];
        let call_id = arr[2].as_str().unwrap();
        let resp = dispatch_method(
            &mut guard,
            name,
            args,
            call_id,
            &mut created_ids,
            &mut query_results,
        );
        responses.push(resp);
    }

    Json(json!({ "methodResponses": responses })).into_response()
}

fn dispatch_method(
    state: &mut MockState,
    name: &str,
    args: &Value,
    call_id: &str,
    created_ids: &mut BTreeMap<String, String>,
    query_results: &mut BTreeMap<String, Vec<String>>,
) -> Value {
    match name {
        "Mailbox/get" => handle_mailbox_get(state, args, call_id),
        "Mailbox/changes" => handle_mailbox_changes(state, args, call_id),
        "Mailbox/set" => handle_mailbox_set(state, args, call_id),
        "Email/query" => handle_email_query(state, args, call_id, query_results),
        "Email/get" => handle_email_get(state, args, call_id, query_results),
        "Email/changes" => handle_email_changes(state, args, call_id),
        "Email/set" => handle_email_set(state, args, call_id, created_ids),
        "Identity/get" => json!(["Identity/get", {
            "accountId": "acc-1",
            "state": "id-1",
            "list": [{ "id": "ident-1", "name": "Alice", "email": "alice@example.test" }],
        }, call_id]),
        "EmailSubmission/set" => handle_submission_set(state, args, call_id, created_ids),
        other => json!(["error", { "type": "unknownMethod", "description": other }, call_id]),
    }
}

fn handle_mailbox_get(state: &MockState, args: &Value, call_id: &str) -> Value {
    let mut list = Vec::new();
    let mut not_found = Vec::new();
    if let Some(ids) = args.get("ids").and_then(Value::as_array) {
        for raw in ids {
            let id = raw.as_str().unwrap();
            if let Some(mb) = state.mailboxes.get(id) {
                list.push(mailbox_json(mb));
            } else {
                not_found.push(id.to_string());
            }
        }
    } else {
        for mb in state.mailboxes.values() {
            list.push(mailbox_json(mb));
        }
    }
    json!(["Mailbox/get", {
        "accountId": "acc-1",
        "state": format!("ms-{}", state.mailbox_state),
        "list": list,
        "notFound": not_found,
    }, call_id])
}

fn mailbox_json(mb: &MockMailbox) -> Value {
    json!({
        "id": mb.id,
        "name": mb.name,
        "parentId": mb.parent_id,
        "role": mb.role,
    })
}

fn handle_mailbox_changes(state: &mut MockState, args: &Value, call_id: &str) -> Value {
    if matches!(state.fault, Some(NextFault::CannotCalculateChanges)) {
        state.fault = None;
        return json!(["error", { "type": "cannotCalculateChanges" }, call_id]);
    }
    let since = args["sinceState"].as_str().unwrap_or("");
    let current = format!("ms-{}", state.mailbox_state);
    if since == current {
        return json!(["Mailbox/changes", {
            "accountId": "acc-1",
            "oldState": since,
            "newState": current,
            "hasMoreChanges": false,
            "created": [],
            "updated": [],
            "destroyed": [],
        }, call_id]);
    }
    let resp = json!(["Mailbox/changes", {
        "accountId": "acc-1",
        "oldState": since,
        "newState": current,
        "hasMoreChanges": false,
        "created": state.mailbox_created,
        "updated": state.mailbox_updated,
        "destroyed": state.mailbox_destroyed,
    }, call_id]);
    state.mailbox_created.clear();
    state.mailbox_updated.clear();
    state.mailbox_destroyed.clear();
    resp
}

fn handle_mailbox_set(state: &mut MockState, args: &Value, call_id: &str) -> Value {
    let mut created = serde_json::Map::new();
    let mut updated = serde_json::Map::new();
    let mut not_updated = serde_json::Map::new();
    let mut destroyed = Vec::new();
    let mut not_destroyed = serde_json::Map::new();

    if let Some(map) = args.get("create").and_then(Value::as_object) {
        for (cid, obj) in map {
            let id = state.alloc_id("mb");
            let name = obj["name"].as_str().unwrap_or("").to_string();
            let parent_id = obj
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_string);
            state.mailboxes.insert(
                id.clone(),
                MockMailbox {
                    id: id.clone(),
                    name,
                    parent_id,
                    role: None,
                },
            );
            state.mailbox_state += 1;
            state.mailbox_created.push(id.clone());
            created.insert(cid.clone(), json!({ "id": id }));
        }
    }

    if let Some(map) = args.get("update").and_then(Value::as_object) {
        for (id, patch) in map {
            if let Some(mb) = state.mailboxes.get_mut(id) {
                if let Some(name) = patch.get("name").and_then(Value::as_str) {
                    mb.name = name.to_string();
                }
                state.mailbox_state += 1;
                state.mailbox_updated.push(id.clone());
                updated.insert(id.clone(), Value::Null);
            } else {
                not_updated.insert(id.clone(), json!({ "type": "notFound" }));
            }
        }
    }

    if let Some(list) = args.get("destroy").and_then(Value::as_array) {
        for raw in list {
            let id = raw.as_str().unwrap();
            let has_email = state.emails.values().any(|e| e.mailboxes.contains(id));
            if !state.mailboxes.contains_key(id) {
                not_destroyed.insert(id.to_string(), json!({ "type": "notFound" }));
            } else if has_email {
                not_destroyed.insert(
                    id.to_string(),
                    json!({ "type": "mailboxHasEmail", "description": "non-empty" }),
                );
            } else {
                state.mailboxes.remove(id);
                state.mailbox_state += 1;
                state.mailbox_destroyed.push(id.to_string());
                destroyed.push(id.to_string());
            }
        }
    }

    json!(["Mailbox/set", {
        "accountId": "acc-1",
        "newState": format!("ms-{}", state.mailbox_state),
        "created": created,
        "updated": updated,
        "notUpdated": not_updated,
        "destroyed": destroyed,
        "notDestroyed": not_destroyed,
    }, call_id])
}

fn handle_email_query(
    state: &mut MockState,
    args: &Value,
    call_id: &str,
    query_results: &mut BTreeMap<String, Vec<String>>,
) -> Value {
    if matches!(state.fault, Some(NextFault::QueryStateBumpOnNext)) {
        state.fault = None;
        state.query_state += 1;
    }

    let filter = args.get("filter");
    let mut matching: Vec<String> = state
        .emails
        .values()
        .filter(|email| matches_filter(email, filter))
        .map(|email| email.id.clone())
        .collect();
    matching.sort();

    let total = matching.len() as u64;
    let position = args.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
    let page: Vec<String> = matching.into_iter().skip(position).take(limit).collect();
    query_results.insert(call_id.to_string(), page.clone());

    json!(["Email/query", {
        "accountId": "acc-1",
        "queryState": format!("qs-{}", state.query_state),
        "position": position,
        "total": total,
        "ids": page,
    }, call_id])
}

fn matches_filter(email: &MockEmail, filter: Option<&Value>) -> bool {
    let Some(filter) = filter.and_then(Value::as_object) else {
        return true;
    };
    if let Some(mb) = filter.get("inMailbox").and_then(Value::as_str) {
        if !email.mailboxes.contains(mb) {
            return false;
        }
    }
    if let Some(header) = filter.get("header").and_then(Value::as_array) {
        if header.len() == 2 && header[0].as_str() == Some("Message-ID") {
            let needle = header[1].as_str().unwrap_or("");
            let matches = email
                .message_id
                .as_deref()
                .is_some_and(|mid| mid.contains(needle));
            if !matches {
                return false;
            }
        }
    }
    true
}

fn handle_email_get(
    state: &MockState,
    args: &Value,
    call_id: &str,
    query_results: &BTreeMap<String, Vec<String>>,
) -> Value {
    let ids: Vec<String> = if let Some(backref) = args.get("#ids") {
        let result_of = backref["resultOf"].as_str().unwrap_or("");
        query_results.get(result_of).cloned().unwrap_or_default()
    } else {
        args.get("ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    let mut list = Vec::new();
    let mut not_found = Vec::new();
    for id in ids {
        if let Some(email) = state.emails.get(&id) {
            let mb_map: serde_json::Map<String, Value> = email
                .mailboxes
                .iter()
                .map(|m| (m.clone(), Value::Bool(true)))
                .collect();
            let kw_map: serde_json::Map<String, Value> = email
                .keywords
                .iter()
                .map(|k| (k.clone(), Value::Bool(true)))
                .collect();
            list.push(json!({
                "id": email.id,
                "blobId": email.blob_id,
                "threadId": email.thread_id,
                "mailboxIds": mb_map,
                "keywords": kw_map,
                "size": 1234,
                "receivedAt": "2026-12-01T10:00:00Z",
                "messageId": email.message_id.as_ref().map(|m| vec![m.clone()]),
                "subject": email.subject,
                "from": [{ "name": "Alice", "email": "alice@example.test" }],
                "to": [{ "name": null, "email": "bob@example.test" }],
                "cc": [],
                "preview": "hello",
                "hasAttachment": false,
                "header:X-Posthaste-Draft-Id:asText": email.draft_header,
            }));
            if let (Some(obj), Some(extra)) = (
                list.last_mut().and_then(Value::as_object_mut),
                email.extra.as_object(),
            ) {
                obj.extend(extra.clone());
            }
        } else {
            not_found.push(id);
        }
    }

    json!(["Email/get", {
        "accountId": "acc-1",
        "state": format!("es-{}", state.email_state),
        "list": list,
        "notFound": not_found,
    }, call_id])
}

fn handle_email_changes(state: &mut MockState, args: &Value, call_id: &str) -> Value {
    if matches!(state.fault, Some(NextFault::CannotCalculateChanges)) {
        state.fault = None;
        return json!(["error", { "type": "cannotCalculateChanges" }, call_id]);
    }
    let since = args["sinceState"].as_str().unwrap_or("");
    let current = format!("es-{}", state.email_state);
    if since == current {
        return json!(["Email/changes", {
            "accountId": "acc-1",
            "oldState": since,
            "newState": current,
            "hasMoreChanges": false,
            "created": [],
            "updated": [],
            "destroyed": [],
        }, call_id]);
    }
    let resp = json!(["Email/changes", {
        "accountId": "acc-1",
        "oldState": since,
        "newState": current,
        "hasMoreChanges": false,
        "created": state.email_created,
        "updated": state.email_updated,
        "destroyed": state.email_destroyed,
    }, call_id]);
    state.email_created.clear();
    state.email_updated.clear();
    state.email_destroyed.clear();
    resp
}

fn handle_email_set(
    state: &mut MockState,
    args: &Value,
    call_id: &str,
    created_ids: &mut BTreeMap<String, String>,
) -> Value {
    if matches!(state.fault, Some(NextFault::PartialEmailSetErrors)) {
        state.fault = None;
        return json!(["Email/set", {
            "accountId": "acc-1",
            "newState": format!("es-{}", state.email_state),
            "updated": { "m1": null },
            "notUpdated": {
                "m2": { "type": "rateLimit", "description": "slow down" },
                "m3": { "type": "forbidden", "description": "denied" },
                "m4": { "type": "serverFail" },
            },
        }, call_id]);
    }

    let mut created = serde_json::Map::new();
    let mut updated = serde_json::Map::new();
    let mut not_updated = serde_json::Map::new();
    let mut destroyed = Vec::new();
    let mut not_destroyed = serde_json::Map::new();

    if let Some(map) = args.get("create").and_then(Value::as_object) {
        for (cid, obj) in map {
            let id = state.alloc_id("em");
            let mailboxes: BTreeSet<String> = obj["mailboxIds"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_bool().filter(|b| *b).map(|_| k.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let keywords: BTreeSet<String> = obj["keywords"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_bool().filter(|b| *b).map(|_| k.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let message_id = obj
                .get("messageId")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .map(str::to_string);
            state.emails.insert(
                id.clone(),
                MockEmail {
                    id: id.clone(),
                    blob_id: format!("blob-{id}"),
                    thread_id: format!("thr-{id}"),
                    mailboxes,
                    keywords,
                    subject: obj["subject"].as_str().unwrap_or("").to_string(),
                    message_id,
                    draft_header: None,
                    extra: json!({}),
                },
            );
            state.email_state += 1;
            state.query_state += 1;
            state.email_created.push(id.clone());
            created_ids.insert(format!("#{cid}"), id.clone());
            created.insert(cid.clone(), json!({ "id": id }));
        }
    }

    if let Some(map) = args.get("update").and_then(Value::as_object) {
        for (id, patch) in map {
            if let Some(email) = state.emails.get_mut(id) {
                apply_patch_object(email, patch);
                state.email_state += 1;
                state.email_updated.push(id.clone());
                updated.insert(id.clone(), Value::Null);
            } else {
                not_updated.insert(id.clone(), json!({ "type": "notFound" }));
            }
        }
    }

    if let Some(list) = args.get("destroy").and_then(Value::as_array) {
        for raw in list {
            let id = raw.as_str().unwrap();
            if state.emails.remove(id).is_some() {
                state.email_state += 1;
                state.query_state += 1;
                state.email_destroyed.push(id.to_string());
                destroyed.push(id.to_string());
            } else {
                not_destroyed.insert(id.to_string(), json!({ "type": "notFound" }));
            }
        }
    }

    json!(["Email/set", {
        "accountId": "acc-1",
        "newState": format!("es-{}", state.email_state),
        "created": created,
        "updated": updated,
        "notUpdated": not_updated,
        "destroyed": destroyed,
        "notDestroyed": not_destroyed,
    }, call_id])
}

fn apply_patch_object(email: &mut MockEmail, patch: &Value) {
    let Some(map) = patch.as_object() else { return };
    for (path, val) in map {
        if let Some(raw_mb) = path.strip_prefix("mailboxIds/") {
            let mb = raw_mb.replace("~1", "/").replace("~0", "~");
            if val.as_bool() == Some(true) {
                email.mailboxes.insert(mb);
            } else if val.is_null() {
                email.mailboxes.remove(&mb);
            }
        } else if let Some(raw_kw) = path.strip_prefix("keywords/") {
            let kw = raw_kw.replace("~1", "/").replace("~0", "~");
            if val.as_bool() == Some(true) {
                email.keywords.insert(kw);
            } else if val.is_null() {
                email.keywords.remove(&kw);
            }
        }
    }
}

fn handle_submission_set(
    state: &mut MockState,
    args: &Value,
    call_id: &str,
    created_ids: &BTreeMap<String, String>,
) -> Value {
    if let Some(NextFault::SubmissionReject { error_type }) = state.fault.take() {
        return json!(["EmailSubmission/set", {
            "accountId": "acc-1",
            "newState": "sub-1",
            "notCreated": {
                "sub0": { "type": error_type, "description": "refused" },
            },
        }, call_id]);
    }

    let mut created = serde_json::Map::new();
    if let Some(map) = args.get("create").and_then(Value::as_object) {
        for (cid, obj) in map {
            let raw_email_id = obj["emailId"].as_str().unwrap_or("");
            let email_id = created_ids
                .get(raw_email_id)
                .cloned()
                .unwrap_or_else(|| raw_email_id.to_string());
            let sub_id = state.alloc_id("sub");
            state.submissions.push(email_id.clone());

            if let Some(patch) = args
                .get("onSuccessUpdateEmail")
                .and_then(|m| m.get(format!("#{cid}")))
            {
                if let Some(email) = state.emails.get_mut(&email_id) {
                    apply_patch_object(email, patch);
                    state.email_state += 1;
                    state.email_updated.push(email_id);
                }
            }
            created.insert(cid.clone(), json!({ "id": sub_id }));
        }
    }

    json!(["EmailSubmission/set", {
        "accountId": "acc-1",
        "newState": "sub-2",
        "created": created,
    }, call_id])
}

#[tokio::test]
async fn connect_full_pull_paged_stateless_and_delta_reset() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(2).await;

    assert_eq!(adapter.promises().tier, Tier::Linearizable);
    assert_eq!(adapter.promises().max_batch, 16);

    // Page 1 of full pull: 2 emails, all 4 mailboxes, no listing yet, more = true.
    let chunk1 = adapter.pull(None).await.expect("chunk 1");
    assert_eq!(chunk1.mailboxes.len(), 4);
    assert_eq!(chunk1.messages.len(), 2);
    assert_eq!(chunk1.metas.len(), 2);
    assert!(chunk1.listing.is_none());
    assert!(chunk1.more);

    // Verify authored_local_id and normalized Message-ID projection on m2.
    let m2_meta = chunk1
        .metas
        .iter()
        .find(|(id, _)| id.as_str() == "m2")
        .map(|(_, m)| m)
        .expect("m2 meta");
    assert_eq!(m2_meta.message_id.as_deref(), Some("seed-2@example.test"));
    assert_eq!(
        m2_meta.authored_local_id,
        Some(LocalId::test("local-draft-2"))
    );

    // Statelessness (port-stateless): a fresh adapter resumes page 2 using only the checkpoint.
    let mut fresh = server.connect(2).await;
    let chunk2 = fresh
        .pull(Some(chunk1.checkpoint.clone()))
        .await
        .expect("chunk 2");
    assert_eq!(chunk2.messages.len(), 1);
    assert!(!chunk2.more);
    let listing = chunk2.listing.as_ref().expect("final chunk has listing");
    for id in ["m1", "m2", "m3"] {
        assert!(listing.messages.keep.contains(&ProviderId::test(id)));
    }
    for id in ["mb-inbox", "mb-sent", "mb-drafts", "mb-archive"] {
        assert!(listing.mailboxes.keep.contains(&MailboxId::test(id)));
    }

    // Ingest both chunks through the real kernel applier.
    let mut input = IngestInput::default();
    let w1 = ingest(&input, &chunk1, &adapter.promises());
    input.messages.extend(w1.messages);
    input.mailboxes.extend(w1.mailboxes);
    input.checkpoint = w1.checkpoint;
    let w2 = ingest(&input, &chunk2, &adapter.promises());
    input.messages.extend(w2.messages);
    input.mailboxes.extend(w2.mailboxes);
    input.checkpoint = w2.checkpoint;
    assert_eq!(input.messages.len(), 3);
    assert_eq!(input.checkpoint.as_ref().unwrap().seq, 2);

    // Mutate m1 remotely (move from Inbox to Archive) -> delta pull emits Fact::Present (move-is-state).
    {
        let mut s = server.state.lock().unwrap();
        let m1 = s.emails.get_mut("m1").unwrap();
        m1.mailboxes.remove("mb-inbox");
        m1.mailboxes.insert("mb-archive".to_string());
        s.email_state += 1;
        s.email_updated.push("m1".to_string());
    }
    let delta_chunk = fresh
        .pull(input.checkpoint.clone())
        .await
        .expect("delta pull");
    assert!(delta_chunk.listing.is_none());
    assert!(!delta_chunk.more);
    assert_eq!(delta_chunk.messages.len(), 1);
    match &delta_chunk.messages[0] {
        Fact::Present { id, value, .. } => {
            assert_eq!(id.as_str(), "m1");
            assert_eq!(
                value.mailboxes,
                BTreeSet::from([MailboxId::test("mb-archive")])
            );
        }
        other => panic!("expected move as Present fact, got {other:?}"),
    }

    // cannotCalculateChanges -> PullError::Reset.
    server.state.lock().unwrap().fault = Some(NextFault::CannotCalculateChanges);
    assert_eq!(
        fresh.pull(Some(delta_chunk.checkpoint)).await,
        Err(PullError::Reset)
    );

    // Corrupted checkpoint -> PullError::Reset.
    assert_eq!(
        fresh
            .pull(Some(Checkpoint {
                provider: Opaque("not-json".to_string()),
                seq: 1
            }))
            .await,
        Err(PullError::Reset)
    );
}

#[tokio::test]
async fn full_pull_resets_if_query_state_changes_mid_listing() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(2).await;

    let chunk1 = adapter.pull(None).await.expect("page 1");
    assert!(chunk1.more);

    server.state.lock().unwrap().fault = Some(NextFault::QueryStateBumpOnNext);
    assert_eq!(
        adapter.pull(Some(chunk1.checkpoint)).await,
        Err(PullError::Reset)
    );
}

#[tokio::test]
async fn change_uses_patch_paths_only_and_classifies_per_item_outcomes() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;

    let delta = Delta::new(
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test("mb-archive")]),
            keywords: BTreeSet::from([Keyword::FLAGGED, Keyword::test("team/a~b")]),
        },
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test("mb-inbox")]),
            keywords: BTreeSet::from([Keyword::SEEN]),
        },
    )
    .unwrap();

    let outcome = adapter
        .execute(Command::Change {
            messages: vec![ProviderId::test("m1")],
            delta: delta.clone(),
        })
        .await
        .expect("change sent");
    assert_eq!(
        outcome,
        Outcome::Items(vec![(
            ProviderId::test("m1"),
            ItemOutcome::Applied { version: None }
        )])
    );

    // Wire assertion (patch-paths): Email/set update MUST contain patch paths
    // with RFC 6901 escaping and NEVER whole `mailboxIds` or `keywords` keys.
    let last_req = server
        .state
        .lock()
        .unwrap()
        .recorded_requests
        .last()
        .unwrap()
        .clone();
    let patch = last_req["methodCalls"][0][1]["update"]["m1"]
        .as_object()
        .expect("patch object");
    assert!(
        !patch.contains_key("mailboxIds"),
        "must not write whole mailboxIds"
    );
    assert!(
        !patch.contains_key("keywords"),
        "must not write whole keywords"
    );
    assert_eq!(patch.get("mailboxIds/mb-archive"), Some(&Value::Bool(true)));
    assert_eq!(patch.get("mailboxIds/mb-inbox"), Some(&Value::Null));
    assert_eq!(patch.get("keywords/$flagged"), Some(&Value::Bool(true)));
    assert_eq!(patch.get("keywords/$seen"), Some(&Value::Null));
    assert_eq!(patch.get("keywords/team~1a~0b"), Some(&Value::Bool(true)));

    // Per-item classification: Applied, NotApplied, Rejected, Unknown (serverFail & missing).
    server.state.lock().unwrap().fault = Some(NextFault::PartialEmailSetErrors);
    let outcome = adapter
        .execute(Command::Change {
            messages: vec![
                ProviderId::test("m1"),
                ProviderId::test("m2"),
                ProviderId::test("m3"),
                ProviderId::test("m4"),
                ProviderId::test("m5"),
            ],
            delta,
        })
        .await
        .expect("batch sent");
    let Outcome::Items(items) = outcome else {
        panic!("expected Items");
    };
    assert_eq!(items[0].1, ItemOutcome::Applied { version: None });
    assert!(matches!(items[1].1, ItemOutcome::NotApplied(_)));
    assert!(matches!(items[2].1, ItemOutcome::Rejected(_)));
    assert_eq!(items[3].1, ItemOutcome::Unknown);
    assert_eq!(items[4].1, ItemOutcome::Unknown);
}

#[tokio::test]
async fn destroy_is_idempotent_on_not_found() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;

    let outcome = adapter
        .execute(Command::Destroy {
            messages: vec![ProviderId::test("m1"), ProviderId::test("already-gone")],
        })
        .await
        .expect("destroy sent");
    assert_eq!(
        outcome,
        Outcome::Items(vec![
            (
                ProviderId::test("m1"),
                ItemOutcome::Applied { version: None }
            ),
            (
                ProviderId::test("already-gone"),
                ItemOutcome::Applied { version: None }
            ),
        ])
    );
    assert!(!server.state.lock().unwrap().emails.contains_key("m1"));
}

#[tokio::test]
async fn send_atomic_ensure_sent_ensure_draft_and_refusal_cleanup() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;

    let local = LocalId::test("send-1");
    let message_id = MessageIdHeader::from_local(&local);
    let content = Content {
        to: vec!["Bob <bob@example.test>".to_string()],
        subject: "Hello".to_string(),
        body: "Hi **Bob**".to_string(),
        ..Content::default()
    };

    // 1. Fresh send: creates in Drafts with $draft, submits, moves to Sent without $draft.
    let res = adapter
        .execute(Command::Send {
            local: local.clone(),
            message_id: message_id.clone(),
            content: content.clone(),
        })
        .await
        .expect("send 1");
    assert_eq!(res, Outcome::Send(SendOutcome::Accepted));
    assert_eq!(server.state.lock().unwrap().submissions.len(), 1);
    {
        let s = server.state.lock().unwrap();
        let sent_email = s
            .emails
            .values()
            .find(|e| e.message_id.as_deref() == Some(message_id.normalized()))
            .expect("sent email stored");
        assert!(sent_email.mailboxes.contains("mb-sent"));
        assert!(!sent_email.mailboxes.contains("mb-drafts"));
        assert!(!sent_email.keywords.contains("$draft"));
    }

    // 2. Ensure check (Sent hit): repeating same Send returns Accepted without submitting again.
    let res2 = adapter
        .execute(Command::Send {
            local: local.clone(),
            message_id: message_id.clone(),
            content: content.clone(),
        })
        .await
        .expect("send 2");
    assert_eq!(res2, Outcome::Send(SendOutcome::Accepted));
    assert_eq!(
        server.state.lock().unwrap().submissions.len(),
        1,
        "ensure check must prevent duplicate submission"
    );

    // 3. Ensure check (Draft hit): leftover draft is submitted directly without creating another.
    let local_draft = LocalId::test("send-draft-resume");
    let mid_draft = MessageIdHeader::from_local(&local_draft);
    {
        let mut s = server.state.lock().unwrap();
        s.emails.insert(
            "leftover-draft".to_string(),
            MockEmail {
                id: "leftover-draft".to_string(),
                blob_id: "b-d".to_string(),
                thread_id: "t-d".to_string(),
                mailboxes: BTreeSet::from(["mb-drafts".to_string()]),
                keywords: BTreeSet::from(["$draft".to_string()]),
                subject: "Resume".to_string(),
                message_id: Some(mid_draft.normalized().to_string()),
                draft_header: None,
                extra: json!({}),
            },
        );
    }
    let email_count_before = server.state.lock().unwrap().emails.len();
    let res3 = adapter
        .execute(Command::Send {
            local: local_draft,
            message_id: mid_draft,
            content: content.clone(),
        })
        .await
        .expect("draft resume");
    assert_eq!(res3, Outcome::Send(SendOutcome::Accepted));
    {
        let s = server.state.lock().unwrap();
        assert_eq!(
            s.emails.len(),
            email_count_before,
            "must not create second email"
        );
        assert_eq!(
            s.submissions.last().map(String::as_str),
            Some("leftover-draft")
        );
        let resumed = s.emails.get("leftover-draft").unwrap();
        assert!(resumed.mailboxes.contains("mb-sent"));
        assert!(!resumed.keywords.contains("$draft"));
    }

    // 4. Refused submission destroys the draft email it created before answering.
    let local_refused = LocalId::test("send-refused");
    let mid_refused = MessageIdHeader::from_local(&local_refused);
    server.state.lock().unwrap().fault = Some(NextFault::SubmissionReject {
        error_type: "invalidRecipients",
    });
    let res4 = adapter
        .execute(Command::Send {
            local: local_refused,
            message_id: mid_refused.clone(),
            content,
        })
        .await
        .expect("send refused");
    assert!(matches!(res4, Outcome::Send(SendOutcome::Rejected(_))));
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .emails
            .values()
            .any(|e| e.message_id.as_deref() == Some(mid_refused.normalized())),
        "refused submission must destroy the created draft email"
    );
}

#[tokio::test]
async fn mailbox_commands_honour_ensure_semantics() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;

    // Fresh create.
    let res = adapter
        .execute(Command::CreateMailbox {
            request: posthaste_port::MailboxRequestId(1),
            parent: None,
            name: "Projects".to_string(),
        })
        .await
        .expect("create");
    let created_id = match res {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, value, .. })) => {
            assert_eq!(value.name, "Projects");
            id
        }
        other => panic!("unexpected create outcome: {other:?}"),
    };

    // Ensure repeat: same name + parent returns existing mailbox id without creating a duplicate.
    let count_before = server.state.lock().unwrap().mailboxes.len();
    let res_dup = adapter
        .execute(Command::CreateMailbox {
            request: posthaste_port::MailboxRequestId(2),
            parent: None,
            name: "Projects".to_string(),
        })
        .await
        .expect("create ensure");
    assert_eq!(server.state.lock().unwrap().mailboxes.len(), count_before);
    match res_dup {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, .. })) => {
            assert_eq!(id, created_id);
        }
        other => panic!("unexpected ensure outcome: {other:?}"),
    }

    // Rename preserves id and updates name.
    let renamed = adapter
        .execute(Command::RenameMailbox {
            request: posthaste_port::MailboxRequestId(3),
            id: created_id.clone(),
            name: "Work".to_string(),
        })
        .await
        .expect("rename");
    match renamed {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, value, .. })) => {
            assert_eq!(id, created_id);
            assert_eq!(value.name, "Work");
        }
        other => panic!("unexpected rename outcome: {other:?}"),
    }

    // Delete existing mailbox -> Gone.
    let deleted = adapter
        .execute(Command::DeleteMailbox {
            request: posthaste_port::MailboxRequestId(4),
            id: created_id.clone(),
        })
        .await
        .expect("delete");
    assert_eq!(
        deleted,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
            id: created_id.clone(),
            version: Version(0),
        }))
    );

    // Ensure delete of already-absent mailbox -> Applied(Gone).
    let deleted_again = adapter
        .execute(Command::DeleteMailbox {
            request: posthaste_port::MailboxRequestId(5),
            id: created_id.clone(),
        })
        .await
        .expect("delete ensure");
    assert_eq!(
        deleted_again,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
            id: created_id,
            version: Version(0),
        }))
    );

    // Deleting non-empty Inbox -> Rejected (mailboxHasEmail).
    let non_empty = adapter
        .execute(Command::DeleteMailbox {
            request: posthaste_port::MailboxRequestId(6),
            id: MailboxId::test("mb-inbox"),
        })
        .await
        .expect("delete non-empty");
    assert!(matches!(
        non_empty,
        Outcome::Mailbox(MailboxOutcome::Rejected(_))
    ));
}

#[tokio::test]
async fn unsent_vs_unknown_classification() {
    // Post-send HTTP 500 -> Unknown (never Unsent, never Refused).
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;
    server.state.lock().unwrap().fault = Some(NextFault::Http500);
    let outcome = adapter
        .execute(Command::Destroy {
            messages: vec![ProviderId::test("m1")],
        })
        .await
        .expect("post-send error is Outcome::Unknown, not Unsent");
    assert_eq!(
        outcome,
        Outcome::Items(vec![(ProviderId::test("m1"), ItemOutcome::Unknown)])
    );

    // Pre-send connection refusal on closed loopback port -> Err(Unsent).
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let mut cfg = JmapConfig::new(
        format!("http://{dead_addr}"),
        JmapAuth::Bearer("tok".to_string()),
    );
    cfg.timeout = Duration::from_secs(2);
    let mut offline = JmapAdapter::from_session(
        JmapSession {
            api_url: format!("http://{dead_addr}/jmap/api"),
            account_id: "acc-1".to_string(),
            max_objects_in_set: 16,
            download_url: None,
            upload_url: None,
            event_source_url: None,
        },
        cfg,
    )
    .expect("from_session");

    assert_eq!(
        offline
            .execute(Command::Destroy {
                messages: vec![ProviderId::test("m1")]
            })
            .await,
        Err(Unsent)
    );
    assert_eq!(offline.pull(None).await, Err(PullError::Unreachable));
}

#[tokio::test]
async fn ingest_kernel_roundtrip_tracks_role_and_version() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;
    let chunk = adapter.pull(None).await.expect("pull");
    let writes = ingest(&IngestInput::default(), &chunk, &adapter.promises());
    assert!(matches!(
        writes.mailboxes.get(&MailboxId::test("mb-inbox")),
        Some(Entry::Present { value, version: Version(1), .. }) if value.role == Some(MailboxRole::Inbox)
    ));
}

#[tokio::test]
async fn http_auth_failure_during_execute_returns_unsent_for_reauth() {
    let server = MockServer::start().await;
    let mut adapter = server.connect(10).await;

    // HTTP 401 on Change -> Err(Unsent), NOT permanent Rejected.
    server.state.lock().unwrap().fault = Some(NextFault::Http401);
    assert_eq!(
        adapter
            .execute(Command::Change {
                messages: vec![ProviderId::test("m1")],
                delta: Delta::adding(MessageState {
                    mailboxes: BTreeSet::new(),
                    keywords: BTreeSet::from([Keyword::FLAGGED]),
                }),
            })
            .await,
        Err(Unsent)
    );

    // HTTP 401 on Send -> Err(Unsent), so the driver reverts to Held and
    // reconnects with a refreshed OAuth token instead of permanently failing.
    server.state.lock().unwrap().fault = Some(NextFault::Http401);
    let local = LocalId::test("l-auth");
    assert_eq!(
        adapter
            .execute(Command::Send {
                message_id: MessageIdHeader::from_local(&local),
                local,
                content: Content {
                    to: vec!["bob@example.test".to_string()],
                    subject: "Auth retry".to_string(),
                    body: "hello".to_string(),
                    ..Content::default()
                },
            })
            .await,
        Err(Unsent)
    );

    // HTTP 403 on CreateMailbox -> Err(Unsent).
    server.state.lock().unwrap().fault = Some(NextFault::Http403);
    assert_eq!(
        adapter
            .execute(Command::CreateMailbox {
                request: posthaste_port::MailboxRequestId(99),
                parent: None,
                name: "Projects".to_string(),
            })
            .await,
        Err(Unsent)
    );
}

#[tokio::test]
async fn response_exceeding_max_response_bytes_is_rejected() {
    let server = MockServer::start().await;
    let mut cfg = JmapConfig::new(
        &server.base_url,
        JmapAuth::Basic {
            username: "alice".to_string(),
            password: "secret".to_string(),
        },
    );
    // Tiny cap that still lets session discovery fail or lets API fail cleanly.
    cfg.max_response_bytes = 64;
    let err = JmapAdapter::connect(cfg.clone()).await;
    assert!(matches!(
        err,
        Err(posthaste_jmap::JmapError::InvalidSession(_))
    ));

    // Even when starting from a pre-known session, an oversized API reply
    // fails cleanly instead of buffering unboundedly.
    let mut adapter = JmapAdapter::from_session(
        JmapSession {
            api_url: format!("{}/jmap/api", server.base_url),
            account_id: "acc-1".to_string(),
            max_objects_in_set: 16,
            download_url: None,
            upload_url: None,
            event_source_url: None,
        },
        cfg,
    )
    .expect("from_session");
    assert_eq!(adapter.pull(None).await, Err(PullError::Unreachable));
}

fn body_email() -> MockEmail {
    MockEmail {
        id: "m9".to_string(),
        blob_id: "blob-9".to_string(),
        thread_id: "thr-9".to_string(),
        mailboxes: BTreeSet::from(["mb-inbox".to_string()]),
        keywords: BTreeSet::new(),
        subject: "Newsletter".to_string(),
        message_id: Some("news-9@example.test".to_string()),
        draft_header: None,
        extra: json!({
            "textBody": [{ "partId": "1" }],
            "htmlBody": [{ "partId": "2" }],
            "bodyValues": {
                "1": { "value": "Plain news" },
                "2": { "value": "<p>HTML news</p>" },
            },
            "attachments": [
                { "blobId": "att-1", "name": "report.pdf", "type": "application/pdf", "size": 9, "disposition": "attachment" },
                { "blobId": "att-2", "type": "image/png", "size": 4, "cid": "logo@example.test", "disposition": "inline" },
            ],
            "header:List-Unsubscribe:asText": "<mailto:unsub@example.test>",
            "header:List-Unsubscribe-Post:asText": "List-Unsubscribe=One-Click",
        }),
    }
}

#[tokio::test]
async fn reader_fetch_body_download_and_upload_blobs() {
    let server = MockServer::start().await;
    {
        let mut s = server.state.lock().unwrap();
        s.emails.insert("m9".to_string(), body_email());
        s.blobs.insert(
            "blob-9".to_string(),
            b"From: news@example.test\r\n\r\nraw".to_vec(),
        );
        s.blobs.insert("att-1".to_string(), b"Hello PDF".to_vec());
    }
    let adapter = server.connect(10).await;
    let reader = adapter.reader();

    let body = reader
        .fetch_body(&ProviderId::test("m9"), &BlobId::test("blob-9"))
        .await
        .expect("fetch body");
    assert_eq!(body.body_text.as_deref(), Some("Plain news"));
    assert_eq!(body.body_html.as_deref(), Some("<p>HTML news</p>"));
    assert_eq!(
        body.raw_mime.as_deref(),
        Some(&b"From: news@example.test\r\n\r\nraw"[..])
    );
    assert_eq!(
        body.list_unsubscribe.as_deref(),
        Some("<mailto:unsub@example.test>")
    );
    assert_eq!(
        body.list_unsubscribe_post.as_deref(),
        Some("List-Unsubscribe=One-Click")
    );
    assert_eq!(body.attachments.len(), 2);
    assert_eq!(body.attachments[0].blob_id.as_str(), "att-1");
    assert_eq!(body.attachments[0].name.as_deref(), Some("report.pdf"));
    assert!(!body.attachments[0].is_inline);
    assert_eq!(body.attachments[0].bytes, None);
    assert_eq!(
        body.attachments[1].cid.as_deref(),
        Some("logo@example.test")
    );
    assert!(body.attachments[1].is_inline);

    let request = server
        .state
        .lock()
        .unwrap()
        .recorded_requests
        .last()
        .cloned()
        .unwrap();
    let args = &request["methodCalls"][0][1];
    assert_eq!(args["fetchTextBodyValues"], json!(true));
    assert_eq!(args["fetchHTMLBodyValues"], json!(true));
    assert!(args["maxBodyValueBytes"].as_u64().is_some());

    let missing = reader
        .fetch_body(&ProviderId::test("nope"), &BlobId::test("nope"))
        .await;
    assert!(matches!(
        missing,
        Err(JmapError::HttpStatus { status: 404, .. })
    ));

    assert_eq!(
        reader
            .download_blob(&BlobId::test("att-1"))
            .await
            .expect("download"),
        b"Hello PDF".to_vec()
    );
    assert!(matches!(
        reader.download_blob(&BlobId::test("gone")).await,
        Err(JmapError::HttpStatus { status: 404, .. })
    ));

    let uploaded = reader
        .upload_blob("application/pdf", b"%PDF-1.7".to_vec())
        .await
        .expect("upload");
    assert_eq!(uploaded.as_str(), "up-1");
    assert_eq!(
        server.state.lock().unwrap().uploads,
        vec![("application/pdf".to_string(), b"%PDF-1.7".to_vec())]
    );

    // Downloads are bounded by max_blob_bytes.
    let mut cfg = JmapConfig::new(&server.base_url, JmapAuth::Bearer("tok".to_string()));
    cfg.max_blob_bytes = 4;
    let small = posthaste_jmap::JmapReader::from_session(reader.session().clone(), cfg)
        .expect("small reader");
    assert!(matches!(
        small.download_blob(&BlobId::test("att-1")).await,
        Err(JmapError::Connect(_))
    ));
}

#[tokio::test]
async fn reader_push_events_and_missing_session_urls() {
    let server = MockServer::start().await;
    let adapter = server.connect(10).await;
    let reader = adapter.reader();

    server.state.lock().unwrap().sse_push = true;
    let event = reader
        .wait_push_event(&["Email", "Mailbox"], 30, Duration::from_secs(5))
        .await
        .expect("push");
    assert_eq!(event, JmapPushEvent::StateChanged);

    server.state.lock().unwrap().sse_push = false;
    let eof = reader
        .wait_push_event(&[], 15, Duration::from_secs(5))
        .await
        .expect("eof");
    assert_eq!(eof, JmapPushEvent::Eof);

    let queries = server.state.lock().unwrap().sse_queries.clone();
    assert_eq!(
        queries,
        vec![
            "types=Email,Mailbox&closeafter=no&ping=30".to_string(),
            "types=*&closeafter=no&ping=15".to_string(),
        ]
    );

    // A session without the optional URLs refuses cleanly.
    let bare = posthaste_jmap::JmapReader::from_session(
        JmapSession {
            api_url: format!("{}/jmap/api", server.base_url),
            account_id: "acc-1".to_string(),
            max_objects_in_set: 16,
            download_url: None,
            upload_url: None,
            event_source_url: None,
        },
        JmapConfig::new(&server.base_url, JmapAuth::Bearer("tok".to_string())),
    )
    .expect("bare reader");
    assert!(matches!(
        bare.download_blob(&BlobId::test("att-1")).await,
        Err(JmapError::InvalidSession(_))
    ));
    assert!(matches!(
        bare.upload_blob("text/plain", b"x".to_vec()).await,
        Err(JmapError::InvalidSession(_))
    ));
    assert!(matches!(
        bare.wait_push_event(&[], 30, Duration::from_secs(1)).await,
        Err(JmapError::InvalidSession(_))
    ));
}

#[tokio::test]
async fn pull_projects_reply_metadata_and_send_emits_reply_headers() {
    let server = MockServer::start().await;
    server
        .state
        .lock()
        .unwrap()
        .emails
        .get_mut("m3")
        .unwrap()
        .extra = json!({
        "bcc": [{ "name": null, "email": "hidden@example.test" }],
        "replyTo": [{ "name": "Lists", "email": "lists@example.test" }],
        "inReplyTo": ["parent@example.test"],
    });
    let mut adapter = server.connect(10).await;
    let chunk = adapter.pull(None).await.expect("pull");
    let (_, m3) = chunk
        .metas
        .iter()
        .find(|(id, _)| id.as_str() == "m3")
        .expect("m3 meta");
    assert_eq!(m3.bcc.len(), 1);
    assert!(m3.bcc[0].contains("hidden@example.test"));
    assert_eq!(m3.reply_to.len(), 1);
    assert!(m3.reply_to[0].contains("lists@example.test"));
    assert_eq!(m3.in_reply_to.as_deref(), Some("parent@example.test"));
    let (_, m1) = chunk
        .metas
        .iter()
        .find(|(id, _)| id.as_str() == "m1")
        .expect("m1 meta");
    assert!(m1.bcc.is_empty() && m1.reply_to.is_empty() && m1.in_reply_to.is_none());

    let local = LocalId::test("l-reply");
    let res = adapter
        .execute(Command::Send {
            message_id: MessageIdHeader::from_local(&local),
            local,
            content: Content {
                to: vec!["bob@example.test".to_string()],
                subject: "Re: Subject 3".to_string(),
                body: "reply".to_string(),
                headers: Box::new(posthaste_port::ContentHeaders {
                    from: Some("Alias <alias@example.test>".to_string()),
                    in_reply_to: Some("<parent@example.test>".to_string()),
                    references: Some("<root@example.test> <parent@example.test>".to_string()),
                }),
                attachments: vec![
                    AttachmentRef {
                        blob_id: BlobId::test("up-1"),
                        name: Some("a.pdf".to_string()),
                        mime_type: Some("application/pdf".to_string()),
                    },
                    AttachmentRef::from(BlobId::test("raw-2")),
                ],
                ..Content::default()
            },
        })
        .await
        .expect("send");
    assert_eq!(res, Outcome::Send(SendOutcome::Accepted));

    let requests = server.state.lock().unwrap().recorded_requests.clone();
    let created = requests
        .iter()
        .flat_map(|r| r["methodCalls"].as_array().cloned().unwrap_or_default())
        .filter(|c| c[0] == "Email/set")
        .find_map(|c| {
            c[1]["create"]
                .as_object()
                .and_then(|m| m.values().next().cloned())
        })
        .expect("Email/set create");
    assert_eq!(
        created["from"],
        json!([{ "name": "Alias", "email": "alias@example.test" }])
    );
    assert_eq!(created["inReplyTo"], json!(["parent@example.test"]));
    assert_eq!(
        created["references"],
        json!(["root@example.test", "parent@example.test"])
    );
    assert_eq!(
        created["attachments"],
        json!([
            { "blobId": "up-1", "name": "a.pdf", "type": "application/pdf", "disposition": "attachment" },
            { "blobId": "raw-2", "name": null, "type": "application/octet-stream", "disposition": "attachment" },
        ])
    );
}
