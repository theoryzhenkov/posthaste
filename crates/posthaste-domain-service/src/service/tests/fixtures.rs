use posthaste_domain_model::Keyword;

use super::*;

pub(super) fn sample_smart_mailbox() -> SmartMailbox {
    SmartMailbox {
        id: SmartMailboxId::test("default-inbox"),
        name: "Inbox".to_string(),
        kind: SmartMailboxKind::Default,
        default_key: Some("inbox".to_string()),
        role: None,
        parent_id: None,
        rule: MailQueryRule {
            root: MailQueryGroup {
                operator: MailQueryGroupOperator::All,
                negated: false,
                nodes: vec![MailQueryRuleNode::Condition(MailQueryCondition {
                    field: MailQueryField::MailboxRole,
                    operator: MailQueryOperator::Equals,
                    negated: false,
                    value: MailQueryValue::String("inbox".to_string()),
                })],
            },
        },
        created_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
        updated_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
    }
}

pub(super) fn sample_source() -> AccountSettings {
    AccountSettings {
        id: AccountId::test("primary"),
        name: "Primary".to_string(),
        full_name: None,
        signature: None,
        email_patterns: Vec::new(),
        driver: posthaste_domain_model::AccountDriver::Mock,
        enabled: true,
        appearance: None,
        transport: Default::default(),
        created_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
        updated_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
    }
}

pub(super) fn sample_message_summary(
    id: &str,
    keywords: impl IntoIterator<Item = Keyword>,
) -> MessageSummary {
    MessageSummary {
        id: MessageId::test(id),
        source_id: AccountId::test("primary"),
        source_name: "Primary".to_string(),
        source_thread_id: ThreadId::test("thread-1"),
        conversation_id: ConversationId::test("conversation-1"),
        subject: Some("Hello".to_string()),
        from_name: Some("PostHaste Updates".to_string()),
        from_email: Some("hello@example.com".to_string()),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        preview: None,
        received_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
        has_attachment: false,
        is_read: false,
        is_flagged: false,
        mailbox_ids: vec![MailboxId::test("inbox")],
        keywords: keywords.into_iter().collect(),
        version: None,
        rfc_message_id: None,
        in_reply_to: None,
        draft_id: None,
    }
}

pub(super) fn sample_message_record(id: &str, size: i64, has_attachment: bool) -> MessageRecord {
    MessageRecord {
        subject: Some("Hello".to_string()),
        from_name: Some("PostHaste Updates".to_string()),
        from_email: Some("hello@example.com".to_string()),
        received_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
        has_attachment,
        size,
        mailbox_ids: vec![MailboxId::test("inbox")],
        ..MessageRecord::blank(MessageId::test(id), ThreadId::test("thread-1"))
    }
}

pub(super) fn sample_cache_fetch_candidate(
    message_id: &str,
    fetch_bytes: u64,
) -> CacheFetchCandidate {
    CacheFetchCandidate {
        account_id: "primary".to_string(),
        message_id: message_id.to_string(),
        layer: CacheLayer::Body,
        object_id: None,
        fetch_unit: CacheFetchUnit::BodyOnly,
        fetch_bytes,
        priority: 1.0,
    }
}

pub(super) fn sample_fetch_lease(request_limit: usize, byte_limit: u64) -> CacheFetchLease {
    CacheFetchLease::new(request_limit, byte_limit, 0.0)
}

pub(super) fn sample_cache_rescore_candidate(message_id: &str) -> CacheRescoreCandidate {
    CacheRescoreCandidate {
        account_id: "primary".to_string(),
        message_id: message_id.to_string(),
        layer: CacheLayer::Body,
        object_id: None,
        fetch_unit: CacheFetchUnit::BodyOnly,
        state: CacheObjectState::Wanted,
        value_bytes: 32 * 1024,
        fetch_bytes: 32 * 1024,
        priority: 1.0,
        message_size: 32 * 1024,
        has_attachment: false,
        received_at: posthaste_domain_model::RFC3339_EPOCH.to_string(),
        in_inbox: true,
        unread: true,
        flagged: false,
        thread_activity: 0.0,
        sender_affinity: 0.0,
        local_behavior: 0.0,
        search: Some(posthaste_domain_model::CacheSearchSignals {
            total_messages: 1_000,
            result_count: 5,
            result_rank: 0,
        }),
        direct_user_boost: 0.8,
        pinned: false,
        signal_reason: "search-visible".to_string(),
        rescore_priority: 108.0,
    }
}

pub(super) fn sample_fetched_body() -> FetchedBody {
    FetchedBody {
        body_html: None,
        body_text: Some("Cached body".to_string()),
        raw_mime: None,
        attachments: Vec::new(),
        list_unsubscribe: None,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
    }
}

pub(super) fn sample_automation_rule() -> AutomationRule {
    AutomationRule {
        id: "rule-posthaste".to_string(),
        name: "Posthaste".to_string(),
        enabled: true,
        triggers: vec![AutomationTrigger::MessageArrived],
        condition: MailQueryRule {
            root: MailQueryGroup {
                operator: MailQueryGroupOperator::Any,
                negated: false,
                nodes: vec![
                    MailQueryRuleNode::Condition(MailQueryCondition {
                        field: MailQueryField::FromName,
                        operator: MailQueryOperator::Contains,
                        negated: false,
                        value: MailQueryValue::String("posthaste".to_string()),
                    }),
                    MailQueryRuleNode::Condition(MailQueryCondition {
                        field: MailQueryField::FromEmail,
                        operator: MailQueryOperator::Contains,
                        negated: false,
                        value: MailQueryValue::String("posthaste".to_string()),
                    }),
                ],
            },
        },
        actions: vec![AutomationAction::ApplyTag {
            tag: "newsletter".to_string(),
        }],
        backfill: true,
    }
}

/// Rewind every settled op's `settled_at_mono` marker by `secs`: simulates
/// real time elapsing between a settlement and a later cycle's entry stamp
/// (the monotonic clock is second-granular, so an in-test cycle otherwise
/// starts within the settlement's own second and correctly does not truncate).
pub(super) fn backdate_settled_markers(store: &TestStore, secs: i64) {
    let mut markers = store
        .settled_markers
        .lock()
        .expect("settled markers lock poisoned");
    for (settled_at, _) in markers.values_mut() {
        if let Some(at) = settled_at.as_mut() {
            *at -= secs;
        }
    }
}
