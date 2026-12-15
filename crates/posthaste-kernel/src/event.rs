//! The kernel's closed vocabulary of inputs and outputs: events in, effects
//! out. Persisted types (`Effect` and what it holds) derive serde; events are
//! inputs and do not. Types marked PLACEHOLDER are the minimum slice 3a needs
//! to observe copies; slices 3b and 3c own their final shape.
//!
//! @spec docs/kernel/L1-kernel#2-the-step-contract
//! @spec docs/kernel/L2-sync#1-the-provider-port

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use posthaste_vocab::{Keyword, LocalId, MailboxRole, MessageIdHeader, ProviderId, Timestamp};

use crate::authored::{Body, Content, HoldRequest, Rev, SendFiling, StuckReason, Uncertainty};
use crate::instant::Instant;
use crate::kernel::Kernel;
use crate::seq::Seq;

/// What the shell feeds the kernel. Every event is stepped with a [`Clocks`]
/// stamp; `Tick` carries nothing else.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// A typed user or script command.
    User(Command),
    /// The result of an `Effect::Execute`.
    Provider(CallId, ProviderOutcome),
    /// What sync observed, and cycle markers.
    Remote(RemoteDelta),
    /// Lets deadlines pass: the stamp is the only input.
    Tick,
    /// The shell came back up.
    Restarted,
}

/// What the kernel asks the world to do. Persisted with the new state before
/// it runs ([L1-kernel §3](docs/kernel/L1-kernel.md)). `Fetch` arrives in 3c.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Effect {
    /// Run a provider command; the result returns as `Event::Provider` with
    /// the same `CallId`.
    Execute(CallId, ProviderCommand),
    /// Tell the user, or the shell's log, something.
    Notify(Notice),
}

/// Identifies one in-flight `Effect::Execute`. Minted by the kernel from a
/// counter in its own state: deterministic, never reused. Opaque to the shell.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct CallId(u64);

impl CallId {
    /// Rebuilds a `CallId` the shell persisted. Only the kernel mints new ones.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The call minted at `seq`: one counter mints both.
    pub(crate) const fn from_seq(seq: Seq) -> Self {
        Self(seq.as_raw())
    }

    pub const fn as_raw(self) -> u64 {
        self.0
    }
}

/// Both clocks, read by the shell when it steps an event: a monotonic reading
/// (undo-send holds, backoff) and a wall reading (send-later).
///
/// @spec docs/kernel/L1-kernel#4-time
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Clocks {
    pub mono: Instant,
    pub wall: Timestamp,
}

/// A typed user command. Each names the entity it acts on; the backend mints
/// the `LocalId` of a compose session.
///
/// @spec docs/kernel/L2-authored-mail#3-the-send-machine
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// Start a compose session.
    Compose { id: LocalId, body: Body },
    /// Turn a base draft row into an entity. `body` is the row's content,
    /// parsed by the shell.
    AdoptDraft {
        id: LocalId,
        row: RemoteMessage,
        body: Body,
    },
    /// Replace the content.
    Edit { id: LocalId, body: Body },
    /// Send the draft: held as requested, or at once when `None`.
    Send {
        id: LocalId,
        due: Option<HoldRequest>,
    },
    /// Cancel a held send, returning it to composing.
    CancelSend { id: LocalId },
    /// Send again after an uncertain or failed send: a new decision to send.
    RetrySend { id: LocalId },
    /// Retry a stuck copy op.
    RetryCopy { id: LocalId },
    /// Throw the message away.
    Discard { id: LocalId },
    /// Acknowledge a discarded message whose copy could not be removed.
    Dismiss { id: LocalId },
}

/// The kind of a [`Command`] that reached no transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandKind {
    Edit,
    Send,
    CancelSend,
    RetrySend,
    RetryCopy,
    Discard,
    Dismiss,
}

/// A write the adapter performs against the provider. Intents (3b) add
/// `ApplyDelta`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ProviderCommand {
    /// Send the message. `message_id` is the same on every attempt. Touches no
    /// draft copy.
    Send {
        id: LocalId,
        message_id: MessageIdHeader,
        content: Content,
    },
    /// Save a draft copy carrying `X-Posthaste-Draft-Id` and `-Rev`.
    SaveDraft { id: LocalId, content: Content },
    /// Destroy a draft copy.
    DestroyCopy { id: LocalId, copy: ProviderId },
    /// Append the sent message to the Sent mailbox (clients that file).
    FileSent {
        id: LocalId,
        message_id: MessageIdHeader,
        content: Content,
    },
}

/// The provider's answer to an `Effect::Execute`: one variant per command kind.
///
/// @spec docs/kernel/L2-sync#1-the-provider-port
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderOutcome {
    Send(SendOutcome),
    Copy(CopyOutcome),
    /// PLACEHOLDER (3b): intents; no delta call exists in 3a.
    Delta(DeltaOutcome),
}

/// What a command did to its scope: the objects it created or changed, as they
/// are after it, and the ids it removed (axiom P2).
///
/// Beyond the L2-sync sketch (`Readback(Vec<RemoteMessage>)`), which cannot say
/// that an object was removed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Readback {
    pub present: Vec<RemoteMessage>,
    pub removed: Vec<ProviderId>,
}

/// The answer to a send. Each variant is an observation, a refusal, or unknown
/// ([L1-kernel §4](docs/kernel/L1-kernel.md)).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SendOutcome {
    /// Observation.
    Accepted {
        filing: SendFiling,
        readback: Readback,
    },
    /// Refusal: provably not received; safe to retry. The readback lists what
    /// the attempt left behind.
    NotDispatched {
        reason: Transient,
        readback: Readback,
    },
    /// Refusal: permanent.
    Rejected {
        reason: RejectReason,
        readback: Readback,
    },
    /// Unknown: may have been sent.
    Unknown { cause: Uncertainty },
}

/// The answer to a copy command (`SaveDraft`, `DestroyCopy`, `FileSent`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyOutcome {
    /// Observation: what the command did.
    Done { readback: Readback },
    /// Refusal: provably not applied.
    NotApplied { reason: Transient },
    /// Refusal: permanent.
    Rejected { reason: RejectReason },
    /// Unknown: may have been applied.
    Unknown { cause: Uncertainty },
}

/// PLACEHOLDER (3b).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeltaOutcome {
    Applied { readback: Option<Readback> },
    NotApplied { reason: Transient },
    Rejected { reason: RejectReason },
    Unknown { cause: Uncertainty },
}

/// A temporary failure, described for the user.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transient(pub String);

/// A permanent refusal, described for the user.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RejectReason(pub String);

/// PLACEHOLDER (3c): a sync position, opaque to the kernel.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Checkpoint(pub Vec<u8>);

/// What sync observed. In 3a the kernel reads copies out of `Changes` and
/// `Snapshot`, and numbers cycles; the rest of their handling (base diff,
/// checkpoints) and `Reset` are 3c.
///
/// @spec docs/kernel/L2-sync#3-remote-deltas
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RemoteDelta {
    Changes {
        scope: Scope,
        upserts: Vec<RemoteMessage>,
        removed: Vec<ProviderId>,
        next: Checkpoint,
    },
    Snapshot {
        scope: Scope,
        page: Vec<RemoteMessage>,
        ids: Option<CompleteIdSet>,
        next: Checkpoint,
    },
    /// 3c: answered with `Fetch`; rejected as `Unsupported` until then.
    Reset { scope: Scope },
    /// The shell is about to fetch every scope of the account once.
    CycleStarted,
    /// The shell fetched the last scope.
    CycleCompleted,
}

/// PLACEHOLDER (3c): the part of a base row the kernel reads to classify
/// copies. The shell fills `roles` from the row's mailboxes, the same way it
/// resolves `BaseFacts`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteMessage {
    pub id: ProviderId,
    /// The `Message-ID`, compared through `MessageIdHeader::matches` (bracket-
    /// and whitespace-insensitive), so any spelling of it is accepted.
    pub message_id: Option<String>,
    pub authored_local_id: Option<LocalId>,
    pub authored_rev: Option<Rev>,
    pub keywords: BTreeSet<Keyword>,
    pub roles: BTreeSet<MailboxRole>,
}

/// PLACEHOLDER (3c): which slice of an account a delta covers. 3a only needs
/// to know which copies a complete id set speaks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    Account,
    Mailbox(MailboxRole),
}

/// PLACEHOLDER (3c): the full id set of a scope, paged to exhaustion. 3c makes
/// it constructible only by the adapter function that does the paging.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompleteIdSet(pub BTreeSet<ProviderId>);

/// PLACEHOLDER (3c): changes to base. Always empty in 3a.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct BaseDiff {}

/// A user-facing (or shell-log) notice.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Notice {
    /// A send may or may not have gone out; the user must retry or discard.
    SendUncertain { id: LocalId },
    /// A send failed; the user must retry, edit, or discard.
    SendFailed { id: LocalId },
    /// A copy command is stuck; the words are safe locally.
    CopyStuck { id: LocalId, reason: StuckReason },
}

/// Why an entity left the kernel ([L2-intents §4](docs/kernel/L2-intents.md));
/// 3b adds the intent reasons.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Retirement {
    /// Delivered and converged: the Sent copy is observed and no draft remains.
    /// Intents still targeting `Authored(id)` retarget to `Remote(sent)`.
    Adopted { sent: ProviderId },
    /// Discarded and converged (or dismissed while stuck).
    Destroyed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Retired {
    pub id: LocalId,
    pub reason: Retirement,
}

/// The result of one accepted event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    /// The next state.
    pub kernel: Kernel,
    pub effects: Vec<Effect>,
    pub base: BaseDiff,
    /// Entities that left the kernel in this step, with why. (Beyond the
    /// L1 §2 shape: 3b retargets intents from it.)
    pub retired: Vec<Retired>,
}

/// `step` refused the event; the caller still holds the previous state. A
/// rejected user command becomes an error reply.
///
/// @spec docs/kernel/L1-kernel#2-the-step-contract
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum Rejected {
    #[error("no authored message {0}")]
    UnknownEntity(LocalId),
    #[error("authored message {0} already exists")]
    DuplicateEntity(LocalId),
    #[error("{id}: no transition on {command:?}")]
    NoTransition { id: LocalId, command: CommandKind },
    /// The row is not a draft (no `$draft`, not in Drafts).
    #[error("{0} is not a draft row")]
    NotADraft(ProviderId),
    /// The row's `authored_local_id` names another entity.
    #[error("draft row {row} belongs to {owner}")]
    DraftOfAnother { row: ProviderId, owner: LocalId },
    /// The row is already a copy of a live entity.
    #[error("draft row {row} is already a copy of {owner}")]
    AlreadyACopy { row: ProviderId, owner: LocalId },
    #[error("{0}: revision counter exhausted")]
    RevExhausted(LocalId),
    /// A late answer to a superseded attempt: no in-flight call has this id.
    #[error("outcome for call {call:?} matches no in-flight call")]
    Superseded { call: CallId },
    /// The scope may still change under an unknown outcome; the command can
    /// be issued from `at`.
    #[error("{id}: not before {at:?}")]
    NotBefore { id: LocalId, at: Instant },
    #[error("no sync cycle is running")]
    NoCycleRunning,
    /// 3c.
    #[error("sync reset is not handled until slice 3c")]
    Unsupported,
}
