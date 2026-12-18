//! `MailQueryRule` evaluation over the views.

use super::*;

#[test]
fn rules_scope_by_account_and_source_name() {
    let mut harness = Harness::seeded();
    let a2 = account("a2");
    harness.ingest_mailboxes(&a2, &[("inbox", "Inbox", Some(MailboxRole::Inbox))]);
    harness.ingest(&a2, &[mail("n1", &["inbox"], 2500).subject("Home news")]);
    harness.names.insert(a2.clone(), "Home".to_string());

    assert_eq!(
        harness.matching(Vec::new()),
        ["m1", "m2", "n1", "m3", "m4", "m5"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::SourceId, "a1")]),
        ["m1", "m2", "m3", "m4", "m5"]
    );
    assert_eq!(harness.matching(vec![eq(F::SourceId, "a2")]), ["n1"]);
    assert_eq!(
        harness.matching(vec![one_of(F::SourceId, &["a2", "a9"])]),
        ["n1"]
    );
    assert!(harness.matching(vec![eq(F::SourceId, "a9")]).is_empty());
    assert_eq!(
        harness.matching(vec![contains(F::SourceName, "hom")]),
        ["n1"]
    );
    assert_eq!(harness.matching(vec![eq(F::SourceName, "Home")]), ["n1"]);
    // The same mailbox id in two accounts is two mailboxes.
    assert_eq!(
        harness.matching(vec![eq(F::SourceId, "a2"), eq(F::MailboxId, "inbox")]),
        ["n1"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::MailboxId, "inbox")]),
        ["m1", "m2", "n1", "m3", "m5"]
    );
    // An account scope holds under negation and for flags too.
    assert_eq!(
        harness.matching(vec![eq(F::SourceId, "a1"), not(eq(F::MailboxId, "inbox"))]),
        ["m4"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::SourceId, "a2"), is(F::IsRead, false)]),
        ["n1"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::SourceId, "a1"), is(F::IsRead, false)]),
        ["m2", "m4"]
    );
    assert_eq!(
        harness.traverse(
            &all(vec![eq(F::SourceId, "a1")]),
            2,
            MessageSortField::Flagged,
            SortDirection::Desc
        ),
        ["m3", "m2", "m5", "m4", "m1"]
    );

    // Sorted by source name, then by account and message id.
    assert_eq!(
        harness.traverse(
            &everything(),
            4,
            MessageSortField::Source,
            SortDirection::Asc
        ),
        ["n1", "m1", "m2", "m3", "m4", "m5"]
    );
    let n1 = &harness.list(&all(vec![eq(F::SourceId, "a2")]))[0];
    assert_eq!(n1.source_name, "Home");

    // An account without a name is named, filtered, and sorted by its id.
    harness.names.remove(&a2);
    assert_eq!(harness.matching(vec![eq(F::SourceName, "a2")]), ["n1"]);
    assert_eq!(
        harness.list(&all(vec![eq(F::SourceId, "a2")]))[0].source_name,
        "a2"
    );
    assert_eq!(
        harness.traverse(
            &everything(),
            4,
            MessageSortField::Source,
            SortDirection::Desc
        ),
        ["m5", "m4", "m3", "m2", "m1", "n1"]
    );
}

#[test]
fn rules_match_mailboxes_by_id_name_and_role() {
    let harness = Harness::seeded();
    assert_eq!(
        harness.matching(vec![eq(F::MailboxId, "inbox")]),
        ["m1", "m2", "m3", "m5"]
    );
    assert_eq!(
        harness.matching(vec![one_of(F::MailboxId, &["arch", "proj"])]),
        ["m3", "m4"]
    );
    assert!(harness.matching(vec![one_of(F::MailboxId, &[])]).is_empty());
    assert_eq!(
        harness.matching(vec![not(eq(F::MailboxId, "inbox"))]),
        ["m4"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::MailboxName, "Projects")]),
        ["m3"]
    );
    assert_eq!(
        harness.matching(vec![contains(F::MailboxName, "ARCH")]),
        ["m4"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::MailboxRole, "archive")]),
        ["m4"]
    );
    assert_eq!(
        harness.matching(vec![one_of(F::MailboxRole, &["archive", "trash"])]),
        ["m4"]
    );
}

#[test]
fn a_role_override_moves_the_role_for_rules_and_counts() {
    let harness = Harness::seeded();
    let (proj, arch) = (mailbox_id("proj"), mailbox_id("arch"));
    assert_eq!(harness.app.role_override(&a1(), &proj).unwrap(), None);

    // A local role on a mailbox the provider gave none.
    harness
        .app
        .set_role_override(&a1(), &proj, MailboxRole::Snooze)
        .unwrap();
    assert_eq!(
        harness.app.role_override(&a1(), &proj).unwrap(),
        Some(MailboxRole::Snooze)
    );
    assert_eq!(harness.role_of("proj"), Some(MailboxRole::Snooze));
    assert_eq!(harness.matching(vec![eq(F::MailboxRole, "snooze")]), ["m3"]);

    // At most one mailbox per role: giving it to another takes it from the first.
    harness
        .app
        .set_role_override(&a1(), &arch, MailboxRole::Snooze)
        .unwrap();
    assert_eq!(harness.app.role_override(&a1(), &proj).unwrap(), None);
    assert_eq!(harness.role_of("proj"), None);
    // The override wins over the provider's role for that mailbox.
    assert_eq!(harness.role_of("arch"), Some(MailboxRole::Snooze));
    assert_eq!(harness.matching(vec![eq(F::MailboxRole, "snooze")]), ["m4"]);
    assert!(harness
        .matching(vec![eq(F::MailboxRole, "archive")])
        .is_empty());

    // Clearing shows the provider's role again.
    assert!(harness.app.clear_role_override(&a1(), &arch).unwrap());
    assert!(!harness.app.clear_role_override(&a1(), &arch).unwrap());
    assert_eq!(harness.role_of("arch"), Some(MailboxRole::Archive));

    // Overriding a role the provider gave elsewhere moves it: the provider's
    // archive mailbox stops being the archive while the override stands.
    harness
        .app
        .set_role_override(&a1(), &proj, MailboxRole::Archive)
        .unwrap();
    assert_eq!(harness.role_of("proj"), Some(MailboxRole::Archive));
    assert_eq!(harness.role_of("arch"), None);
    assert_eq!(
        harness.matching(vec![eq(F::MailboxRole, "archive")]),
        ["m3"]
    );

    // Setting the same override again changes nothing; another account is untouched.
    harness
        .app
        .set_role_override(&a1(), &proj, MailboxRole::Archive)
        .unwrap();
    harness
        .app
        .set_role_override(&account("a2"), &proj, MailboxRole::Archive)
        .unwrap();
    assert_eq!(harness.role_of("proj"), Some(MailboxRole::Archive));
    assert!(harness.app.clear_role_override(&a1(), &proj).unwrap());
    assert_eq!(
        harness.matching(vec![eq(F::MailboxRole, "archive")]),
        ["m4"]
    );
}

#[test]
fn rules_match_flags_keywords_and_threads() {
    let harness = Harness::seeded();
    assert_eq!(
        harness.matching(vec![is(F::IsRead, true)]),
        ["m1", "m3", "m5"]
    );
    assert_eq!(harness.matching(vec![is(F::IsRead, false)]), ["m2", "m4"]);
    assert_eq!(harness.matching(vec![is(F::IsFlagged, true)]), ["m2", "m3"]);
    assert_eq!(
        harness.matching(vec![is(F::IsFlagged, false)]),
        ["m1", "m4", "m5"]
    );
    assert_eq!(
        harness.matching(vec![is(F::HasAttachment, true)]),
        ["m2", "m4"]
    );
    assert_eq!(
        harness.matching(vec![is(F::HasAttachment, false)]),
        ["m1", "m3", "m5"]
    );
    assert_eq!(harness.matching(vec![eq(F::Keyword, "work")]), ["m3"]);
    // Keywords compare in canonical form.
    assert_eq!(
        harness.matching(vec![eq(F::Keyword, "$FLAGGED")]),
        ["m2", "m3"]
    );
    assert_eq!(
        harness.matching(vec![one_of(F::Keyword, &["work", "nope"])]),
        ["m3"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::ConversationId, "t1")]),
        ["m1", "m2"]
    );
    assert_eq!(
        harness.matching(vec![one_of(F::ThreadId, &["t-m3", "t-m4"])]),
        ["m3", "m4"]
    );
    assert_eq!(harness.matching(vec![eq(F::MessageId, "m5")]), ["m5"]);
}

#[test]
fn rules_match_text_fields_with_every_text_operator() {
    let harness = Harness::seeded();
    assert_eq!(harness.matching(vec![contains(F::FromName, "ali")]), ["m1"]);
    assert_eq!(
        harness.matching(vec![eq(F::FromEmail, "bob@example.com")]),
        ["m2"]
    );
    assert_eq!(
        harness.matching(vec![text(F::FromEmail, Op::EndsWith, "@EXAMPLE.com")]),
        ["m1", "m2", "m3", "m4", "m5"]
    );
    assert_eq!(
        harness.matching(vec![one_of(
            F::FromEmail,
            &["carol@example.com", "dave@example.com"]
        )]),
        ["m3", "m4"]
    );
    // A recipient matches by email or by name.
    assert_eq!(harness.matching(vec![contains(F::To, "dave d")]), ["m2"]);
    assert_eq!(harness.matching(vec![contains(F::To, "carol@")]), ["m2"]);
    assert_eq!(harness.matching(vec![eq(F::To, "bob@example.com")]), ["m1"]);
    assert_eq!(
        harness.matching(vec![one_of(F::To, &["dave@example.com"])]),
        ["m2"]
    );
    assert_eq!(
        harness.matching(vec![text(F::To, Op::BeginsWith, "bob")]),
        ["m1"]
    );
    assert_eq!(
        harness.matching(vec![text(F::To, Op::Regex, "^(carol|bob)@")]),
        ["m1", "m2"]
    );

    assert_eq!(
        harness.matching(vec![contains(F::Subject, "ZEBRA")]),
        ["m3"]
    );
    assert_eq!(harness.matching(vec![eq(F::Subject, "apple pie")]), ["m2"]);
    assert_eq!(
        harness.matching(vec![text(F::Subject, Op::BeginsWith, "bud")]),
        ["m1"]
    );
    assert_eq!(
        harness.matching(vec![text(F::Subject, Op::EndsWith, "NOTES")]),
        ["m4"]
    );
    assert_eq!(
        harness.matching(vec![text(F::Subject, Op::Regex, "^[a-z]+ pie$")]),
        ["m2"]
    );
    // LIKE wildcards in the value match themselves.
    assert_eq!(harness.matching(vec![contains(F::Subject, "%")]), ["m5"]);
    assert_eq!(harness.matching(vec![contains(F::Subject, "_")]), ["m5"]);
    assert_eq!(
        harness.matching(vec![text(F::Subject, Op::BeginsWith, "50%")]),
        ["m5"]
    );
    assert_eq!(
        harness.matching(vec![contains(F::Preview, "of m4")]),
        ["m4"]
    );
    // Hostile text is a value like any other.
    assert!(harness
        .matching(vec![contains(
            F::Subject,
            "'; DROP TABLE base_messages; --"
        )])
        .is_empty());
    assert_eq!(harness.matching(Vec::new()).len(), 5);
}

#[test]
fn rules_compare_sizes_and_dates() {
    let harness = Harness::seeded();
    assert_eq!(
        harness.matching(vec![text(F::Size, Op::Gt, "400")]),
        ["m2", "m5"]
    );
    assert_eq!(harness.matching(vec![text(F::Size, Op::Le, "100")]), ["m1"]);

    // 3000 seconds after the epoch, as an instant in two forms.
    assert_eq!(
        harness.matching(vec![text(F::ReceivedAt, Op::Lt, "1970-01-01T00:50:00Z")]),
        ["m1", "m2"]
    );
    let absolute = MailQueryValue::Date(DateValue::Absolute {
        value: "1970-01-01T02:50:00+02:00".to_string(),
    });
    assert_eq!(
        harness.matching(vec![node(F::ReceivedAt, Op::Ge, absolute)]),
        ["m3", "m4", "m5"]
    );

    // A relative bound rolls with the clock: all of this mail is decades old.
    let last_week = || {
        MailQueryValue::Date(DateValue::Relative {
            amount: 1,
            unit: DateUnit::Weeks,
        })
    };
    assert!(harness
        .matching(vec![node(F::ReceivedAt, Op::Gt, last_week())])
        .is_empty());
    assert_eq!(
        harness
            .matching(vec![node(F::ReceivedAt, Op::Lt, last_week())])
            .len(),
        5
    );
}

#[test]
fn rules_combine_with_negation_and_nested_groups() {
    let harness = Harness::seeded();
    assert_eq!(
        harness.matching(vec![not(is(F::IsRead, true))]),
        ["m2", "m4"]
    );
    assert_eq!(
        harness.matching(vec![
            eq(F::MailboxId, "inbox"),
            any(vec![is(F::IsFlagged, true), contains(F::Subject, "budget")]),
        ]),
        ["m1", "m2", "m3"]
    );
    assert_eq!(
        harness.matching(vec![not(any(vec![
            is(F::IsFlagged, true),
            is(F::HasAttachment, true)
        ]))]),
        ["m1", "m5"]
    );
    assert_eq!(
        harness.matching(vec![any(vec![
            group(
                MailQueryGroupOperator::All,
                vec![eq(F::MailboxId, "arch"), is(F::IsRead, false)]
            ),
            group(
                MailQueryGroupOperator::All,
                vec![eq(F::Keyword, "work"), not(eq(F::MailboxId, "trash"))]
            ),
        ])]),
        ["m3", "m4"]
    );
    // An empty group matches everything; negated, nothing.
    assert_eq!(harness.matching(vec![any(Vec::new())]).len(), 5);
    assert!(harness.matching(vec![not(any(Vec::new()))]).is_empty());
}

#[test]
fn a_rule_the_schema_does_not_allow_is_an_invalid_query() {
    let harness = Harness::seeded();
    for rule in [
        all(vec![text(F::Subject, Op::Lt, "a")]),
        all(vec![contains(F::MailboxId, "in")]),
        all(vec![is(F::Subject, true)]),
        all(vec![text(F::Size, Op::Gt, "large")]),
    ] {
        let result = harness.page(&rule, 10, None, MessageSortField::Date, SortDirection::Desc);
        assert!(
            matches!(result, Err(AppStoreError::InvalidQuery(_))),
            "{rule:?}"
        );
    }
    // A pattern that does not compile fails the query instead of matching nothing.
    let bad_regex = harness.page(
        &all(vec![text(F::Subject, Op::Regex, "(unclosed")]),
        10,
        None,
        MessageSortField::Date,
        SortDirection::Desc,
    );
    assert!(matches!(bad_regex, Err(AppStoreError::Sqlite(_))));
}
