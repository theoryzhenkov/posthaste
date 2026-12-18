//! End-to-end Gmail mutation wire-correctness scenarios against the mock Gmail
//! IMAP server: a user change must actually change the message *on the
//! server* — as a net delta, never a whole-set overwrite — and settle applied
//! in the kernel. Drives a `posthaste-driver` loop over the real
//! `posthaste-gmail` adapter (user transaction -> claim -> execute -> settle
//! -> pull).
//!
//! What these pin, against the provider-correctness bugs the kernel closed:
//!
//! - Archive is the net delta "remove INBOX": one `UID STORE -X-GM-LABELS
//!   (\Inbox)` in All Mail. The message keeps every other label (no blind
//!   mailbox overwrite), and nothing is expunged.
//! - Moving to Trash is one `UID MOVE` out of All Mail; Gmail strips the other
//!   labels itself, and the next pull converges on trash-only membership.
//! - Keyword changes are `UID STORE ±FLAGS`.
//! - Destroy is `\Deleted` + the UID-scoped `UID EXPUNGE`. Plain
//!   `EXPUNGE`/`CLOSE` are answered with `BAD` by the mock, so a regression to
//!   the RFC 4315 mailbox-wide expunge fails loudly.
//! - The Gmail adapter refuses a server without the Gmail extensions at
//!   connect time rather than guessing at generic-IMAP semantics.
//!
// spec: docs/testing/L1#provider-observation-matrix

#[path = "common/mod.rs"]
mod common;

use std::collections::BTreeSet;

use posthaste_algebra::{Delta, MessageState};
use posthaste_gmail::{GmailAdapter, GmailError};
use posthaste_testkit::{
    GmailImapFixture, Harness, MAILBOX_ALL_MAIL, MAILBOX_INBOX, MAILBOX_PROJECT_ALPHA,
    MAILBOX_STARRED, MAILBOX_TRASH,
};
use posthaste_vocab::{AccountId, Keyword, ProviderId};

use common::{
    assert_no_mailbox_wide_expunge, commands_in, connect_account, gmail_config, mailbox_id,
    mailboxes, messages_in,
};

/// The seeded message's UID on the mock server.
const SEEDED_UID: u32 = 1;

/// The seeded message's provider id, read from the INBOX view's single row.
fn seeded_message_id(harness: &Harness, account: &AccountId) -> ProviderId {
    let rows = messages_in(harness, account, MAILBOX_INBOX);
    assert_eq!(rows.len(), 1, "the seeded message should be in INBOX");
    rows[0].id.clone()
}

/// The mailboxes the kernel view shows for `message`.
fn view_mailboxes(harness: &Harness, account: &AccountId, message: &ProviderId) -> MessageState {
    harness
        .store
        .view_message(account, message)
        .expect("view should read")
        .expect("the message should be visible")
}

/// Archive on Gmail is the net delta "remove INBOX": the message already
/// lives in All Mail (label model), so the wire is exactly one `UID STORE
/// -X-GM-LABELS (\Inbox)` in All Mail. The message must leave INBOX on the
/// server while keeping its other labels, nothing may be expunged, and the
/// next pulls must not resurrect the INBOX membership.
#[tokio::test]
async fn gmail_archive_removes_only_the_inbox_label() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-archive");
    let driver = connect_account(&harness, &gmail, "gmail-archive").await;
    let message = seeded_message_id(&harness, &account);

    driver
        .change(
            &message,
            Delta::removing(mailboxes(&harness, &account, &[MAILBOX_INBOX])),
        )
        .await;

    // The wire: one label removal in All Mail, and no expunge of any kind.
    let commands = gmail.commands();
    let stores = commands_in(&commands, MAILBOX_ALL_MAIL, "UID STORE");
    assert_eq!(
        stores.len(),
        1,
        "archive is exactly one UID STORE, wire: {commands:#?}"
    );
    assert!(
        commands[stores[0]].ends_with("-X-GM-LABELS (\\Inbox)"),
        "archive removes only the \\Inbox label, got: {}",
        commands[stores[0]]
    );
    assert!(
        commands.iter().all(|line| !line.contains("EXPUNGE")),
        "archiving must not expunge anything, wire: {commands:#?}"
    );
    assert_no_mailbox_wide_expunge(&commands);

    // Server state (what other clients see): gone from INBOX, still in
    // All Mail and Starred, custom label intact.
    assert!(
        !gmail.mailbox_contains_uid(MAILBOX_INBOX, SEEDED_UID),
        "the archived message must actually leave INBOX on the server"
    );
    assert!(
        gmail.mailbox_contains_uid(MAILBOX_ALL_MAIL, SEEDED_UID),
        "the archived message must remain in All Mail"
    );
    assert!(
        gmail.mailbox_contains_uid(MAILBOX_STARRED, SEEDED_UID),
        "archiving must not unstar the message"
    );
    assert!(
        gmail.mailbox_contains_uid(MAILBOX_PROJECT_ALPHA, SEEDED_UID),
        "archiving must not strip an unrelated label"
    );

    // Coherence: the write-through already shows the archive, and the next
    // pulls observe the provider state without resurrecting INBOX.
    let archived = mailboxes(
        &harness,
        &account,
        &[MAILBOX_STARRED, MAILBOX_PROJECT_ALPHA],
    );
    assert_eq!(view_mailboxes(&harness, &account, &message), archived);
    driver.sync().await;
    driver.sync().await;
    assert_eq!(view_mailboxes(&harness, &account, &message), archived);
    assert!(
        messages_in(&harness, &account, MAILBOX_INBOX).is_empty(),
        "the archived message must not resurrect in the INBOX view after re-pulls"
    );
}

/// Moving into Trash takes the `UID MOVE` path out of All Mail. On Gmail,
/// moving into Trash strips every other label server-side — the fixture
/// models that, and the next pull must converge on trash-only membership even
/// though the user only asked to drop INBOX.
#[tokio::test]
async fn gmail_move_to_trash_uses_uid_move() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-move");
    let driver = connect_account(&harness, &gmail, "gmail-move").await;
    let message = seeded_message_id(&harness, &account);

    let delta = Delta::new(
        mailboxes(&harness, &account, &[MAILBOX_TRASH]),
        mailboxes(&harness, &account, &[MAILBOX_INBOX]),
    )
    .expect("add and remove are disjoint");
    driver.change(&message, delta).await;

    let commands = gmail.commands();
    assert_eq!(
        commands_in(&commands, MAILBOX_ALL_MAIL, "UID MOVE").len(),
        1,
        "a move into Trash should be one UID MOVE out of All Mail, wire: {commands:#?}"
    );
    assert!(
        commands.iter().all(|line| !line.contains("UID COPY")),
        "a move must never be COPY + delete, wire: {commands:#?}"
    );
    assert_no_mailbox_wide_expunge(&commands);

    assert!(
        !gmail.mailbox_contains_uid(MAILBOX_INBOX, SEEDED_UID),
        "the moved message must leave INBOX on the server"
    );
    assert!(
        gmail.mailbox_contains_uid(MAILBOX_TRASH, SEEDED_UID),
        "the moved message must be in Trash on the server"
    );

    driver.sync().await;
    assert_eq!(
        view_mailboxes(&harness, &account, &message),
        mailboxes(&harness, &account, &[MAILBOX_TRASH]),
        "the pull converges on Gmail's trash-only membership"
    );
    assert!(messages_in(&harness, &account, MAILBOX_INBOX).is_empty());
    assert_eq!(messages_in(&harness, &account, MAILBOX_TRASH).len(), 1);
}

/// The app-shaped trash flow asks for Trash and the removal of *every* current
/// mailbox. Gmail strips the other labels itself when the message moves into
/// Trash, so the follow-up label removals find nothing left to remove — they
/// are idempotent, and the change must still settle applied with the message
/// in Trash only.
#[tokio::test]
async fn gmail_trash_flow_tolerates_gmail_stripping_labels_on_move() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-trash");
    let driver = connect_account(&harness, &gmail, "gmail-trash").await;
    let message = seeded_message_id(&harness, &account);

    let delta = Delta::new(
        mailboxes(&harness, &account, &[MAILBOX_TRASH]),
        mailboxes(
            &harness,
            &account,
            &[MAILBOX_INBOX, MAILBOX_STARRED, MAILBOX_PROJECT_ALPHA],
        ),
    )
    .expect("add and remove are disjoint");
    // `change` asserts settled-applied with no notice: the already-stripped
    // removals must not fail the mutation.
    driver.change(&message, delta).await;

    let commands = gmail.commands();
    assert_eq!(
        commands_in(&commands, MAILBOX_ALL_MAIL, "UID MOVE").len(),
        1,
        "the trash flow should MOVE the message into Trash once, wire: {commands:#?}"
    );
    assert_no_mailbox_wide_expunge(&commands);

    assert!(
        gmail.mailbox_contains_uid(MAILBOX_TRASH, SEEDED_UID),
        "the trashed message must be in Trash on the server"
    );
    assert!(
        !gmail.mailbox_contains_uid(MAILBOX_INBOX, SEEDED_UID),
        "the trashed message must leave INBOX on the server"
    );
    assert!(
        !gmail.mailbox_contains_uid(MAILBOX_ALL_MAIL, SEEDED_UID),
        "a trashed message is not in All Mail on Gmail"
    );
    assert_eq!(
        gmail.message_labels(SEEDED_UID),
        BTreeSet::from(["\\Trash".to_string()]),
        "only the Trash label remains on the server"
    );

    driver.sync().await;
    assert_eq!(
        view_mailboxes(&harness, &account, &message),
        mailboxes(&harness, &account, &[MAILBOX_TRASH]),
    );
}

/// Keyword changes are `UID STORE ±FLAGS` deltas: marking read and flagged
/// sets exactly those flags on the server, and un-flagging removes only that
/// one.
#[tokio::test]
async fn gmail_keyword_changes_store_flag_deltas() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-flags");
    let driver = connect_account(&harness, &gmail, "gmail-flags").await;
    let message = seeded_message_id(&harness, &account);
    let keywords = |names: &[&str]| MessageState {
        mailboxes: BTreeSet::new(),
        keywords: names.iter().map(|name| Keyword::test(name)).collect(),
    };

    driver
        .change(&message, Delta::adding(keywords(&["$seen", "$flagged"])))
        .await;
    assert_eq!(
        gmail.message_flags(SEEDED_UID),
        BTreeSet::from(["\\Flagged".to_string(), "\\Seen".to_string()]),
    );

    driver
        .change(&message, Delta::removing(keywords(&["$flagged"])))
        .await;
    assert_eq!(
        gmail.message_flags(SEEDED_UID),
        BTreeSet::from(["\\Seen".to_string()]),
        "un-flagging removes only \\Flagged"
    );

    let commands = gmail.commands();
    let stores: Vec<&str> = commands_in(&commands, MAILBOX_ALL_MAIL, "UID STORE")
        .into_iter()
        .map(|index| commands[index].as_str())
        .collect();
    assert_eq!(stores.len(), 2, "one STORE per change, wire: {commands:#?}");
    assert!(stores[0].contains("+FLAGS (") && stores[1].ends_with("-FLAGS (\\Flagged)"));
    assert!(
        stores.iter().all(|line| !line.contains("X-GM-LABELS")),
        "a keyword change must not touch labels, wire: {stores:#?}"
    );

    // The pull agrees with the write-through: read, not flagged, labels intact.
    driver.sync().await;
    let state = view_mailboxes(&harness, &account, &message);
    assert_eq!(state.keywords, Keyword::test_set(["$seen"]));
    assert!(state
        .mailboxes
        .contains(&mailbox_id(&harness, &account, MAILBOX_INBOX)));
}

/// Destroy marks `\Deleted` and follows with `UID EXPUNGE` in All Mail — the
/// UID-scoped form that cannot sweep other clients' deleted messages. The
/// message is gone from the server and from the view, before and after the
/// next pull.
#[tokio::test]
async fn gmail_destroy_uid_expunges_the_message() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-destroy");
    let driver = connect_account(&harness, &gmail, "gmail-destroy").await;
    let message = seeded_message_id(&harness, &account);

    driver.destroy(&message).await;

    let commands = gmail.commands();
    let stores = commands_in(&commands, MAILBOX_ALL_MAIL, "UID STORE");
    let store = *stores
        .iter()
        .find(|index| commands[**index].contains("\\Deleted"))
        .unwrap_or_else(|| {
            panic!("destroy should mark \\Deleted in All Mail, wire: {commands:#?}")
        });
    let expunges = commands_in(&commands, MAILBOX_ALL_MAIL, "UID EXPUNGE");
    assert_eq!(
        expunges.len(),
        1,
        "destroy should UID EXPUNGE exactly once, wire: {commands:#?}"
    );
    assert!(
        store < expunges[0],
        "\\Deleted must be set before the UID EXPUNGE"
    );
    assert_no_mailbox_wide_expunge(&commands);

    assert!(
        !gmail.mailbox_contains_uid(MAILBOX_ALL_MAIL, SEEDED_UID),
        "the destroyed message must be gone from the server"
    );
    assert!(harness.messages(&account).is_empty());
    driver.sync().await;
    assert!(
        harness.messages(&account).is_empty(),
        "the destroyed message must stay gone after a re-pull"
    );
}

/// The kernel has no generic-IMAP adapter: the Gmail adapter depends on
/// `CONDSTORE` and `X-GM-EXT-1`, and must refuse a plain IMAP server at
/// connect time instead of running Gmail label semantics against folders.
#[tokio::test]
async fn gmail_adapter_refuses_a_server_without_gmail_extensions() {
    for imap in [
        GmailImapFixture::start_generic_uidplus().await,
        GmailImapFixture::start_generic_without_uidplus().await,
    ] {
        let refused = GmailAdapter::connect(gmail_config(&imap, 1)).await;
        assert!(
            matches!(refused, Err(GmailError::MissingCapability(_))),
            "a generic IMAP server must be refused for its missing capability, got: {:?}",
            refused.err()
        );
        assert!(
            imap.commands()
                .iter()
                .all(|line| !line.contains("SELECT") && !line.contains("EXAMINE")),
            "a refused server must not be touched beyond the handshake"
        );
    }
}
