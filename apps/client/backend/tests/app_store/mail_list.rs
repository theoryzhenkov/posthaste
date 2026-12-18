//! Mail-list sorting, keyset pagination, and row conversion.

use super::*;

#[test]
fn the_mail_list_sorts_by_every_field_and_pages_without_gaps() {
    let harness = Harness::seeded();
    let cases: [(MessageSortField, [&str; 5]); 5] = [
        (MessageSortField::Date, ["m1", "m2", "m3", "m4", "m5"]),
        // By the sender's name, or the email when there is no name.
        (MessageSortField::From, ["m1", "m2", "m3", "m4", "m5"]),
        // Case-insensitive: "50% off_sale", "apple pie", "Budget report", ...
        (MessageSortField::Subject, ["m5", "m2", "m1", "m4", "m3"]),
        // Unflagged first; ties by message id.
        (MessageSortField::Flagged, ["m1", "m4", "m5", "m2", "m3"]),
        (MessageSortField::Attachment, ["m1", "m3", "m5", "m2", "m4"]),
    ];
    for (sort, ascending) in cases {
        let descending: Vec<&str> = ascending.iter().rev().copied().collect();
        for limit in [1, 2, 3, 5, 50] {
            assert_eq!(
                harness.traverse(&everything(), limit, sort, SortDirection::Asc),
                ascending,
                "{sort:?} ascending, windows of {limit}"
            );
            assert_eq!(
                harness.traverse(&everything(), limit, sort, SortDirection::Desc),
                descending,
                "{sort:?} descending, windows of {limit}"
            );
        }
    }
}

#[test]
fn a_window_reports_its_cursor_only_when_more_follow() {
    let harness = Harness::seeded();
    let first = harness
        .page(
            &everything(),
            2,
            None,
            MessageSortField::Date,
            SortDirection::Desc,
        )
        .unwrap();
    assert_eq!(ids(&first.items), ["m5", "m4"]);
    let cursor = first.next_cursor.expect("more messages follow");
    assert_eq!(cursor.sort_value, at(4000).to_string());
    assert_eq!(cursor.source_id, a1());
    assert_eq!(cursor.message_id.as_str(), "m4");

    // An exact fit ends the list: no cursor to an empty window.
    let rest = harness
        .page(
            &everything(),
            3,
            Some(&cursor),
            MessageSortField::Date,
            SortDirection::Desc,
        )
        .unwrap();
    assert_eq!(ids(&rest.items), ["m3", "m2", "m1"]);
    assert!(rest.next_cursor.is_none());

    // A limit of zero still serves one row; a huge one is clamped.
    let one = harness
        .page(
            &everything(),
            0,
            None,
            MessageSortField::Date,
            SortDirection::Desc,
        )
        .unwrap();
    assert_eq!(ids(&one.items), ["m5"]);
    let clamped = harness
        .page(
            &everything(),
            usize::MAX,
            None,
            MessageSortField::Date,
            SortDirection::Desc,
        )
        .unwrap();
    assert_eq!(clamped.items.len(), 5);
}

#[test]
fn a_cursor_that_does_not_fit_its_sort_is_refused() {
    let harness = Harness::seeded();
    let cursor = |sort_value: &str| MessageCursor {
        sort_value: sort_value.to_string(),
        source_id: a1(),
        message_id: message_id("m3"),
    };
    for (sort, sort_value) in [
        (MessageSortField::Date, "not a date"),
        (MessageSortField::Flagged, "yes"),
        (MessageSortField::Attachment, ""),
    ] {
        let result = harness.page(
            &everything(),
            2,
            Some(&cursor(sort_value)),
            sort,
            SortDirection::Asc,
        );
        assert!(
            matches!(result, Err(AppStoreError::InvalidQuery(_))),
            "{sort:?} {sort_value:?}"
        );
    }
    // A date cursor in another RFC 3339 form seeks as the same instant.
    let offset_form = harness
        .page(
            &everything(),
            5,
            Some(&cursor("1970-01-01T02:50:00+02:00")),
            MessageSortField::Date,
            SortDirection::Asc,
        )
        .unwrap();
    assert_eq!(ids(&offset_form.items), ["m4", "m5"]);
}

#[test]
fn a_summary_carries_the_stored_message_without_loss() {
    let harness = Harness::seeded();
    let items = harness.list(&all(vec![eq(F::MessageId, "m2")]));
    let [m2] = items.as_slice() else {
        panic!("expected one message, got {items:?}");
    };
    assert_eq!(m2.source_id, a1());
    assert_eq!(m2.source_name, "Work");
    assert_eq!(m2.source_thread_id.as_str(), "t1");
    assert_eq!(m2.conversation_id.as_str(), "t1");
    assert_eq!(m2.subject.as_deref(), Some("apple pie"));
    assert_eq!(m2.from_name, None);
    assert_eq!(m2.from_email.as_deref(), Some("bob@example.com"));
    assert_eq!(
        m2.to,
        [
            Recipient {
                name: None,
                email: "carol@example.com".to_string()
            },
            Recipient {
                name: Some("Dave D".to_string()),
                email: "dave@example.com".to_string()
            },
        ]
    );
    assert!(m2.cc.is_empty() && m2.bcc.is_empty() && m2.reply_to.is_empty());
    assert_eq!(m2.preview.as_deref(), Some("preview of m2"));
    assert_eq!(m2.received_at, at(2000));
    assert!(m2.has_attachment);
    assert!(!m2.is_read);
    assert!(m2.is_flagged);
    assert_eq!(mailboxes(m2), ["inbox"]);
    assert_eq!(keywords(m2), ["$flagged"]);
    assert_eq!(m2.rfc_message_id.as_deref(), Some("m2@example.com"));
    assert_eq!(m2.in_reply_to, None);
    assert_eq!(m2.draft_id, None);
    assert!(m2.version.is_some());

    let m1 = &harness.list(&all(vec![eq(F::MessageId, "m1")]))[0];
    assert_eq!(m1.from_name.as_deref(), Some("Alice Adams"));
    assert_eq!(m1.from_email.as_deref(), Some("alice@example.com"));
    assert!(m1.is_read);
}
