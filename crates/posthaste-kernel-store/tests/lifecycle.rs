//! Schema open lifecycle, version gating (recreate older, refuse newer),
//! multi-account isolation, and structural `one-in-flight` journal enforcement.

use std::collections::BTreeSet;
use std::time::Duration;

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_kernel::{Config, JournalWrite, UserEvent, Writes};
use posthaste_kernel_store::{KernelStore, OpenOutcome, StoreError, SCHEMA_VERSION};
use posthaste_planner::UserChange;
use posthaste_port::{Checkpoint, Chunk, Command, Content, MailboxMeta, Opaque, Promises, Tier};
use posthaste_vocab::{
    AccountId, Backoff, Clocks, Instant, LocalId, MailboxId, MailboxRole, MessageRef, ProviderId,
    Timestamp,
};
use rusqlite::Connection;
use tempfile::TempDir;

fn acc(s: &str) -> AccountId {
    AccountId::new(s).unwrap()
}

fn pid(s: &str) -> ProviderId {
    ProviderId::new(s).unwrap()
}

fn mb(s: &str) -> MailboxId {
    MailboxId::new(s).unwrap()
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

fn state(mailboxes: &[&str]) -> MessageState {
    MessageState {
        mailboxes: mailboxes.iter().map(|m| mb(m)).collect(),
        keywords: BTreeSet::new(),
    }
}

fn seed_chunk(msg: &str, box_id: &str) -> Chunk {
    Chunk {
        messages: vec![Fact::Present {
            id: pid(msg),
            value: state(&[box_id]),
            version: Version(1),
        }],
        mailboxes: vec![Fact::Present {
            id: mb(box_id),
            value: MailboxMeta {
                name: box_id.into(),
                parent: None,
                role: Some(MailboxRole::Inbox),
            },
            version: Version(1),
        }],
        metas: vec![],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("c1".into()),
            seq: 1,
        },
        more: false,
    }
}

#[test]
fn open_creates_reopens_recreates_older_and_refuses_newer() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kernel.sqlite");

    // 1. Fresh creation.
    let (store, outcome) = KernelStore::open(&db_path).unwrap();
    assert_eq!(outcome, OpenOutcome::Created);
    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    store
        .run_ingest(&acc("a1"), &seed_chunk("m1", "inbox"), &promises)
        .unwrap();
    drop(store);

    // 2. Reopen preserves data.
    let (store, outcome) = KernelStore::open(&db_path).unwrap();
    assert_eq!(outcome, OpenOutcome::Existing);
    assert_eq!(
        store.view_message(&acc("a1"), &pid("m1")).unwrap(),
        Some(state(&["inbox"]))
    );
    drop(store);

    // 3. Newer schema version is refused cleanly without touching data.
    {
        let raw = Connection::open(&db_path).unwrap();
        raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
    }
    match KernelStore::open(&db_path) {
        Err(StoreError::NewerSchema { found, supported }) => {
            assert_eq!(found, SCHEMA_VERSION + 1);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        Ok(_) => panic!("newer schema must be refused"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }

    // 4. Older schema version (non-empty unversioned DB) is deleted & recreated.
    let old_path = dir.path().join("legacy.sqlite");
    {
        let raw = Connection::open(&old_path).unwrap();
        raw.execute_batch("CREATE TABLE legacy_scratch (id INTEGER PRIMARY KEY);")
            .unwrap();
        raw.pragma_update(None, "user_version", 0_u32).unwrap();
    }
    let (fresh, outcome) = KernelStore::open(&old_path).unwrap();
    assert_eq!(
        outcome,
        OpenOutcome::Recreated {
            previous_version: 0
        }
    );
    assert!(fresh.view_all_messages(&acc("a1")).unwrap().is_empty());
}

#[test]
fn accounts_are_isolated_in_one_database() {
    let store = KernelStore::open_in_memory().unwrap();
    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    let a1 = acc("acct-1");
    let a2 = acc("acct-2");

    store
        .run_ingest(&a1, &seed_chunk("m1", "inbox"), &promises)
        .unwrap();
    store
        .run_ingest(&a2, &seed_chunk("m1", "arch"), &promises)
        .unwrap();
    store
        .run_user(
            &a1,
            UserEvent::Compose {
                local: LocalId::new("l1").unwrap(),
                content: Content {
                    subject: "for a1".into(),
                    ..Content::default()
                },
            },
            &config(Tier::Versioned),
            &clocks(0),
        )
        .unwrap();

    assert_eq!(
        store.view_message(&a1, &pid("m1")).unwrap(),
        Some(state(&["inbox"]))
    );
    assert_eq!(
        store.view_message(&a2, &pid("m1")).unwrap(),
        Some(state(&["arch"]))
    );
    assert_eq!(store.authored_messages(&a1).unwrap().len(), 1);
    assert!(store.authored_messages(&a2).unwrap().is_empty());
}

#[test]
fn journal_primary_key_enforces_one_in_flight_per_account() {
    let store = KernelStore::open_in_memory().unwrap();
    let a1 = acc("a1");
    let cmd = Command::Change {
        messages: vec![pid("m1")],
        delta: Delta::adding(state(&["arch"])),
    };
    let claim_writes = Writes {
        journal: JournalWrite::Claim(cmd.clone()),
        ..Writes::default()
    };

    store.apply_writes(&a1, &claim_writes).unwrap();
    assert_eq!(store.journal(&a1).unwrap(), Some(cmd));

    // A second raw claim on the same account fails the PRIMARY KEY constraint.
    assert!(store.apply_writes(&a1, &claim_writes).is_err());

    // A claim on a different account succeeds independently.
    store.apply_writes(&acc("a2"), &claim_writes).unwrap();

    // Even if user changes arrive while claimed, run_claim is a no-op while
    // the journal row is present.
    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    store
        .run_ingest(&a1, &seed_chunk("m1", "inbox"), &promises)
        .unwrap();
    store
        .run_user(
            &a1,
            UserEvent::Change(UserChange::Destroy {
                targets: vec![MessageRef::Remote(pid("m1"))],
            }),
            &config(Tier::Versioned),
            &clocks(0),
        )
        .unwrap();
    let second_claim = store
        .run_claim(&a1, &config(Tier::Versioned), &clocks(1))
        .unwrap();
    assert!(second_claim.command.is_none());
}

#[test]
fn file_store_uses_wal_read_connection_and_opens_read_only_handles() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("wal.sqlite");
    let (store, _) = KernelStore::open(&db_path).unwrap();
    assert_eq!(store.path(), Some(db_path.as_path()));

    let promises = Promises {
        tier: Tier::Versioned,
        max_batch: 8,
    };
    store
        .run_ingest(&acc("a1"), &seed_chunk("m1", "inbox"), &promises)
        .unwrap();

    // Dedicated reader connection sees the WAL-committed write immediately.
    assert_eq!(
        store.view_message(&acc("a1"), &pid("m1")).unwrap(),
        Some(state(&["inbox"]))
    );

    // External callers can open additional read-only WAL connections that
    // cannot write (query_only = ON).
    let ro = store
        .open_read_connection()
        .unwrap()
        .expect("file-backed store yields a read connection");
    let count: i64 = ro
        .query_row("SELECT count(*) FROM view_messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    let query_only: i64 = ro
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap();
    assert_eq!(query_only, 1);
    assert!(
        ro.execute("CREATE TABLE ro_probe (x INTEGER)", []).is_err(),
        "read-only connection must refuse writes"
    );

    // In-memory store has no backing file path.
    let mem = KernelStore::open_in_memory().unwrap();
    assert!(mem.path().is_none());
    assert!(mem.open_read_connection().unwrap().is_none());
}
