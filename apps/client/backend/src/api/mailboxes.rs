//! The mailbox family: counts, provider-mailbox create/rename/delete, and
//! local role overrides (`L1-backend §4`, `L2-planner §6`).

use axum::http::StatusCode;
use posthaste_client_models::{
    ApiErrorKind, CreateMailboxIntent, DeleteMailboxIntent, MailboxCountsQuery,
    MailboxCountsResult, MailboxCountsRow, RenameMailboxIntent, SetMailboxRoleIntent,
};
use posthaste_domain_model::MailboxRole;
use posthaste_kernel::UserEvent;
use posthaste_planner::mailbox::MailboxOp;

use super::{offload_read, scoped_accounts, ApiFailure};
use crate::AppState;

pub(crate) fn evaluate_mailbox_counts(
    app: &AppState,
    query: MailboxCountsQuery,
) -> Result<MailboxCountsResult, ApiFailure> {
    let mut rows = Vec::new();
    for account_id in scoped_accounts(app, query.account_id.as_ref())? {
        let mut mailboxes = app.app_store.query_mailbox_counts(&account_id)?;
        // Display order is part of the answer — role mailboxes first in a
        // fixed precedence, then named folders by name — so the client
        // renders the rows verbatim instead of re-sorting a query answer.
        mailboxes.sort_by(|left, right| {
            mailbox_role_rank(left.role)
                .cmp(&mailbox_role_rank(right.role))
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        rows.extend(mailboxes.into_iter().map(|mailbox| MailboxCountsRow {
            account_id: account_id.clone(),
            mailbox,
        }));
    }
    Ok(MailboxCountsResult { rows })
}

/// Fixed display precedence for role mailboxes; named folders follow, by
/// name.
fn mailbox_role_rank(role: Option<MailboxRole>) -> u8 {
    match role {
        Some(MailboxRole::Inbox) => 0,
        Some(MailboxRole::Drafts) => 1,
        Some(MailboxRole::Sent) => 2,
        Some(MailboxRole::Archive) => 3,
        Some(MailboxRole::Junk) => 4,
        Some(MailboxRole::Trash) => 5,
        Some(MailboxRole::Snooze) | None => 6,
    }
}

pub(crate) async fn create_mailbox(
    app: &AppState,
    intent: CreateMailboxIntent,
) -> Result<u64, ApiFailure> {
    let name = intent.name.trim();
    if name.is_empty() {
        return Err(ApiFailure::malformed("mailbox name must not be empty"));
    }
    scoped_accounts(app, Some(&intent.account_id))?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Mailbox(MailboxOp::Create {
                parent: None,
                name: name.to_string(),
            }),
        )
        .await?;
    Ok(wait_mailbox_requests_drained(app, &intent.account_id)
        .await
        .max(generation))
}

pub(crate) async fn rename_mailbox(
    app: &AppState,
    intent: RenameMailboxIntent,
) -> Result<u64, ApiFailure> {
    let name = intent.name.trim();
    if name.is_empty() {
        return Err(ApiFailure::malformed("mailbox name must not be empty"));
    }
    scoped_accounts(app, Some(&intent.account_id))?;
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Mailbox(MailboxOp::Rename {
                id: intent.mailbox_id,
                name: name.to_string(),
            }),
        )
        .await?;
    Ok(wait_mailbox_requests_drained(app, &intent.account_id)
        .await
        .max(generation))
}

pub(crate) async fn delete_mailbox(
    app: &AppState,
    intent: DeleteMailboxIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    if !intent.remove_emails {
        let store = app.app_store.clone();
        let aid = intent.account_id.clone();
        let mid = intent.mailbox_id.clone();
        let non_empty = offload_read(move || {
            let mailboxes = store.query_mailbox_counts(&aid)?;
            Ok(mailboxes
                .into_iter()
                .find(|m| m.id == mid)
                .is_some_and(|m| m.total_emails > 0))
        })
        .await?;
        if non_empty {
            return Err(ApiFailure::new(
                StatusCode::CONFLICT,
                ApiErrorKind::Conflict,
                format!("mailbox {} is not empty", intent.mailbox_id.as_str()),
                false,
            ));
        }
    }
    let (_, generation) = app
        .supervisor
        .submit_user(
            &intent.account_id,
            UserEvent::Mailbox(MailboxOp::Delete {
                id: intent.mailbox_id,
            }),
        )
        .await?;
    Ok(wait_mailbox_requests_drained(app, &intent.account_id)
        .await
        .max(generation))
}

/// If the account's driver is online, wait briefly for pending mailbox
/// requests to settle so provider-assigned mailbox ids are immediately
/// queryable. Never blocks offline or stopped accounts.
async fn wait_mailbox_requests_drained(
    app: &AppState,
    account_id: &posthaste_domain_model::AccountId,
) -> u64 {
    let Some(handle) = app.supervisor.handle(account_id).await else {
        return app.events.generation();
    };
    let mut rx = handle.subscribe();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let kstore = app.kernel_store.clone();
        let aid = account_id.clone();
        let empty = tokio::task::spawn_blocking(move || {
            kstore
                .pending_mailbox_requests(&aid)
                .map(|m| m.is_empty())
                .unwrap_or(true)
        })
        .await
        .unwrap_or(true);
        if empty {
            return app.events.bump();
        }
        let state = rx.borrow().state.clone();
        if matches!(
            state,
            posthaste_driver::DriverState::Offline { .. } | posthaste_driver::DriverState::Stopped
        ) {
            return app.events.generation();
        }
        if tokio::time::timeout_at(deadline, rx.changed())
            .await
            .is_err()
        {
            return app.events.generation();
        }
    }
}

pub(crate) async fn set_mailbox_role(
    app: &AppState,
    intent: SetMailboxRoleIntent,
) -> Result<u64, ApiFailure> {
    scoped_accounts(app, Some(&intent.account_id))?;
    let store = app.app_store.clone();
    let aid = intent.account_id.clone();
    let mid = intent.mailbox_id.clone();
    let role = intent.role;
    offload_read(move || {
        let exists = store
            .query_mailbox_counts(&aid)?
            .into_iter()
            .any(|m| m.id == mid);
        if !exists {
            return Err(ApiFailure::unknown_id(format!("mailbox {}", mid.as_str())));
        }
        match role {
            Some(role) => store.set_role_override(&aid, &mid, role)?,
            None => {
                store.clear_role_override(&aid, &mid)?;
            }
        }
        Ok(())
    })
    .await?;
    Ok(app.events.bump())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_role_rank_orders_roles_before_named_folders() {
        assert!(
            mailbox_role_rank(Some(MailboxRole::Inbox))
                < mailbox_role_rank(Some(MailboxRole::Drafts))
        );
        assert!(
            mailbox_role_rank(Some(MailboxRole::Drafts))
                < mailbox_role_rank(Some(MailboxRole::Sent))
        );
        assert!(mailbox_role_rank(Some(MailboxRole::Trash)) < mailbox_role_rank(None));
        assert_eq!(
            mailbox_role_rank(None),
            mailbox_role_rank(Some(MailboxRole::Snooze))
        );
    }
}
