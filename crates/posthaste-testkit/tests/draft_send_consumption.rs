//! End-to-end authored-mail scenarios (K6) against the mock Gmail IMAP+SMTP
//! fixture: an authored draft that is sent must retire cleanly — exactly ONE
//! Sent copy on the provider and in the view, and no lingering draft anywhere.
//! Drives a `posthaste-driver` loop over the real `posthaste-gmail` adapter
//! (compose -> send -> claim -> SMTP -> settle -> pull -> adopt).
//!
//! The provider-correctness bug these pin (owner field report): a draft used
//! to be a chain of provider-side create/update/delete operations that a
//! separate send had to remember to consume, and it did not — sending a draft
//! left it sitting in Drafts forever. In the mail kernel a draft is one
//! authored entity for its whole life: it lives in the local authored plane
//! (never as a provider draft), sending is a transition of that same entity,
//! and it retires when base shows its Sent copy, matched by exact
//! `Message-ID`. There is nothing left over to consume.
//!
//! The Gmail Sent-copy rider is asserted too: Gmail SMTP auto-places the Sent
//! copy, so a client `APPEND` into Sent would be the classic duplicate — none
//! may appear on the wire.
//!
// spec: docs/kernel/L2-authored-mail#3-the-send-machine
// spec: docs/kernel/L2-authored-mail#5-retirement
// spec: docs/testing/L1#provider-observation-matrix

#[path = "common/mod.rs"]
mod common;

use std::collections::BTreeSet;

use posthaste_algebra::{Delta, MessageState};
use posthaste_kernel::{UserEvent, UserRejection};
use posthaste_kernel_store::UserError;
use posthaste_planner::UserChange;
use posthaste_port::Content;
use posthaste_send::{Event, Rejection, Rev, SendState, When};
use posthaste_testkit::{GmailImapFixture, Harness, MAILBOX_DRAFTS, MAILBOX_SENT};
use posthaste_vocab::{AccountId, Keyword, LocalId, MessageIdHeader, MessageRef};

use common::{connect_account, messages_in, subjects_in, Account};

/// The words of a compose session.
fn content(subject: &str) -> Content {
    Content {
        to: vec!["bob@example.test".to_string()],
        subject: subject.to_string(),
        body: "The final body, as composed.".to_string(),
        ..Content::default()
    }
}

/// Start an authored draft: one entity in the authored plane, `Composing`.
fn compose(driver: &Account, local: &LocalId, subject: &str) {
    driver.submit(UserEvent::Compose {
        local: local.clone(),
        content: content(subject),
    });
    assert_eq!(driver.send_state(local), Some(SendState::Composing));
}

/// Ask to send the draft right away and wait for the SMTP submission to be
/// accepted: the entity is `Delivered`, still awaiting its Sent copy in base.
async fn send_now(driver: &Account, local: &LocalId) {
    driver.submit(UserEvent::Send {
        local: local.clone(),
        event: Event::Send { when: When::Now },
    });
    driver
        .wait_for_send_state(local, SendState::Delivered)
        .await;
}

/// Every wire command line that APPENDs anything.
fn append_commands(commands: &[String]) -> Vec<String> {
    commands
        .iter()
        .filter(|line| line.contains(" APPEND "))
        .cloned()
        .collect()
}

/// K6: sending an authored draft retires it cleanly. Exactly one SMTP
/// submission, exactly one Sent copy (auto-placed by Gmail SMTP; the client
/// must NOT also APPEND one), no draft on the provider at any point, and after
/// the next pull the authored entity is gone — adopted by its Sent copy, which
/// is the only thing the view shows for it.
#[tokio::test]
async fn sent_draft_retires_with_exactly_one_sent_copy_and_no_lingering_draft() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-send-draft");
    let driver = connect_account(&harness, &gmail, "gmail-send-draft").await;
    let local = LocalId::test("compose-session-1");

    compose(&driver, &local, "Quarterly reply");
    // A draft is local until sent: composing puts nothing on the provider.
    assert_eq!(gmail.mailbox_message_count(MAILBOX_DRAFTS), 0);
    assert_eq!(gmail.smtp_submission_count(), 0);

    send_now(&driver, &local).await;

    // The submission happened exactly once, under the entity's stable
    // Message-ID, and Gmail placed the single Sent copy.
    assert_eq!(
        gmail.smtp_submission_count(),
        1,
        "exactly one SMTP submission"
    );
    assert_eq!(
        gmail.mailbox_subjects(MAILBOX_SENT),
        vec!["Quarterly reply".to_string()],
        "exactly one Sent copy, auto-placed by Gmail SMTP"
    );
    // Until base shows the copy, the entity is still the one authored message
    // (Delivered); the view shows no remote twin of it.
    assert!(
        messages_in(&harness, &account, MAILBOX_SENT).is_empty(),
        "base has not pulled the Sent copy yet"
    );

    // The pull brings the Sent copy into base; the claim that follows adopts
    // it and retires the authored entity.
    driver.sync().await;
    assert_eq!(
        driver.send_state(&local),
        None,
        "the sent draft must retire from the authored plane"
    );
    let sent = messages_in(&harness, &account, MAILBOX_SENT);
    assert_eq!(sent.len(), 1, "exactly one Sent row in the view: {sent:#?}");
    assert_eq!(sent[0].meta.subject, "Quarterly reply");
    assert_eq!(
        sent[0].meta.message_id.as_deref(),
        Some(MessageIdHeader::from_local(&local).normalized()),
        "the Sent copy is matched by the entity's exact Message-ID"
    );

    // No lingering draft: not on the provider, not in the view.
    assert_eq!(
        gmail.mailbox_message_count(MAILBOX_DRAFTS),
        0,
        "no draft may be left on the provider"
    );
    assert!(
        messages_in(&harness, &account, MAILBOX_DRAFTS).is_empty(),
        "no draft may be left in the local Drafts view"
    );

    // The Sent-copy rider on the wire: no client APPEND at all on Gmail, and
    // nothing was expunged to "consume" anything.
    let commands = gmail.commands();
    let appends = append_commands(&commands);
    assert!(
        appends.is_empty(),
        "Gmail auto-places the Sent copy; a client APPEND is the classic duplicate: {appends:#?}"
    );
    assert!(
        commands.iter().all(|line| !line.contains("EXPUNGE")),
        "retiring a sent draft expunges nothing, wire: {commands:#?}"
    );
    driver.assert_no_notices();

    // A further pull changes nothing: still one Sent copy, one submission.
    driver.sync().await;
    assert_eq!(
        gmail.smtp_submission_count(),
        1,
        "the send is never repeated"
    );
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_SENT),
        vec!["Quarterly reply".to_string()]
    );
}

/// A send touches only its own entity: another draft still being composed
/// stays in the authored plane untouched, and an unrelated draft some other
/// client saved on the provider stays in Drafts — on the server and in the
/// view.
#[tokio::test]
async fn send_leaves_other_drafts_untouched() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    // A provider-side draft from another client, present before the account
    // connects.
    gmail.deliver_draft("Unrelated provider draft");
    let harness = Harness::new();
    let account = AccountId::test("gmail-send-plain");
    let driver = connect_account(&harness, &gmail, "gmail-send-plain").await;
    assert_eq!(
        subjects_in(&harness, &account, MAILBOX_DRAFTS),
        vec!["Unrelated provider draft".to_string()],
        "the provider draft is pulled into the Drafts view"
    );

    let kept = LocalId::test("compose-session-kept");
    let sent = LocalId::test("compose-session-sent");
    compose(&driver, &kept, "Still composing");
    compose(&driver, &sent, "Standalone send");

    send_now(&driver, &sent).await;
    driver.sync().await;

    assert_eq!(
        gmail.smtp_submission_count(),
        1,
        "only the sent one submits"
    );
    assert_eq!(driver.send_state(&sent), None, "the sent one retired");
    assert_eq!(
        driver.send_state(&kept),
        Some(SendState::Composing),
        "an unsent draft must stay exactly as it was"
    );
    assert_eq!(
        gmail.mailbox_subjects(MAILBOX_DRAFTS),
        vec!["Unrelated provider draft".to_string()],
        "a send must not touch a provider draft it does not own"
    );
    let drafts = messages_in(&harness, &account, MAILBOX_DRAFTS);
    assert_eq!(drafts.len(), 1, "the provider draft is still in the view");
    assert!(drafts[0].state.keywords.contains(&Keyword::DRAFT));
    assert_eq!(
        gmail.mailbox_subjects(MAILBOX_SENT),
        vec!["Standalone send".to_string()],
        "the send still lands its single Sent copy"
    );
    driver.assert_no_notices();
}

/// The identity half of K6: one `LocalId` names the message for its whole
/// life. Edits bump its revision in place (a stale revision is refused, never
/// forked into a twin), the sent words are the last edit, and a change the
/// user makes to the delivered message *before* its Sent copy reaches base is
/// re-keyed onto that copy at adoption and pushed to the provider — never
/// stranded on a vanished local id.
#[tokio::test]
async fn edits_keep_one_identity_and_a_change_on_the_delivered_message_follows_its_sent_copy() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-draft-identity");
    let driver = connect_account(&harness, &gmail, "gmail-draft-identity").await;
    let local = LocalId::test("compose-session-1");

    compose(&driver, &local, "Draft v1");
    driver.submit(UserEvent::Send {
        local: local.clone(),
        event: Event::Edit {
            content: content("Draft v2"),
            rev: Rev(1),
        },
    });
    // An edit that saw the old revision is refused and writes nothing.
    let stale = driver.handle.submit_user(UserEvent::Send {
        local: local.clone(),
        event: Event::Edit {
            content: content("Stale twin"),
            rev: Rev(1),
        },
    });
    assert!(
        matches!(
            stale,
            Err(UserError::Rejected(UserRejection::Send(
                Rejection::StaleRev
            )))
        ),
        "a stale edit must be refused, got: {stale:?}"
    );
    let authored = driver
        .store
        .authored_messages(&account)
        .expect("authored messages should load");
    assert_eq!(authored.len(), 1, "still exactly one entity: {authored:#?}");
    assert_eq!(authored[0].rev, Rev(2));
    assert_eq!(authored[0].content.subject, "Draft v2");

    send_now(&driver, &local).await;
    assert_eq!(
        gmail.mailbox_subjects(MAILBOX_SENT),
        vec!["Draft v2".to_string()],
        "the sent words are the last accepted edit"
    );

    // Flag the delivered message while base does not show its Sent copy yet:
    // the patch can only target the authored entity.
    driver.submit(UserEvent::Change(UserChange::Change {
        targets: vec![MessageRef::Authored(local.clone())],
        delta: Delta::adding(MessageState {
            mailboxes: BTreeSet::new(),
            keywords: BTreeSet::from([Keyword::FLAGGED]),
        }),
    }));

    // The pull shows the copy; adoption re-keys the patch onto it, and the
    // driver pushes it.
    driver.sync().await;
    driver.settle_patches().await;

    assert_eq!(driver.send_state(&local), None, "the entity retired");
    let sent = messages_in(&harness, &account, MAILBOX_SENT);
    assert_eq!(sent.len(), 1, "exactly one Sent row, no twin: {sent:#?}");
    assert!(
        sent[0].state.keywords.contains(&Keyword::FLAGGED),
        "the view shows the flag on the Sent copy"
    );
    let sent_uid = gmail
        .uid_of_subject("Draft v2")
        .expect("exactly one provider message carries the sent subject");
    assert_eq!(
        gmail.gmail_msgid(sent_uid).map(|id| id.to_string()),
        Some(sent[0].id.as_str().to_string()),
        "the view row is the provider's Sent copy"
    );
    assert!(
        gmail.message_flags(sent_uid).contains("\\Flagged"),
        "the re-keyed change reached the provider's Sent copy"
    );
    assert_eq!(gmail.smtp_submission_count(), 1);
    assert_eq!(gmail.mailbox_message_count(MAILBOX_DRAFTS), 0);
}

/// Discarding a draft that was never sent removes the entity and touches the
/// provider not at all.
#[tokio::test]
async fn discarded_draft_leaves_nothing_behind() {
    let gmail = GmailImapFixture::start_condstore_only().await;
    let harness = Harness::new();
    let account = AccountId::test("gmail-draft-discard");
    let driver = connect_account(&harness, &gmail, "gmail-draft-discard").await;
    let local = LocalId::test("compose-session-1");
    let wire_before = gmail.commands().len();

    compose(&driver, &local, "Never mind");
    driver.submit(UserEvent::Send {
        local: local.clone(),
        event: Event::Discard,
    });
    driver.sync().await;

    assert_eq!(driver.send_state(&local), None, "the draft is gone");
    assert_eq!(gmail.smtp_submission_count(), 0, "nothing was sent");
    assert_eq!(gmail.mailbox_message_count(MAILBOX_DRAFTS), 0);
    assert_eq!(gmail.mailbox_message_count(MAILBOX_SENT), 0);
    assert!(
        gmail.commands()[wire_before..]
            .iter()
            .all(|line| !line.contains("UID STORE") && !line.contains(" APPEND ")),
        "discarding a local draft must not mutate the provider"
    );
    assert!(messages_in(&harness, &account, MAILBOX_SENT).is_empty());
}
