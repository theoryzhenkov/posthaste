//! Unit tests for the five pure kernel transactions (`user`, `ingest`, `claim`,
//! `settle`, `restart`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use posthaste_algebra::{
    CompleteIdSet, Delta, Entry, Fact, MessageState, Origin, Patch, RemoveAbsent, Version,
};
use posthaste_kernel::{
    claim, ingest, restart, settle, user, ClaimInput, Config, IngestInput, JournalWrite,
    RestartInput, SettleInput, UserEvent, UserInput, UserRejection,
};
use posthaste_planner::mailbox::{MailboxOp, MailboxRequest};
use posthaste_planner::{PatchRow, PatchWrite, Retirement};
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, Listing, MailboxMeta, MailboxRequestId, MessageMeta,
    Opaque, Outcome, Promises, SendOutcome, Tier, Unsent,
};
use posthaste_send::{compose, Authored, Entity, Event, Hold, SendState, When, Write};
use posthaste_vocab::{
    Backoff, BlobId, Clocks, Instant, LocalId, MailboxId, MessageIdHeader, MessageRef, ProviderId,
    ThreadId, Timestamp,
};

fn pid(s: &str) -> ProviderId {
    ProviderId::new(s).unwrap()
}

fn lid(s: &str) -> LocalId {
    LocalId::new(s).unwrap()
}

fn mb(s: &str) -> MailboxId {
    MailboxId::new(s).unwrap()
}

fn clocks(secs: u64) -> Clocks {
    Clocks {
        mono: Instant::ZERO.saturating_add(Duration::from_secs(secs)),
        wall: Timestamp::from_unix_timestamp(0).unwrap(),
    }
}

fn config(tier: Tier) -> Config {
    let backoff = Backoff {
        base: Duration::from_secs(1),
        max: Duration::from_secs(8),
    };
    Config {
        planner: posthaste_planner::Config {
            attempt_cap: 2,
            backoff,
            batch_limit: 4,
        },
        send: posthaste_send::Config {
            undo_window: Duration::from_secs(5),
            attempt_cap: 2,
            backoff,
        },
        tier,
    }
}

fn state(mailboxes: &[&str]) -> MessageState {
    MessageState {
        mailboxes: mailboxes.iter().map(|m| mb(m)).collect(),
        keywords: BTreeSet::new(),
    }
}

fn dummy_meta() -> MessageMeta {
    MessageMeta {
        subject: "s".into(),
        from: vec![],
        to: vec![],
        cc: vec![],
        bcc: vec![],
        reply_to: vec![],
        date: Timestamp::from_unix_timestamp(0).unwrap(),
        preview: String::new(),
        size: 0,
        has_attachment: false,
        thread_id: ThreadId::new("t1").unwrap(),
        blob_id: BlobId::new("b1").unwrap(),
        message_id: None,
        in_reply_to: None,
        authored_local_id: None,
    }
}

#[test]
fn user_routes_compose_and_rejects_duplicate() {
    let input = UserInput {
        messages: BTreeMap::new(),
        delivered: BTreeSet::new(),
        mailboxes: BTreeSet::new(),
        requests: BTreeMap::new(),
        rows: BTreeMap::new(),
        authored: None,
        next_order: 1,
        next_request: MailboxRequestId(1),
    };
    let cfg = config(Tier::Versioned);
    let out = user(
        &input,
        UserEvent::Compose {
            local: lid("l1"),
            content: Content::default(),
        },
        &cfg,
        &clocks(0),
    )
    .unwrap();
    assert_eq!(out.authored.len(), 1);

    let mut dup = input;
    dup.authored = Some(compose(lid("l1"), Content::default()));
    let err = user(
        &dup,
        UserEvent::Compose {
            local: lid("l1"),
            content: Content::default(),
        },
        &cfg,
        &clocks(0),
    );
    assert_eq!(err, Err(UserRejection::AlreadyComposed));
}

#[test]
fn ingest_restamps_linearizable_and_dedups_metas() {
    let m1 = pid("m1");
    let m2 = pid("m2");
    let input = IngestInput {
        messages: BTreeMap::from([
            (
                m1.clone(),
                Entry::Present {
                    value: state(&["inbox"]),
                    version: Version(1),
                    origin: Origin::Fact,
                },
            ),
            (
                m2.clone(),
                Entry::Present {
                    value: state(&["inbox"]),
                    version: Version(1),
                    origin: Origin::Fact,
                },
            ),
        ]),
        mailboxes: BTreeMap::new(),
        stored_metas: BTreeSet::from([m1.clone()]),
        checkpoint: Some(Checkpoint {
            provider: Opaque("p1".into()),
            seq: 4,
        }),
    };
    let chunk = Chunk {
        messages: vec![Fact::Present {
            id: m1.clone(),
            value: state(&["arch"]),
            version: Version(0),
        }],
        mailboxes: vec![],
        metas: vec![(m1.clone(), dummy_meta()), (m2.clone(), dummy_meta())],
        listing: Some(Listing {
            messages: RemoveAbsent {
                keep: CompleteIdSet::new(BTreeSet::from([m1.clone()])),
                as_of: Version(0),
            },
            mailboxes: RemoveAbsent {
                keep: CompleteIdSet::new(BTreeSet::new()),
                as_of: Version(0),
            },
        }),
        checkpoint: Checkpoint {
            provider: Opaque("p2".into()),
            seq: 0,
        },
        more: false,
    };
    let promises = Promises {
        tier: Tier::Linearizable,
        max_batch: 10,
    };

    let out = ingest(&input, &chunk, &promises);
    assert_eq!(
        out.messages.get(&m1),
        Some(&Entry::Present {
            value: state(&["arch"]),
            version: Version(5),
            origin: Origin::Fact,
        })
    );
    assert_eq!(
        out.messages.get(&m2),
        Some(&Entry::Gone {
            version: Version(5)
        })
    );
    assert_eq!(out.metas.len(), 1);
    assert_eq!(out.metas[0].0, m2);
    assert_eq!(
        out.checkpoint,
        Some(Checkpoint {
            provider: Opaque("p2".into()),
            seq: 5,
        })
    );
}

#[test]
fn claim_enforces_unit_order_and_rekeys_adopted_patches() {
    let l1 = lid("l1");
    let l2 = lid("l2");
    let s1 = pid("s1");
    let m1 = pid("m1");
    let due_send = Authored {
        local: l1.clone(),
        content: Content::default(),
        rev: posthaste_send::Rev(1),
        send: SendState::Held {
            due: Hold::Monotonic(clocks(0).mono),
            attempt: 0,
        },
    };
    let delivered = Authored {
        local: l2.clone(),
        content: Content::default(),
        rev: posthaste_send::Rev(1),
        send: SendState::Delivered,
    };
    let req_id = MailboxRequestId(1);
    let authored_patch = PatchRow {
        target: MessageRef::Authored(l2.clone()),
        patch: Patch::Change(Delta::adding(state(&["arch"]))),
        attempts: 0,
        not_before: None,
        order: 1,
        unconfirmed: false,
    };
    let remote_patch = PatchRow {
        target: MessageRef::Remote(m1.clone()),
        patch: Patch::Change(Delta::adding(state(&["arch"]))),
        attempts: 0,
        not_before: Some(clocks(10).mono),
        order: 2,
        unconfirmed: false,
    };
    let input = ClaimInput {
        journal: None,
        entities: vec![
            Entity {
                authored: due_send,
                sent_copy: None,
            },
            Entity {
                authored: delivered,
                sent_copy: Some(s1.clone()),
            },
        ],
        requests: BTreeMap::from([(
            req_id,
            MailboxRequest {
                request: req_id,
                op: MailboxOp::Create {
                    parent: None,
                    name: "Work".into(),
                },
                attempts: 0,
                not_before: None,
            },
        )]),
        rows: BTreeMap::from([
            (authored_patch.target.clone(), authored_patch),
            (remote_patch.target.clone(), remote_patch),
        ]),
        messages: BTreeMap::from([(s1.clone(), state(&["sent"])), (m1, state(&["inbox"]))]),
    };

    let out = claim(&input, &config(Tier::Versioned), &clocks(1));
    // Send beats mailbox and patch units.
    assert!(matches!(
        out.journal,
        JournalWrite::Claim(Command::Send { ref local, .. }) if *local == l1
    ));
    // Delivered authored message with Sent copy retired and its patch rekeyed to `s1`.
    assert!(out.authored.iter().any(|w| matches!(
        w,
        Write::Remove { local, .. } if *local == l2
    )));
    assert!(out.patches.iter().any(|w| matches!(
        w,
        PatchWrite::Delete(MessageRef::Authored(local), Retirement::Rekeyed) if *local == l2
    )));
    assert!(out.patches.iter().any(|w| matches!(
        w,
        PatchWrite::Upsert(row) if row.target == MessageRef::Remote(s1.clone())
    )));
    assert_eq!(out.deadline, Some(clocks(10).mono));
}

#[test]
fn settle_unsent_reverts_and_unknown_send_wants_pull() {
    let l1 = lid("l1");
    let sending = Authored {
        local: l1.clone(),
        content: Content::default(),
        rev: posthaste_send::Rev(1),
        send: SendState::Sending { attempt: 1 },
    };
    let cmd = Command::Send {
        local: l1.clone(),
        message_id: MessageIdHeader::from_local(&l1),
        content: Content::default(),
    };
    let input = SettleInput {
        authored: Some(sending),
        ..SettleInput::default()
    };
    let cfg = config(Tier::Versioned);

    let reverted = settle(&input, &cmd, Err(Unsent), &cfg, &clocks(2), Version(2));
    assert_eq!(reverted.journal, JournalWrite::Clear);
    assert!(!reverted.pull_wanted);
    assert!(matches!(
        &reverted.authored[..],
        [Write::Upsert(Authored {
            send: SendState::Held { attempt: 0, .. },
            ..
        })]
    ));

    let unknown = settle(
        &input,
        &cmd,
        Ok(Outcome::Send(SendOutcome::Unknown)),
        &cfg,
        &clocks(2),
        Version(2),
    );
    assert_eq!(unknown.journal, JournalWrite::Clear);
    assert!(unknown.pull_wanted);
    assert!(matches!(
        &unknown.authored[..],
        [Write::Upsert(Authored {
            send: SendState::Uncertain,
            ..
        })]
    ));
}

#[test]
fn settle_linearizable_advances_checkpoint_on_write_through() {
    let id = mb("m1");
    let req_id = MailboxRequestId(1);
    let cmd = Command::CreateMailbox {
        request: req_id,
        parent: None,
        name: "Work".into(),
    };
    let input = SettleInput {
        requests: BTreeMap::from([(
            req_id,
            MailboxRequest {
                request: req_id,
                op: MailboxOp::Create {
                    parent: None,
                    name: "Work".into(),
                },
                attempts: 0,
                not_before: None,
            },
        )]),
        checkpoint: Some(Checkpoint {
            provider: Opaque("p1".into()),
            seq: 3,
        }),
        ..SettleInput::default()
    };
    let fact = Fact::Present {
        id: id.clone(),
        value: MailboxMeta {
            name: "Work".into(),
            parent: None,
            role: None,
        },
        version: Version(0),
    };
    let out = settle(
        &input,
        &cmd,
        Ok(Outcome::Mailbox(posthaste_port::MailboxOutcome::Applied(
            fact,
        ))),
        &config(Tier::Linearizable),
        &clocks(1),
        Version(4),
    );
    assert_eq!(out.checkpoint.as_ref().map(|c| c.seq), Some(4));
    assert!(out.mailboxes.contains_key(&id));
}

#[test]
fn restart_settles_journal_unknown_rearms_deadlines_and_wants_pull() {
    let l1 = lid("l1");
    let l2 = lid("l2");
    let sending = Authored {
        local: l1.clone(),
        content: Content::default(),
        rev: posthaste_send::Rev(1),
        send: SendState::Sending { attempt: 1 },
    };
    let held = Authored {
        local: l2.clone(),
        content: Content::default(),
        rev: posthaste_send::Rev(1),
        send: SendState::Held {
            due: Hold::Monotonic(clocks(99).mono),
            attempt: 0,
        },
    };
    let cmd = Command::Send {
        local: l1.clone(),
        message_id: MessageIdHeader::from_local(&l1),
        content: Content::default(),
    };
    let input = RestartInput {
        journal: Some(cmd),
        authored: vec![sending, held],
        ..RestartInput::default()
    };

    let out = restart(&input, &config(Tier::Versioned), &clocks(0));
    assert_eq!(out.journal, JournalWrite::Clear);
    assert!(out.pull_wanted);
    assert!(out.authored.iter().any(|w| matches!(
        w,
        Write::Upsert(Authored { local, send: SendState::Uncertain, .. }) if *local == l1
    )));
    assert!(out.authored.iter().any(|w| matches!(
        w,
        Write::Upsert(Authored { local, send: SendState::Held { due: Hold::Monotonic(at), .. }, .. })
            if *local == l2 && *at == clocks(5).mono
    )));
}

#[test]
fn user_rejects_send_for_missing_authored_message() {
    let input = UserInput {
        messages: BTreeMap::new(),
        delivered: BTreeSet::new(),
        mailboxes: BTreeSet::new(),
        requests: BTreeMap::new(),
        rows: BTreeMap::new(),
        authored: None,
        next_order: 1,
        next_request: MailboxRequestId(1),
    };
    let err = user(
        &input,
        UserEvent::Send {
            local: lid("missing"),
            event: Event::Send { when: When::Now },
        },
        &config(Tier::Versioned),
        &clocks(0),
    );
    assert_eq!(err, Err(UserRejection::NoSuchMessage));
}
