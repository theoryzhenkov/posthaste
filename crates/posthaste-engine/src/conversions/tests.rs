use serde_json::json;

use super::*;

#[test]
fn message_record_prefers_sent_at_over_server_received_at() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "sentAt": "2026-03-01T12:34:56Z"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(
        to_message_record(&email).unwrap().received_at,
        Timestamp::test("2026-03-01T12:34:56Z")
    );
}

#[test]
fn message_record_falls_back_to_received_at_when_sent_at_is_missing() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(
        to_message_record(&email).unwrap().received_at,
        Timestamp::test("2026-04-22T19:04:20Z")
    );
}

#[test]
fn message_record_skips_a_sent_at_that_overflows_utc_for_a_valid_received_at() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "sentAt": "9999-12-31T23:59:59-12:00"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(
        to_message_record(&email).unwrap().received_at,
        Timestamp::test("2026-04-22T19:04:20Z")
    );
}

#[test]
fn message_record_without_a_representable_date_uses_the_epoch() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "9999-12-31T23:59:59-12:00",
        "sentAt": "9999-12-31T23:59:59-12:00"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(
        to_message_record(&email).unwrap().received_at,
        Timestamp::UNIX_EPOCH
    );
}

#[test]
fn message_record_reads_the_draft_id_header() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "draft-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "header:X-Posthaste-Draft-Id:asText": "draft-local-stable"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(
        to_message_record(&email).unwrap().draft_id.as_deref(),
        Some("draft-local-stable")
    );
}

#[test]
fn message_record_has_no_draft_id_without_the_header() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z"
    }))
    .expect("deserialize JMAP email");

    assert_eq!(to_message_record(&email).unwrap().draft_id, None);
}

#[test]
fn message_record_parses_the_list_unsubscribe_headers() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "newsletter-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "header:List-Unsubscribe":
            "<https://news.example.com/unsub/opaque>, <mailto:unsub@example.com?subject=stop>",
        "header:List-Unsubscribe-Post": "List-Unsubscribe=One-Click"
    }))
    .expect("deserialize JMAP email");

    let parsed = to_message_record(&email)
        .unwrap()
        .list_unsubscribe
        .expect("targets parsed");
    assert_eq!(
        parsed.https.as_deref(),
        Some("https://news.example.com/unsub/opaque")
    );
    assert_eq!(
        parsed.mailto.as_deref(),
        Some("mailto:unsub@example.com?subject=stop")
    );
    assert!(parsed.one_click);
}

#[test]
fn message_record_without_post_header_is_not_one_click() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "newsletter-2",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "header:List-Unsubscribe": "<https://news.example.com/unsub/opaque>"
    }))
    .expect("deserialize JMAP email");

    let parsed = to_message_record(&email)
        .unwrap()
        .list_unsubscribe
        .expect("targets parsed");
    assert!(!parsed.one_click);
}

#[test]
fn message_record_has_no_unsubscribe_without_the_header_or_with_junk() {
    for header in [
        None,
        Some("no angle brackets"),
        Some("<http://insecure.example.com/u>"),
    ] {
        let mut fixture = json!({
            "id": "message-1",
            "threadId": "thread-1",
            "receivedAt": "2026-04-22T19:04:20Z"
        });
        if let Some(header) = header {
            fixture["header:List-Unsubscribe"] = json!(header);
        }
        let email: jmap_client::email::Email =
            serde_json::from_value(fixture).expect("deserialize JMAP email");
        assert_eq!(
            to_message_record(&email).unwrap().list_unsubscribe,
            None,
            "header: {header:?}"
        );
    }
}

fn assert_rejected(result: Result<impl std::fmt::Debug, GatewayError>) {
    match result {
        Err(GatewayError::Rejected(message)) => assert!(message.contains("empty"), "{message}"),
        other => panic!("expected GatewayError::Rejected, got {other:?}"),
    }
}

#[test]
fn message_record_rejects_a_missing_id() {
    let email: jmap_client::email::Email =
        serde_json::from_value(json!({ "threadId": "thread-1" })).expect("deserialize");

    assert_rejected(to_message_record(&email));
}

#[test]
fn message_record_rejects_a_missing_thread_id() {
    let email: jmap_client::email::Email =
        serde_json::from_value(json!({ "id": "message-1" })).expect("deserialize");

    assert_rejected(to_message_record(&email));
}

#[test]
fn mailbox_record_rejects_a_missing_id() {
    let mailbox: jmap_client::mailbox::Mailbox =
        serde_json::from_value(json!({ "name": "Inbox" })).expect("deserialize");

    assert_rejected(to_mailbox_record(&mailbox));
}

#[test]
fn message_record_canonicalizes_keywords_and_drops_invalid_ones() {
    let email: jmap_client::email::Email = serde_json::from_value(json!({
        "id": "message-1",
        "threadId": "thread-1",
        "receivedAt": "2026-04-22T19:04:20Z",
        "keywords": {
            "$Seen": true,
            "$junk": true,
            "Work": true,
            "has space": true,
            "bad(paren": true
        }
    }))
    .expect("deserialize JMAP email");

    // The record is kept; only the two invalid keywords are dropped.
    let keywords = to_message_record(&email).unwrap().keywords;

    assert_eq!(
        keywords,
        posthaste_domain_model::Keyword::test_set(["$seen", "$junk", "work"])
    );
}

#[test]
fn mailbox_record_maps_known_jmap_roles_and_reads_the_rest_as_none() {
    let role_of = |role: &str| {
        // `from_str`, not `from_value`: the JMAP role deserializer borrows.
        let body = json!({ "id": "mb-1", "name": "Box", "role": role }).to_string();
        let mailbox: jmap_client::mailbox::Mailbox =
            serde_json::from_str(&body).expect("deserialize");
        to_mailbox_record(&mailbox).expect("record").role
    };

    assert_eq!(role_of("inbox"), Some(MailboxRole::Inbox));
    assert_eq!(role_of("drafts"), Some(MailboxRole::Drafts));
    assert_eq!(role_of("sent"), Some(MailboxRole::Sent));
    assert_eq!(role_of("trash"), Some(MailboxRole::Trash));
    assert_eq!(role_of("junk"), Some(MailboxRole::Junk));
    assert_eq!(role_of("archive"), Some(MailboxRole::Archive));
    for provider_only in ["important", "all", "flagged", "subscribed", "snoozed"] {
        assert_eq!(role_of(provider_only), None, "{provider_only}");
    }
}
