use std::collections::BTreeMap;

use posthaste_algebra::{Entry, MessageState, Version};
use posthaste_planner::mailbox::{self, MailboxRequest};
use posthaste_planner::{Input, PatchRow};
use posthaste_port::{
    Checkpoint, Command, ItemOutcome, MailboxOutcome, MailboxRequestId, Outcome, SendOutcome,
};
use posthaste_send::Authored;
use posthaste_vocab::{Clocks, MessageRef, ProviderId};

use crate::writes::{overlay_authored, overlay_requests, overlay_rows};
use crate::{settle, Config, SettleInput, Writes};

/// The rows a restart needs.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestartInput {
    /// The journal row, if any.
    pub journal: Option<Command>,
    /// Every authored message.
    pub authored: Vec<Authored>,
    /// Every pending mailbox request.
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
    /// Every patch row.
    pub rows: BTreeMap<MessageRef, PatchRow>,
    /// Base's entry for every message the journaled `Change` or `Destroy`
    /// names.
    pub messages: BTreeMap<ProviderId, Entry<MessageState>>,
    /// The stored checkpoint, if any.
    pub checkpoint: Option<Checkpoint>,
}

/// At startup, before the first claim: settles a found journal row as
/// `Unknown` for every item, then calls each unit's `restart`, which re-arms
/// monotonic deadlines from the new clock. The units' restarts see the rows
/// as the settle left them.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub fn restart(input: &RestartInput, config: &Config, now: &Clocks) -> Writes {
    let mut rows = input.rows.clone();
    let mut requests = input.requests.clone();
    let mut authored = input.authored.clone();
    let mut out = Writes::default();
    if let Some(command) = &input.journal {
        let found = SettleInput {
            authored: send_entity(input, command),
            messages: input.messages.clone(),
            rows: input.rows.clone(),
            requests: input.requests.clone(),
            checkpoint: input.checkpoint.clone(),
            ..SettleInput::default()
        };
        out = settle(
            &found,
            command,
            Ok(unknown(command)),
            config,
            now,
            Version(0),
        );
        overlay_rows(&mut rows, &out.patches);
        overlay_requests(&mut requests, &out.requests);
        overlay_authored(&mut authored, &out.authored);
    }
    let journaled = match &input.journal {
        Some(Command::Send { local, .. }) => Some(local),
        _ => None,
    };
    out.patches.extend(posthaste_planner::restart(&Input {
        rows,
        ..Input::default()
    }));
    out.requests
        .extend(mailbox::restart(&mailbox::MailboxInput {
            requests,
            ..mailbox::MailboxInput::default()
        }));
    let step = posthaste_send::restart(&authored, journaled, &config.send, now);
    out.authored.extend(step.writes);
    out.notices.extend(step.notices);
    out.pull_wanted = true;
    out
}

fn send_entity(input: &RestartInput, command: &Command) -> Option<Authored> {
    let Command::Send { local, .. } = command else {
        return None;
    };
    input.authored.iter().find(|a| a.local == *local).cloned()
}

/// What a command's answer is when nobody saw one: unknown for every item.
fn unknown(command: &Command) -> Outcome {
    match command {
        Command::Change { messages, .. } | Command::Destroy { messages } => Outcome::Items(
            messages
                .iter()
                .map(|id| (id.clone(), ItemOutcome::Unknown))
                .collect(),
        ),
        Command::Send { .. } => Outcome::Send(SendOutcome::Unknown),
        Command::CreateMailbox { .. }
        | Command::RenameMailbox { .. }
        | Command::DeleteMailbox { .. } => Outcome::Mailbox(MailboxOutcome::Unknown),
    }
}
