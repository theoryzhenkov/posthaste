use posthaste_domain_model::{
    MailQueryCondition, MailQueryField, MailQueryGroup, MailQueryGroupOperator, MailQueryOperator,
    MailQueryRule, MailQueryRuleNode, MailQueryValue, MailboxRole, SmartMailbox, SmartMailboxId,
    SmartMailboxKind, RFC3339_EPOCH,
};

/// Returns the built-in smart mailboxes: Inbox, Archive, Drafts, Sent, Junk,
/// Trash, and All Mail. Each filters by `mailbox_role`; All Mail uses an empty
/// rule (matches everything).
///
/// @spec docs/L1-accounts#smart-mailbox-defaults
pub fn default_smart_mailboxes() -> Vec<SmartMailbox> {
    vec![
        role_mailbox("default-inbox", "Inbox", "inbox", MailboxRole::Inbox),
        role_mailbox(
            "default-archive",
            "Archive",
            "archive",
            MailboxRole::Archive,
        ),
        role_mailbox("default-drafts", "Drafts", "drafts", MailboxRole::Drafts),
        role_mailbox("default-sent", "Sent", "sent", MailboxRole::Sent),
        role_mailbox("default-junk", "Junk", "junk", MailboxRole::Junk),
        role_mailbox("default-trash", "Trash", "trash", MailboxRole::Trash),
        all_mail_mailbox(),
    ]
}

/// Constructs a default smart mailbox that filters messages by a single
/// `mailbox_role` condition.
fn role_mailbox(id: &str, name: &str, default_key: &str, role: MailboxRole) -> SmartMailbox {
    let timestamp = RFC3339_EPOCH.to_string();
    SmartMailbox {
        id: SmartMailboxId::new(id).expect("default smart mailbox ids are non-empty literals"),
        name: name.to_string(),
        kind: SmartMailboxKind::Default,
        default_key: Some(default_key.to_string()),
        role: Some(role),
        parent_id: None,
        rule: MailQueryRule {
            root: MailQueryGroup {
                operator: MailQueryGroupOperator::All,
                negated: false,
                nodes: vec![MailQueryRuleNode::Condition(MailQueryCondition {
                    field: MailQueryField::MailboxRole,
                    operator: MailQueryOperator::Equals,
                    negated: false,
                    value: MailQueryValue::String(role.as_str().to_string()),
                })],
            },
        },
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

/// Constructs the "All Mail" smart mailbox with an empty rule that matches
/// every message.
fn all_mail_mailbox() -> SmartMailbox {
    let timestamp = RFC3339_EPOCH.to_string();
    SmartMailbox {
        id: SmartMailboxId::new("default-all-mail").expect("literal id is non-empty"),
        name: "All Mail".to_string(),
        kind: SmartMailboxKind::Default,
        default_key: Some("all-mail".to_string()),
        role: None,
        parent_id: None,
        rule: MailQueryRule {
            root: MailQueryGroup {
                operator: MailQueryGroupOperator::All,
                negated: false,
                nodes: Vec::new(),
            },
        },
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}
