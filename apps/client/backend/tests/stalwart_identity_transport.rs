//! Live-Stalwart verification of JMAP session discovery, off-pipeline body/blob
//! round-trip, and deterministic `Message-ID` send round-trip through
//! [`JmapAdapter`] and [`JmapReader`].
//!
//! Gated behind `POSTHASTE_STALWART_INTEGRATION=1`.

use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig};
use posthaste_port::{Command, Content, ContentHeaders, Outcome, Port, SendOutcome};
use posthaste_testkit::StalwartFixture;
use posthaste_vocab::{LocalId, MessageIdHeader};

#[tokio::test]
async fn jmap_session_body_and_send_message_id_round_trip_against_stalwart() {
    if std::env::var("POSTHASTE_STALWART_INTEGRATION").as_deref() != Ok("1") {
        eprintln!("skipping Stalwart integration; set POSTHASTE_STALWART_INTEGRATION=1");
        return;
    }

    let stalwart = StalwartFixture::start();
    let mut cfg = JmapConfig::new(
        &stalwart.http_url,
        JmapAuth::Basic {
            username: "dev".to_string(),
            password: stalwart.password.clone(),
        },
    );
    cfg.sender_email = Some(stalwart.email());
    cfg.sender_name = Some("Dev".to_string());

    let mut adapter = JmapAdapter::connect(cfg)
        .await
        .expect("JMAP adapter should connect");

    // 1. Off-pipeline JmapReader shares the discovered JMAP session and can
    //    upload/download immutable blobs cleanly.
    let reader = adapter.reader();
    assert!(!reader.session().account_id.is_empty());
    let uploaded = reader
        .upload_blob("text/plain", b"round-trip blob".to_vec())
        .await
        .expect("blob upload should succeed");
    let downloaded = reader
        .download_blob(&uploaded)
        .await
        .expect("blob download should succeed");
    assert_eq!(downloaded, b"round-trip blob");

    // 2. Sending a message stamps the deterministic Message-ID header, which
    //    round-trips on the pulled Sent copy so the kernel can retire the
    //    authored row by exact Message-ID match (L2-authored-mail).
    let local = LocalId::new("stalwart-id-roundtrip").expect("local id");
    let message_id = MessageIdHeader::from_local(&local);
    let outcome = adapter
        .execute(Command::Send {
            local,
            message_id: message_id.clone(),
            content: Content {
                to: vec![format!("Dev <{}>", stalwart.email())],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Identity and Message-ID round-trip".to_string(),
                body: "round-trip body".to_string(),
                attachments: Vec::new(),
                headers: Box::new(ContentHeaders {
                    from: Some(format!("Dev <{}>", stalwart.email())),
                    in_reply_to: None,
                    references: None,
                }),
            },
        })
        .await
        .expect("JMAP send should execute");
    assert_eq!(outcome, Outcome::Send(SendOutcome::Accepted));

    let chunk = adapter.pull(None).await.expect("pull should succeed");
    let expected_norm = message_id.normalized();
    let sent = chunk.metas.iter().find(|(_, meta)| {
        meta.message_id.as_deref() == Some(expected_norm)
            && meta.subject == "Identity and Message-ID round-trip"
    });
    let (sent_pid, sent_meta) = sent.unwrap_or_else(|| {
        panic!("pulled Sent copy must carry the stamped Message-ID header ({expected_norm})")
    });

    // 3. Off-pipeline JmapReader fetches the sent message's body cleanly.
    let fetched = reader
        .fetch_body(sent_pid, &sent_meta.blob_id)
        .await
        .expect("JmapReader::fetch_body should succeed");
    assert!(
        fetched
            .body_text
            .as_deref()
            .is_some_and(|t| t.contains("round-trip body")),
        "fetched body should contain sent text: {fetched:?}"
    );
}
