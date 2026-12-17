use std::collections::{BTreeMap, BTreeSet};

use posthaste_algebra::MessageState;
use posthaste_planner::mailbox::{self, MailboxInput, MailboxOp, MailboxRejection, MailboxRequest};
use posthaste_planner::{apply_user, Input, PatchRow, Rejection, UserChange};
use posthaste_port::{Content, MailboxRequestId};
use posthaste_send::{compose, Authored, Event};
use posthaste_vocab::{Clocks, LocalId, MailboxId, MessageRef, ProviderId};

use crate::{Config, Writes};

/// What the user asks of the kernel.
///
/// @spec docs/kernel/L2-driver#3-user-transactions
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UserEvent {
    /// A change to existing mail ([L2-planner §2]).
    Change(UserChange),
    /// A mailbox request ([L2-planner §6]); the kernel mints its id.
    Mailbox(MailboxOp),
    /// Starts an authored message; the backend minted `local`.
    Compose { local: LocalId, content: Content },
    /// An event for an authored message ([L2-authored-mail §3]).
    Send { local: LocalId, event: Event },
}

/// Why a user event was refused. A refused event writes nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UserRejection {
    Change(Rejection),
    Mailbox(MailboxRejection),
    Send(posthaste_send::Rejection),
    /// A `Send` event named an authored message that does not exist.
    NoSuchMessage,
    /// `Compose` named a `LocalId` that already exists.
    AlreadyComposed,
}

/// The rows a user transaction needs. Which rows depend on the event; a field
/// the event does not use may be left empty.
///
/// @spec docs/kernel/L2-driver#3-user-transactions
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserInput {
    /// `Change`: the present base state of every `Remote` target; a target
    /// missing here is invisible.
    pub messages: BTreeMap<ProviderId, MessageState>,
    /// `Change`: the targets of the `Authored` kind that are `Delivered` with
    /// no Sent copy in base yet.
    pub delivered: BTreeSet<LocalId>,
    /// `Change` and `Mailbox`: every mailbox base shows (present entries).
    pub mailboxes: BTreeSet<MailboxId>,
    /// `Change` and `Mailbox`: every pending mailbox request.
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
    /// `Change`: the patch row of every target that has one.
    pub rows: BTreeMap<MessageRef, PatchRow>,
    /// `Compose` and `Send`: the authored message with the event's `local`, if
    /// it exists.
    pub authored: Option<Authored>,
    /// `Change`: the store's next patch sequence number.
    pub next_order: u64,
    /// `Mailbox`: the store's next request id.
    pub next_request: MailboxRequestId,
}

/// Routes a user event to its unit and returns the rows to write. Checked
/// against the current rows, so an event after a claim sees the claimed state.
///
/// @spec docs/kernel/L2-driver#3-user-transactions
pub fn user(
    input: &UserInput,
    event: UserEvent,
    config: &Config,
    now: &Clocks,
) -> Result<Writes, UserRejection> {
    let mut out = Writes::default();
    match event {
        UserEvent::Change(change) => {
            let planner = Input {
                messages: input.messages.clone(),
                delivered: input.delivered.clone(),
                mailboxes: input.mailboxes.clone(),
                deleting: mailbox_input(input).deleting(),
                rows: input.rows.clone(),
            };
            out.patches =
                apply_user(&planner, &change, input.next_order).map_err(UserRejection::Change)?;
        }
        UserEvent::Mailbox(op) => {
            let write = mailbox::request(&mailbox_input(input), input.next_request, op)
                .map_err(UserRejection::Mailbox)?;
            out.requests.push(write);
        }
        UserEvent::Compose { local, content } => {
            if input.authored.is_some() {
                return Err(UserRejection::AlreadyComposed);
            }
            out.authored
                .push(posthaste_send::Write::Upsert(compose(local, content)));
        }
        UserEvent::Send { local, event } => {
            let authored = input
                .authored
                .as_ref()
                .filter(|a| a.local == local)
                .ok_or(UserRejection::NoSuchMessage)?;
            let write = posthaste_send::user(authored, event, &config.send, now)
                .map_err(UserRejection::Send)?;
            out.authored.push(write);
        }
    }
    Ok(out)
}

fn mailbox_input(input: &UserInput) -> MailboxInput {
    MailboxInput {
        mailboxes: input.mailboxes.clone(),
        requests: input.requests.clone(),
    }
}
