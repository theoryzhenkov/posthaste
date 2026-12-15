use std::time::Duration;

use posthaste_port::{Content, Notice, Reason};
use posthaste_vocab::{Backoff, Clocks, Instant, LocalId, ProviderId, Timestamp};
use serde::{Deserialize, Serialize};

/// The revision of an authored message's content, bumped by every edit.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Rev(pub u64);

/// When a held send is due: a monotonic reading (undo window, retry backoff)
/// or a wall time (a scheduled send).
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Hold {
    Monotonic(Instant),
    Wall(Timestamp),
}

impl Hold {
    /// How long ago the hold fell due; `None` if it has not yet.
    pub(crate) fn overdue(self, now: &Clocks) -> Option<Duration> {
        match self {
            Self::Monotonic(at) => now
                .mono
                .as_nanos()
                .checked_sub(at.as_nanos())
                .map(Duration::from_nanos),
            Self::Wall(at) => (now.wall >= at).then(|| (now.wall - at).unsigned_abs()),
        }
    }
}

/// What a `Send` event asks for.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum When {
    UndoWindow,
    At(Timestamp),
    Now,
}

/// Why a send is `Failed`.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FailReason {
    Rejected(Reason),
    AttemptsExhausted,
}

/// The send machine's state. Named `SendState`, not `Send`, so it does not
/// shadow the marker trait.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SendState {
    Composing,
    Held { due: Hold, attempt: u32 },
    Sending { attempt: u32 },
    Uncertain,
    Failed { reason: FailReason },
    Delivered,
}

/// One authored message.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Authored {
    pub local: LocalId,
    pub content: Content,
    pub rev: Rev,
    pub send: SendState,
}

/// An authored message with the delivery evidence base shows for it, as the
/// store loads it for `poll`.
///
/// @spec docs/kernel/L2-authored-mail#4-delivery-evidence
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entity {
    pub authored: Authored,
    /// The lowest `ProviderId` of a Sent copy base shows, if any.
    pub sent_copy: Option<ProviderId>,
}

/// The shell's numbers for the send unit; the caps are finite.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub undo_window: Duration,
    /// Automatic attempts (each answered `NotDispatched`) before `Failed`.
    pub attempt_cap: u32,
    pub backoff: Backoff,
}

/// How an authored entity leaves the authored plane.
///
/// @spec docs/kernel/L2-authored-mail#5-retirement
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Retirement {
    /// Base shows its Sent copy: the entity is replaced by `copy`, and the
    /// driver rekeys its patch rows to it.
    Adopted { copy: ProviderId },
    /// Discarded by the user.
    Destroyed,
}

/// A change to the authored plane, for the store's one writer to apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Write {
    Upsert(Authored),
    Remove {
        local: LocalId,
        retirement: Retirement,
    },
}

/// What a transition records besides the entity.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Step {
    pub writes: Vec<Write>,
    pub notices: Vec<Notice>,
}
