use posthaste_algebra::{Delta, Fact, Version};
use posthaste_vocab::{BlobId, LocalId, MailboxId, MessageIdHeader, MessageRef, ProviderId};
use serde::{Deserialize, Serialize};

use crate::MailboxMeta;

/// A mailbox request's identity, minted by the store in increasing order. It is
/// how the mailbox unit tells its pending requests apart and orders them.
///
/// @spec docs/kernel/L2-planner#6-the-mailbox-unit
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct MailboxRequestId(pub u64);

/// The authored message a `Send` carries: the full words, with attachments by
/// local blob reference.
///
/// @spec docs/kernel/L2-authored-mail#2-state
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Content {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub attachments: Vec<BlobId>,
}

/// The one provider command the driver runs at a time.
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Command {
    /// The same delta for every message.
    Change {
        messages: Vec<ProviderId>,
        delta: Delta,
    },
    Destroy {
        messages: Vec<ProviderId>,
    },
    Send {
        local: LocalId,
        message_id: MessageIdHeader,
        content: Content,
    },
    CreateMailbox {
        request: MailboxRequestId,
        parent: Option<MailboxId>,
        name: String,
    },
    RenameMailbox {
        request: MailboxRequestId,
        id: MailboxId,
        name: String,
    },
    DeleteMailbox {
        request: MailboxRequestId,
        id: MailboxId,
    },
}

/// Why the server or adapter refused a command, for the user.
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Reason(pub String);

/// The answer for one message of a `Change` or `Destroy`. `Applied` is known;
/// `NotApplied` and `Rejected` are refused; `Unknown` is unknown.
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ItemOutcome {
    /// In the versioned tier, `version` is the one the server gave the change.
    Applied {
        version: Option<Version>,
    },
    NotApplied(Reason),
    Rejected(Reason),
    Unknown,
}

/// The answer for a `Send`.
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SendOutcome {
    Accepted,
    NotDispatched(Reason),
    Rejected(Reason),
    Unknown,
}

/// The answer for a mailbox command. `Applied` carries the mailbox's new
/// state, or `Gone` for a delete.
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MailboxOutcome {
    Applied(Fact<MailboxId, MailboxMeta>),
    NotApplied(Reason),
    Rejected(Reason),
    Unknown,
}

/// The answer to a [`Command`].
///
/// @spec docs/kernel/L2-port#6-commands-and-outcomes
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    /// For `Change` and `Destroy`: one per message.
    Items(Vec<(ProviderId, ItemOutcome)>),
    Send(SendOutcome),
    Mailbox(MailboxOutcome),
}

/// The command was not written to the connection: nothing happened and no
/// outcome exists. The driver reverts its claim.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Unsent;

/// Something the user should be told, emitted by a unit when a row leaves or a
/// send changes state for the worse.
///
/// @spec docs/kernel/L2-planner#5-settling
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Notice {
    /// The provider refused a change for good.
    ChangeRejected {
        target: MessageRef,
        reason: Reason,
    },
    /// A change was refused or unanswered `cap` times and given up.
    ChangeExhausted {
        target: MessageRef,
    },
    SendRejected {
        local: LocalId,
        reason: Reason,
    },
    SendExhausted {
        local: LocalId,
    },
    /// The outcome of a send is unknown: the user decides to retry or discard.
    SendUncertain {
        local: LocalId,
    },
    MailboxRejected {
        request: MailboxRequestId,
        reason: Reason,
    },
    MailboxExhausted {
        request: MailboxRequestId,
    },
}
