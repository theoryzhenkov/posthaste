//! The properties, each named after the spec assertion it checks.
//!
//! Safety properties are evaluated by [`check`] after every step: it records the
//! violated ones in the ghost state, which exploration then stops at. Liveness
//! is a bounded drain ([`crate::liveness`]).

use std::sync::Arc;

use posthaste_port::Command;
use posthaste_send::SendState;
use stateright::Property;

use crate::ids::{local, Msg};
use crate::model::{Action, Author, Driver, KernelModel, State};

/// Assertion ids of docs/kernel (L1 §9, L2-driver §6, L2-authored-mail §8,
/// L2-planner §7).
pub mod name {
    pub const ONE_IN_FLIGHT: &str = "one-in-flight";
    pub const NO_DOUBLE_SEND: &str = "no-double-send";
    pub const EVIDENCE_IS_TRUE: &str = "evidence-is-true";
    pub const RETIRE_ON_COPY: &str = "retire-on-copy";
    pub const WORDS_NEVER_DROPPED: &str = "words-never-dropped";
    pub const UNKNOWN_IS_UNCERTAIN: &str = "unknown-is-uncertain";
    pub const VERSION_JOIN: &str = "version-join";
    pub const NO_FLICKER: &str = "no-flicker/no-lost-undo";
    pub const OFFLINE_NOT_OUTCOME: &str = "offline-not-outcome";
    pub const FINITE_RETRY: &str = "finite-retry";
    pub const FIXED_UNIT_ORDER: &str = "fixed-unit-order";
    pub const BACKOFF_HONOURED: &str = "backoff-honoured";
    pub const HOLD_HONOURED: &str = "hold-honoured";
    pub const LIVENESS: &str = "liveness-healthy-drain-converges";
}

/// Bitmask flags for violated safety properties (stored in `Ghost::bad`).
pub mod bad {
    pub const ONE_IN_FLIGHT: u16 = 1 << 0;
    pub const NO_DOUBLE_SEND: u16 = 1 << 1;
    pub const EVIDENCE_IS_TRUE: u16 = 1 << 2;
    pub const RETIRE_ON_COPY: u16 = 1 << 3;
    pub const WORDS_NEVER_DROPPED: u16 = 1 << 4;
    pub const UNKNOWN_IS_UNCERTAIN: u16 = 1 << 5;
    pub const VERSION_JOIN: u16 = 1 << 6;
    pub const NO_FLICKER: u16 = 1 << 7;
    pub const OFFLINE_NOT_OUTCOME: u16 = 1 << 8;
    pub const FINITE_RETRY: u16 = 1 << 9;
    pub const FIXED_UNIT_ORDER: u16 = 1 << 10;
    pub const BACKOFF_HONOURED: u16 = 1 << 11;
    pub const HOLD_HONOURED: u16 = 1 << 12;
}

/// Bitmask flags for transient step witnesses (stored in `Ghost::seen` for one
/// transition, then cleared so equivalent states merge instead of splitting by
/// path history).
pub mod witness {
    pub const LANDED: u16 = 1 << 0;
    pub const RESTART_JOURNAL: u16 = 1 << 1;
    pub const STALE_FACT: u16 = 1 << 2;
    pub const UNSENT_REVERTED: u16 = 1 << 3;
    pub const RETIRED_APPLIED: u16 = 1 << 4;
    pub const RETIRED_SATISFIED: u16 = 1 << 5;
    pub const RETIRED_EXHAUSTED: u16 = 1 << 6;
    pub const STALE_LISTING: u16 = 1 << 7;
}

fn is_send(command: Option<&Command>) -> bool {
    matches!(command, Some(Command::Send { .. }))
}

/// The properties `next` violates after `action` took `prev` to it.
fn violations(model: &KernelModel, prev: &State, action: &Action, next: &mut State) -> u16 {
    let mut flags = 0u16;
    let store = &next.store;
    let cap = model.config.planner.attempt_cap;

    if store.journal.len() > 1 {
        flags |= bad::ONE_IN_FLIGHT;
    }
    if next.ghost.submissions > 1 {
        flags |= bad::NO_DOUBLE_SEND;
    }
    let entity = store.authored.get(&local());
    if entity.is_some_and(|a| a.send == SendState::Delivered) && next.ghost.submissions == 0 {
        flags |= bad::EVIDENCE_IS_TRUE;
    }
    if prev.store.authored.contains_key(&local()) && entity.is_none() && *action != Action::Discard
    {
        if !next.prov.has_sent_copy() {
            flags |= bad::RETIRE_ON_COPY;
        }
        next.ghost.author = Author::Retired;
    }
    if let Author::Active(words) = &next.ghost.author {
        if next
            .store
            .authored
            .get(&local())
            .is_none_or(|a| a.content != *words)
        {
            flags |= bad::WORDS_NEVER_DROPPED;
        }
    }
    if *action == Action::Claim
        && prev.ghost.send_unknown
        && is_send(next.store.journal.first())
        && prev.store.journal.is_empty()
    {
        flags |= bad::UNKNOWN_IS_UNCERTAIN;
    }
    if !versions_kept(prev, next) {
        flags |= bad::VERSION_JOIN;
    }
    let flicker = Msg::MAIL
        .into_iter()
        .any(|m| !next.ghost.tainted.contains(&m) && next.store.view(m) != next.ghost.intent[&m]);
    if flicker {
        flags |= bad::NO_FLICKER;
    }
    if !offline_ok(prev, action, next) {
        flags |= bad::OFFLINE_NOT_OUTCOME;
    }
    let rows = next.store.patches.values().all(|r| r.attempts <= cap);
    let requests = next.store.requests.values().all(|r| r.attempts <= cap);
    let sends = next.store.authored.values().all(|a| match a.send {
        SendState::Held { attempt, .. } | SendState::Sending { attempt } => attempt <= cap,
        _ => true,
    });
    if !(rows && requests && sends) {
        flags |= bad::FINITE_RETRY;
    }
    if *action == Action::Claim {
        flags |= claim_order(prev, next);
    }
    flags
}

/// What a claim may take: a command only when its row or hold is ready
/// (`not_before` and `due` have passed), and a due send before anything else.
fn claim_order(prev: &State, next: &State) -> u16 {
    let mut flags = 0u16;
    let Some(command) = next
        .store
        .journal
        .first()
        .filter(|_| prev.store.journal.is_empty())
    else {
        return flags;
    };
    let now = prev.now;
    let due = prev.store.authored.get(&local()).is_some_and(|a| {
        matches!(a.send, SendState::Held { due: posthaste_send::Hold::Monotonic(at), .. } if at.as_nanos() <= now)
            && prev.store.sent_copy(&a.local).is_none()
    });
    match command {
        Command::Change { messages, .. } | Command::Destroy { messages } => {
            if due {
                flags |= bad::FIXED_UNIT_ORDER;
            }
            let waiting = messages.iter().any(|id| {
                prev.store
                    .patches
                    .get(&posthaste_vocab::MessageRef::Remote(id.clone()))
                    .and_then(|row| row.not_before)
                    .is_some_and(|at| at.as_nanos() > now)
            });
            if waiting {
                flags |= bad::BACKOFF_HONOURED;
            }
        }
        Command::Send { .. } => {
            if !due {
                flags |= bad::HOLD_HONOURED;
            }
        }
        _ => {}
    }
    flags
}

/// No base entry's version ever decreases, and none disappears.
fn versions_kept(prev: &State, next: &State) -> bool {
    let kept = |before: Option<posthaste_algebra::Version>,
                after: Option<posthaste_algebra::Version>| {
        before.is_none_or(|b| after.is_some_and(|a| a >= b))
    };
    let boxes_ok = Arc::ptr_eq(&prev.store.boxes, &next.store.boxes)
        || prev.store.boxes.iter().all(|(id, e)| {
            kept(
                Some(e.version()),
                next.store.boxes.get(id).map(|n| n.version()),
            )
        });
    boxes_ok
        && prev.store.base.iter().all(|(id, e)| {
            kept(
                Some(e.version()),
                next.store.base.get(id).map(|n| n.version()),
            )
        })
}

/// `Unsent` leaves the attempt counts and notices as the claim found them, and
/// going offline or online touches nothing.
fn offline_ok(prev: &State, action: &Action, next: &State) -> bool {
    match action {
        Action::Offline | Action::Online => next.store == prev.store,
        Action::Settle if matches!(prev.driver, Driver::Answered(Err(_))) => {
            let Some(pre) = &prev.ghost.pre else {
                return false;
            };
            let rows = pre
                .attempts
                .iter()
                .all(|(t, n)| next.store.patches.get(t).is_none_or(|r| r.attempts == *n));
            let send = pre.send_attempt.is_none_or(|n| {
                matches!(
                    next.store.authored.get(&local()).map(|a| &a.send),
                    Some(SendState::Held { attempt, .. }) if *attempt == n
                )
            });
            rows && send && next.store.notices == prev.store.notices
        }
        _ => true,
    }
}

pub fn check(model: &KernelModel, prev: &State, action: &Action, next: &mut State) {
    next.ghost.bad |= violations(model, prev, action, next);
}

macro_rules! never {
    ($name:expr, $bit:expr) => {
        Property::always($name, |_, s: &State| s.ghost.bad & $bit == 0)
    };
}

/// A situation the steps record in the ghost state on the step it occurs.
macro_rules! seen {
    ($what:expr, $bit:expr) => {
        Property::sometimes(concat!("witness: ", $what), |_, s: &State| {
            s.ghost.seen & $bit != 0
        })
    };
}

pub fn properties(liveness: bool) -> Vec<Property<KernelModel>> {
    let mut properties = vec![
        never!(name::ONE_IN_FLIGHT, bad::ONE_IN_FLIGHT),
        never!(name::NO_DOUBLE_SEND, bad::NO_DOUBLE_SEND),
        never!(name::EVIDENCE_IS_TRUE, bad::EVIDENCE_IS_TRUE),
        never!(name::RETIRE_ON_COPY, bad::RETIRE_ON_COPY),
        never!(name::WORDS_NEVER_DROPPED, bad::WORDS_NEVER_DROPPED),
        never!(name::UNKNOWN_IS_UNCERTAIN, bad::UNKNOWN_IS_UNCERTAIN),
        never!(name::VERSION_JOIN, bad::VERSION_JOIN),
        never!(name::NO_FLICKER, bad::NO_FLICKER),
        never!(name::OFFLINE_NOT_OUTCOME, bad::OFFLINE_NOT_OUTCOME),
        never!(name::FINITE_RETRY, bad::FINITE_RETRY),
        never!(name::FIXED_UNIT_ORDER, bad::FIXED_UNIT_ORDER),
        never!(name::BACKOFF_HONOURED, bad::BACKOFF_HONOURED),
        never!(name::HOLD_HONOURED, bad::HOLD_HONOURED),
        // Witnesses: a property that holds proves nothing if the model cannot
        // reach the situation it guards.
        Property::sometimes(
            "witness: sent, copy arrived, entity retired",
            |_, s: &State| s.ghost.author == Author::Retired,
        ),
        Property::sometimes("witness: a send went uncertain", |_, s: &State| {
            s.store
                .authored
                .values()
                .any(|a| a.send == SendState::Uncertain)
        }),
        Property::sometimes("witness: a send failed", |_, s: &State| {
            s.store
                .authored
                .values()
                .any(|a| matches!(a.send, SendState::Failed { .. }))
        }),
        Property::sometimes("witness: a notice was recorded", |_, s: &State| {
            s.store.notices > 0
        }),
    ];
    properties.extend([
        seen!("a lingering request landed", witness::LANDED),
        seen!("restart found a journal row", witness::RESTART_JOURNAL),
        seen!("a stale fact was returned", witness::STALE_FACT),
        seen!("Unsent reverted a claim", witness::UNSENT_REVERTED),
        seen!("row retired: Applied", witness::RETIRED_APPLIED),
        seen!("row retired: Satisfied", witness::RETIRED_SATISFIED),
        seen!("row retired: Exhausted", witness::RETIRED_EXHAUSTED),
        seen!("a stale listing was applied", witness::STALE_LISTING),
    ]);
    if liveness {
        properties.push(Property::always(
            name::LIVENESS,
            |m: &KernelModel, s: &State| {
                // Drained from the states where the driver is idle: every other
                // state reaches one by completing its step (restart, execute,
                // settle), and the drain itself is those same steps, so draining
                // from it adds nothing.
                !matches!(s.driver, Driver::Idle) || m.drain(s).is_ok()
            },
        ));
    }
    properties
}
