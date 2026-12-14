use posthaste_domain_model::{
    AccountDriver, AccountId, AccountSettings, AccountTransportSettings, AutomationAction,
    AutomationRule, AutomationTrigger, MailQueryCondition, MailQueryField, MailQueryGroup,
    MailQueryGroupOperator, MailQueryOperator, MailQueryRule, MailQueryRuleNode, MailQueryValue,
    MailboxId, MailboxRecord, MailboxRole, MessageId, MessageRecord, ThreadId, RFC3339_EPOCH,
};

pub(super) fn account(id: &str, name: &str) -> AccountSettings {
    AccountSettings {
        id: AccountId::test(id),
        name: name.to_string(),
        full_name: None,
        signature: None,
        email_patterns: Vec::new(),
        driver: AccountDriver::Mock,
        enabled: true,
        appearance: None,
        transport: AccountTransportSettings::default(),
        created_at: RFC3339_EPOCH.to_string(),
        updated_at: RFC3339_EPOCH.to_string(),
    }
}

pub(super) fn mailbox(id: &str, name: &str, role: Option<&str>) -> MailboxRecord {
    MailboxRecord {
        id: MailboxId::test(id),
        name: name.to_string(),
        role: role.map(|role| MailboxRole::parse(role).expect("test role is in the vocabulary")),
        unread_emails: 0,
        total_emails: 0,
    }
}

pub(super) fn message(
    id: &str,
    mailbox_ids: &[&str],
    from_name: &str,
    from_email: &str,
    keywords: &[&str],
) -> MessageRecord {
    MessageRecord {
        subject: Some(format!("Subject {id}")),
        from_name: Some(from_name.to_string()),
        from_email: Some(from_email.to_string()),
        preview: Some(format!("Preview {id}")),
        received_at: "2026-03-31T10:00:00Z".to_string(),
        size: 42,
        mailbox_ids: mailbox_ids.iter().map(|id| MailboxId::test(*id)).collect(),
        keywords: keywords
            .iter()
            .map(|keyword| posthaste_domain_model::Keyword::test(keyword))
            .collect(),
        body_text: Some(format!("Body {id}")),
        rfc_message_id: Some(format!("<{id}@example.test>")),
        ..MessageRecord::blank(MessageId::test(id), ThreadId::test(format!("thread-{id}")))
    }
}

fn condition(
    field: MailQueryField,
    operator: MailQueryOperator,
    value: MailQueryValue,
) -> MailQueryRuleNode {
    MailQueryRuleNode::Condition(MailQueryCondition {
        field,
        operator,
        negated: false,
        value,
    })
}

pub(super) fn source_is(account_id: &str) -> MailQueryRuleNode {
    condition(
        MailQueryField::SourceId,
        MailQueryOperator::Equals,
        MailQueryValue::String(account_id.to_string()),
    )
}

pub(super) fn from_contains(value: &str) -> MailQueryRuleNode {
    MailQueryRuleNode::Group(MailQueryGroup {
        operator: MailQueryGroupOperator::Any,
        negated: false,
        nodes: vec![
            condition(
                MailQueryField::FromName,
                MailQueryOperator::Contains,
                MailQueryValue::String(value.to_string()),
            ),
            condition(
                MailQueryField::FromEmail,
                MailQueryOperator::Contains,
                MailQueryValue::String(value.to_string()),
            ),
        ],
    })
}

pub(super) fn mailbox_role_is(role: &str) -> MailQueryRuleNode {
    condition(
        MailQueryField::MailboxRole,
        MailQueryOperator::Equals,
        MailQueryValue::String(role.to_string()),
    )
}

pub(super) fn rule(
    id: &str,
    nodes: Vec<MailQueryRuleNode>,
    actions: Vec<AutomationAction>,
) -> AutomationRule {
    AutomationRule {
        id: id.to_string(),
        name: id.to_string(),
        enabled: true,
        triggers: vec![AutomationTrigger::MessageArrived],
        condition: MailQueryRule {
            root: MailQueryGroup {
                operator: MailQueryGroupOperator::All,
                negated: false,
                nodes,
            },
        },
        actions,
        backfill: true,
    }
}
