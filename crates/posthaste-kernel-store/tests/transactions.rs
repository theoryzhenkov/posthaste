//! End-to-end tests of all five SQLite transactions: `run_user`, `run_ingest`,
//! `run_claim`, `run_settle`, and `run_restart`.

use std::collections::BTreeSet;
use std::time::Duration;

use posthaste_algebra::{CompleteIdSet, Delta, Fact, MessageState, RemoveAbsent, Version};
use posthaste_kernel::{Config, UserEvent};
use posthaste_kernel_store::{KernelStore, MailboxPending, UserError};
use posthaste_planner::mailbox::MailboxOp;
use posthaste_planner::UserChange;
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ItemOutcome, Listing, MailboxMeta, MailboxOutcome,
    MessageMeta, Opaque, Outcome, Promises, SendOutcome, Tier, Unsent,
};
use posthaste_send::{Event, SendState, When};
use posthaste_vocab::{
    AccountId, Backoff, BlobId, Clocks, Instant, Keyword, LocalId, MailboxId, MailboxRole,
    MessageIdHeader, MessageRef, ProviderId, SystemKeyword, ThreadId, Timestamp,
};

fn acc() -> AccountId {
    AccountId::new("a1").unwrap()
}

fn pid(s: &str) -> ProviderId {
    ProviderId::new(s).unwrap()
}

fn lid(s: &str) -> LocalId {
    LocalId::new(s).unwrap()
}

fn mb(s: &str) -> MailboxId {
    MailboxId::new(s).unwrap()
}

fn kw_seen() -> Keyword {
    Keyword::System(SystemKeyword::Seen)
}

fn kw_draft() -> Keyword {
    Keyword::System(SystemKeyword::Draft)
}

fn clocks(secs: u64) -> Clocks {
    Clocks {
        mono: Instant::from_nanos(secs * 1_000_000_000),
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
            batch_limit: 8,
        },
        send: posthaste_send::Config {
            undo_window: Duration::from_secs(5),
            attempt_cap: 2,
            backoff,
        },
        tier,
    }
}

fn state(mailboxes: &[&str], keywords: &[Keyword]) -> MessageState {
    MessageState {
        mailboxes: mailboxes.iter().map(|m| mb(m)).collect(),
        keywords: keywords.iter().cloned().collect(),
    }
}

fn meta_with_mid(message_id: Option<String>) -> MessageMeta {
    MessageMeta {
        subject: "sub".into(),
        from: vec!["a@x".into()],
        to: vec!["b@x".into()],
        cc: vec![],
        bcc: vec![],
        reply_to: vec![],
        date: Timestamp::from_unix_timestamp(1000).unwrap(),
        preview: "hi".into(),
        size: 42,
        has_attachment: false,
        thread_id: ThreadId::new("t1").unwrap(),
        blob_id: BlobId::new("b1").unwrap(),
        message_id,
        in_reply_to: None,
        authored_local_id: None,
    }
}

fn seed_account(store: &KernelStore, tier: Tier) {
    let promises = Promises { tier, max_batch: 8 };
    let chunk = Chunk {
        messages: vec![Fact::Present {
            id: pid("m1"),
            value: state(&["inbox"], &[]),
            version: Version(1),
        }],
        mailboxes: vec![
            Fact::Present {
                id: mb("inbox"),
                value: MailboxMeta {
                    name: "Inbox".into(),
                    parent: None,
                    role: Some(MailboxRole::Inbox),
                },
                version: Version(1),
            },
            Fact::Present {
                id: mb("arch"),
                value: MailboxMeta {
                    name: "Archive".into(),
                    parent: None,
                    role: Some(MailboxRole::Archive),
                },
                version: Version(1),
            },
            Fact::Present {
                id: mb("sent"),
                value: MailboxMeta {
                    name: "Sent".into(),
                    parent: None,
                    role: Some(MailboxRole::Sent),
                },
                version: Version(1),
            },
            Fact::Present {
                id: mb("drafts"),
                value: MailboxMeta {
                    name: "Drafts".into(),
                    parent: None,
                    role: Some(MailboxRole::Drafts),
                },
                version: Version(1),
            },
        ],
        metas: vec![(pid("m1"), meta_with_mid(Some("m1@x".into())))],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c1".into()),
            seq: 1,
        },
        more: false,
    };
    store.run_ingest(&acc(), &chunk, &promises).unwrap();
}

#[test]
fn unknown_then_undo_persists_unconfirmed_and_recovers_against_stale_pull() {
    let store = KernelStore::open_in_memory().unwrap();
    let cfg = config(Tier::Versioned);
    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    seed_account(&store, Tier::Versioned);

    let archive = Delta::new(state(&["arch"], &[]), state(&["inbox"], &[])).unwrap();
    let unarchive = Delta::new(state(&["inbox"], &[]), state(&["arch"], &[])).unwrap();

    // 1. Archive -> claim -> settle Unknown (sets unconfirmed=true in SQLite).
    store
        .run_user(
            &acc(),
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Remote(pid("m1"))],
                delta: archive,
            }),
            &cfg,
            &clocks(0),
        )
        .unwrap();
    let claimed = store.run_claim(&acc(), &cfg, &clocks(0)).unwrap();
    let cmd = claimed.command.expect("archive claimed");
    let settled = store
        .run_settle(
            &acc(),
            &cmd,
            Ok(Outcome::Items(vec![(pid("m1"), ItemOutcome::Unknown)])),
            &cfg,
            &clocks(0),
        )
        .unwrap();
    assert!(settled.pull_wanted);

    // 2. User unarchives before pull; view shows inbox immediately.
    store
        .run_user(
            &acc(),
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Remote(pid("m1"))],
                delta: unarchive.clone(),
            }),
            &cfg,
            &clocks(1),
        )
        .unwrap();
    assert_eq!(
        store.view_message(&acc(), &pid("m1")).unwrap(),
        Some(state(&["inbox"], &[]))
    );

    // 3. Stale pull returns v1 (inbox): unconfirmed row must NOT retire, and
    //    next claim must emit the full unarchive delta.
    let stale_pull = Chunk {
        messages: vec![Fact::Present {
            id: pid("m1"),
            value: state(&["inbox"], &[]),
            version: Version(1),
        }],
        mailboxes: vec![],
        metas: vec![],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c2".into()),
            seq: 2,
        },
        more: false,
    };
    store.run_ingest(&acc(), &stale_pull, &promises).unwrap();
    let next_claim = store.run_claim(&acc(), &cfg, &clocks(1)).unwrap();
    assert_eq!(
        next_claim.command,
        Some(Command::Change {
            messages: vec![pid("m1")],
            delta: unarchive,
        })
    );

    // 4. Applied at v3 retires row and writes through v3; stale v2 pull cannot
    //    flicker back to arch.
    store
        .run_settle(
            &acc(),
            next_claim.command.as_ref().unwrap(),
            Ok(Outcome::Items(vec![(
                pid("m1"),
                ItemOutcome::Applied {
                    version: Some(Version(3)),
                },
            )])),
            &cfg,
            &clocks(2),
        )
        .unwrap();
    let late_stale_v2 = Chunk {
        messages: vec![Fact::Present {
            id: pid("m1"),
            value: state(&["arch"], &[]),
            version: Version(2),
        }],
        mailboxes: vec![],
        metas: vec![],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c3".into()),
            seq: 3,
        },
        more: false,
    };
    store.run_ingest(&acc(), &late_stale_v2, &promises).unwrap();
    assert_eq!(
        store.view_message(&acc(), &pid("m1")).unwrap(),
        Some(state(&["inbox"], &[]))
    );
}

#[test]
fn authored_lifecycle_hides_sent_copy_until_retirement_and_rekeys_patch() {
    let store = KernelStore::open_in_memory().unwrap();
    let cfg = config(Tier::Linearizable);
    let promises = Promises {
        tier: Tier::Linearizable,
        max_batch: 8,
    };
    seed_account(&store, Tier::Linearizable);

    let l1 = lid("l1");
    let mid = MessageIdHeader::from_local(&l1).normalized().to_owned();

    // Compose -> Edit -> Send(Now) -> Claim -> Settle(Accepted).
    store
        .run_user(
            &acc(),
            UserEvent::Compose {
                local: l1.clone(),
                content: Content {
                    subject: "hello".into(),
                    body: "v1".into(),
                    ..Content::default()
                },
            },
            &cfg,
            &clocks(0),
        )
        .unwrap();
    store
        .run_user(
            &acc(),
            UserEvent::Send {
                local: l1.clone(),
                event: Event::Send { when: When::Now },
            },
            &cfg,
            &clocks(0),
        )
        .unwrap();
    let claim1 = store.run_claim(&acc(), &cfg, &clocks(0)).unwrap();
    let send_cmd = claim1.command.expect("send claimed");
    assert!(matches!(send_cmd, Command::Send { ref local, .. } if *local == l1));

    // Unsent reverts without counting an attempt.
    store
        .run_settle(&acc(), &send_cmd, Err(Unsent), &cfg, &clocks(0))
        .unwrap();
    assert!(matches!(
        store.authored_messages(&acc()).unwrap()[0].send,
        SendState::Held { attempt: 0, .. }
    ));

    // Claim again -> Accepted -> Delivered.
    let claim2 = store.run_claim(&acc(), &cfg, &clocks(1)).unwrap();
    store
        .run_settle(
            &acc(),
            claim2.command.as_ref().unwrap(),
            Ok(Outcome::Send(SendOutcome::Accepted)),
            &cfg,
            &clocks(1),
        )
        .unwrap();

    // User marks the delivered authored message as seen before its Sent copy arrives.
    store
        .run_user(
            &acc(),
            UserEvent::Change(UserChange::Change {
                targets: vec![MessageRef::Authored(l1.clone())],
                delta: Delta::adding(state(&[], &[kw_seen()])),
            }),
            &cfg,
            &clocks(2),
        )
        .unwrap();

    // Provider delivers a $draft copy first (NOT valid Sent evidence), plus two
    // Sent copies (s2 and s1; lowest id s1 must win).
    let chunk = Chunk {
        messages: vec![
            Fact::Present {
                id: pid("d0"),
                value: state(&["sent"], &[kw_draft()]),
                version: Version(0),
            },
            Fact::Present {
                id: pid("s2"),
                value: state(&["sent"], &[]),
                version: Version(0),
            },
            Fact::Present {
                id: pid("s1"),
                value: state(&["sent"], &[]),
                version: Version(0),
            },
        ],
        mailboxes: vec![],
        metas: vec![
            (pid("d0"), meta_with_mid(Some(mid.clone()))),
            (pid("s2"), meta_with_mid(Some(mid.clone()))),
            (pid("s1"), meta_with_mid(Some(mid))),
        ],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c2".into()),
            seq: 0,
        },
        more: false,
    };
    store.run_ingest(&acc(), &chunk, &promises).unwrap();

    // `no-double-row`: while authored entity exists, base rows with its Message-ID are hidden.
    assert_eq!(store.view_message(&acc(), &pid("s1")).unwrap(), None);
    assert_eq!(store.view_message(&acc(), &pid("s2")).unwrap(), None);
    // `view_sent_copies` skips $draft d0 and picks lowest id s1.
    assert_eq!(store.sent_copy(&acc(), &l1).unwrap(), Some(pid("s1")));

    // Claim retires the authored entity, rekeys its patch to s1, and plans +$seen on s1!
    let claim3 = store.run_claim(&acc(), &cfg, &clocks(3)).unwrap();
    assert!(store.authored_messages(&acc()).unwrap().is_empty());
    assert_eq!(
        claim3.command,
        Some(Command::Change {
            messages: vec![pid("s1")],
            delta: Delta::adding(state(&[], &[kw_seen()])),
        })
    );
    // View now shows s1 with the rekeyed +$seen patch folded over base!
    assert_eq!(
        store.view_message(&acc(), &pid("s1")).unwrap(),
        Some(state(&["sent"], &[kw_seen()]))
    );
}

#[test]
fn mailbox_requests_reflect_in_view_and_gate_targets() {
    let store = KernelStore::open_in_memory().unwrap();
    let cfg = config(Tier::Linearizable);
    seed_account(&store, Tier::Linearizable);

    // Pending create, pending rename, pending delete.
    store
        .run_user(
            &acc(),
            UserEvent::Mailbox(MailboxOp::Create {
                parent: None,
                name: "Projects".into(),
            }),
            &cfg,
            &clocks(0),
        )
        .unwrap();
    store
        .run_user(
            &acc(),
            UserEvent::Mailbox(MailboxOp::Rename {
                id: mb("arch"),
                name: "All Archived".into(),
            }),
            &cfg,
            &clocks(0),
        )
        .unwrap();
    store
        .run_user(
            &acc(),
            UserEvent::Mailbox(MailboxOp::Delete { id: mb("drafts") }),
            &cfg,
            &clocks(0),
        )
        .unwrap();

    let boxes = store.view_mailboxes(&acc()).unwrap();
    let creating = boxes
        .iter()
        .find(|b| b.pending == MailboxPending::Creating)
        .expect("pending create visible");
    assert_eq!(creating.name, "Projects");
    assert!(!creating.targetable);

    let renaming = boxes
        .iter()
        .find(|b| b.mailbox_id == Some(mb("arch")))
        .expect("arch visible");
    assert_eq!(renaming.name, "All Archived");
    assert_eq!(renaming.pending, MailboxPending::Renaming);
    assert!(renaming.targetable);

    let deleting = boxes
        .iter()
        .find(|b| b.mailbox_id == Some(mb("drafts")))
        .expect("drafts visible");
    assert_eq!(deleting.pending, MailboxPending::Deleting);
    assert!(!deleting.targetable);

    // User change targeting a deleting mailbox is rejected.
    let err = store.run_user(
        &acc(),
        UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(pid("m1"))],
            delta: Delta::adding(state(&["drafts"], &[])),
        }),
        &cfg,
        &clocks(0),
    );
    assert!(matches!(err, Err(UserError::Rejected(_))));

    // Claim and settle the oldest mailbox request (Create "Projects").
    let claim1 = store.run_claim(&acc(), &cfg, &clocks(1)).unwrap();
    let cmd = claim1.command.expect("create claimed");
    assert!(matches!(cmd, Command::CreateMailbox { ref name, .. } if name == "Projects"));
    store
        .run_settle(
            &acc(),
            &cmd,
            Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                id: mb("projects"),
                value: MailboxMeta {
                    name: "Projects".into(),
                    parent: None,
                    role: None,
                },
                version: Version(0),
            }))),
            &cfg,
            &clocks(1),
        )
        .unwrap();
    let after = store.view_mailboxes(&acc()).unwrap();
    assert!(after
        .iter()
        .any(|b| b.mailbox_id == Some(mb("projects")) && b.pending == MailboxPending::Synced));
}

#[test]
fn restart_settles_in_flight_journal_unknown_and_records_dismissible_notice() {
    let store = KernelStore::open_in_memory().unwrap();
    let cfg = config(Tier::Versioned);
    seed_account(&store, Tier::Versioned);

    let l1 = lid("l1");
    store
        .run_user(
            &acc(),
            UserEvent::Compose {
                local: l1.clone(),
                content: Content::default(),
            },
            &cfg,
            &clocks(0),
        )
        .unwrap();
    store
        .run_user(
            &acc(),
            UserEvent::Send {
                local: l1,
                event: Event::Send { when: When::Now },
            },
            &cfg,
            &clocks(0),
        )
        .unwrap();
    let claimed = store.run_claim(&acc(), &cfg, &clocks(0)).unwrap();
    assert!(claimed.command.is_some());

    // Simulated crash & restart at new clock 0.
    let recovered = store.run_restart(&acc(), &cfg, &clocks(0)).unwrap();
    assert!(recovered.pull_wanted);
    assert!(store.journal(&acc()).unwrap().is_none());
    assert_eq!(
        store.authored_messages(&acc()).unwrap()[0].send,
        SendState::Uncertain
    );
    let notices = store.notices(&acc()).unwrap();
    assert_eq!(notices.len(), 1);
    store.dismiss_notice(&acc(), notices[0].id).unwrap();
    assert!(store.notices(&acc()).unwrap().is_empty());
}

#[test]
fn listing_tombstones_absent_messages_respecting_as_of() {
    let store = KernelStore::open_in_memory().unwrap();
    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    seed_account(&store, Tier::Versioned);

    // Add m2 at version 5, then apply a stale listing as_of version 3 keeping
    // nothing: m1 (v1 <= 3) becomes Gone; m2 (v5 > 3) survives!
    let add_m2 = Chunk {
        messages: vec![Fact::Present {
            id: pid("m2"),
            value: state(&["inbox"], &[]),
            version: Version(5),
        }],
        mailboxes: vec![],
        metas: vec![],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c2".into()),
            seq: 5,
        },
        more: false,
    };
    store.run_ingest(&acc(), &add_m2, &promises).unwrap();

    let stale_listing = Chunk {
        messages: vec![],
        mailboxes: vec![],
        metas: vec![],
        listing: Some(Listing {
            messages: RemoveAbsent {
                keep: CompleteIdSet::new(BTreeSet::new()),
                as_of: Version(3),
            },
            mailboxes: RemoveAbsent {
                keep: CompleteIdSet::new(
                    ["inbox", "arch", "sent", "drafts"]
                        .into_iter()
                        .map(mb)
                        .collect(),
                ),
                as_of: Version(3),
            },
        }),
        checkpoint: Checkpoint {
            provider: Opaque("c3".into()),
            seq: 5,
        },
        more: false,
    };
    store.run_ingest(&acc(), &stale_listing, &promises).unwrap();

    assert_eq!(store.view_message(&acc(), &pid("m1")).unwrap(), None);
    assert_eq!(
        store.view_message(&acc(), &pid("m2")).unwrap(),
        Some(state(&["inbox"], &[]))
    );
}
