//! The send machine: the table of L2-authored-mail §3, one arm per row.
//!
//! @spec docs/kernel/L2-authored-mail#3-the-send-machine

use std::time::Duration;

use posthaste_port::{Command, Content, Notice, SendOutcome};
use posthaste_vocab::{Clocks, Instant, LocalId, MessageIdHeader};

use crate::{
    Authored, Config, Entity, FailReason, Hold, Retirement, Rev, SendState, Step, When, Write,
};

/// What the user can do to an authored message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// Carries the `rev` the caller saw.
    Edit {
        content: Content,
        rev: Rev,
    },
    Send {
        when: When,
    },
    CancelSend,
    RetrySend,
    Discard,
}

/// Why a user event was refused. A refused event changes nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    /// The edit saw an older revision.
    StaleRev,
    /// The driver has claimed it; nothing but its outcome moves it.
    AlreadySending,
    /// The table has no row for this event in this state.
    WrongState,
}

/// A settle for an entity that is not `Sending`: a driver bug.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotSending;

/// Starts an authored message at revision 1. The backend mints `local`.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
pub fn compose(local: LocalId, content: Content) -> Authored {
    Authored {
        local,
        content,
        rev: Rev(1),
        send: SendState::Composing,
    }
}

/// A user event, checked against the current state.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
pub fn user(
    authored: &Authored,
    event: Event,
    config: &Config,
    now: &Clocks,
) -> Result<Write, Rejection> {
    let moved = |send, content: Option<Content>| {
        let mut next = authored.clone();
        next.send = send;
        if let Some(content) = content {
            next.content = content;
            next.rev = Rev(authored.rev.0.saturating_add(1));
        }
        Ok(Write::Upsert(next))
    };
    match (&authored.send, event) {
        (SendState::Sending { .. }, _) => Err(Rejection::AlreadySending),
        (SendState::Composing | SendState::Failed { .. }, Event::Edit { content, rev }) => {
            if rev == authored.rev {
                moved(SendState::Composing, Some(content))
            } else {
                Err(Rejection::StaleRev)
            }
        }
        (SendState::Composing | SendState::Failed { .. }, Event::Send { when }) => moved(
            SendState::Held {
                due: due(when, config, now),
                attempt: 0,
            },
            None,
        ),
        (SendState::Held { .. }, Event::CancelSend) => moved(SendState::Composing, None),
        (SendState::Uncertain | SendState::Failed { .. }, Event::RetrySend) => moved(
            SendState::Held {
                due: Hold::Monotonic(now.mono),
                attempt: 0,
            },
            None,
        ),
        (
            SendState::Composing | SendState::Uncertain | SendState::Failed { .. },
            Event::Discard,
        ) => Ok(Write::Remove {
            local: authored.local.clone(),
            retirement: Retirement::Destroyed,
        }),
        _ => Err(Rejection::WrongState),
    }
}

fn due(when: When, config: &Config, now: &Clocks) -> Hold {
    match when {
        When::UndoWindow => Hold::Monotonic(now.mono.saturating_add(config.undo_window)),
        When::At(at) => Hold::Wall(at),
        When::Now => Hold::Monotonic(now.mono),
    }
}

/// What the claim transaction learns from the authored plane.
///
/// @spec docs/kernel/L2-authored-mail#4-delivery-evidence
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    /// Evidence moves and retirements, then the claim's `Sending` row.
    pub writes: Vec<Write>,
    pub command: Option<Command>,
    /// When the earliest hold still in the future falls due.
    pub deadline: Option<Instant>,
}

/// Evidence first: a Sent copy delivers `Held`, `Uncertain`, and `Failed`
/// entities and retires `Delivered` ones; `Sending` waits for its outcome. Then
/// the entity whose hold fell due earliest (then the lowest `LocalId`) is
/// claimed. The result does not depend on the order of `entities`.
///
/// @spec docs/kernel/L2-authored-mail#4-delivery-evidence
pub fn poll(entities: &[Entity], now: &Clocks) -> Plan {
    let mut sorted: Vec<&Entity> = entities.iter().collect();
    sorted.sort_by(|a, b| a.authored.local.cmp(&b.authored.local));
    let mut writes: Vec<Write> = sorted.iter().copied().filter_map(evidence).collect();
    // Longest overdue first; `sorted` makes the first of equals the lowest id.
    let claimed = sorted
        .iter()
        .filter_map(|entity| claim(entity, now))
        .reduce(|best, next| if next.0 > best.0 { next } else { best });
    let command = claimed.map(|(_, write, command)| {
        writes.push(write);
        command
    });
    Plan {
        writes,
        command,
        deadline: entities.iter().filter_map(|e| deadline(e, now)).min(),
    }
}

fn evidence(entity: &Entity) -> Option<Write> {
    let copy = entity.sent_copy.as_ref()?;
    match entity.authored.send {
        SendState::Held { .. } | SendState::Uncertain | SendState::Failed { .. } => {
            Some(Write::Upsert(Authored {
                send: SendState::Delivered,
                ..entity.authored.clone()
            }))
        }
        SendState::Delivered => Some(Write::Remove {
            local: entity.authored.local.clone(),
            retirement: Retirement::Adopted { copy: copy.clone() },
        }),
        SendState::Composing | SendState::Sending { .. } => None,
    }
}

/// The claim of a due entity, with how long overdue it is.
fn claim(entity: &Entity, now: &Clocks) -> Option<(Duration, Write, Command)> {
    let authored = &entity.authored;
    match authored.send {
        SendState::Held { due, attempt } if entity.sent_copy.is_none() => Some((
            due.overdue(now)?,
            Write::Upsert(Authored {
                send: SendState::Sending {
                    attempt: attempt + 1,
                },
                ..authored.clone()
            }),
            Command::Send {
                local: authored.local.clone(),
                message_id: MessageIdHeader::from_local(&authored.local),
                content: authored.content.clone(),
            },
        )),
        _ => None,
    }
}

/// A hold still in the future, as a monotonic reading.
fn deadline(entity: &Entity, now: &Clocks) -> Option<Instant> {
    if entity.sent_copy.is_some() {
        return None;
    }
    let SendState::Held { due, .. } = entity.authored.send else {
        return None;
    };
    match due {
        Hold::Monotonic(at) => Some(at).filter(|at| *at > now.mono),
        Hold::Wall(at) if at > now.wall => {
            Some(now.mono.saturating_add((at - now.wall).unsigned_abs()))
        }
        Hold::Wall(_) => None,
    }
}

/// The outcome of the claimed `Send`.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
pub fn settle(
    authored: &Authored,
    outcome: &SendOutcome,
    config: &Config,
    now: &Clocks,
) -> Result<Step, NotSending> {
    let SendState::Sending { attempt } = authored.send else {
        return Err(NotSending);
    };
    let local = authored.local.clone();
    let (send, notice) = match outcome {
        SendOutcome::Accepted => (SendState::Delivered, None),
        SendOutcome::NotDispatched(_) if attempt < config.attempt_cap => (
            SendState::Held {
                due: Hold::Monotonic(now.mono.saturating_add(config.backoff.delay(attempt))),
                attempt,
            },
            None,
        ),
        SendOutcome::NotDispatched(_) => (
            SendState::Failed {
                reason: FailReason::AttemptsExhausted,
            },
            Some(Notice::SendExhausted { local }),
        ),
        SendOutcome::Rejected(reason) => (
            SendState::Failed {
                reason: FailReason::Rejected(reason.clone()),
            },
            Some(Notice::SendRejected {
                local,
                reason: reason.clone(),
            }),
        ),
        SendOutcome::Unknown => (SendState::Uncertain, Some(Notice::SendUncertain { local })),
    };
    Ok(step(authored, send, notice))
}

/// The command was never written to the connection: back to `Held`, ready now,
/// with the attempt count it had before the claim.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub fn unsent(authored: &Authored, now: &Clocks) -> Result<Write, NotSending> {
    let SendState::Sending { attempt } = authored.send else {
        return Err(NotSending);
    };
    Ok(Write::Upsert(Authored {
        send: SendState::Held {
            due: Hold::Monotonic(now.mono),
            attempt: attempt.saturating_sub(1),
        },
        ..authored.clone()
    }))
}

fn step(authored: &Authored, send: SendState, notice: Option<Notice>) -> Step {
    Step {
        writes: vec![Write::Upsert(Authored {
            send,
            ..authored.clone()
        })],
        notices: notice.into_iter().collect(),
    }
}

/// At startup: a monotonic hold is re-armed to a full undo window from the new
/// clock, and the claimed send the journal still holds (`journal`) becomes
/// `Uncertain`, never back to `Held`.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
pub fn restart(
    entities: &[Authored],
    journal: Option<&LocalId>,
    config: &Config,
    now: &Clocks,
) -> Step {
    let mut out = Step::default();
    for authored in entities {
        match authored.send {
            SendState::Held {
                due: Hold::Monotonic(_),
                attempt,
            } => out.writes.push(Write::Upsert(Authored {
                send: SendState::Held {
                    due: Hold::Monotonic(now.mono.saturating_add(config.undo_window)),
                    attempt,
                },
                ..authored.clone()
            })),
            SendState::Sending { .. } if journal == Some(&authored.local) => {
                let moved = step(
                    authored,
                    SendState::Uncertain,
                    Some(Notice::SendUncertain {
                        local: authored.local.clone(),
                    }),
                );
                out.writes.extend(moved.writes);
                out.notices.extend(moved.notices);
            }
            _ => {}
        }
    }
    out
}
