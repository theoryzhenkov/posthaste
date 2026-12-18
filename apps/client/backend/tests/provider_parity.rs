//! Cross-provider kernel projection parity tests (`GmailAdapter` / `GmailReader`
//! vs `JmapAdapter`-shaped facts on `KernelStore`).
//!
//! Asserts that:
//! - Gmail raw-MIME body fetching (`GmailReader::fetch_body`) parses text/body
//!   cleanly from a live mock Gmail IMAP server without touching `\Seen`
//! - Removing a single label on Gmail (`Tier::Versioned`) converges identically
//!   to removing a mailbox on JMAP (`Tier::Linearizable`)
//! - Adding a keyword delta (`+$flagged`) on a multi-mailbox Gmail message
//!   preserves all existing mailboxes/labels (`L2-algebra §1`)

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_domain_model::AccountDriver;
use posthaste_driver::{Connector, Driver, DriverConfig, DriverState};
use posthaste_gmail::{GmailAdapter, GmailAuth, GmailConfig, GmailReader, TransportSecurity};
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_port::{Checkpoint, Chunk, MailboxMeta, MessageMeta, Opaque, Promises, Tier};
use posthaste_testkit::{GmailImapFixture, Harness, SEEDED_SUBJECT};
use posthaste_vocab::{
    AccountId, BlobId, Keyword, MailboxId, MailboxRole, MessageRef, ProviderId, ThreadId, Timestamp,
};

fn gmail_config(fixture: &GmailImapFixture) -> GmailConfig {
    GmailConfig {
        imap_host: "127.0.0.1".to_string(),
        imap_port: fixture.port(),
        imap_security: TransportSecurity::Plain,
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: fixture.smtp_port(),
        smtp_security: TransportSecurity::Plain,
        sender_name: Some("Gmail Dev".to_string()),
        timeout: Duration::from_secs(5),
        send_timeout: Duration::from_secs(5),
        listing_interval: 1,
        ..GmailConfig::gmail(fixture.username(), fixture.password(), GmailAuth::Password)
    }
}

struct GmailConnector {
    config: GmailConfig,
}

impl Connector for GmailConnector {
    type Port = GmailAdapter;

    async fn connect(&mut self) -> Result<GmailAdapter, String> {
        GmailAdapter::connect(self.config.clone())
            .await
            .map_err(|err| err.to_string())
    }
}

#[tokio::test]
async fn gmail_body_fetch_parses_seeded_message_without_setting_seen() {
    let fixture = GmailImapFixture::start().await;
    let uid = fixture
        .uid_of_subject(SEEDED_SUBJECT)
        .expect("seeded message uid");
    let msgid = fixture.gmail_msgid(uid).expect("seeded x-gm-msgid");
    let flags_before = fixture.message_flags(uid);

    let mut reader = GmailReader::new(gmail_config(&fixture));
    let pid = ProviderId::new(msgid.to_string()).expect("provider id");
    let body = reader
        .fetch_body(&pid)
        .await
        .expect("GmailReader should fetch and parse body");

    assert!(
        body.body_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty()),
        "parsed text body should be non-empty: {body:?}"
    );
    assert!(
        body.raw_mime.as_ref().is_some_and(|raw| !raw.is_empty()),
        "raw RFC 822 source should be returned for caching"
    );
    assert_eq!(
        fixture.message_flags(uid),
        flags_before,
        "BODY.PEEK[] fetch must not alter \\Seen or any other flag"
    );
}

#[test]
fn single_label_vanish_converges_identically_across_versioned_and_linearizable_tiers() {
    let harness = Harness::new();
    let jmap_acc = AccountId::test("jmap-labels");
    let gmail_acc = AccountId::test("gmail-labels");
    harness.save_account(
        "jmap-labels",
        "JMAP Labels",
        AccountDriver::Jmap,
        Default::default(),
    );
    harness.save_account(
        "gmail-labels",
        "Gmail Labels",
        AccountDriver::ImapSmtp,
        Default::default(),
    );

    let mb_inbox = MailboxId::test("inbox");
    let mb_archive = MailboxId::test("archive");
    let pid = ProviderId::new("msg-1").expect("pid");
    let meta = MessageMeta {
        subject: "Label parity".to_string(),
        from: vec!["Alice <alice@example.org>".to_string()],
        to: vec!["Dev <dev@example.org>".to_string()],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        date: "2026-06-01T10:00:00Z".parse::<Timestamp>().expect("ts"),
        preview: "preview".to_string(),
        size: 128,
        has_attachment: false,
        thread_id: ThreadId::test("th-1"),
        blob_id: BlobId::test("blob-1"),
        message_id: None,
        in_reply_to: None,
        authored_local_id: None,
    };

    let mailboxes = vec![
        Fact::Present {
            id: mb_inbox.clone(),
            value: MailboxMeta {
                name: "Inbox".to_string(),
                parent: None,
                role: Some(MailboxRole::Inbox),
            },
            version: Version(1),
        },
        Fact::Present {
            id: mb_archive.clone(),
            value: MailboxMeta {
                name: "Archive".to_string(),
                parent: None,
                role: Some(MailboxRole::Archive),
            },
            version: Version(1),
        },
    ];

    let initial_chunk = Chunk {
        messages: vec![Fact::Present {
            id: pid.clone(),
            value: MessageState {
                mailboxes: BTreeSet::from([mb_inbox, mb_archive.clone()]),
                keywords: BTreeSet::new(),
            },
            version: Version(1),
        }],
        mailboxes,
        metas: vec![(pid.clone(), meta)],
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("cp-1".to_string()),
            seq: 1,
        },
        more: false,
    };

    let jmap_promises = Promises {
        tier: Tier::Linearizable,
        max_batch: 64,
    };
    let gmail_promises = Promises {
        tier: Tier::Versioned,
        max_batch: 64,
    };
    harness
        .store
        .run_ingest(&jmap_acc, &initial_chunk, &jmap_promises)
        .expect("jmap initial ingest");
    harness
        .store
        .run_ingest(&gmail_acc, &initial_chunk, &gmail_promises)
        .expect("gmail initial ingest");

    // Second pull: Inbox label removed, Archive remains (newer version).
    let remove_inbox = Chunk {
        messages: vec![Fact::Present {
            id: pid,
            value: MessageState {
                mailboxes: BTreeSet::from([mb_archive.clone()]),
                keywords: BTreeSet::new(),
            },
            version: Version(2),
        }],
        mailboxes: Vec::new(),
        metas: Vec::new(),
        listing: None,
        checkpoint: Checkpoint {
            provider: Opaque("cp-2".to_string()),
            seq: 2,
        },
        more: false,
    };
    harness
        .store
        .run_ingest(&jmap_acc, &remove_inbox, &jmap_promises)
        .expect("jmap delta ingest");
    harness
        .store
        .run_ingest(&gmail_acc, &remove_inbox, &gmail_promises)
        .expect("gmail delta ingest");

    let jmap_msgs = harness.messages(&jmap_acc);
    let gmail_msgs = harness.messages(&gmail_acc);
    assert_eq!(jmap_msgs.len(), 1);
    assert_eq!(gmail_msgs.len(), 1);
    assert_eq!(jmap_msgs[0].state.mailboxes, BTreeSet::from([mb_archive]));
    assert_eq!(gmail_msgs[0].state.mailboxes, jmap_msgs[0].state.mailboxes);
}

#[tokio::test]
async fn gmail_flag_delta_updates_keywords_without_losing_existing_mailboxes() {
    let fixture = GmailImapFixture::start().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-flags");
    harness.save_account(
        "gmail-flags",
        "Gmail Flags",
        AccountDriver::ImapSmtp,
        fixture.imap_transport(),
    );

    let (handle, _task) = Driver::spawn(
        account.clone(),
        Arc::clone(&harness.store),
        GmailConnector {
            config: gmail_config(&fixture),
        },
        DriverConfig {
            sync_interval: None,
            ..DriverConfig::default()
        },
    );

    // Wait for initial sync.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while harness.messages(&account).is_empty() || handle.snapshot().state != DriverState::Idle {
        assert!(
            tokio::time::Instant::now() < deadline,
            "initial sync timed out"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let before = harness
        .messages(&account)
        .into_iter()
        .find(|m| m.meta.subject == SEEDED_SUBJECT)
        .expect("seeded message");
    let before_mailboxes = before.state.mailboxes.clone();
    assert!(
        before_mailboxes.len() >= 2,
        "seeded message should belong to multiple labels/mailboxes: {before_mailboxes:?}"
    );

    handle
        .submit_user(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(before.id.clone())],
            delta: Delta::new(
                MessageState {
                    mailboxes: BTreeSet::new(),
                    keywords: BTreeSet::from([Keyword::FLAGGED]),
                },
                MessageState::default(),
            )
            .expect("disjoint delta"),
        }))
        .expect("flag delta accepted");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(harness
        .store
        .pending_patches(&account)
        .expect("patches")
        .is_empty()
        && harness.store.journal(&account).expect("journal").is_none()
        && handle.snapshot().state == DriverState::Idle)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "flag patch timed out"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    handle.request_pull();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let after = harness
        .messages(&account)
        .into_iter()
        .find(|m| m.meta.subject == SEEDED_SUBJECT)
        .expect("seeded message after flag");
    assert!(after.state.keywords.contains(&Keyword::FLAGGED));
    assert_eq!(
        after.state.mailboxes, before_mailboxes,
        "keyword delta must preserve every existing mailbox/label"
    );

    handle.shutdown();
}
