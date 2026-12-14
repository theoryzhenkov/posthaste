//! Deterministic, offline workloads for profiling and benchmarking the
//! `posthaste-store` SQLite hot paths.
//!
//! Every workload drives the store through its public domain ports only, so the
//! profile binary (`posthaste-profile`), the Criterion timing benches, and the
//! iai-callgrind regression gate all share one source of truth. Fixtures are
//! fully synthetic and require no network or external services.

use std::collections::BTreeSet;

use posthaste_domain_model::{
    AccountId, ImapMailboxSyncState, ImapMessageLocation, ImapModSeq, ImapUid, ImapUidValidity,
    Keyword, MailboxId, MailboxRecord, MailboxRole, MessageId, MessagePage, MessageRecord,
    MessageSortField, MessageSummary, Recipient, SortDirection, SyncBatch, SyncCursor, SyncObject,
    ThreadId, Timestamp,
};
use posthaste_domain_service::{
    MessageDetailStore, MessageListStore, SmartMailboxStore, SourceProjectionStore, SyncWriteStore,
};
use posthaste_query_grammar::parse_query;
use posthaste_store::DatabaseStore;
use tempfile::TempDir;

/// Default mailbox population used by the standalone profile binary and the
/// Criterion benches. Large enough that query/search/ingest costs dominate the
/// per-iteration overhead, small enough to stay fast in CI.
pub const DEFAULT_MESSAGE_COUNT: usize = 5_000;
/// Number of UI/sync turns in the longer session workload.
pub const DEFAULT_SESSION_ROUNDS: usize = 25;
/// Messages touched by each synthetic incoming sync delta in the session loop.
pub const DEFAULT_SESSION_DELTA_MESSAGES: usize = 40;

const ACCOUNT: &str = "primary";
const SUBJECT_WORDS: &[&str] = &[
    "invoice", "meeting", "report", "launch", "budget", "review", "proposal", "reminder", "update",
    "draft",
];
const SENDERS: &[&str] = &["alice", "bob", "carol", "dave", "erin", "frank"];

/// A ready-to-drive store fixture. Holds the backing temp dir so it is cleaned
/// up when the fixture is dropped.
pub struct Fixture {
    pub store: DatabaseStore,
    pub account: AccountId,
    _temp: TempDir,
}

/// Generate `count` deterministic synthetic messages with varied subjects,
/// senders, bodies, and mailboxes so search/sort paths see realistic shapes.
pub fn synthetic_messages(count: usize) -> Vec<MessageRecord> {
    let thread_span = (count / 8).max(1);
    (0..count)
        .map(|i| {
            let word = SUBJECT_WORDS[i % SUBJECT_WORDS.len()];
            let sender = SENDERS[i % SENDERS.len()];
            let mailbox = if i % 4 == 0 { "archive" } else { "inbox" };
            MessageRecord {
                id: id::<MessageId>(format!("msg-{i:06}")),
                source_thread_id: id::<ThreadId>(format!("thread-{}", i % thread_span)),
                remote_blob_id: None,
                subject: Some(format!("{word} for project {} ({i})", i % 50)),
                from_name: Some(format!("{sender} example")),
                from_email: Some(format!("{sender}@example.test")),
                to: vec![Recipient {
                    name: Some("Inbox Owner".to_string()),
                    email: "owner@example.test".to_string(),
                }],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                preview: Some(format!("Preview for {word} message {i}.")),
                received_at: ts(format!(
                    "2026-{:02}-{:02}T{:02}:00:00Z",
                    (i % 12) + 1,
                    (i % 28) + 1,
                    i % 24
                )),
                has_attachment: i % 7 == 0,
                size: 1024 + (i as i64 % 4096),
                mailbox_ids: vec![id::<MailboxId>(mailbox)],
                keywords: if i % 3 == 0 {
                    BTreeSet::from([Keyword::SEEN])
                } else {
                    BTreeSet::new()
                },
                body_html: Some(format!(
                    "<p>{word} body for message {i}. Lorem ipsum dolor sit amet.</p>"
                )),
                body_text: Some(format!(
                    "{word} body for message {i}. Lorem ipsum dolor sit amet."
                )),
                raw_mime: None,
                rfc_message_id: Some(format!("<{i}@example.test>")),
                in_reply_to: None,
                references: Vec::new(),
                draft_id: None,
                list_unsubscribe: None,
            }
        })
        .collect()
}

fn mailboxes() -> Vec<MailboxRecord> {
    vec![
        MailboxRecord {
            id: id::<MailboxId>("inbox"),
            name: "Inbox".to_string(),
            role: Some(MailboxRole::Inbox),
            unread_emails: 0,
            total_emails: 0,
        },
        MailboxRecord {
            id: id::<MailboxId>("archive"),
            name: "Archive".to_string(),
            role: Some(MailboxRole::Archive),
            unread_emails: 0,
            total_emails: 0,
        },
    ]
}

/// Wrap `messages` in a full `SyncBatch` with the standard mailbox set and a
/// single message cursor.
pub fn sync_batch(messages: Vec<MessageRecord>) -> SyncBatch {
    SyncBatch {
        mailboxes: mailboxes(),
        messages,
        imap_mailbox_states: Vec::new(),
        imap_message_locations: Vec::new(),
        deleted_imap_message_locations: Vec::new(),
        deleted_mailbox_ids: Vec::new(),
        absence_deleted_imap_message_locations: Vec::new(),
        absence_deleted_message_ids: Vec::new(),
        deleted_message_ids: Vec::new(),
        replace_all_mailboxes: false,
        replace_all_messages: false,
        cursors: vec![SyncCursor {
            object_type: SyncObject::Message,
            state: "state-1".to_string(),
            updated_at: ts("2026-03-31T10:00:00Z"),
        }],
    }
}

/// Open a fresh, empty store in a throwaway temp dir with the source projection
/// already registered (apply/query both expect a known source).
pub fn open_empty() -> Fixture {
    let temp = TempDir::new().expect("create temp dir");
    let store = DatabaseStore::open(temp.path().join("mail.sqlite"), temp.path().join("data"))
        .expect("open store");
    let account = id::<AccountId>(ACCOUNT);
    store
        .upsert_source_projection(&account, "Primary")
        .expect("seed source projection");
    Fixture {
        store,
        account,
        _temp: temp,
    }
}

/// Open a store pre-seeded with `count` synthetic messages.
pub fn open_seeded(count: usize) -> Fixture {
    let fixture = open_empty();
    fixture
        .store
        .apply_sync_batch(
            &posthaste_domain_service::BaseWrite::legacy("bench base seed"),
            &fixture.account,
            &sync_batch(synthetic_messages(count)),
        )
        .expect("seed messages");
    fixture
}

/// Like [`synthetic_messages`], but every `has_attachment` message carries a
/// large, inline-image-shaped `body_html`/`body_text` — the realistic shape of
/// an email with attachments, where the body holds base64 inline parts. This is
/// what makes a full message-detail read expensive, and it is the cohort the
/// mutation path silently pays for (see [`mutate_full_detail`]).
pub fn synthetic_messages_heavy(count: usize) -> Vec<MessageRecord> {
    // ~128 KiB of inline-image-shaped filler, only on attachment-bearing rows.
    let inline_blob = "A".repeat(128 * 1024);
    synthetic_messages(count)
        .into_iter()
        .map(|mut message| {
            if message.has_attachment {
                message.body_html = Some(format!(
                    "<p>See attached.</p><img src=\"data:image/png;base64,{inline_blob}\"/>"
                ));
                message.body_text = Some("See attached.\n".repeat(4096));
            }
            message
        })
        .collect()
}

/// Open a store pre-seeded with `count` messages where attachment-bearing rows
/// have large bodies ([`synthetic_messages_heavy`]).
pub fn open_seeded_heavy(count: usize) -> Fixture {
    let fixture = open_empty();
    fixture
        .store
        .apply_sync_batch(
            &posthaste_domain_service::BaseWrite::legacy("bench base seed"),
            &fixture.account,
            &sync_batch(synthetic_messages_heavy(count)),
        )
        .expect("seed messages");
    fixture
}

// --- Operations under profile -------------------------------------------------

/// Apply a pre-built batch into an existing fixture. Lets benches keep batch
/// construction out of the measured section.
pub fn apply_batch(fixture: &Fixture, batch: &SyncBatch) {
    fixture
        .store
        .apply_sync_batch(
            &posthaste_domain_service::BaseWrite::legacy("bench base seed"),
            &fixture.account,
            batch,
        )
        .expect("apply sync batch");
}

/// Ingest path: apply a single sync batch of `count` messages into a fresh store.
pub fn ingest(count: usize) {
    let fixture = open_empty();
    apply_batch(&fixture, &sync_batch(synthetic_messages(count)));
}

/// Query path: first page of the inbox, newest first.
pub fn list_inbox(fixture: &Fixture) -> MessagePage {
    fixture
        .store
        .list_message_page(
            &fixture.account,
            Some(&id::<MailboxId>("inbox")),
            50,
            None,
            MessageSortField::Date,
            SortDirection::Desc,
        )
        .expect("list inbox page")
}

/// Search path: a parsed smart-mailbox rule over the inbox.
pub fn search(fixture: &Fixture) -> MessagePage {
    let rule = parse_query("in:inbox subject:invoice").expect("parse query");
    fixture
        .store
        .query_message_page_by_rule(&rule, 50, None, MessageSortField::Date, SortDirection::Desc)
        .expect("rule query page")
}

/// Search path (FTS5 index): the prototype full-text index over header fields.
/// Compare against [`search`], which scans with `LIKE`/`lower()`.
pub fn fts_search(fixture: &Fixture) -> Vec<MessageSummary> {
    fixture
        .store
        .fts_search_messages(&fixture.account, "invoice", 50)
        .expect("fts search")
}

/// A full message-detail read paired with a state-assertion write. This was the
/// shape of the domain mutation path before the cost fix: every keyword/mailbox/
/// destroy op funnelled through `queue_then_emit_message_operation`, which read
/// the FULL detail — `body_html` + `body_text` + attachments — before the write,
/// so a mutation paid to materialize the whole body (dominant for attachment-
/// shaped messages with large inline bodies). The mutation path no longer reads
/// the body (it acknowledges via the appended event), so this workload now
/// isolates the standalone `get_message_detail` cost — the read-model tiering
/// target: profiling it over [`open_seeded_heavy`] shows how much a body read
/// costs, which any caller that reaches for full detail still pays.
pub fn mutate_full_detail(fixture: &Fixture, index: usize) {
    let id = id::<MessageId>(format!("msg-{index:06}"));
    let _ = fixture
        .store
        .get_message_detail(&fixture.account, &id)
        .expect("get message detail");
    overlay_flag_fold(fixture, &id);
}

/// Mutation path (NS1): fold a keyword flip into the OVERLAY plane — the
/// store write the mutation path performs now (base is sync's alone).
pub fn mutate(fixture: &Fixture, index: usize) {
    let id = id::<MessageId>(format!("msg-{index:06}"));
    overlay_flag_fold(fixture, &id);
}

/// Read base, flip `$flagged`, upsert the folded row into the overlay — the
/// NS1 mutation-path store write (`refresh_message_overlay`'s store half).
fn overlay_flag_fold(fixture: &Fixture, id: &MessageId) {
    use posthaste_domain_service::MessageOverlayStore;
    let mut record = fixture
        .store
        .read_base_message_record(&fixture.account, id)
        .expect("read base record")
        .expect("seeded message exists");
    if !record.keywords.remove(&Keyword::FLAGGED) {
        record.keywords.insert(Keyword::FLAGGED);
    }
    fixture
        .store
        .upsert_overlay_message(&fixture.account, &record)
        .expect("upsert overlay row");
}

/// Longer offline application loop: a user repeatedly opens an FTS-backed smart
/// mailbox while incremental sync/mutation traffic arrives in the same session.
///
/// The workload keeps message ids bounded (it updates existing rows rather than
/// growing the database forever), but exercises the combined hot paths that a
/// real session interleaves: FTS lookup + summary hydration, inbox listing,
/// keyword mutations, message upserts, and IMAP location/state writes.
pub fn session_loop(fixture: &Fixture, rounds: usize) {
    for round in 0..rounds {
        let _ = fts_search(fixture);
        let _ = list_inbox(fixture);
        mutate(fixture, round % DEFAULT_MESSAGE_COUNT);
        apply_batch(
            fixture,
            &session_delta_batch(round, DEFAULT_SESSION_DELTA_MESSAGES),
        );
    }
}

fn session_delta_batch(round: usize, count: usize) -> SyncBatch {
    let mut messages = synthetic_messages(count);
    for (offset, message) in messages.iter_mut().enumerate() {
        let index = (round * count + offset) % DEFAULT_MESSAGE_COUNT;
        message.id = id::<MessageId>(format!("msg-{index:06}"));
        message.source_thread_id = id::<ThreadId>(format!("thread-{}", index / 8));
        message.preview = Some(format!(
            "Session round {round} updated preview for message {index}."
        ));
        message.received_at = ts(format!(
            "2026-{:02}-{:02}T{:02}:30:00Z",
            (round % 12) + 1,
            (index % 28) + 1,
            index % 24
        ));
        if offset % 5 == 0 {
            message.keywords = BTreeSet::from([Keyword::SEEN, Keyword::FLAGGED]);
        }
    }

    let imap_message_locations = messages
        .iter()
        .enumerate()
        .map(|(offset, message)| ImapMessageLocation {
            message_id: message.id.clone(),
            mailbox_id: message.mailbox_ids[0].clone(),
            uid_validity: ImapUidValidity(42),
            uid: ImapUid((round * count + offset + 1) as u32),
            modseq: Some(ImapModSeq((round * count + offset + 1) as u64)),
            updated_at: ts(format!("2026-04-{:02}T10:00:00Z", (round % 28) + 1)),
        })
        .collect();

    SyncBatch {
        mailboxes: mailboxes(),
        messages,
        imap_mailbox_states: vec![
            ImapMailboxSyncState {
                mailbox_id: id::<MailboxId>("inbox"),
                mailbox_name: "Inbox".to_string(),
                uid_validity: ImapUidValidity(42),
                highest_uid: Some(ImapUid((round * count + count) as u32)),
                highest_modseq: Some(ImapModSeq((round * count + count) as u64)),
                partial_initial_uid: None,
                updated_at: ts(format!("2026-04-{:02}T10:00:00Z", (round % 28) + 1)),
            },
            ImapMailboxSyncState {
                mailbox_id: id::<MailboxId>("archive"),
                mailbox_name: "Archive".to_string(),
                uid_validity: ImapUidValidity(43),
                highest_uid: Some(ImapUid((round * count + count / 2) as u32)),
                highest_modseq: Some(ImapModSeq((round * count + count / 2) as u64)),
                partial_initial_uid: None,
                updated_at: ts(format!("2026-04-{:02}T10:00:00Z", (round % 28) + 1)),
            },
        ],
        imap_message_locations,
        deleted_imap_message_locations: Vec::new(),
        deleted_mailbox_ids: Vec::new(),
        absence_deleted_imap_message_locations: Vec::new(),
        absence_deleted_message_ids: Vec::new(),
        deleted_message_ids: Vec::new(),
        replace_all_mailboxes: false,
        replace_all_messages: false,
        cursors: vec![SyncCursor {
            object_type: SyncObject::Message,
            state: format!("session-state-{round}"),
            updated_at: ts(format!("2026-04-{:02}T10:00:00Z", (round % 28) + 1)),
        }],
    }
}

/// Builds a fixture id from a value that is non-empty by construction.
/// Parses a synthetic fixture timestamp; every caller formats a valid RFC 3339
/// literal.
fn ts(raw: impl AsRef<str>) -> Timestamp {
    raw.as_ref()
        .parse()
        .expect("synthetic timestamps are RFC 3339")
}

fn id<T>(raw: impl AsRef<str>) -> T
where
    T: for<'a> TryFrom<&'a str, Error = posthaste_domain_model::EmptyId>,
{
    T::try_from(raw.as_ref()).expect("fixture ids are non-empty")
}
