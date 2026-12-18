//! Declarative TOML fixture loader: a fixture declares accounts + messages
//! (with field overrides); loading it creates the accounts and seeds the
//! messages into the kernel store's base plane, so the view reflects the
//! declared state.
//!
// spec: docs/testing/L1#declarative-fixtures

use posthaste_config::ConfigRepository;
use posthaste_testkit::Harness;
use posthaste_vocab::{AccountId, Keyword, MailboxId};

const FIXTURE_TOML: &str = r#"
[[accounts]]
id = "a"

  [[accounts.messages]]
  id = "m-1"
  mailbox = "inbox"
  subject = "Welcome to Posthaste"
  keywords = ["$seen", "$flagged"]

  [[accounts.messages]]
  id = "m-2"
  mailbox = "inbox"
"#;

#[test]
fn declarative_fixture_loads_accounts_and_messages_into_the_view() {
    let harness = Harness::new();
    let accounts = harness
        .load_fixture_toml(FIXTURE_TOML)
        .expect("fixture should load");

    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].as_str(), "a");
    // The account itself landed in the config repository.
    assert!(
        harness
            .config
            .get_source(&accounts[0])
            .expect("config should read")
            .is_some(),
        "the declared account should be saved"
    );

    let messages = harness.messages(&AccountId::test("a"));

    // Both declared messages are present.
    assert_eq!(messages.len(), 2);
    // Subject overrides landed: the declared subject for m-1, the default for m-2.
    let subjects: Vec<&str> = messages.iter().map(|m| m.meta.subject.as_str()).collect();
    assert!(
        subjects.contains(&"Welcome to Posthaste"),
        "declared subject override should be present; got {subjects:?}"
    );
    assert!(
        subjects.contains(&"Subject m-2"),
        "default subject should still apply when unset; got {subjects:?}"
    );
    // Keyword overrides landed: m-1 is flagged (declared), m-2 is not (default).
    let flagged = messages
        .iter()
        .find(|m| m.meta.subject == "Welcome to Posthaste")
        .expect("m-1 should be present");
    assert!(
        flagged.state.keywords.contains(&Keyword::FLAGGED),
        "declared $flagged keyword should apply"
    );
    let plain = messages
        .iter()
        .find(|m| m.meta.subject == "Subject m-2")
        .expect("m-2 should be present");
    assert_eq!(
        plain.state.keywords,
        Keyword::test_set(["$seen"]),
        "an undeclared keyword set defaults to read"
    );
}

const UNREAD_FIXTURE_TOML: &str = r#"
[[accounts]]
id = "a"

  [[accounts.messages]]
  id = "m-read"
  mailbox = "inbox"
  keywords = ["$seen"]

  [[accounts.messages]]
  id = "m-unread"
  mailbox = "inbox"
  keywords = []
"#;

#[test]
fn fixture_unread_message_is_counted_in_the_mailbox_view() {
    // A message without `$seen` is unread; the mailbox's view must show both
    // messages and exactly one of them unread.
    let harness = Harness::new();
    let accounts = harness
        .load_fixture_toml(UNREAD_FIXTURE_TOML)
        .expect("fixture should load");
    let inbox = MailboxId::test("inbox");

    // The seeded inbox is a real mailbox in base, with its role parsed.
    let mailboxes = harness
        .store
        .view_mailboxes(&accounts[0])
        .expect("mailboxes should load");
    assert_eq!(mailboxes.len(), 1, "only the seeded inbox: {mailboxes:#?}");
    assert_eq!(mailboxes[0].mailbox_id.as_ref(), Some(&inbox));
    assert_eq!(mailboxes[0].role, Some(posthaste_vocab::MailboxRole::Inbox));

    let counts = harness
        .store
        .view_mailbox_counts(&accounts[0])
        .expect("counts should load");
    assert_eq!(
        counts.get(&inbox),
        Some(&2),
        "both messages are in the inbox"
    );

    let unread: Vec<String> = harness
        .messages_in(&accounts[0], &inbox)
        .into_iter()
        .filter(|m| !m.state.keywords.contains(&Keyword::SEEN))
        .map(|m| m.id.into_string())
        .collect();
    assert_eq!(
        unread,
        vec!["m-unread".to_string()],
        "exactly the message without $seen is unread"
    );
}

#[test]
fn reseeding_a_message_replaces_its_state_and_programmatic_seeds_use_the_baseline() {
    let harness = Harness::new();
    let account = AccountId::test("a");

    harness.seed_messages(&account, &[("m-1", "inbox"), ("m-2", "archive")]);
    let seeded = harness.messages(&account);
    assert_eq!(seeded.len(), 2);
    assert_eq!(seeded[0].meta.subject, "Subject m-1");
    assert_eq!(
        seeded[0].meta.from,
        vec!["Alice <alice@example.com>".to_string()]
    );

    // A later seed of the same id wins (linearizable arrival order).
    harness.seed_messages(&account, &[("m-1", "archive")]);
    let archive = harness.messages_in(&account, &MailboxId::test("archive"));
    assert_eq!(archive.len(), 2, "m-1 moved to archive beside m-2");
    assert!(
        harness
            .messages_in(&account, &MailboxId::test("inbox"))
            .is_empty(),
        "the re-seed replaced m-1's mailboxes"
    );
}
