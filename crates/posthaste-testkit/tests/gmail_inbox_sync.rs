//! End-to-end Gmail pull scenarios against the mock Gmail IMAP server: an
//! initial full pull lands the baseline INBOX message in the kernel store and
//! its view, and later pulls after a fixture mutation exercise the real
//! CONDSTORE delta path (`CHANGEDSINCE`) plus the complete-listing expunge
//! reconciliation. Self-contained (no real server, so it runs
//! unconditionally). Drives a `posthaste-driver` loop over the real
//! `posthaste-gmail` adapter into a `KernelStore`.
//!
//! The Gmail adapter scans All Mail (plus Trash and Spam) once and projects
//! `X-GM-LABELS` onto mailboxes, so a message is fetched once however many
//! labels it carries, and its identity is its `X-GM-MSGID`.
//!
// spec: docs/testing/L1#provider-observation-matrix

#[path = "common/mod.rs"]
mod common;

use posthaste_testkit::{
    GmailImapFixture, Harness, MAILBOX_INBOX, MAILBOX_PROJECT_ALPHA, MAILBOX_STARRED,
    SEEDED_GMAIL_MSGID, SEEDED_SUBJECT,
};
use posthaste_vocab::AccountId;

use common::{connect_account, connect_account_with, mailbox_id, messages_in, subjects_in};

#[tokio::test]
async fn gmail_pull_lands_inbox_message_in_the_view() {
    // The QRESYNC-advertising personality: the adapter is CONDSTORE-only and
    // must work unchanged against a server that also offers QRESYNC.
    let gmail = GmailImapFixture::start().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-imap");

    // Save + connect + initial full pull.
    let _driver = connect_account(&harness, &gmail, "gmail-imap").await;

    let rows = messages_in(&harness, &account, MAILBOX_INBOX);
    assert_eq!(
        rows.len(),
        1,
        "exactly the one seeded Gmail INBOX message should surface in the view"
    );
    // Prove it is the seeded Gmail message that round-tripped through the IMAP
    // FETCH parse, not an artifact: its meta carries the subject, and its
    // provider id is the stable `X-GM-MSGID`.
    assert_eq!(rows[0].meta.subject, SEEDED_SUBJECT);
    assert_eq!(rows[0].id.as_str(), SEEDED_GMAIL_MSGID.to_string());
    // Labels are projected onto mailboxes: the seeded message carries
    // `\Inbox`, `\Starred`, and one custom label.
    assert_eq!(
        rows[0].state.mailboxes,
        [MAILBOX_INBOX, MAILBOX_STARRED, MAILBOX_PROJECT_ALPHA]
            .iter()
            .map(|name| mailbox_id(&harness, &account, name))
            .collect(),
    );
    // The base version is the real IMAP per-message MODSEQ end to end (the
    // versioned tier): the mock serves the baseline message at modseq 100.
    assert_eq!(
        rows[0].version, 100,
        "the view row should carry version = MODSEQ; got: {:?}",
        rows[0]
    );
    // One message, one header fetch — however many labels it carries.
    assert_eq!(gmail.header_fetch_count(), 1);
    assert!(
        gmail
            .commands()
            .iter()
            .all(|line| !line.contains("VANISHED")),
        "the adapter never uses the QRESYNC VANISHED modifier"
    );
}

/// A delivery arrives through the `CHANGEDSINCE` delta at once; an expunge is
/// only reconciled by the next complete listing (`listing_interval`). With an
/// interval of 2, the first pull after the mutation shows the new message
/// beside the not-yet-reconciled old one, and the second (a listing) removes
/// the expunged message — fetching no header beyond the one new message.
#[tokio::test]
async fn gmail_delta_delivers_at_once_and_listing_reconciles_the_expunge() {
    const NEW_SUBJECT: &str = "Board deck (final)";

    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-imap-delta");

    // Baseline: the seeded message is pulled and visible.
    let driver = connect_account_with(&harness, &gmail, "gmail-imap-delta", 2).await;
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_INBOX),
        vec![SEEDED_SUBJECT.to_string()],
        "baseline view should show the seeded subject"
    );
    let baseline_headers = gmail.header_fetch_count();

    // Mutate the mailbox: expunge the seeded message and deliver a new one,
    // advancing HIGHESTMODSEQ.
    gmail.vanish_inbox_and_deliver(NEW_SUBJECT);
    driver.sync().await;

    // The re-pull took the CONDSTORE delta path, not a full snapshot: the
    // mock counts the `CHANGEDSINCE` fetches it answered, and exactly the one
    // replacement message's header was fetched.
    assert!(
        gmail.changedsince_fetch_count() >= 1,
        "the re-pull should have issued a CHANGEDSINCE (CONDSTORE delta) fetch"
    );
    assert_eq!(
        gmail.header_fetch_count(),
        baseline_headers + 1,
        "the delta should fetch exactly the replacement message's header"
    );
    let mut after_delta = subjects_in(&harness, &account, MAILBOX_INBOX);
    after_delta.sort();
    assert_eq!(
        after_delta,
        vec![NEW_SUBJECT.to_string(), SEEDED_SUBJECT.to_string()],
        "a delta pull delivers the new message; the expunge waits for the listing"
    );

    // The next pull is a complete listing: the expunged message leaves the
    // view, and no header is fetched for it.
    driver.sync().await;
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_INBOX),
        vec![NEW_SUBJECT.to_string()],
        "after the listing the view should hold exactly the replacement message"
    );
    assert_eq!(
        gmail.header_fetch_count(),
        baseline_headers + 1,
        "the listing reconciles by id; it must not fetch headers"
    );
}

/// The zero-refetch gate, against the Gmail-faithful CONDSTORE-only server: a
/// second pull with no mailbox changes must not re-fetch a single header —
/// even when it is a complete listing.
#[tokio::test]
async fn second_pull_with_no_changes_fetches_zero_headers() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-condstore-nochange");

    let driver = connect_account(&harness, &gmail, "gmail-condstore-nochange").await;
    let baseline_headers = gmail.header_fetch_count();
    assert!(
        baseline_headers >= 1,
        "the initial full pull should have fetched the seeded header"
    );

    driver.sync().await;

    assert_eq!(
        gmail.header_fetch_count(),
        baseline_headers,
        "a no-change re-pull must fetch zero headers"
    );
    assert_eq!(
        gmail.changedsince_fetch_count(),
        0,
        "an unchanged HIGHESTMODSEQ needs no CHANGEDSINCE fetch at all"
    );
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_INBOX).len(),
        1,
        "the seeded message should still be in the view after the no-op re-pull"
    );
}

/// CONDSTORE incrementality: delivering one message into a two-message
/// mailbox must fetch exactly the one new header — the two unchanged messages
/// are not re-fetched.
#[tokio::test]
async fn delta_fetches_only_the_changed_messages() {
    const SECOND_SUBJECT: &str = "Roadmap review";
    const NEW_SUBJECT: &str = "Standup notes";

    let gmail = GmailImapFixture::start_condstore_only().await;
    // Two messages in INBOX before the account exists, so the initial pull
    // lands both and the later delta has unchanged messages to NOT re-fetch.
    gmail.deliver_additional(SECOND_SUBJECT);
    let harness = Harness::new();
    let account = AccountId::test("gmail-condstore-delta");

    let driver = connect_account(&harness, &gmail, "gmail-condstore-delta").await;
    let baseline_headers = gmail.header_fetch_count();
    assert_eq!(
        baseline_headers, 2,
        "the initial pull should fetch each seeded message's header exactly once"
    );

    gmail.deliver_additional(NEW_SUBJECT);
    driver.sync().await;

    assert!(
        gmail.changedsince_fetch_count() >= 1,
        "the re-pull should have issued a CHANGEDSINCE (CONDSTORE delta) fetch"
    );
    assert_eq!(
        gmail.header_fetch_count(),
        baseline_headers + 1,
        "the CONDSTORE delta should fetch exactly the one delivered message's header"
    );

    let mut after = subjects_in(&harness, &account, MAILBOX_INBOX);
    after.sort();
    assert_eq!(
        after,
        vec![
            SEEDED_SUBJECT.to_string(),
            SECOND_SUBJECT.to_string(),
            NEW_SUBJECT.to_string(),
        ],
        "the delivered message joins the two unchanged ones"
    );
}

/// Deletion detection without QRESYNC: `CHANGEDSINCE` cannot report expunges,
/// so the complete listing reconciles the ids the server still holds against
/// base — the expunged message leaves the view while zero headers are fetched.
#[tokio::test]
async fn listing_detects_an_expunged_message_as_gone() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-condstore-expunge");

    let driver = connect_account(&harness, &gmail, "gmail-condstore-expunge").await;
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_INBOX).len(),
        1,
        "baseline should hold one message"
    );
    let baseline_headers = gmail.header_fetch_count();

    gmail.expunge_inbox();
    driver.sync().await;

    assert_eq!(
        gmail.header_fetch_count(),
        baseline_headers,
        "a pure-expunge re-pull must fetch zero headers"
    );
    assert!(
        harness.messages(&account).is_empty(),
        "the expunged message should be removed from the view"
    );
}
