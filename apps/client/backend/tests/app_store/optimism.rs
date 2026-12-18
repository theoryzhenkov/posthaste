//! Kernel user transactions showing in every query at once.

use super::*;

#[test]
fn a_user_change_shows_in_every_query_the_moment_the_kernel_commits_it() {
    let harness = Harness::seeded();
    assert_eq!(harness.count("inbox"), (4, 1));
    assert_eq!(harness.count("arch"), (1, 1));
    assert_eq!(harness.count("proj"), (1, 0));
    assert_eq!(harness.count("trash"), (0, 0));
    assert_eq!(harness.app.query_tags(&a1()).unwrap(), ["work"]);

    // Archive m1.
    harness.change(
        MessageRef::Remote(pid("m1")),
        Delta::new(state(&["arch"], &[]), state(&["inbox"], &[])).unwrap(),
    );
    assert_eq!(
        harness.matching(vec![eq(F::MailboxId, "inbox")]),
        ["m2", "m3", "m5"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::MailboxRole, "archive")]),
        ["m1", "m4"]
    );
    assert_eq!(harness.count("inbox"), (3, 1));
    assert_eq!(harness.count("arch"), (2, 1));
    let in_thread = harness.thread("t1");
    assert_eq!(ids(&in_thread), ["m1", "m2"]);
    assert_eq!(mailboxes(&in_thread[0]), ["arch"]);

    // Star m5 and tag it.
    harness.change(
        MessageRef::Remote(pid("m5")),
        Delta::adding(state(&[], &["$flagged", "later"])),
    );
    assert_eq!(
        harness.matching(vec![is(F::IsFlagged, true)]),
        ["m2", "m3", "m5"]
    );
    let starred = harness.thread("t-m5");
    assert!(starred[0].is_flagged);
    assert_eq!(keywords(&starred[0]), ["$flagged", "$seen", "later"]);
    assert_eq!(harness.app.query_tags(&a1()).unwrap(), ["later", "work"]);
    assert_eq!(
        harness.traverse(
            &everything(),
            2,
            MessageSortField::Flagged,
            SortDirection::Desc
        ),
        ["m5", "m3", "m2", "m4", "m1"]
    );

    // Read m2, unread m1.
    harness.change(
        MessageRef::Remote(pid("m2")),
        Delta::adding(state(&[], &["$seen"])),
    );
    harness.change(
        MessageRef::Remote(pid("m1")),
        Delta::removing(state(&[], &["$seen"])),
    );
    assert_eq!(harness.count("inbox"), (3, 0));
    assert_eq!(harness.count("arch"), (2, 2));
    assert_eq!(harness.matching(vec![is(F::IsRead, false)]), ["m1", "m4"]);
    let detail = harness
        .app
        .query_message_detail(&a1(), &message_id("m2"), "Work")
        .unwrap()
        .expect("m2 is visible");
    assert!(detail.summary.is_read);

    // Destroy m3.
    harness.user(
        UserEvent::Change(UserChange::Destroy {
            targets: vec![MessageRef::Remote(pid("m3"))],
        }),
        0,
    );
    assert_eq!(harness.matching(Vec::new()), ["m1", "m2", "m4", "m5"]);
    assert!(harness.thread("t-m3").is_empty());
    assert_eq!(harness.count("inbox"), (2, 0));
    assert_eq!(harness.count("proj"), (0, 0));
    assert_eq!(harness.app.query_tags(&a1()).unwrap(), ["later"]);
    assert!(harness
        .app
        .query_message_detail(&a1(), &message_id("m3"), "Work")
        .unwrap()
        .is_none());
}

#[test]
fn mailbox_counts_list_every_mailbox_by_role_then_name() {
    let harness = Harness::seeded();
    let counts = harness.app.query_mailbox_counts(&a1()).unwrap();
    let listed: Vec<(&str, &str, Option<MailboxRole>)> = counts
        .iter()
        .map(|row| (row.id.as_str(), row.name.as_str(), row.role))
        .collect();
    assert_eq!(
        listed,
        [
            ("proj", "Projects", None),
            ("arch", "Archive", Some(MailboxRole::Archive)),
            ("drafts", "Drafts", Some(MailboxRole::Drafts)),
            ("inbox", "Inbox", Some(MailboxRole::Inbox)),
            ("sent", "Sent", Some(MailboxRole::Sent)),
            ("trash", "Trash", Some(MailboxRole::Trash)),
        ]
    );
    assert!(harness
        .app
        .query_mailbox_counts(&account("a9"))
        .unwrap()
        .is_empty());
}
