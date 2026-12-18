//! Authored mail projected into Drafts, the outbox, and Sent.

use super::*;

fn content(subject: &str, body: &str, in_reply_to: Option<&str>) -> Content {
    Content {
        to: vec!["Bob <bob@example.com>".to_string()],
        cc: vec!["carol@example.com".to_string()],
        bcc: Vec::new(),
        subject: subject.to_string(),
        body: body.to_string(),
        attachments: vec![AttachmentRef {
            blob_id: BlobId::new("blob-upload").unwrap(),
            name: Some("notes.txt".to_string()),
            mime_type: None,
        }],
        headers: Box::new(ContentHeaders {
            from: Some("Me <me@example.com>".to_string()),
            in_reply_to: in_reply_to.map(ToString::to_string),
            references: None,
        }),
    }
}

fn compose(harness: &Harness, local: &LocalId, content: Content) {
    harness.user(
        UserEvent::Compose {
            local: local.clone(),
            content,
        },
        0,
    );
}

fn send(harness: &Harness, local: &LocalId, when: When) {
    harness.user(
        UserEvent::Send {
            local: local.clone(),
            event: Event::Send { when },
        },
        0,
    );
}

/// Claims the due send and settles it with `outcome`.
fn deliver(harness: &Harness, seconds: u64, outcome: SendOutcome) {
    let claimed = harness
        .kernel
        .run_claim(&a1(), &config(), &clocks(seconds))
        .unwrap();
    let command = claimed.command.expect("a send is due");
    assert!(matches!(command, Command::Send { .. }));
    harness
        .kernel
        .run_settle(
            &a1(),
            &command,
            Ok(Outcome::Send(outcome)),
            &config(),
            &clocks(seconds),
        )
        .unwrap();
}

#[test]
fn an_authored_message_shows_once_in_the_scope_of_its_send_state() {
    let harness = Harness::seeded();
    let local = lid("draft-1");
    let drafts = || harness.list(&all(vec![eq(F::MailboxRole, "drafts")]));
    let outbox = || harness.list(&all(vec![eq(F::MailboxRole, OUTBOX_SCOPE)]));
    let sent = || harness.list(&all(vec![eq(F::MailboxRole, "sent")]));

    // Composing: in Drafts, rendered from its content.
    compose(
        &harness,
        &local,
        content("Hello Bob", "Draft body text", None),
    );
    let composing = drafts();
    assert_eq!(ids(&composing), ["draft-1"]);
    let draft = &composing[0];
    assert_eq!(draft.subject.as_deref(), Some("Hello Bob"));
    assert_eq!(draft.from_name.as_deref(), Some("Me"));
    assert_eq!(draft.from_email.as_deref(), Some("me@example.com"));
    assert_eq!(draft.to[0].email, "bob@example.com");
    assert_eq!(draft.cc[0].email, "carol@example.com");
    assert_eq!(draft.preview.as_deref(), Some("Draft body text"));
    assert!(draft.has_attachment);
    assert!(draft.is_read);
    assert_eq!(keywords(draft), ["$draft", "$seen"]);
    assert_eq!(mailboxes(draft), ["drafts"]);
    assert_eq!(draft.draft_id.as_deref(), Some("draft-1"));
    assert_eq!(
        draft.rfc_message_id.as_deref(),
        Some(MessageIdHeader::from_local(&local).normalized())
    );
    assert_eq!(draft.version, None);
    assert_eq!(draft.source_thread_id.as_str(), "authored:draft-1");
    assert_eq!(
        harness.matching(vec![eq(F::MailboxId, "drafts")]),
        ["draft-1"]
    );
    assert_eq!(harness.count("drafts"), (1, 0));
    assert!(outbox().is_empty());
    // It is a message like any other to the rest of the rule language.
    assert_eq!(
        harness.matching(vec![contains(F::Subject, "hello")]),
        ["draft-1"]
    );
    assert_eq!(
        harness.matching(vec![eq(F::Keyword, "$draft")]),
        ["draft-1"]
    );
    assert_eq!(harness.matching(Vec::new()).len(), 6);

    let detail = harness
        .app
        .query_message_detail(&a1(), &message_id("draft-1"), "Work")
        .unwrap()
        .expect("a draft has a detail");
    assert_eq!(detail.summary.id.as_str(), "draft-1");
    assert_eq!(detail.body_text.as_deref(), Some("Draft body text"));
    assert_eq!(detail.body_html, None);
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.attachments[0].blob_id.as_str(), "blob-upload");
    assert_eq!(detail.attachments[0].filename.as_deref(), Some("notes.txt"));
    assert_eq!(detail.attachments[0].mime_type, "application/octet-stream");

    // Held: out of Drafts, in the outbox, in no mailbox.
    send(&harness, &local, When::Now);
    assert!(drafts().is_empty());
    assert_eq!(harness.count("drafts"), (0, 0));
    let held = outbox();
    assert_eq!(ids(&held), ["draft-1"]);
    assert!(mailboxes(&held[0]).is_empty());
    assert_eq!(keywords(&held[0]), ["$seen"]);
    assert_eq!(harness.matching(Vec::new()).len(), 6);

    // Sending: still in the outbox.
    let claimed = harness
        .kernel
        .run_claim(&a1(), &config(), &clocks(1))
        .unwrap();
    let command = claimed.command.expect("the send is due");
    assert_eq!(ids(&outbox()), ["draft-1"]);
    assert!(drafts().is_empty() && sent().is_empty());

    // Delivered: in Sent, from local content, before any Sent copy exists.
    harness
        .kernel
        .run_settle(
            &a1(),
            &command,
            Ok(Outcome::Send(SendOutcome::Accepted)),
            &config(),
            &clocks(1),
        )
        .unwrap();
    assert!(outbox().is_empty());
    let delivered = sent();
    assert_eq!(ids(&delivered), ["draft-1"]);
    assert_eq!(mailboxes(&delivered[0]), ["sent"]);
    assert_eq!(harness.count("sent"), (1, 0));

    // A change to the delivered message shows before its copy arrives.
    harness.change(
        MessageRef::Authored(local.clone()),
        Delta::adding(state(&[], &["$flagged"])),
    );
    assert!(sent()[0].is_flagged);
    assert_eq!(harness.matching(vec![is(F::IsFlagged, true)]).len(), 3);

    // The Sent copy arrives carrying the authored Message-ID: it stays hidden
    // while the authored message exists, so there is one row, not two.
    harness.ingest(
        &a1(),
        &[mail("s1", &["sent"], 6000)
            .keywords(&["$seen"])
            .subject("Hello Bob")
            .thread("t-sent")
            .rfc_message_id(MessageIdHeader::from_local(&local).normalized())],
    );
    assert_eq!(ids(&sent()), ["draft-1"]);
    assert_eq!(harness.count("sent"), (1, 0));
    assert_eq!(harness.matching(Vec::new()).len(), 6);
    assert!(harness
        .app
        .query_message_detail(&a1(), &message_id("s1"), "Work")
        .unwrap()
        .is_none());
    // The authored message already sits in its copy's thread.
    assert_eq!(ids(&harness.thread("t-sent")), ["draft-1"]);

    // Retirement swaps the authored row for the copy, patch and all.
    harness
        .kernel
        .run_claim(&a1(), &config(), &clocks(2))
        .unwrap();
    let retired = sent();
    assert_eq!(ids(&retired), ["s1"]);
    assert!(retired[0].is_flagged);
    assert_eq!(retired[0].received_at, at(6000));
    assert_eq!(harness.count("sent"), (1, 0));
    assert_eq!(ids(&harness.thread("t-sent")), ["s1"]);
    assert_eq!(harness.matching(Vec::new()).len(), 6);
}

#[test]
fn an_authored_message_takes_its_thread_and_date_from_what_is_known() {
    let harness = Harness::seeded();

    // A reply joins its parent's thread and sorts last in it.
    let reply = lid("reply-1");
    compose(
        &harness,
        &reply,
        content("Re: Budget report", "Looks good.", Some("<m1@example.com>")),
    );
    let thread = harness.thread("t1");
    assert_eq!(ids(&thread), ["m1", "m2", "reply-1"]);
    assert_eq!(thread[2].in_reply_to.as_deref(), Some("<m1@example.com>"));
    assert_eq!(
        harness.matching(vec![eq(F::ConversationId, "t1")]),
        ["m1", "m2", "reply-1"]
    );

    // Without a date of its own, local work sorts as the newest mail.
    let undated = &harness.list(&all(vec![eq(F::MessageId, "reply-1")]))[0];
    assert_eq!(undated.received_at.to_string(), "9999-12-31T23:59:59.999Z");
    assert_eq!(
        harness.traverse(
            &everything(),
            2,
            MessageSortField::Date,
            SortDirection::Desc
        ),
        ["reply-1", "m5", "m4", "m3", "m2", "m1"]
    );

    // A scheduled send carries its send time.
    let scheduled = lid("later-1");
    compose(&harness, &scheduled, content("Later", "Scheduled.", None));
    send(&harness, &scheduled, When::At(at(4500)));
    let held = harness.list(&all(vec![eq(F::MailboxRole, OUTBOX_SCOPE)]));
    assert_eq!(ids(&held), ["later-1"]);
    assert_eq!(held[0].received_at, at(4500));
    assert_eq!(
        harness.traverse(&everything(), 3, MessageSortField::Date, SortDirection::Asc),
        ["m1", "m2", "m3", "m4", "later-1", "m5", "reply-1"]
    );
}

#[test]
fn a_failed_send_returns_to_drafts_and_a_discard_removes_the_message() {
    let harness = Harness::seeded();
    let local = lid("draft-2");
    compose(&harness, &local, content("Bounce", "Body.", None));
    send(&harness, &local, When::Now);
    deliver(
        &harness,
        1,
        SendOutcome::Rejected(Reason("recipient refused".to_string())),
    );
    let failed = harness.list(&all(vec![eq(F::MailboxRole, "drafts")]));
    assert_eq!(ids(&failed), ["draft-2"]);
    assert_eq!(keywords(&failed[0]), ["$draft", "$seen"]);
    assert_eq!(harness.count("drafts"), (1, 0));
    assert!(harness
        .matching(vec![eq(F::MailboxRole, OUTBOX_SCOPE)])
        .is_empty());

    harness.user(
        UserEvent::Send {
            local,
            event: Event::Discard,
        },
        2,
    );
    assert!(harness
        .matching(vec![eq(F::MailboxRole, "drafts")])
        .is_empty());
    assert_eq!(harness.count("drafts"), (0, 0));
    assert!(harness
        .app
        .query_message_detail(&a1(), &message_id("draft-2"), "Work")
        .unwrap()
        .is_none());
}
