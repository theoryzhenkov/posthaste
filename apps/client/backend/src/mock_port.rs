//! In-memory [`Port`] and read-only body/blob helper for `AccountDriver::Mock`
//! accounts (used by tests and local demos).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static TEST_SYNC_DELAY_MS: AtomicU64 = AtomicU64::new(0);

/// Configures an artificial delay on [`MockPort::pull`] for integration tests
/// that assert transient `Syncing` status and progress.
pub fn set_sync_delay_for_tests(ms: u64) {
    TEST_SYNC_DELAY_MS.store(ms, Ordering::Release);
}

/// Clears any artificial delay configured via [`set_sync_delay_for_tests`].
pub fn clear_sync_delay_for_tests() {
    TEST_SYNC_DELAY_MS.store(0, Ordering::Release);
}

use posthaste_algebra::{apply, CompleteIdSet, Fact, MessageState, RemoveAbsent, Version};
use posthaste_port::{
    Checkpoint, Chunk, Command, FetchedAttachment, FetchedBody, ItemOutcome, Listing, MailboxMeta,
    MailboxOutcome, MessageMeta, Opaque, Outcome, Port, Promises, PullError, Reason, SendOutcome,
    Tier, Unsent,
};
use posthaste_vocab::{BlobId, Keyword, MailboxId, MailboxRole, ProviderId, ThreadId, Timestamp};

#[derive(Clone)]
struct MockMessage {
    state: MessageState,
    meta: MessageMeta,
    body: FetchedBody,
}

struct MockState {
    revision: u64,
    next_id: u64,
    mailboxes: BTreeMap<MailboxId, MailboxMeta>,
    messages: BTreeMap<ProviderId, MockMessage>,
    blobs: BTreeMap<BlobId, Vec<u8>>,
}

impl MockState {
    fn seeded() -> Self {
        let mut mailboxes = BTreeMap::new();
        for (id, name, role) in [
            ("mb-inbox", "Inbox", Some(MailboxRole::Inbox)),
            ("mb-drafts", "Drafts", Some(MailboxRole::Drafts)),
            ("mb-sent", "Sent", Some(MailboxRole::Sent)),
            ("mb-archive", "Archive", Some(MailboxRole::Archive)),
            ("mb-trash", "Trash", Some(MailboxRole::Trash)),
        ] {
            mailboxes.insert(
                mb(id),
                MailboxMeta {
                    name: name.to_string(),
                    parent: None,
                    role,
                },
            );
        }

        let mut blobs = BTreeMap::new();
        let roadmap_pdf = b"%PDF-1.4\n% Mock roadmap attachment\n".to_vec();
        let invoice_pdf = b"%PDF-1.4\n% Mock invoice attachment\n".to_vec();
        blobs.insert(blob("blob-att-roadmap"), roadmap_pdf.clone());
        blobs.insert(blob("blob-att-invoice"), invoice_pdf.clone());

        let mut messages = BTreeMap::new();
        messages.insert(
            pid("em-001"),
            MockMessage {
                state: MessageState {
                    mailboxes: BTreeSet::from([mb("mb-inbox")]),
                    keywords: BTreeSet::from([Keyword::SEEN, Keyword::FLAGGED]),
                },
                meta: MessageMeta {
                    subject: "Q2 planning priorities".to_string(),
                    from: vec!["Alice Chen <alice@example.com>".to_string()],
                    to: vec![],
                    cc: vec![],
                    bcc: vec![],
                    reply_to: vec![],
                    date: ts("2026-03-31T09:00:00Z"),
                    preview: "Roadmap draft attached.".to_string(),
                    size: 48_120,
                    has_attachment: true,
                    thread_id: thr("th-roadmap"),
                    blob_id: blob("blob-em-001"),
                    message_id: Some("em-001@mock".to_string()),
                    in_reply_to: None,
                    authored_local_id: None,
                },
                body: FetchedBody {
                    body_html: Some("<p>Roadmap draft attached.</p>".to_string()),
                    body_text: Some("Roadmap draft attached.".to_string()),
                    raw_mime: Some(
                        b"From: Alice <alice@example.com>\r\nSubject: Q2 planning priorities\r\n\r\nRoadmap draft attached.\r\n"
                            .to_vec(),
                    ),
                    attachments: vec![FetchedAttachment {
                        blob_id: blob("blob-att-roadmap"),
                        name: Some("roadmap.pdf".to_string()),
                        mime_type: "application/pdf".to_string(),
                        size: roadmap_pdf.len() as u64,
                        cid: None,
                        is_inline: false,
                        bytes: Some(roadmap_pdf),
                    }],
                    list_unsubscribe: None,
                    list_unsubscribe_post: None,
                },
            },
        );
        messages.insert(
            pid("em-002"),
            MockMessage {
                state: MessageState {
                    mailboxes: BTreeSet::from([mb("mb-inbox"), mb("mb-archive")]),
                    keywords: BTreeSet::new(),
                },
                meta: MessageMeta {
                    subject: "Re: Q2 planning priorities".to_string(),
                    from: vec!["Marcus Johnson <marcus@example.com>".to_string()],
                    to: vec![],
                    cc: vec![],
                    bcc: vec![],
                    reply_to: vec![],
                    date: ts("2026-03-31T09:30:00Z"),
                    preview: "Looks good; one question on staffing.".to_string(),
                    size: 4_120,
                    has_attachment: false,
                    thread_id: thr("th-roadmap"),
                    blob_id: blob("blob-em-002"),
                    message_id: Some("em-002@mock".to_string()),
                    in_reply_to: Some("em-001@mock".to_string()),
                    authored_local_id: None,
                },
                body: FetchedBody {
                    body_html: Some("<p>Looks good; one question on staffing.</p>".to_string()),
                    body_text: Some("Looks good; one question on staffing.".to_string()),
                    raw_mime: Some(
                        b"From: Marcus <marcus@example.com>\r\nSubject: Re: Q2 planning priorities\r\n\r\nLooks good; one question on staffing.\r\n"
                            .to_vec(),
                    ),
                    attachments: vec![],
                    list_unsubscribe: None,
                    list_unsubscribe_post: None,
                },
            },
        );
        messages.insert(
            pid("em-003"),
            MockMessage {
                state: MessageState {
                    mailboxes: BTreeSet::from([mb("mb-inbox")]),
                    keywords: BTreeSet::from([Keyword::SEEN]),
                },
                meta: MessageMeta {
                    subject: "Invoice #2026-0312".to_string(),
                    from: vec!["Cloudflare Billing <billing@cloudflare.com>".to_string()],
                    to: vec![],
                    cc: vec![],
                    bcc: vec![],
                    reply_to: vec![],
                    date: ts("2026-03-30T15:00:00Z"),
                    preview: "Your March invoice is ready.".to_string(),
                    size: 52_010,
                    has_attachment: true,
                    thread_id: thr("th-invoice"),
                    blob_id: blob("blob-em-003"),
                    message_id: Some("em-003@mock".to_string()),
                    in_reply_to: None,
                    authored_local_id: None,
                },
                body: FetchedBody {
                    body_html: Some("<p>Your March invoice is ready.</p>".to_string()),
                    body_text: Some("Your March invoice is ready.".to_string()),
                    raw_mime: Some(
                        b"From: Cloudflare Billing <billing@cloudflare.com>\r\nSubject: Invoice #2026-0312\r\nList-Unsubscribe: <https://billing.example.com/unsubscribe/em-003>, <mailto:unsubscribe@billing.example.com?subject=unsubscribe>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nYour March invoice is ready.\r\n"
                            .to_vec(),
                    ),
                    attachments: vec![FetchedAttachment {
                        blob_id: blob("blob-att-invoice"),
                        name: Some("invoice.pdf".to_string()),
                        mime_type: "application/pdf".to_string(),
                        size: invoice_pdf.len() as u64,
                        cid: None,
                        is_inline: false,
                        bytes: Some(invoice_pdf),
                    }],
                    list_unsubscribe: Some(
                        "<https://billing.example.com/unsubscribe/em-003>, <mailto:unsubscribe@billing.example.com?subject=unsubscribe>"
                            .to_string(),
                    ),
                    list_unsubscribe_post: Some("List-Unsubscribe=One-Click".to_string()),
                },
            },
        );

        Self {
            revision: 1,
            next_id: 100,
            mailboxes,
            messages,
            blobs,
        }
    }

    fn alloc(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }
}

/// Shared handle to one mock account's state, used by both [`MockPort`] and
/// [`MockReader`].
#[derive(Clone)]
pub(crate) struct MockBackend {
    state: Arc<Mutex<MockState>>,
    notify: Arc<tokio::sync::Notify>,
}

impl MockBackend {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::seeded())),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(crate) fn port(&self) -> MockPort {
        MockPort {
            state: self.state.clone(),
            notify: self.notify.clone(),
        }
    }

    pub(crate) fn reader(&self) -> MockReader {
        MockReader {
            state: self.state.clone(),
            notify: self.notify.clone(),
        }
    }
}

/// In-memory [`Port`] for `AccountDriver::Mock`.
pub(crate) struct MockPort {
    state: Arc<Mutex<MockState>>,
    notify: Arc<tokio::sync::Notify>,
}

impl Port for MockPort {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        let delay_ms = TEST_SYNC_DELAY_MS.load(Ordering::Acquire);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let guard = self.state.lock().map_err(|_| PullError::Unreachable)?;
        let next_seq = from.as_ref().map_or(1, |c| c.seq.saturating_add(1));
        let rev_str = guard.revision.to_string();
        if from.as_ref().is_some_and(|c| c.provider.0 == rev_str) {
            return Ok(Chunk {
                messages: Vec::new(),
                mailboxes: Vec::new(),
                metas: Vec::new(),
                listing: None,
                checkpoint: Checkpoint {
                    provider: Opaque(rev_str),
                    seq: next_seq,
                },
                more: false,
            });
        }
        let messages: Vec<_> = guard
            .messages
            .iter()
            .map(|(id, m)| Fact::Present {
                id: id.clone(),
                value: m.state.clone(),
                version: Version(0),
            })
            .collect();
        let mailboxes: Vec<_> = guard
            .mailboxes
            .iter()
            .map(|(id, meta)| Fact::Present {
                id: id.clone(),
                value: meta.clone(),
                version: Version(0),
            })
            .collect();
        let metas: Vec<_> = guard
            .messages
            .iter()
            .map(|(id, m)| (id.clone(), m.meta.clone()))
            .collect();
        let listing = Some(Listing {
            messages: RemoveAbsent {
                keep: CompleteIdSet::new(guard.messages.keys().cloned().collect()),
                as_of: Version(0),
            },
            mailboxes: RemoveAbsent {
                keep: CompleteIdSet::new(guard.mailboxes.keys().cloned().collect()),
                as_of: Version(0),
            },
        });
        Ok(Chunk {
            messages,
            mailboxes,
            metas,
            listing,
            checkpoint: Checkpoint {
                provider: Opaque(rev_str),
                seq: next_seq,
            },
            more: false,
        })
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        let mut guard = self.state.lock().map_err(|_| Unsent)?;
        match command {
            Command::Change { messages, delta } => {
                let mut items = Vec::with_capacity(messages.len());
                for id in messages {
                    if let Some(msg) = guard.messages.get_mut(&id) {
                        msg.state = apply(&msg.state, &delta);
                        items.push((id, ItemOutcome::Applied { version: None }));
                    } else {
                        items.push((id, ItemOutcome::Rejected(Reason("not found".into()))));
                    }
                }
                guard.revision += 1;
                Ok(Outcome::Items(items))
            }
            Command::Destroy { messages } => {
                let mut items = Vec::with_capacity(messages.len());
                for id in messages {
                    guard.messages.remove(&id);
                    items.push((id, ItemOutcome::Applied { version: None }));
                }
                guard.revision += 1;
                Ok(Outcome::Items(items))
            }
            Command::Send {
                message_id,
                content,
                ..
            } => {
                let normalized = message_id.normalized().to_string();
                let already_sent = guard
                    .messages
                    .values()
                    .any(|m| m.meta.message_id.as_deref() == Some(normalized.as_str()));
                if !already_sent {
                    let sent_id = guard.alloc("em-sent");
                    let provider_id = pid(&sent_id);
                    let thread_id = thr(&format!("th-{sent_id}"));
                    let blob_id = blob(&format!("blob-{sent_id}"));
                    let from_addr = content
                        .headers
                        .from
                        .clone()
                        .unwrap_or_else(|| "mock@example.com".to_string());
                    guard.messages.insert(
                        provider_id,
                        MockMessage {
                            state: MessageState {
                                mailboxes: BTreeSet::from([mb("mb-sent")]),
                                keywords: BTreeSet::from([Keyword::SEEN]),
                            },
                            meta: MessageMeta {
                                subject: content.subject.clone(),
                                from: vec![from_addr],
                                to: content.to.clone(),
                                cc: content.cc.clone(),
                                bcc: content.bcc.clone(),
                                reply_to: vec![],
                                date: posthaste_domain_model::timestamp_now(),
                                preview: content.body.chars().take(120).collect(),
                                size: content.body.len() as u64,
                                has_attachment: !content.attachments.is_empty(),
                                thread_id,
                                blob_id,
                                message_id: Some(normalized),
                                in_reply_to: content.headers.in_reply_to.clone(),
                                authored_local_id: None,
                            },
                            body: FetchedBody {
                                body_html: None,
                                body_text: Some(content.body),
                                raw_mime: None,
                                attachments: vec![],
                                list_unsubscribe: None,
                                list_unsubscribe_post: None,
                            },
                        },
                    );
                    guard.revision += 1;
                    self.notify.notify_one();
                }
                Ok(Outcome::Send(SendOutcome::Accepted))
            }
            Command::CreateMailbox { parent, name, .. } => {
                if let Some((existing_id, existing_meta)) = guard
                    .mailboxes
                    .iter()
                    .find(|(_, meta)| meta.name == name && meta.parent == parent)
                {
                    return Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                        id: existing_id.clone(),
                        value: existing_meta.clone(),
                        version: Version(0),
                    })));
                }
                let id = mb(&guard.alloc("mb"));
                let meta = MailboxMeta {
                    name,
                    parent,
                    role: None,
                };
                guard.mailboxes.insert(id.clone(), meta.clone());
                guard.revision += 1;
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                    id,
                    value: meta,
                    version: Version(0),
                })))
            }
            Command::RenameMailbox { id, name, .. } => {
                let Some(meta) = guard.mailboxes.get_mut(&id) else {
                    return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(
                        "mailbox not found".into(),
                    ))));
                };
                meta.name = name;
                let updated = meta.clone();
                guard.revision += 1;
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                    id,
                    value: updated,
                    version: Version(0),
                })))
            }
            Command::DeleteMailbox { id, .. } => {
                let has_messages = guard
                    .messages
                    .values()
                    .any(|m| m.state.mailboxes.contains(&id));
                if has_messages {
                    return Ok(Outcome::Mailbox(MailboxOutcome::Rejected(Reason(
                        "mailbox is not empty".into(),
                    ))));
                }
                guard.mailboxes.remove(&id);
                guard.revision += 1;
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
                    id,
                    version: Version(0),
                })))
            }
        }
    }

    fn promises(&self) -> Promises {
        Promises {
            tier: Tier::Linearizable,
            max_batch: 64,
        }
    }
}

/// Read-only off-pipeline helper for `AccountDriver::Mock`.
#[derive(Clone)]
pub(crate) struct MockReader {
    state: Arc<Mutex<MockState>>,
    notify: Arc<tokio::sync::Notify>,
}

impl MockReader {
    pub(crate) async fn wait_change(&self) {
        self.notify.notified().await;
    }
    pub(crate) fn fetch_body(&self, provider_id: &ProviderId) -> Option<FetchedBody> {
        self.state
            .lock()
            .ok()?
            .messages
            .get(provider_id)
            .map(|m| m.body.clone())
    }

    pub(crate) fn download_blob(&self, blob_id: &BlobId) -> Option<Vec<u8>> {
        self.state.lock().ok()?.blobs.get(blob_id).cloned()
    }

    pub(crate) fn upload_blob(&self, bytes: Vec<u8>) -> Option<BlobId> {
        let mut guard = self.state.lock().ok()?;
        let id = blob(&guard.alloc("blob-up"));
        guard.blobs.insert(id.clone(), bytes);
        Some(id)
    }
}

fn mb(raw: &str) -> MailboxId {
    MailboxId::new(raw).expect("static mock mailbox id is non-empty")
}

fn pid(raw: &str) -> ProviderId {
    ProviderId::new(raw).expect("static mock provider id is non-empty")
}

fn thr(raw: &str) -> ThreadId {
    ThreadId::new(raw).expect("static mock thread id is non-empty")
}

fn blob(raw: &str) -> BlobId {
    BlobId::new(raw).expect("static mock blob id is non-empty")
}

fn ts(raw: &str) -> Timestamp {
    raw.parse().expect("static mock RFC 3339 timestamp")
}
