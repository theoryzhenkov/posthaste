use super::helpers::automation_query_rule;
use super::*;
use posthaste_domain_model::Keyword;
use posthaste_observability::{events, ph_warn};
use std::collections::BTreeSet;

impl MailService {
    pub(crate) async fn apply_automation_rules(
        &self,
        account_id: &AccountId,
        messages: &[MessageRecord],
        _gateway: &dyn MailGateway,
    ) -> Result<Vec<DomainEvent>, ServiceError> {
        if self.config.get_source(account_id)?.is_none() {
            return Ok(Vec::new());
        }
        let settings = self.config.get_app_settings()?;
        if settings.automation_rules.is_empty() || messages.is_empty() {
            return Ok(Vec::new());
        }

        let mut events = Vec::new();
        let message_ids = messages
            .iter()
            .map(|message| message.id.clone())
            .collect::<Vec<_>>();
        for rule in settings.automation_rules.iter().filter(|rule| {
            rule.enabled
                && rule
                    .triggers
                    .iter()
                    .any(|trigger| trigger == &AutomationTrigger::MessageArrived)
        }) {
            for action in &rule.actions {
                let query_rule = automation_query_rule(account_id, rule, action, &message_ids);
                let page = self.smart_mailboxes.query_message_page_by_rule(
                    &query_rule,
                    messages.len(),
                    None,
                    MessageSortField::Date,
                    SortDirection::Asc,
                )?;
                for message in page.items {
                    let result = self
                        .apply_automation_action(account_id, &message, action)
                        .await?;
                    events.extend(result.events);
                }
            }
        }
        Ok(events)
    }

    pub(in crate::service) async fn apply_automation_action(
        &self,
        account_id: &AccountId,
        message: &MessageSummary,
        action: &AutomationAction,
    ) -> Result<CommandAck, ServiceError> {
        match action {
            AutomationAction::ApplyTag { tag } => {
                let Some(tag) = automation_tag_keyword(tag) else {
                    return Ok(CommandAck { events: Vec::new() });
                };
                if message.keywords.contains(&tag) {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::from([tag]),
                        remove: BTreeSet::new(),
                    },
                )
                .await
            }
            AutomationAction::RemoveTag { tag } => {
                let Some(tag) = automation_tag_keyword(tag) else {
                    return Ok(CommandAck { events: Vec::new() });
                };
                if !message.keywords.contains(&tag) {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::new(),
                        remove: BTreeSet::from([tag]),
                    },
                )
                .await
            }
            AutomationAction::MarkRead => {
                if message.is_read {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::from([Keyword::SEEN]),
                        remove: BTreeSet::new(),
                    },
                )
                .await
            }
            AutomationAction::MarkUnread => {
                if !message.is_read {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::new(),
                        remove: BTreeSet::from([Keyword::SEEN]),
                    },
                )
                .await
            }
            AutomationAction::Flag => {
                if message.is_flagged {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::from([Keyword::FLAGGED]),
                        remove: BTreeSet::new(),
                    },
                )
                .await
            }
            AutomationAction::Unflag => {
                if !message.is_flagged {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.set_keywords(
                    account_id,
                    &message.id,
                    &SetKeywordsCommand {
                        add: BTreeSet::new(),
                        remove: BTreeSet::from([Keyword::FLAGGED]),
                    },
                )
                .await
            }
            AutomationAction::MoveToMailbox { mailbox_id } => {
                if message.mailbox_ids.len() == 1
                    && message
                        .mailbox_ids
                        .iter()
                        .any(|candidate| candidate == mailbox_id)
                {
                    return Ok(CommandAck { events: Vec::new() });
                }
                self.replace_mailboxes(
                    account_id,
                    &message.id,
                    &ReplaceMailboxesCommand {
                        mailbox_ids: vec![mailbox_id.clone()],
                    },
                )
                .await
            }
        }
    }
}

/// An automation tag is user config, parsed here where it becomes a keyword.
/// Rule save validates tags, but a rule loaded from config written before that
/// check may carry one that is not a keyword: its action is skipped with a
/// warning rather than failing the whole run.
fn automation_tag_keyword(tag: &str) -> Option<Keyword> {
    match Keyword::new(tag) {
        Ok(keyword) => Some(keyword),
        Err(error) => {
            ph_warn!(
                events::DOMAIN_AUTOMATION_TAG_SKIPPED,
                tag = %tag,
                error = %error,
                "skipping automation action: tag is not a valid keyword"
            );
            None
        }
    }
}
