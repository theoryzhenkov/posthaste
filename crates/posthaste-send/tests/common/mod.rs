//! The L2-authored-mail §3 table as data, and a driver that runs one event
//! against one state through the crate's public functions.

#![allow(dead_code)]

use std::time::Duration;

use posthaste_port::{Command, Content, Notice, Reason, SendOutcome};
use posthaste_send::{
    poll, restart, settle, user, Authored, Config, Entity, Event, FailReason, Hold, Retirement,
    Rev, SendState, When, Write,
};
use posthaste_vocab::{Backoff, Clocks, Instant, LocalId, MessageIdHeader, ProviderId, Timestamp};

pub const CAP: u32 = 3;

pub fn secs(n: u64) -> Instant {
    Instant::ZERO.saturating_add(Duration::from_secs(n))
}

pub fn ts(value: &str) -> Timestamp {
    value.parse().unwrap()
}

pub fn config() -> Config {
    Config {
        undo_window: Duration::from_secs(10),
        attempt_cap: CAP,
        backoff: Backoff {
            base: Duration::from_secs(2),
            max: Duration::from_secs(60),
        },
    }
}

/// Monotonic 1000 s, wall 2026-06-01: past every hold the states below carry.
pub fn now() -> Clocks {
    Clocks {
        mono: secs(1000),
        wall: ts("2026-06-01T00:00:00.000Z"),
    }
}

pub fn local() -> LocalId {
    LocalId::new("l1").unwrap()
}

pub fn content(subject: &str) -> Content {
    Content {
        subject: subject.into(),
        ..Content::default()
    }
}

pub fn copy() -> ProviderId {
    ProviderId::new("p7").unwrap()
}

pub fn reason() -> Reason {
    Reason("no".into())
}

pub fn authored(send: SendState) -> Authored {
    Authored {
        local: local(),
        content: content("hello"),
        rev: Rev(3),
        send,
    }
}

pub fn failed() -> SendState {
    SendState::Failed {
        reason: FailReason::Rejected(reason()),
    }
}

pub fn held(attempt: u32) -> SendState {
    SendState::Held {
        due: Hold::Monotonic(secs(100)),
        attempt,
    }
}

/// One representative value of each state (`Sending` at both sides of the cap).
pub fn states() -> Vec<SendState> {
    vec![
        SendState::Composing,
        held(1),
        SendState::Sending { attempt: 1 },
        SendState::Sending { attempt: CAP },
        SendState::Uncertain,
        failed(),
        SendState::Delivered,
    ]
}

/// What can happen to an entity: a user event, or a step of the driver's
/// transactions.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    Edit(Rev),
    Send(When),
    CancelSend,
    RetrySend,
    Discard,
    /// A claim with the hold passed and no evidence.
    Claim,
    /// A claim with a Sent copy in base.
    Evidence,
    Settle(SendOutcome),
    Restart {
        journal: bool,
    },
}

/// One representative value of each event.
pub fn events() -> Vec<Ev> {
    vec![
        Ev::Edit(Rev(3)),
        Ev::Edit(Rev(2)),
        Ev::Send(When::UndoWindow),
        Ev::Send(When::At(wall_due())),
        Ev::Send(When::Now),
        Ev::CancelSend,
        Ev::RetrySend,
        Ev::Discard,
        Ev::Claim,
        Ev::Evidence,
        Ev::Settle(SendOutcome::Accepted),
        Ev::Settle(SendOutcome::NotDispatched(reason())),
        Ev::Settle(SendOutcome::Rejected(reason())),
        Ev::Settle(SendOutcome::Unknown),
        Ev::Restart { journal: false },
        Ev::Restart { journal: true },
    ]
}

pub fn wall_due() -> Timestamp {
    ts("2026-07-01T00:00:00.000Z")
}

/// What an accepted event produced.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub writes: Vec<Write>,
    pub command: Option<Command>,
    pub notices: Vec<Notice>,
}

/// Runs `ev` against `state`. `Err` means the event changed nothing: the user
/// function refused it, or the driver step produced no write.
pub fn drive(state: &SendState, ev: &Ev) -> Result<Seen, ()> {
    let a = authored(state.clone());
    let (cfg, at) = (config(), now());
    let seen = |writes: Vec<Write>, command, notices| {
        if writes.is_empty() {
            Err(())
        } else {
            Ok(Seen {
                writes,
                command,
                notices,
            })
        }
    };
    let user_event = |event| {
        user(&a, event, &cfg, &at)
            .map(|write| Seen {
                writes: vec![write],
                command: None,
                notices: vec![],
            })
            .map_err(|_| ())
    };
    match ev {
        Ev::Edit(rev) => user_event(Event::Edit {
            content: content("edited"),
            rev: *rev,
        }),
        Ev::Send(when) => user_event(Event::Send { when: *when }),
        Ev::CancelSend => user_event(Event::CancelSend),
        Ev::RetrySend => user_event(Event::RetrySend),
        Ev::Discard => user_event(Event::Discard),
        Ev::Claim | Ev::Evidence => {
            let sent_copy = (*ev == Ev::Evidence).then(copy);
            let plan = poll(
                &[Entity {
                    authored: a,
                    sent_copy,
                }],
                &at,
            );
            seen(plan.writes, plan.command, vec![])
        }
        Ev::Settle(outcome) => settle(&a, outcome, &cfg, &at)
            .map(|step| Seen {
                writes: step.writes,
                command: None,
                notices: step.notices,
            })
            .map_err(|_| ()),
        Ev::Restart { journal } => {
            let step = restart(
                std::slice::from_ref(&a),
                journal.then(local).as_ref(),
                &cfg,
                &at,
            );
            seen(step.writes, None, step.notices)
        }
    }
}

/// What one row of the table says happens.
#[derive(Clone, Debug)]
pub enum To {
    /// The entity keeps its content and revision and takes this state.
    State(SendState),
    /// An edit: new content, `rev + 1`, `Composing`.
    Edited,
    Removed(Retirement),
}

#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub state: SendState,
    pub ev: Ev,
    pub to: To,
    pub command: bool,
    pub notices: usize,
}

fn row(
    name: &str,
    states: &[SendState],
    ev: Ev,
    to: To,
    command: bool,
    notices: usize,
) -> Vec<Row> {
    states
        .iter()
        .map(|state| Row {
            name: format!("{name} / {state:?} / {ev:?}"),
            state: state.clone(),
            ev: ev.clone(),
            to: to.clone(),
            command,
            notices,
        })
        .collect()
}

/// The table of L2-authored-mail §3, one row per (state, event) pair it
/// accepts. `Compose` has no prior state and is tested on its own.
pub fn table() -> Vec<Row> {
    use SendState::*;
    let now = now();
    let editable = [Composing, failed()];
    let sending = [Sending { attempt: 1 }, Sending { attempt: CAP }];
    let evidence_states = [held(1), Uncertain, failed()];
    let state = |s: SendState| To::State(s);
    let held_at = |due, attempt| Held { due, attempt };
    let unc = |n| {
        row(
            "unknown",
            &sending,
            Ev::Settle(SendOutcome::Unknown),
            state(Uncertain),
            false,
            n,
        )
    };
    [
        row("edit", &editable, Ev::Edit(Rev(3)), To::Edited, false, 0),
        row(
            "send",
            &editable,
            Ev::Send(When::UndoWindow),
            state(held_at(
                Hold::Monotonic(now.mono.saturating_add(Duration::from_secs(10))),
                0,
            )),
            false,
            0,
        ),
        row(
            "send",
            &editable,
            Ev::Send(When::At(wall_due())),
            state(held_at(Hold::Wall(wall_due()), 0)),
            false,
            0,
        ),
        row(
            "send",
            &editable,
            Ev::Send(When::Now),
            state(held_at(Hold::Monotonic(now.mono), 0)),
            false,
            0,
        ),
        row(
            "cancel",
            &[held(1)],
            Ev::CancelSend,
            state(Composing),
            false,
            0,
        ),
        row(
            "claim",
            &[held(1)],
            Ev::Claim,
            state(Sending { attempt: 2 }),
            true,
            0,
        ),
        row(
            "accepted",
            &sending,
            Ev::Settle(SendOutcome::Accepted),
            state(Delivered),
            false,
            0,
        ),
        row(
            "not-dispatched below cap",
            &sending[..1],
            Ev::Settle(SendOutcome::NotDispatched(reason())),
            state(held_at(
                Hold::Monotonic(now.mono.saturating_add(Duration::from_secs(2))),
                1,
            )),
            false,
            0,
        ),
        row(
            "not-dispatched at cap",
            &sending[1..],
            Ev::Settle(SendOutcome::NotDispatched(reason())),
            state(Failed {
                reason: FailReason::AttemptsExhausted,
            }),
            false,
            1,
        ),
        row(
            "rejected",
            &sending,
            Ev::Settle(SendOutcome::Rejected(reason())),
            state(failed()),
            false,
            1,
        ),
        unc(1),
        row(
            "restart journal",
            &sending,
            Ev::Restart { journal: true },
            state(Uncertain),
            false,
            1,
        ),
        row(
            "retry",
            &[Uncertain, failed()],
            Ev::RetrySend,
            state(held_at(Hold::Monotonic(now.mono), 0)),
            false,
            0,
        ),
        row(
            "discard",
            &[Composing, Uncertain, failed()],
            Ev::Discard,
            To::Removed(Retirement::Destroyed),
            false,
            0,
        ),
        row(
            "evidence",
            &evidence_states,
            Ev::Evidence,
            state(Delivered),
            false,
            0,
        ),
        row(
            "adopt",
            &[Delivered],
            Ev::Evidence,
            To::Removed(Retirement::Adopted { copy: copy() }),
            false,
            0,
        ),
        row(
            "restart rearm",
            &[held(1)],
            Ev::Restart { journal: false },
            state(held_at(
                Hold::Monotonic(now.mono.saturating_add(Duration::from_secs(10))),
                1,
            )),
            false,
            0,
        ),
        row(
            "restart rearm",
            &[held(1)],
            Ev::Restart { journal: true },
            state(held_at(
                Hold::Monotonic(now.mono.saturating_add(Duration::from_secs(10))),
                1,
            )),
            false,
            0,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Checks `seen` against a table row: the one write, its content, the command
/// and the notices.
pub fn assert_row(row: &Row, seen: &Seen) {
    let ctx = &row.name;
    assert_eq!(seen.writes.len(), 1, "{ctx}");
    assert_eq!(seen.command.is_some(), row.command, "{ctx}");
    assert_eq!(seen.notices.len(), row.notices, "{ctx}");
    match (&row.to, &seen.writes[0]) {
        (To::State(send), Write::Upsert(a)) => {
            assert_eq!(a, &authored(send.clone()), "{ctx}");
        }
        (To::Edited, Write::Upsert(a)) => {
            let expected = Authored {
                content: content("edited"),
                rev: Rev(4),
                ..authored(SendState::Composing)
            };
            assert_eq!(a, &expected, "{ctx}");
        }
        (
            To::Removed(want),
            Write::Remove {
                local: l,
                retirement,
            },
        ) => {
            assert_eq!(l, &local(), "{ctx}");
            assert_eq!(retirement, want, "{ctx}");
        }
        (to, write) => panic!("{ctx}: expected {to:?}, got {write:?}"),
    }
    if let Some(Command::Send {
        local,
        message_id,
        content,
    }) = &seen.command
    {
        assert_eq!(message_id, &MessageIdHeader::from_local(local), "{ctx}");
        assert_eq!(content, &authored(row.state.clone()).content, "{ctx}");
    }
}
