use std::collections::BTreeSet;

use posthaste_domain_model::{
    Keyword, MailboxRecord, MailboxRole, MessageAttachment, MessageRecord, Timestamp,
};

/// Parses a sample timestamp; every caller passes an RFC 3339 literal.
pub(super) fn sample_timestamp(raw: &str) -> Timestamp {
    raw.parse().expect("mock timestamps are RFC 3339 literals")
}

/// Parses a sample id; every caller passes a non-empty literal or a prefixed
/// formatted value.
pub(super) fn id<T>(raw: &str) -> T
where
    T: for<'a> TryFrom<&'a str, Error = posthaste_domain_model::EmptyId>,
{
    T::try_from(raw).expect("mock ids are non-empty by construction")
}

pub(super) fn sample_mailboxes() -> Vec<MailboxRecord> {
    vec![
        MailboxRecord {
            id: id("mb-inbox"),
            name: "Inbox".to_string(),
            role: Some(MailboxRole::Inbox),
            unread_emails: 2,
            total_emails: 3,
        },
        MailboxRecord {
            id: id("mb-archive"),
            name: "Archive".to_string(),
            role: Some(MailboxRole::Archive),
            unread_emails: 0,
            total_emails: 0,
        },
        MailboxRecord {
            id: id("mb-trash"),
            name: "Trash".to_string(),
            role: Some(MailboxRole::Trash),
            unread_emails: 0,
            total_emails: 0,
        },
    ]
}

/// Seed data: three messages across two threads with pre-populated bodies.
pub(super) fn sample_messages() -> Vec<MessageRecord> {
    vec![
        MessageRecord {
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            id: id("em-001"),
            source_thread_id: id("th-roadmap"),
            remote_blob_id: None,
            subject: Some("Q2 planning priorities".to_string()),
            from_name: Some("Alice Chen".to_string()),
            from_email: Some("alice@example.com".to_string()),
            to: Vec::new(),
            preview: Some("Roadmap draft attached.".to_string()),
            received_at: sample_timestamp("2026-03-31T09:00:00Z"),
            has_attachment: true,
            size: 48120,
            mailbox_ids: vec![id("mb-inbox")],
            keywords: BTreeSet::from([Keyword::SEEN, Keyword::FLAGGED]),
            body_html: Some("<p>Roadmap draft attached.</p>".to_string()),
            body_text: Some("Roadmap draft attached.".to_string()),
            raw_mime: Some("From: Alice <alice@example.com>\r\nSubject: Q2 planning priorities\r\n\r\nRoadmap draft attached.\r\n".to_string()),
            rfc_message_id: Some("<em-001@mock>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            draft_id: None,
            list_unsubscribe: None,
        },
        MessageRecord {
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            id: id("em-002"),
            source_thread_id: id("th-roadmap"),
            remote_blob_id: None,
            subject: Some("Re: Q2 planning priorities".to_string()),
            from_name: Some("Marcus Johnson".to_string()),
            from_email: Some("marcus@example.com".to_string()),
            to: Vec::new(),
            preview: Some("Looks good; one question on staffing.".to_string()),
            received_at: sample_timestamp("2026-03-31T09:30:00Z"),
            has_attachment: false,
            size: 4120,
            mailbox_ids: vec![id("mb-inbox"), id("mb-archive")],
            keywords: BTreeSet::new(),
            body_html: Some("<p>Looks good; one question on staffing.</p>".to_string()),
            body_text: Some("Looks good; one question on staffing.".to_string()),
            raw_mime: Some("From: Marcus <marcus@example.com>\r\nSubject: Re: Q2 planning priorities\r\n\r\nLooks good; one question on staffing.\r\n".to_string()),
            rfc_message_id: Some("<em-002@mock>".to_string()),
            in_reply_to: Some("<em-001@mock>".to_string()),
            references: vec!["<em-001@mock>".to_string()],
            draft_id: None,
            list_unsubscribe: None,
        },
        MessageRecord {
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            id: id("em-003"),
            source_thread_id: id("th-invoice"),
            remote_blob_id: None,
            subject: Some("Invoice #2026-0312".to_string()),
            from_name: Some("Cloudflare Billing".to_string()),
            from_email: Some("billing@cloudflare.com".to_string()),
            to: Vec::new(),
            preview: Some("Your March invoice is ready.".to_string()),
            received_at: sample_timestamp("2026-03-30T15:00:00Z"),
            has_attachment: true,
            size: 52010,
            mailbox_ids: vec![id("mb-inbox")],
            keywords: BTreeSet::from([Keyword::SEEN]),
            body_html: Some("<p>Your March invoice is ready.</p>".to_string()),
            body_text: Some("Your March invoice is ready.".to_string()),
            raw_mime: Some("From: Cloudflare Billing <billing@cloudflare.com>\r\nSubject: Invoice #2026-0312\r\n\r\nYour March invoice is ready.\r\n".to_string()),
            rfc_message_id: Some("<em-003@mock>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            draft_id: None,
            // Newsletter-ish sample: exercises the Unsubscribe affordance in
            // mock-provider demos (one-click https + mailto fallback).
            list_unsubscribe: Some(posthaste_domain_model::ListUnsubscribe {
                https: Some("https://billing.example.com/unsubscribe/em-003".to_string()),
                mailto: Some("mailto:unsubscribe@billing.example.com?subject=unsubscribe".to_string()),
                one_click: true,
            }),
        },
    ]
}

pub(super) fn sample_attachments(message_id: &str) -> Vec<MessageAttachment> {
    match message_id {
        "em-001" => vec![MessageAttachment {
            id: "attachment-1".to_string(),
            blob_id: id("blob-roadmap"),
            part_id: Some("2".to_string()),
            filename: Some("roadmap.md".to_string()),
            mime_type: "text/markdown".to_string(),
            size: 42,
            disposition: Some("attachment".to_string()),
            cid: None,
            is_inline: false,
        }],
        "em-003" => vec![MessageAttachment {
            id: "attachment-1".to_string(),
            blob_id: id("blob-invoice"),
            part_id: Some("2".to_string()),
            filename: Some("invoice-2026-0312.txt".to_string()),
            mime_type: "text/plain".to_string(),
            size: 58,
            disposition: Some("attachment".to_string()),
            cid: None,
            is_inline: false,
        }],
        _ => Vec::new(),
    }
}

pub(super) fn sample_attachment_bytes(blob_id: &str) -> Option<Vec<u8>> {
    match blob_id {
        "blob-roadmap" => {
            Some(b"# Q2 roadmap\n\n- Search\n- Attachments\n- Compose polish\n".to_vec())
        }
        "blob-invoice" => Some(b"Invoice 2026-0312\nAmount due: $42.00\nStatus: Paid\n".to_vec()),
        _ => None,
    }
}
