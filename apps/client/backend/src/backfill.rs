//! Automation rule evaluation and durable backfill draining on top of
//! [`AppStore`] and the mail kernel.
//!
//! Every rule action compiles to a net [`Delta`] submitted through the account
//! driver — never a whole-set write and never a direct store mutation.

use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::{Delta, MessageState};
use posthaste_domain_model::{
    AccountId, AutomationAction, AutomationRule, AutomationTrigger, DomainEvent, Keyword,
    MailQueryCondition, MailQueryField, MailQueryGroup, MailQueryGroupOperator, MailQueryOperator,
    MailQueryRule, MailQueryRuleNode, MailQueryValue, MailboxId, MessageSortField, SortDirection,
    EVENT_TOPIC_MESSAGE_UPDATED,
};
use posthaste_domain_service::ConfigRepository;
use posthaste_kernel::UserEvent;
use posthaste_planner::UserChange;
use posthaste_vocab::{MessageRef, ProviderId};

use crate::event_bus::EventBus;
use crate::store::{AppStore, BackfillProgress, BackfillStatus};
use crate::supervisor::AccountSupervisor;

/// Messages processed per backfill batch so large mailboxes drain incrementally
/// without starving sync or user commands.
pub(crate) const AUTOMATION_BACKFILL_BATCH_SIZE: usize = 25;

/// Ensures every enabled account holds a durable backfill job for every
/// enabled backfill-eligible automation rule.
pub(crate) fn ensure_backfill_jobs(
    config: &dyn ConfigRepository,
    app_store: &AppStore,
) -> Result<(), String> {
    let settings = config.get_app_settings().map_err(|e| e.to_string())?;
    let rules: Vec<&AutomationRule> = settings
        .automation_rules
        .iter()
        .filter(|r| r.enabled && r.backfill)
        .collect();
    if rules.is_empty() {
        return Ok(());
    }
    let sources = config.list_sources().map_err(|e| e.to_string())?;
    let now = posthaste_domain_model::timestamp_now();
    for source in sources.into_iter().filter(|s| s.enabled) {
        for rule in &rules {
            app_store
                .ensure_backfill_job(&source.id, &rule.id, now)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Drops all existing backfill jobs for enabled accounts and re-seeds them for
/// the current ruleset (`forceBackfill`).
pub(crate) fn reset_backfill_jobs(
    config: &dyn ConfigRepository,
    app_store: &AppStore,
) -> Result<(), String> {
    let sources = config.list_sources().map_err(|e| e.to_string())?;
    for source in sources.into_iter().filter(|s| s.enabled) {
        app_store
            .reset_backfill_jobs(&source.id)
            .map_err(|e| e.to_string())?;
    }
    ensure_backfill_jobs(config, app_store)
}

/// Evaluates all enabled `OnReceive` rules against newly arrived messages on
/// `account_id`.
pub(crate) async fn run_arrival_rules(
    account_id: &AccountId,
    account_name: &str,
    new_ids: &BTreeSet<ProviderId>,
    rules: &[AutomationRule],
    app_store: &AppStore,
    handle: &posthaste_driver::DriverHandle,
    events: &EventBus,
) {
    if new_ids.is_empty() {
        return;
    }
    let arrival_rules: Vec<&AutomationRule> = rules
        .iter()
        .filter(|r| r.enabled && r.triggers.contains(&AutomationTrigger::MessageArrived))
        .collect();
    if arrival_rules.is_empty() {
        return;
    }
    let mut names = BTreeMap::new();
    names.insert(account_id.clone(), account_name.to_string());
    for rule in arrival_rules {
        let scoped = scope_rule_to_account(&rule.condition, account_id);
        let Ok(page) = app_store.query_mail_list(
            &scoped,
            &names,
            200,
            None,
            MessageSortField::Date,
            SortDirection::Desc,
        ) else {
            continue;
        };
        for item in page.items {
            let Ok(pid) = ProviderId::new(item.id.as_str()) else {
                continue;
            };
            if !new_ids.contains(&pid) {
                continue;
            }
            let current_boxes: BTreeSet<MailboxId> = item.mailbox_ids.iter().cloned().collect();
            let Some(delta) =
                actions_to_effective_delta(&rule.actions, &current_boxes, &item.keywords)
            else {
                continue;
            };
            if handle
                .submit_user_async(UserEvent::Change(UserChange::Change {
                    targets: vec![MessageRef::Remote(pid)],
                    delta,
                }))
                .await
                .is_ok()
            {
                events.publish(&[DomainEvent {
                    seq: 0,
                    account_id: account_id.clone(),
                    topic: EVENT_TOPIC_MESSAGE_UPDATED.to_string(),
                    occurred_at: posthaste_domain_model::timestamp_now(),
                    mailbox_id: None,
                    message_id: Some(item.id),
                    payload: serde_json::json!({ "source": "automation" }),
                }]);
            }
        }
    }
}

/// Processes one bounded batch of pending automation backfill jobs for
/// `account_id`. Returns `true` if any work was performed.
pub(crate) async fn process_account_backfill(
    account_id: &AccountId,
    account_name: &str,
    rules: &[AutomationRule],
    app_store: &AppStore,
    supervisor: &AccountSupervisor,
    events: &EventBus,
) -> bool {
    let Ok(jobs) = app_store.list_backfill_jobs(account_id) else {
        return false;
    };
    let Some(job) = jobs.into_iter().find(|j| !j.status.is_finished()) else {
        return false;
    };
    let now = posthaste_domain_model::timestamp_now();
    let Some(rule) = rules
        .iter()
        .find(|r| r.id == job.rule_id && r.enabled && r.backfill)
    else {
        let _ = app_store.update_backfill_job(
            job.id,
            &BackfillProgress {
                status: BackfillStatus::Completed,
                matched: job.matched,
                applied: job.applied,
                last_error: None,
            },
            now,
        );
        return false;
    };

    let mut names = BTreeMap::new();
    names.insert(account_id.clone(), account_name.to_string());
    let scoped = scope_rule_to_account(&rule.condition, account_id);
    let page = match app_store.query_mail_list(
        &scoped,
        &names,
        200,
        None,
        MessageSortField::Date,
        SortDirection::Desc,
    ) {
        Ok(page) => page,
        Err(err) => {
            let _ = app_store.update_backfill_job(
                job.id,
                &BackfillProgress {
                    status: BackfillStatus::Failed,
                    matched: job.matched,
                    applied: job.applied,
                    last_error: Some(err.to_string()),
                },
                now,
            );
            return false;
        }
    };

    let total_matched = page.items.len() as u64;
    let mut newly_applied = 0u64;
    let mut pending_remaining = false;
    let mut published = Vec::new();

    for item in page.items {
        let Ok(pid) = ProviderId::new(item.id.as_str()) else {
            continue;
        };
        let current_boxes: BTreeSet<MailboxId> = item.mailbox_ids.iter().cloned().collect();
        let Some(delta) = actions_to_effective_delta(&rule.actions, &current_boxes, &item.keywords)
        else {
            continue;
        };
        if newly_applied as usize >= AUTOMATION_BACKFILL_BATCH_SIZE {
            pending_remaining = true;
            break;
        }
        match supervisor
            .submit_user(
                account_id,
                UserEvent::Change(UserChange::Change {
                    targets: vec![MessageRef::Remote(pid)],
                    delta,
                }),
            )
            .await
        {
            Ok(_) => {
                newly_applied += 1;
                published.push(DomainEvent {
                    seq: 0,
                    account_id: account_id.clone(),
                    topic: EVENT_TOPIC_MESSAGE_UPDATED.to_string(),
                    occurred_at: posthaste_domain_model::timestamp_now(),
                    mailbox_id: None,
                    message_id: Some(item.id),
                    payload: serde_json::json!({ "source": "automation_backfill" }),
                });
            }
            Err(err) => {
                let _ = app_store.update_backfill_job(
                    job.id,
                    &BackfillProgress {
                        status: BackfillStatus::Pending,
                        matched: job.matched.max(total_matched),
                        applied: job.applied + newly_applied,
                        last_error: Some(err.to_string()),
                    },
                    now,
                );
                if !published.is_empty() {
                    events.publish(&published);
                }
                return newly_applied > 0;
            }
        }
    }

    if !published.is_empty() {
        events.publish(&published);
    }

    let status = if pending_remaining {
        BackfillStatus::Running
    } else {
        BackfillStatus::Completed
    };
    let _ = app_store.update_backfill_job(
        job.id,
        &BackfillProgress {
            status,
            matched: job.matched.max(total_matched),
            applied: job.applied + newly_applied,
            last_error: None,
        },
        now,
    );
    newly_applied > 0 || pending_remaining
}

fn scope_rule_to_account(rule: &MailQueryRule, account_id: &AccountId) -> MailQueryRule {
    MailQueryRule {
        root: MailQueryGroup {
            operator: MailQueryGroupOperator::All,
            negated: false,
            nodes: vec![
                MailQueryRuleNode::Condition(MailQueryCondition {
                    field: MailQueryField::SourceId,
                    operator: MailQueryOperator::Equals,
                    negated: false,
                    value: MailQueryValue::String(account_id.to_string()),
                }),
                MailQueryRuleNode::Group(rule.root.clone()),
            ],
        },
    }
}

/// Compiles `actions` into a minimal net [`Delta`] relative to the message's
/// current effective mailboxes and keywords. Returns `None` if every action is
/// already satisfied (making repeated backfill ticks idempotent).
pub(crate) fn actions_to_effective_delta(
    actions: &[AutomationAction],
    current_mailboxes: &BTreeSet<MailboxId>,
    current_keywords: &BTreeSet<Keyword>,
) -> Option<Delta> {
    let mut add_boxes = BTreeSet::new();
    let mut rem_boxes = BTreeSet::new();
    let mut add_kws = BTreeSet::new();
    let mut rem_kws = BTreeSet::new();

    for action in actions {
        match action {
            AutomationAction::ApplyTag { tag } => {
                if let Ok(kw) = Keyword::new(tag.as_str()) {
                    rem_kws.remove(&kw);
                    if !current_keywords.contains(&kw) {
                        add_kws.insert(kw);
                    }
                }
            }
            AutomationAction::RemoveTag { tag } => {
                if let Ok(kw) = Keyword::new(tag.as_str()) {
                    add_kws.remove(&kw);
                    if current_keywords.contains(&kw) {
                        rem_kws.insert(kw);
                    }
                }
            }
            AutomationAction::MarkRead => {
                rem_kws.remove(&Keyword::SEEN);
                if !current_keywords.contains(&Keyword::SEEN) {
                    add_kws.insert(Keyword::SEEN);
                }
            }
            AutomationAction::MarkUnread => {
                add_kws.remove(&Keyword::SEEN);
                if current_keywords.contains(&Keyword::SEEN) {
                    rem_kws.insert(Keyword::SEEN);
                }
            }
            AutomationAction::Flag => {
                rem_kws.remove(&Keyword::FLAGGED);
                if !current_keywords.contains(&Keyword::FLAGGED) {
                    add_kws.insert(Keyword::FLAGGED);
                }
            }
            AutomationAction::Unflag => {
                add_kws.remove(&Keyword::FLAGGED);
                if current_keywords.contains(&Keyword::FLAGGED) {
                    rem_kws.insert(Keyword::FLAGGED);
                }
            }
            AutomationAction::MoveToMailbox { mailbox_id } => {
                rem_boxes.remove(mailbox_id);
                if !current_mailboxes.contains(mailbox_id) {
                    add_boxes.insert(mailbox_id.clone());
                }
                for existing in current_mailboxes {
                    if existing != mailbox_id {
                        add_boxes.remove(existing);
                        rem_boxes.insert(existing.clone());
                    }
                }
            }
        }
    }

    let delta = Delta::new(
        MessageState {
            mailboxes: add_boxes,
            keywords: add_kws,
        },
        MessageState {
            mailboxes: rem_boxes,
            keywords: rem_kws,
        },
    )
    .ok()?;
    (!delta.is_empty()).then_some(delta)
}
