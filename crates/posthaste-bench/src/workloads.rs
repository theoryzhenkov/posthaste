//! Deterministic, offline workloads for profiling and benchmarking the mail
//! kernel's SQLite store (`posthaste-kernel-store`) hot paths.
//!
//! Every workload drives the store through its public transactions and view
//! reads only — ingest (the applier), the stateless view queries, and the
//! user / claim / settle transactions of the patch and authored planes — so
//! the profile binary (`posthaste-profile`), the Criterion timing benches, and
//! the iai-callgrind regression gate all share one source of truth. Fixtures
//! are fully synthetic and require no network or external services: the
//! provider is played by the workload itself, which answers each claimed
//! command with an `Applied` / `Accepted` outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_kernel::{Config, UserEvent};
use posthaste_kernel_store::{KernelStore, ViewMailbox};
use posthaste_planner::UserChange;
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ItemOutcome, MailboxMeta, MessageMeta, Opaque, Outcome,
    Promises, SendOutcome, Tier,
};
use posthaste_send::{Event, When};
use posthaste_vocab::{
    AccountId, Backoff, BlobId, Clocks, EmptyId, Instant, Keyword, LocalId, MailboxId, MailboxRole,
    MessageIdHeader, MessageRef, ProviderId, ThreadId, Timestamp,
};
use tempfile::TempDir;

/// Default mailbox population used by the standalone profile binary and the
/// Criterion benches. Large enough that view/ingest costs dominate the
/// per-iteration overhead, small enough to stay fast in CI.
pub const DEFAULT_MESSAGE_COUNT: usize = 5_000;
/// Number of UI/sync turns in the longer session workload.
pub const DEFAULT_SESSION_ROUNDS: usize = 25;
/// Messages touched by each synthetic incoming pull delta in the session loop.
pub const DEFAULT_SESSION_DELTA_MESSAGES: usize = 40;
/// Point reads per [`view_window`]: one screenful of message rows.
pub const VIEW_WINDOW: usize = 50;

const ACCOUNT: &str = "primary";
const INBOX: &str = "inbox";
const ARCHIVE: &str = "archive";
const SENT: &str = "sent";
const SUBJECT_WORDS: &[&str] = &[
    "invoice", "meeting", "report", "launch", "budget", "review", "proposal", "reminder", "update",
    "draft",
];
const SENDERS: &[&str] = &["alice", "bob", "carol", "dave", "erin", "frank"];

/// The version every seeded fact carries; later facts and write-throughs take
/// strictly higher ones from [`Fixture::next_version`].
const SEED_VERSION: u64 = 1;

/// The synthetic provider is in the versioned tier (as Gmail and JMAP are):
/// every fact and every `Applied` outcome carries the provider's own version.
const PROMISES: Promises = Promises {
    tier: Tier::Versioned,
    max_batch: 64,
};

/// The shell's numbers for every kernel transaction the workloads run.
fn config() -> Config {
    let backoff = Backoff {
        base: Duration::from_secs(2),
        max: Duration::from_secs(60),
    };
    Config {
        planner: posthaste_planner::Config {
            attempt_cap: 5,
            backoff,
            batch_limit: PROMISES.max_batch,
        },
        send: posthaste_send::Config {
            undo_window: Duration::ZERO,
            attempt_cap: 3,
            backoff,
        },
        tier: PROMISES.tier,
    }
}

/// A ready-to-drive kernel store fixture. Holds the backing temp dir so it is
/// cleaned up when the fixture is dropped. The store is file-backed (WAL, with
/// the separate read-only view connection), as in the app.
pub struct Fixture {
    pub store: KernelStore,
    pub account: AccountId,
    /// The synthetic provider's version counter (a `MODSEQ` stand-in).
    version: AtomicU64,
    /// The shell's monotonic clock, advanced one tick per transaction.
    tick: AtomicU64,
    /// Mints the `LocalId` of each authored message.
    composed: AtomicU64,
    _temp: TempDir,
}

impl Fixture {
    /// The next provider version: strictly above every version handed out so
    /// far, so the fact or write-through carrying it always merges.
    fn next_version(&self) -> u64 {
        self.version.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The stamp of one transaction. Deterministic: no wall clock is read.
    fn now(&self) -> Clocks {
        Clocks {
            mono: Instant::from_nanos(self.tick.fetch_add(1, Ordering::Relaxed) + 1),
            wall: Timestamp::UNIX_EPOCH,
        }
    }
}

fn mailbox_facts(version: u64) -> Vec<Fact<MailboxId, MailboxMeta>> {
    [
        (INBOX, "Inbox", MailboxRole::Inbox),
        (ARCHIVE, "Archive", MailboxRole::Archive),
        (SENT, "Sent", MailboxRole::Sent),
    ]
    .into_iter()
    .map(|(mailbox, name, role)| Fact::Present {
        id: id::<MailboxId>(mailbox),
        value: MailboxMeta {
            name: name.to_string(),
            parent: None,
            role: Some(role),
        },
        version: Version(version),
    })
    .collect()
}

fn message_id(index: usize) -> ProviderId {
    id::<ProviderId>(format!("msg-{index:06}"))
}

/// The deterministic state and meta of synthetic message `index`, with varied
/// subjects, senders, mailboxes, and keywords so view paths see realistic
/// shapes.
fn synthetic_message(index: usize, thread_span: usize) -> (MessageState, MessageMeta) {
    let word = SUBJECT_WORDS[index % SUBJECT_WORDS.len()];
    let sender = SENDERS[index % SENDERS.len()];
    let mailbox = if index.is_multiple_of(4) {
        ARCHIVE
    } else {
        INBOX
    };
    let state = MessageState {
        mailboxes: BTreeSet::from([id::<MailboxId>(mailbox)]),
        keywords: if index.is_multiple_of(3) {
            BTreeSet::from([Keyword::SEEN])
        } else {
            BTreeSet::new()
        },
    };
    let meta = MessageMeta {
        subject: format!("{word} for project {} ({index})", index % 50),
        from: vec![format!("{sender} example <{sender}@example.test>")],
        to: vec!["Inbox Owner <owner@example.test>".to_string()],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        date: ts(format!(
            "2026-{:02}-{:02}T{:02}:00:00Z",
            (index % 12) + 1,
            (index % 28) + 1,
            index % 24
        )),
        preview: format!("Preview for {word} message {index}."),
        size: 1024 + (index as u64 % 4096),
        has_attachment: index.is_multiple_of(7),
        thread_id: id::<ThreadId>(format!("thread-{}", index % thread_span)),
        blob_id: id::<BlobId>(format!("blob-{index:06}")),
        message_id: Some(format!("{index}@example.test")),
        in_reply_to: None,
        authored_local_id: None,
    };
    (state, meta)
}

/// One pull's worth of `count` deterministic synthetic messages (with their
/// metas) plus the standard mailbox set, as a first chunk at the seed version.
pub fn synthetic_chunk(count: usize) -> Chunk {
    let thread_span = (count / 8).max(1);
    let mut messages = Vec::with_capacity(count);
    let mut metas = Vec::with_capacity(count);
    for index in 0..count {
        let (state, meta) = synthetic_message(index, thread_span);
        messages.push(Fact::Present {
            id: message_id(index),
            value: state,
            version: Version(SEED_VERSION),
        });
        metas.push((message_id(index), meta));
    }
    Chunk {
        messages,
        mailboxes: mailbox_facts(SEED_VERSION),
        metas,
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("state-1".to_string()),
            seq: SEED_VERSION,
        },
        more: false,
    }
}

/// Open a fresh, empty kernel store in a throwaway temp dir.
pub fn open_empty() -> Fixture {
    let temp = TempDir::new().expect("create temp dir");
    let (store, _outcome) =
        KernelStore::open(temp.path().join("kernel.sqlite")).expect("open kernel store");
    Fixture {
        store,
        account: id::<AccountId>(ACCOUNT),
        version: AtomicU64::new(SEED_VERSION),
        tick: AtomicU64::new(0),
        composed: AtomicU64::new(0),
        _temp: temp,
    }
}

/// Open a store whose base plane is pre-seeded with `count` synthetic
/// messages.
pub fn open_seeded(count: usize) -> Fixture {
    let fixture = open_empty();
    apply_chunk(&fixture, &synthetic_chunk(count));
    fixture
}

// --- Operations under profile -------------------------------------------------

/// Ingest a pre-built chunk into an existing fixture (`KernelStore::run_ingest`,
/// the applier). Lets benches keep chunk construction out of the measured
/// section.
pub fn apply_chunk(fixture: &Fixture, chunk: &Chunk) {
    fixture
        .store
        .run_ingest(&fixture.account, chunk, &PROMISES)
        .expect("ingest chunk");
}

/// Ingest path: apply a single chunk of `count` messages into a fresh store.
pub fn ingest(count: usize) {
    let fixture = open_empty();
    apply_chunk(&fixture, &synthetic_chunk(count));
}

/// View path (whole account): the effective state of every visible message,
/// computed by the stateless `view_messages` / `view_message_mailboxes` /
/// `view_message_keywords` SQL over base and the patch plane.
pub fn view_all(fixture: &Fixture) -> BTreeMap<ProviderId, MessageState> {
    fixture
        .store
        .view_all_messages(&fixture.account)
        .expect("view all messages")
}

/// View path (point reads): the effective state of one screenful
/// ([`VIEW_WINDOW`]) of consecutive messages starting at `start`. Returns how
/// many were visible.
pub fn view_window(fixture: &Fixture, start: usize) -> usize {
    (start..start + VIEW_WINDOW)
        .filter(|index| {
            fixture
                .store
                .view_message(&fixture.account, &message_id(*index))
                .expect("view message")
                .is_some()
        })
        .count()
}

/// View path (sidebar): the mailbox list with pending requests reflected and
/// the live per-mailbox message counts.
pub fn mailbox_overview(fixture: &Fixture) -> (Vec<ViewMailbox>, BTreeMap<MailboxId, u64>) {
    let mailboxes = fixture
        .store
        .view_mailboxes(&fixture.account)
        .expect("view mailboxes");
    let counts = fixture
        .store
        .view_mailbox_counts(&fixture.account)
        .expect("view mailbox counts");
    (mailboxes, counts)
}

/// Mutation path (optimistic half): read message `index`'s effective state and
/// flip `$flagged` with one `user` transaction, which composes the delta into
/// the message's patch row. Nothing is pushed: the view shows the flip through
/// the patch plane alone. See [`push`] for the provider half.
pub fn mutate(fixture: &Fixture, index: usize) {
    let target = message_id(index);
    let flagged = fixture
        .store
        .view_message(&fixture.account, &target)
        .expect("view message")
        .expect("seeded message is visible")
        .keywords
        .contains(&Keyword::FLAGGED);
    let flag = MessageState {
        mailboxes: BTreeSet::new(),
        keywords: BTreeSet::from([Keyword::FLAGGED]),
    };
    let delta = if flagged {
        Delta::removing(flag)
    } else {
        Delta::adding(flag)
    };
    fixture
        .store
        .run_user(
            &fixture.account,
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Remote(target)],
                delta,
            }),
            &config(),
            &fixture.now(),
        )
        .expect("user change");
}

/// Mutation path (provider half): run claim -> settle until the kernel has no
/// command left, answering each claimed command as a provider that applied it
/// (`Applied` at a fresh version for every message of a `Change`/`Destroy`,
/// `Accepted` for a `Send`). Each settle writes the change through to base and
/// retires the patch rows it satisfied. Returns the number of commands settled.
pub fn push(fixture: &Fixture) -> usize {
    let config = config();
    let mut settled = 0;
    loop {
        let claim = fixture
            .store
            .run_claim(&fixture.account, &config, &fixture.now())
            .expect("claim");
        let Some(command) = claim.command else {
            return settled;
        };
        let outcome = match &command {
            Command::Change { messages, .. } | Command::Destroy { messages } => {
                let version = Some(Version(fixture.next_version()));
                Outcome::Items(
                    messages
                        .iter()
                        .map(|message| (message.clone(), ItemOutcome::Applied { version }))
                        .collect(),
                )
            }
            Command::Send { .. } => Outcome::Send(SendOutcome::Accepted),
            Command::CreateMailbox { .. }
            | Command::RenameMailbox { .. }
            | Command::DeleteMailbox { .. } => {
                unreachable!("the workloads make no mailbox requests")
            }
        };
        fixture
            .store
            .run_settle(
                &fixture.account,
                &command,
                Ok(outcome),
                &config,
                &fixture.now(),
            )
            .expect("settle");
        settled += 1;
    }
}

/// Full mutation round trip: [`mutate`] then [`push`] — patch compose, claim,
/// settle with write-through, and patch retirement.
pub fn mutate_and_push(fixture: &Fixture, index: usize) {
    mutate(fixture, index);
    push(fixture);
}

/// Authored-mail lifecycle: compose a message, ask to send it now, let the
/// send claim and settle `Accepted`, ingest the Sent copy the provider then
/// shows (matched by exact `Message-ID`), and run the claim that adopts the
/// copy and retires the authored entity. Each call adds one Sent message to
/// base.
pub fn send_cycle(fixture: &Fixture) {
    let config = config();
    let sequence = fixture.composed.fetch_add(1, Ordering::Relaxed);
    let local = id::<LocalId>(format!("local-{sequence:06}"));
    let subject = format!("Authored message {sequence}");
    for event in [
        UserEvent::Compose {
            local: local.clone(),
            content: Content {
                to: vec!["owner@example.test".to_string()],
                subject: subject.clone(),
                body: "Authored body. Lorem ipsum dolor sit amet.".to_string(),
                ..Content::default()
            },
        },
        UserEvent::Send {
            local: local.clone(),
            event: Event::Send { when: When::Now },
        },
    ] {
        fixture
            .store
            .run_user(&fixture.account, event, &config, &fixture.now())
            .expect("authored user event");
    }
    // Claim + settle the Send: the entity is now Delivered.
    push(fixture);

    // The provider shows the Sent copy on the next pull.
    let version = fixture.next_version();
    let copy = id::<ProviderId>(format!("sent-{sequence:06}"));
    let chunk = Chunk {
        messages: vec![Fact::Present {
            id: copy.clone(),
            value: MessageState {
                mailboxes: BTreeSet::from([id::<MailboxId>(SENT)]),
                keywords: BTreeSet::from([Keyword::SEEN]),
            },
            version: Version(version),
        }],
        mailboxes: Vec::new(),
        metas: vec![(
            copy,
            MessageMeta {
                subject,
                from: vec!["Inbox Owner <owner@example.test>".to_string()],
                to: vec!["owner@example.test".to_string()],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                date: Timestamp::UNIX_EPOCH,
                preview: "Authored body.".to_string(),
                size: 512,
                has_attachment: false,
                thread_id: id::<ThreadId>(format!("thread-sent-{sequence}")),
                blob_id: id::<BlobId>(format!("blob-sent-{sequence:06}")),
                message_id: Some(MessageIdHeader::from_local(&local).normalized().to_string()),
                in_reply_to: None,
                authored_local_id: None,
            },
        )],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque(format!("sent-state-{version}")),
            seq: version,
        },
        more: false,
    };
    apply_chunk(fixture, &chunk);
    // The claim sees the copy as delivery evidence and retires the entity.
    push(fixture);
}

/// Longer offline application loop: a user repeatedly reads the sidebar and a
/// screenful of messages while mutations are pushed and incremental pull
/// deltas arrive in the same session.
///
/// The workload keeps message ids bounded (deltas update existing messages
/// rather than growing the database forever), but exercises the combined hot
/// paths a real session interleaves: view reads, patch compose, claim/settle
/// with write-through, and delta ingest.
pub fn session_loop(fixture: &Fixture, rounds: usize) {
    for round in 0..rounds {
        let _ = mailbox_overview(fixture);
        let _ = view_window(
            fixture,
            (round * VIEW_WINDOW) % (DEFAULT_MESSAGE_COUNT - VIEW_WINDOW),
        );
        mutate_and_push(fixture, round % DEFAULT_MESSAGE_COUNT);
        apply_chunk(
            fixture,
            &session_delta_chunk(fixture, round, DEFAULT_SESSION_DELTA_MESSAGES),
        );
    }
}

/// A pull delta touching `count` existing messages: each takes a fresh
/// provider version, every fifth becomes read + flagged, and every eighth
/// moves between inbox and archive. Metas are re-sent (as an adapter does) and
/// skipped by the applier, which stores a meta once.
fn session_delta_chunk(fixture: &Fixture, round: usize, count: usize) -> Chunk {
    let version = fixture.next_version();
    let thread_span = (DEFAULT_MESSAGE_COUNT / 8).max(1);
    let mut messages = Vec::with_capacity(count);
    let mut metas = Vec::with_capacity(count);
    for offset in 0..count {
        let index = (round * count + offset) % DEFAULT_MESSAGE_COUNT;
        let (mut state, meta) = synthetic_message(index, thread_span);
        if offset.is_multiple_of(5) {
            state.keywords = BTreeSet::from([Keyword::SEEN, Keyword::FLAGGED]);
        }
        if offset.is_multiple_of(8) {
            let moved = if (round + index).is_multiple_of(2) {
                ARCHIVE
            } else {
                INBOX
            };
            state.mailboxes = BTreeSet::from([id::<MailboxId>(moved)]);
        }
        messages.push(Fact::Present {
            id: message_id(index),
            value: state,
            version: Version(version),
        });
        metas.push((message_id(index), meta));
    }
    Chunk {
        messages,
        mailboxes: Vec::new(),
        metas,
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque(format!("session-state-{round}")),
            seq: version,
        },
        more: false,
    }
}

/// Parses a synthetic fixture timestamp; every caller formats a valid RFC 3339
/// literal.
fn ts(raw: impl AsRef<str>) -> Timestamp {
    raw.as_ref()
        .parse()
        .expect("synthetic timestamps are RFC 3339")
}

/// Builds a fixture id from a value that is non-empty by construction.
fn id<T>(raw: impl AsRef<str>) -> T
where
    T: for<'a> TryFrom<&'a str, Error = EmptyId>,
{
    T::try_from(raw.as_ref()).expect("fixture ids are non-empty")
}

#[cfg(test)]
mod tests {
    use super::*;

    const COUNT: usize = 200;

    fn flagged(fixture: &Fixture, index: usize) -> bool {
        fixture
            .store
            .view_message(&fixture.account, &message_id(index))
            .expect("view message")
            .expect("message is visible")
            .keywords
            .contains(&Keyword::FLAGGED)
    }

    fn pending(fixture: &Fixture) -> usize {
        fixture
            .store
            .pending_patches(&fixture.account)
            .expect("pending patches")
            .len()
    }

    #[test]
    fn seeding_lands_every_message_and_mailbox_in_the_view() {
        let fixture = open_seeded(COUNT);

        assert_eq!(view_all(&fixture).len(), COUNT);
        assert_eq!(view_window(&fixture, 0), VIEW_WINDOW);
        let (mailboxes, counts) = mailbox_overview(&fixture);
        assert_eq!(mailboxes.len(), 3);
        assert_eq!(counts.values().sum::<u64>(), COUNT as u64);
        assert_eq!(counts[&id::<MailboxId>(ARCHIVE)], (COUNT / 4) as u64);
    }

    #[test]
    fn mutate_shows_through_the_patch_plane_and_push_writes_it_through() {
        let fixture = open_seeded(COUNT);
        assert!(!flagged(&fixture, 1));

        mutate(&fixture, 1);
        assert!(flagged(&fixture, 1), "the view applies the pending patch");
        assert_eq!(pending(&fixture), 1);

        assert_eq!(push(&fixture), 1, "one command is claimed and settled");
        assert_eq!(pending(&fixture), 0, "the applied patch retired");
        assert!(flagged(&fixture, 1), "base shows the write-through");

        // The flip is a real toggle, and stays one across repeated round trips.
        mutate_and_push(&fixture, 1);
        assert!(!flagged(&fixture, 1));
        assert_eq!(pending(&fixture), 0);
    }

    #[test]
    fn send_cycle_retires_the_authored_message_onto_its_sent_copy() {
        let fixture = open_seeded(COUNT);

        send_cycle(&fixture);
        send_cycle(&fixture);

        assert!(
            fixture
                .store
                .authored_messages(&fixture.account)
                .expect("authored messages")
                .is_empty(),
            "every sent message was adopted by its Sent copy"
        );
        let (_, counts) = mailbox_overview(&fixture);
        assert_eq!(counts[&id::<MailboxId>(SENT)], 2);
        assert_eq!(view_all(&fixture).len(), COUNT + 2);
    }

    #[test]
    fn session_loop_leaves_no_pending_work_and_keeps_the_population_bounded() {
        let fixture = open_seeded(DEFAULT_MESSAGE_COUNT);

        session_loop(&fixture, 3);

        assert_eq!(pending(&fixture), 0);
        assert!(fixture
            .store
            .journal(&fixture.account)
            .expect("journal")
            .is_none());
        assert_eq!(view_all(&fixture).len(), DEFAULT_MESSAGE_COUNT);
        assert!(
            fixture
                .store
                .notices(&fixture.account)
                .expect("notices")
                .is_empty(),
            "no change is refused by the synthetic provider"
        );
    }
}
