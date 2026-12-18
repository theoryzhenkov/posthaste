//! The body cache, attachments, and the full-text index.

use super::*;

fn invoice_body() -> FetchedBody {
    FetchedBody {
        body_html: Some("<p>The quarterly invoice is attached.</p>".to_string()),
        body_text: Some("The quarterly invoice is attached. Don't panic!".to_string()),
        raw_mime: Some(b"Subject: Budget report\r\n\r\nraw".to_vec()),
        attachments: vec![
            FetchedAttachment {
                blob_id: BlobId::new("blob-pdf").unwrap(),
                name: Some("invoice.pdf".to_string()),
                mime_type: "application/pdf".to_string(),
                size: 1234,
                cid: None,
                is_inline: false,
                bytes: None,
            },
            FetchedAttachment {
                blob_id: BlobId::new("blob-logo").unwrap(),
                name: None,
                mime_type: "image/png".to_string(),
                size: 3,
                cid: Some("logo@example.com".to_string()),
                is_inline: true,
                bytes: Some(vec![1, 2, 3]),
            },
        ],
        list_unsubscribe: Some(
            "<mailto:leave@example.com?subject=unsubscribe>,\r\n <https://example.com/leave?id=7>"
                .to_string(),
        ),
        list_unsubscribe_post: Some("List-Unsubscribe=One-Click".to_string()),
    }
}

#[test]
fn a_fetched_body_is_cached_with_its_attachments_and_unsubscribe_targets() {
    let harness = Harness::seeded();
    let (m1, pdf, logo) = (
        pid("m1"),
        BlobId::new("blob-pdf").unwrap(),
        BlobId::new("blob-logo").unwrap(),
    );
    assert!(harness.app.message_body(&a1(), &m1).unwrap().is_none());
    let before = harness
        .app
        .query_message_detail(&a1(), &message_id("m1"), "Work")
        .unwrap()
        .expect("m1 is visible");
    assert_eq!(before.body_text, None);
    assert!(before.attachments.is_empty());

    harness
        .app
        .store_body(&a1(), &m1, &invoice_body(), at(9000))
        .unwrap();

    let detail = harness
        .app
        .query_message_detail(&a1(), &message_id("m1"), "Work")
        .unwrap()
        .expect("m1 is visible");
    assert_eq!(detail.summary.subject.as_deref(), Some("Budget report"));
    assert_eq!(
        detail.body_html.as_deref(),
        Some("<p>The quarterly invoice is attached.</p>")
    );
    assert_eq!(
        detail.body_text.as_deref(),
        Some("The quarterly invoice is attached. Don't panic!")
    );
    assert!(detail.raw_message.is_none());
    let [first, second] = detail.attachments.as_slice() else {
        panic!("expected two attachments, got {:?}", detail.attachments);
    };
    assert_eq!(first.id, "0");
    assert_eq!(first.blob_id, pdf);
    assert_eq!(first.filename.as_deref(), Some("invoice.pdf"));
    assert_eq!(first.mime_type, "application/pdf");
    assert_eq!(first.size, 1234);
    assert_eq!(first.disposition.as_deref(), Some("attachment"));
    assert!(!first.is_inline);
    assert_eq!(second.id, "1");
    assert_eq!(second.cid.as_deref(), Some("logo@example.com"));
    assert_eq!(second.disposition.as_deref(), Some("inline"));
    assert!(second.is_inline);
    // RFC 8058: an https target with the one-click header may be POSTed.
    let unsubscribe = detail.list_unsubscribe.expect("unsubscribe targets");
    assert_eq!(
        unsubscribe.https.as_deref(),
        Some("https://example.com/leave?id=7")
    );
    assert_eq!(
        unsubscribe.mailto.as_deref(),
        Some("mailto:leave@example.com?subject=unsubscribe")
    );
    assert!(unsubscribe.one_click);

    let cached = harness
        .app
        .message_body(&a1(), &m1)
        .unwrap()
        .expect("the body is cached");
    assert_eq!(cached.blob_id.as_ref().map(BlobId::as_str), Some("blob-m1"));
    assert!(cached.has_raw_mime);
    assert_eq!(cached.fetched_at, at(9000));
    assert_eq!(cached.attachments.len(), 2);
    assert_eq!(
        harness.app.raw_mime(&a1(), &m1).unwrap().as_deref(),
        Some(b"Subject: Budget report\r\n\r\nraw".as_slice())
    );
    assert_eq!(harness.app.raw_mime(&a1(), &pid("m2")).unwrap(), None);

    // Blob lookup, and bytes fetched later.
    let inline = harness
        .app
        .find_attachment_by_blob(&a1(), &logo)
        .unwrap()
        .expect("the logo is cached");
    assert_eq!(inline.provider_id, m1);
    assert_eq!(inline.attachment.mime_type, "image/png");
    assert_eq!(inline.bytes.as_deref(), Some([1, 2, 3].as_slice()));
    let unfetched = harness
        .app
        .find_attachment_by_blob(&a1(), &pdf)
        .unwrap()
        .expect("the pdf is known");
    assert_eq!(unfetched.bytes, None);
    assert_eq!(
        harness
            .app
            .set_attachment_bytes(&a1(), &pdf, b"%PDF-1.7")
            .unwrap(),
        1
    );
    let fetched = harness
        .app
        .find_attachment_by_blob(&a1(), &pdf)
        .unwrap()
        .expect("the pdf is known");
    assert_eq!(fetched.bytes.as_deref(), Some(b"%PDF-1.7".as_slice()));
    let unknown = BlobId::new("blob-none").unwrap();
    assert!(harness
        .app
        .find_attachment_by_blob(&a1(), &unknown)
        .unwrap()
        .is_none());
    assert!(harness
        .app
        .find_attachment_by_blob(&account("a2"), &pdf)
        .unwrap()
        .is_none());
    assert_eq!(
        harness
            .app
            .set_attachment_bytes(&a1(), &unknown, b"x")
            .unwrap(),
        0
    );
}

#[test]
fn a_later_fetch_keeps_what_it_omits_and_replaces_the_attachment_list() {
    let harness = Harness::seeded();
    let (m1, pdf) = (pid("m1"), BlobId::new("blob-pdf").unwrap());
    harness
        .app
        .store_body(&a1(), &m1, &invoice_body(), at(9000))
        .unwrap();
    harness
        .app
        .set_attachment_bytes(&a1(), &pdf, b"%PDF-1.7")
        .unwrap();

    // The same message fetched again without raw MIME, bytes, or headers.
    let mut again = invoice_body();
    again.raw_mime = None;
    again.list_unsubscribe = None;
    again.list_unsubscribe_post = None;
    again.attachments[1].bytes = None;
    harness
        .app
        .store_body(&a1(), &m1, &again, at(9500))
        .unwrap();
    let cached = harness.app.message_body(&a1(), &m1).unwrap().unwrap();
    assert!(cached.has_raw_mime);
    assert!(cached.list_unsubscribe.is_some());
    assert_eq!(cached.fetched_at, at(9500));
    let logo = BlobId::new("blob-logo").unwrap();
    for (blob, bytes) in [
        (&pdf, b"%PDF-1.7".as_slice()),
        (&logo, [1, 2, 3].as_slice()),
    ] {
        let attachment = harness
            .app
            .find_attachment_by_blob(&a1(), blob)
            .unwrap()
            .unwrap();
        assert_eq!(attachment.bytes.as_deref(), Some(bytes));
    }

    // A part whose blob changed loses its bytes; a dropped part is removed.
    let mut changed = invoice_body();
    changed.attachments.truncate(1);
    changed.attachments[0].blob_id = BlobId::new("blob-pdf-2").unwrap();
    harness
        .app
        .store_body(&a1(), &m1, &changed, at(9600))
        .unwrap();
    assert!(harness
        .app
        .find_attachment_by_blob(&a1(), &pdf)
        .unwrap()
        .is_none());
    assert!(harness
        .app
        .find_attachment_by_blob(&a1(), &logo)
        .unwrap()
        .is_none());
    let replaced = harness
        .app
        .find_attachment_by_blob(&a1(), &BlobId::new("blob-pdf-2").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(replaced.bytes, None);
    assert_eq!(
        harness
            .app
            .message_body(&a1(), &m1)
            .unwrap()
            .unwrap()
            .attachments
            .len(),
        1
    );
}

#[test]
fn an_unsubscribe_header_without_a_valid_target_is_no_affordance() {
    let harness = Harness::seeded();
    let body = FetchedBody {
        body_text: Some("News".to_string()),
        list_unsubscribe: Some("<http://example.com/leave>".to_string()),
        list_unsubscribe_post: Some("List-Unsubscribe=One-Click".to_string()),
        ..FetchedBody::default()
    };
    harness
        .app
        .store_body(&a1(), &pid("m2"), &body, at(9000))
        .unwrap();
    let cached = harness
        .app
        .message_body(&a1(), &pid("m2"))
        .unwrap()
        .unwrap();
    assert_eq!(cached.list_unsubscribe, None);
    assert!(!cached.has_raw_mime);

    // An https target without the one-click header is a link, not a POST.
    let link_only = FetchedBody {
        list_unsubscribe: Some("<https://example.com/leave>".to_string()),
        ..FetchedBody::default()
    };
    harness
        .app
        .store_body(&a1(), &pid("m3"), &link_only, at(9000))
        .unwrap();
    let unsubscribe = harness
        .app
        .message_body(&a1(), &pid("m3"))
        .unwrap()
        .unwrap()
        .list_unsubscribe
        .expect("an https target");
    assert!(!unsubscribe.one_click);
    assert_eq!(unsubscribe.mailto, None);
}

#[test]
fn body_search_matches_cached_bodies_whatever_the_query_contains() {
    let harness = Harness::seeded();
    let body = |text: &str| FetchedBody {
        body_text: Some(text.to_string()),
        ..FetchedBody::default()
    };
    // A body is searchable as soon as it is cached.
    harness
        .app
        .store_body(&a1(), &pid("m1"), &invoice_body(), at(9000))
        .unwrap();
    harness
        .app
        .store_body(
            &a1(),
            &pid("m2"),
            &body("Lunch at noon? Bring the \"good\" coffee (not decaf)."),
            at(9000),
        )
        .unwrap();
    let search = |query: &str| harness.matching(vec![contains(F::Body, query)]);

    assert_eq!(search("invoice"), ["m1"]);
    assert_eq!(search("QUARTERLY invoice"), ["m1"]);
    // The last token is a prefix.
    assert_eq!(search("quarterly invoi"), ["m1"]);
    // A phrase, not a bag of words.
    assert!(search("invoice quarterly").is_empty());
    // Punctuation and quotes are separators, never query syntax.
    assert_eq!(search("\"don't\" panic!"), ["m1"]);
    assert_eq!(search("the \"good\" coffee (not"), ["m2"]);
    assert_eq!(search("noon? bring"), ["m2"]);
    assert!(search("invoice OR lunch").is_empty());
    assert!(search("body_text:invoice AND NOT panic").is_empty());
    assert_eq!(search("-invoice*"), ["m1"]);
    // Nothing to search for matches nothing, and is not an error.
    assert!(search("").is_empty());
    assert!(search(" \"*\" () -- ").is_empty());
    assert!(search("unrelated").is_empty());

    // Body search composes with the rest of the rule.
    assert_eq!(
        harness.matching(vec![not(contains(F::Body, "invoice"))]),
        ["m2", "m3", "m4", "m5"]
    );
    assert_eq!(
        harness.matching(vec![any(vec![
            contains(F::Body, "lunch"),
            contains(F::Subject, "zebra")
        ])]),
        ["m2", "m3"]
    );

    // A re-fetched body replaces the indexed text.
    harness
        .app
        .store_body(&a1(), &pid("m2"), &body("Dinner instead."), at(9100))
        .unwrap();
    assert!(search("lunch").is_empty());
    assert_eq!(search("dinner"), ["m2"]);
}

#[test]
fn the_index_follows_base_incrementally() {
    let harness = Harness::seeded();
    harness
        .app
        .store_body(&a1(), &pid("m1"), &invoice_body(), at(9000))
        .unwrap();
    // A body for a message base has no data for yet is cached but not indexed.
    let early = FetchedBody {
        body_text: Some("Arrives before its envelope.".to_string()),
        ..FetchedBody::default()
    };
    harness
        .app
        .store_body(&a1(), &pid("m6"), &early, at(9000))
        .unwrap();
    assert_eq!(
        harness
            .app
            .message_body(&a1(), &pid("m6"))
            .unwrap()
            .unwrap()
            .blob_id,
        None
    );

    // m1 was indexed with its body; the other four are indexed now.
    assert_eq!(
        harness.app.sync_fts(&a1()).unwrap(),
        FtsSync {
            indexed: 4,
            removed: 0
        }
    );
    assert_eq!(harness.app.sync_fts(&a1()).unwrap(), FtsSync::default());

    // The envelope arrives: the next pass indexes it with the cached body.
    harness.ingest(&a1(), &[mail("m6", &["inbox"], 6000)]);
    assert_eq!(
        harness.app.sync_fts(&a1()).unwrap(),
        FtsSync {
            indexed: 1,
            removed: 0
        }
    );
    assert_eq!(
        harness.matching(vec![contains(F::Body, "before its envelope")]),
        ["m6"]
    );

    // A message the provider deleted leaves the index; a locally destroyed
    // one stays indexed until base drops it, but is not shown.
    harness.ingest_gone(&a1(), "m1");
    harness.user(
        UserEvent::Change(UserChange::Destroy {
            targets: vec![MessageRef::Remote(pid("m6"))],
        }),
        0,
    );
    assert!(harness
        .matching(vec![contains(F::Body, "before its envelope")])
        .is_empty());
    assert_eq!(
        harness.app.sync_fts(&a1()).unwrap(),
        FtsSync {
            indexed: 0,
            removed: 1
        }
    );
    assert!(harness
        .matching(vec![contains(F::Body, "invoice")])
        .is_empty());
    // Another account's pass does not touch this one.
    assert_eq!(
        harness.app.sync_fts(&account("a2")).unwrap(),
        FtsSync::default()
    );
    assert_eq!(harness.app.sync_fts(&a1()).unwrap(), FtsSync::default());
}
