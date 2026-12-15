//! The state of one authored message: content, the send machine's state, and
//! the observed provider copies. Every lifecycle is an enum whose variants
//! carry exactly their data. The transitions live in [`crate::send`] (§3) and
//! [`crate::copies`] (§4).
//!
//! @spec docs/kernel/L2-authored-mail#2-state

use alloc::collections::BTreeMap;
use alloc::string::String;
use core::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use posthaste_vocab::{ProviderId, Timestamp};

use crate::event::{CallId, RejectReason};
use crate::instant::Instant;
use crate::seq::Seq;

/// PLACEHOLDER (3c): the message's words as the shell encodes them (headers,
/// bodies, attachment references). Opaque to the kernel, which retains and
/// forwards it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Body(pub String);

/// A content revision. Starts at [`Rev::FIRST`]; zero does not exist.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Rev(NonZeroU32);

impl Rev {
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    pub fn new(value: u32) -> Option<Self> {
        NonZeroU32::new(value).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }

    /// `None` when the counter is exhausted.
    pub(crate) fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

/// The message and its revision. Only the user changes it; each edit bumps `rev`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Content {
    pub rev: Rev,
    pub body: Body,
}

/// Who files the Sent copy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SendFiling {
    /// The provider (JMAP `onSuccessUpdateEmail`, Gmail).
    Provider,
    /// The client (an IMAP `APPEND` to Sent).
    Client,
}

/// Why a send's outcome is unknown.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Uncertainty {
    /// The adapter could not tell whether the provider received the message.
    Reported(String),
    /// The shell restarted while the send was in flight.
    Restarted,
    /// The answer did not fit the call it answered (a wrong kind of outcome).
    Misfit,
}

/// Why a send failed for good.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FailReason {
    /// The provider permanently refused the message.
    Rejected(RejectReason),
    /// Every automatic attempt was provably not received, and the cap is spent.
    AttemptsExhausted,
}

/// What a `Send` command asks for. There is no "now": a send without a hold is
/// `Command::Send { due: None }`. The kernel turns the request into a [`Hold`]
/// from the event's stamp, so no command carries a monotonic `Instant`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum HoldRequest {
    UndoWindow,
    Until(Timestamp),
}

/// When a held send leaves `Held`, computed by the kernel.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Hold {
    Monotonic(Instant),
    Wall(Timestamp),
}

/// The send machine: the one irreversible act, dispatched at most once per
/// user decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Send {
    Composing,
    Held { due: Hold },
    Dispatching { attempt: u32, call: CallId },
    Retrying { attempt: u32, at: Instant },
    Uncertain { cause: Uncertainty },
    Failed { reason: FailReason },
    Delivered { filing: SendFiling },
    Discarded,
}

/// What the kernel last observed of one provider copy, and when.
///
/// @spec docs/kernel/L1-kernel#observations-and-causality
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Observed<T> {
    pub value: T,
    pub seen: Seq,
}

/// A provider copy of the entity, as last observed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CopyState {
    /// A draft copy and the rev it holds (`None`: no rev header).
    Draft(Option<Rev>),
    /// The Sent copy.
    Sent,
    /// Observed to be gone. Kept, so an older observation cannot resurrect it,
    /// until a cycle that started after it completes.
    Gone,
}

/// Whether the scope `Copies(L)` may hold a command whose outcome is unknown.
///
/// @spec docs/kernel/L1-kernel#observations-and-causality
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Observations {
    Current,
    /// A command may still land at any stamp strictly before `settle_at`.
    Unsettled {
        since: Seq,
        settle_at: Instant,
    },
}

/// Whether a command may be issued to the scope at a stamp (rule 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Issuing {
    Open,
    NotBefore(Instant),
}

impl Observations {
    pub(crate) fn issuing(&self, now: Instant) -> Issuing {
        match self {
            Self::Unsettled { settle_at, .. } if now < *settle_at => Issuing::NotBefore(*settle_at),
            _ => Issuing::Open,
        }
    }

    /// An outcome of unknown result: unsettled until `settle_at`, never
    /// earlier than it already was.
    pub(crate) fn unknown(&mut self, since: Seq, settle_at: Instant) {
        let settle_at = match self {
            Self::Unsettled {
                settle_at: held, ..
            } => settle_at.max(*held),
            Self::Current => settle_at,
        };
        *self = Self::Unsettled { since, settle_at };
    }

    /// A restart: a monotonic deadline from before it means nothing, so the
    /// bound is taken again from the restart's stamp.
    pub(crate) fn rearm(&mut self, since: Seq, settle_at: Instant) {
        *self = Self::Unsettled { since, settle_at };
    }
}

/// The provider copies of one entity, the op that changes them, and whether
/// the observations may be acted on.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Copies {
    /// The latest observation of each copy, by provider id.
    pub objects: BTreeMap<ProviderId, Observed<CopyState>>,
    pub op: CopyOp,
    pub observations: Observations,
}

/// Proof that the observations of a scope are `Current`. Only
/// [`Copies::current`] produces one, so a decision on absence or on a mutable
/// property that takes this type cannot skip rule 2.
///
/// @spec docs/kernel/L1-kernel#observations-and-causality
#[derive(Clone, Copy, Debug)]
pub struct Current<'a> {
    objects: &'a BTreeMap<ProviderId, Observed<CopyState>>,
}

impl Copies {
    /// The witness, when the observations are `Current`.
    pub fn current(&self) -> Option<Current<'_>> {
        match self.observations {
            Observations::Current => Some(Current {
                objects: &self.objects,
            }),
            Observations::Unsettled { .. } => None,
        }
    }

    /// The observed Sent copy. Monotonic evidence: usable in any scope state.
    pub fn sent_copy(&self) -> Option<&ProviderId> {
        self.objects
            .iter()
            .find(|(_, held)| held.value == CopyState::Sent)
            .map(|(id, _)| id)
    }
}

impl<'a> Current<'a> {
    /// The observed draft copies and the rev each holds, lowest id first.
    pub fn drafts(&self) -> impl Iterator<Item = (&'a ProviderId, Option<Rev>)> + 'a {
        self.objects
            .iter()
            .filter_map(|(id, held)| match held.value {
                CopyState::Draft(rev) => Some((id, rev)),
                CopyState::Sent | CopyState::Gone => None,
            })
    }

    /// The observed Sent copy.
    pub fn sent(&self) -> Option<&'a ProviderId> {
        self.objects
            .iter()
            .find(|(_, held)| held.value == CopyState::Sent)
            .map(|(id, _)| id)
    }
}

/// A copy command, chosen by the reconciler.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CopyCommand {
    /// Save a draft copy of the content at `rev`.
    SaveDraft {
        rev: Rev,
    },
    DestroyCopy(ProviderId),
    FileSent,
}

/// Why a copy op gave up.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum StuckReason {
    Rejected(RejectReason),
    AttemptsExhausted,
}

/// The copy op: one copy command in flight per entity at a time.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CopyOp {
    Idle,
    InFlight {
        command: CopyCommand,
        attempt: u32,
        call: CallId,
    },
    Backoff {
        attempt: u32,
        at: Instant,
    },
    Stuck {
        reason: StuckReason,
    },
}

/// One authored message, from the first keystroke until its Sent copy is synced.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Authored {
    pub content: Content,
    pub send: Send,
    pub copies: Copies,
}
