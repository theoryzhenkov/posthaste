//! Fixtures shared by the planner's tests.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use posthaste_algebra::{Delta, MessageState, Patch};
use posthaste_planner::{Config, Input, PatchRow};
use posthaste_vocab::{Backoff, Instant, Keyword, MailboxId, MessageRef, ProviderId};

pub const CAP: u32 = 2;

pub fn secs(n: u64) -> Instant {
    Instant::ZERO.saturating_add(Duration::from_secs(n))
}

pub fn config() -> Config {
    Config {
        attempt_cap: CAP,
        backoff: Backoff {
            base: Duration::from_secs(1),
            max: Duration::from_secs(8),
        },
        batch_limit: 2,
    }
}

pub fn pid(name: &str) -> ProviderId {
    ProviderId::new(name).unwrap()
}

pub fn rem(name: &str) -> MessageRef {
    MessageRef::Remote(pid(name))
}

pub fn mb(name: &str) -> MailboxId {
    MailboxId::new(name).unwrap()
}

pub fn state(mailboxes: &[&str], keywords: &[&str]) -> MessageState {
    MessageState {
        mailboxes: mailboxes.iter().map(|m| mb(m)).collect(),
        keywords: keywords.iter().map(|k| Keyword::new(k).unwrap()).collect(),
    }
}

pub fn add(mailboxes: &[&str], keywords: &[&str]) -> Delta {
    Delta::adding(state(mailboxes, keywords))
}

pub fn remove(mailboxes: &[&str], keywords: &[&str]) -> Delta {
    Delta::removing(state(mailboxes, keywords))
}

pub fn row(target: MessageRef, patch: Patch, order: u64) -> PatchRow {
    PatchRow {
        target,
        patch,
        attempts: 0,
        not_before: None,
        order,
        unconfirmed: false,
    }
}

pub fn change_row(name: &str, delta: Delta, order: u64) -> PatchRow {
    row(rem(name), Patch::Change(delta), order)
}

/// Mailboxes `a`, `b`, `c` present; the given base messages and rows.
pub fn input(messages: &[(&str, MessageState)], rows: Vec<PatchRow>) -> Input {
    Input {
        messages: messages
            .iter()
            .map(|(name, state)| (pid(name), state.clone()))
            .collect(),
        mailboxes: ["a", "b", "c"].iter().map(|m| mb(m)).collect(),
        rows: rows
            .into_iter()
            .map(|r| (r.target.clone(), r))
            .collect::<BTreeMap<_, _>>(),
        ..Input::default()
    }
}
