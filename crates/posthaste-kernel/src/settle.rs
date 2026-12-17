use std::collections::BTreeMap;

use posthaste_algebra::{apply_write_through, join, Entry, Fact, MessageState, Version};
use posthaste_planner::mailbox::{self, MailboxInput, MailboxRequest};
use posthaste_planner::{BaseWrite, Input, PatchRow};
use posthaste_port::{
    Checkpoint, Command, MailboxMeta, MailboxRequestId, Opaque, Outcome, SendOutcome, Tier, Unsent,
};
use posthaste_send::Authored;
use posthaste_vocab::{Clocks, MailboxId, MessageRef, ProviderId};

use crate::writes::present;
use crate::{Config, JournalWrite, Writes};

/// The rows a settle needs, all for the journaled command only.
///
/// @spec docs/kernel/L2-driver#2-the-loop
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettleInput {
    /// `Send`: the authored message named by the command.
    pub authored: Option<Authored>,
    /// `Change` and `Destroy`: base's entry for every message the command
    /// names (absent ids have no entry).
    pub messages: BTreeMap<ProviderId, Entry<MessageState>>,
    /// `Change` and `Destroy`: the patch row of every message the command names.
    pub rows: BTreeMap<MessageRef, PatchRow>,
    /// Mailbox commands: the command's request.
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
    /// Mailbox commands: base's entry for the command's mailbox, and every
    /// mailbox base shows as present.
    pub mailboxes: BTreeMap<MailboxId, Entry<MailboxMeta>>,
    /// The stored checkpoint, if any.
    pub checkpoint: Option<Checkpoint>,
}

/// Settles the journaled `command` with the adapter's answer: hands the
/// outcome to the claiming unit, merges its write-through facts into base
/// with `join`, records notices, and clears the journal row. `Unsent` reverts
/// the claim and counts nothing. `arrival` is the next arrival number
/// (`checkpoint.seq + 1`), used as the write-through version in the
/// linearizable tier; there the checkpoint advances to it.
///
/// @spec docs/kernel/L2-driver#4-offline-and-restarts
pub fn settle(
    input: &SettleInput,
    command: &Command,
    result: Result<Outcome, Unsent>,
    config: &Config,
    now: &Clocks,
    arrival: Version,
) -> Writes {
    let mut out = Writes {
        journal: JournalWrite::Clear,
        ..Writes::default()
    };
    let Ok(outcome) = result else {
        revert(&mut out, input, command, now);
        return out;
    };
    match command {
        Command::Change { .. } | Command::Destroy { .. } => {
            items(&mut out, input, command, &outcome, config, now, arrival);
        }
        Command::Send { .. } => send(&mut out, input, &outcome, config, now),
        Command::CreateMailbox { .. }
        | Command::RenameMailbox { .. }
        | Command::DeleteMailbox { .. } => {
            mailbox(&mut out, input, command, &outcome, config, now, arrival);
        }
    }
    out
}

/// `Unsent`: only a send moved at the claim, and it goes back to `Held`.
fn revert(out: &mut Writes, input: &SettleInput, command: &Command, now: &Clocks) {
    if let (Command::Send { .. }, Some(authored)) = (command, &input.authored) {
        if let Ok(write) = posthaste_send::unsent(authored, now) {
            out.authored.push(write);
        }
    }
}

fn send(out: &mut Writes, input: &SettleInput, outcome: &Outcome, config: &Config, now: &Clocks) {
    let Some(authored) = &input.authored else {
        return;
    };
    let answer = match outcome {
        Outcome::Send(answer) => answer,
        _ => &SendOutcome::Unknown,
    };
    if matches!(answer, SendOutcome::Unknown) {
        out.pull_wanted = true;
    }
    if let Ok(step) = posthaste_send::settle(authored, answer, &config.send, now) {
        out.authored.extend(step.writes);
        out.notices.extend(step.notices);
    }
}

fn items(
    out: &mut Writes,
    input: &SettleInput,
    command: &Command,
    outcome: &Outcome,
    config: &Config,
    now: &Clocks,
    arrival: Version,
) {
    let planner = Input {
        messages: present(&input.messages),
        rows: input.rows.clone(),
        ..Input::default()
    };
    let settled = posthaste_planner::settle(
        &planner,
        &config.planner,
        command,
        outcome,
        config.tier,
        arrival,
        now.mono,
    );
    out.patches = settled.writes;
    out.notices = settled.notices;
    out.pull_wanted = settled.pull_wanted;
    for write in &settled.base {
        let (id, entry) = match write {
            BaseWrite::Through(through) => (
                &through.id,
                apply_write_through(input.messages.get(&through.id), through),
            ),
            BaseWrite::Gone { id, version } => (
                id,
                Some(join(
                    input.messages.get(id),
                    &Fact::Gone {
                        id: id.clone(),
                        version: *version,
                    },
                )),
            ),
        };
        if let Some(entry) = entry.filter(|e| input.messages.get(id) != Some(e)) {
            out.messages.insert(id.clone(), entry);
        }
    }
    advance_checkpoint(out, input, config, arrival, !settled.base.is_empty());
}

fn mailbox(
    out: &mut Writes,
    input: &SettleInput,
    command: &Command,
    outcome: &Outcome,
    config: &Config,
    now: &Clocks,
    arrival: Version,
) {
    let present = input
        .mailboxes
        .iter()
        .filter(|(_, entry)| matches!(entry, Entry::Present { .. }))
        .map(|(id, _)| id.clone())
        .collect();
    let settled = mailbox::settle(
        &MailboxInput {
            mailboxes: present,
            requests: input.requests.clone(),
        },
        &config.planner,
        command,
        outcome,
        config.tier,
        arrival,
        now.mono,
    );
    out.requests = settled.writes;
    out.notices = settled.notices;
    out.pull_wanted = settled.pull_wanted;
    if let Some(fact) = &settled.base {
        let id = match fact {
            Fact::Present { id, .. } | Fact::Gone { id, .. } => id,
        };
        let merged = join(input.mailboxes.get(id), fact);
        if input.mailboxes.get(id) != Some(&merged) {
            out.mailboxes.insert(id.clone(), merged);
        }
    }
    advance_checkpoint(out, input, config, arrival, settled.base.is_some());
}

/// In the linearizable tier a write-through takes the next arrival number, so
/// the stored sequence moves with it and the next write gets a higher one.
fn advance_checkpoint(
    out: &mut Writes,
    input: &SettleInput,
    config: &Config,
    arrival: Version,
    wrote: bool,
) {
    if wrote && config.tier == Tier::Linearizable {
        let provider = input
            .checkpoint
            .as_ref()
            .map_or_else(|| Opaque(String::new()), |c| c.provider.clone());
        out.checkpoint = Some(Checkpoint {
            provider,
            seq: arrival.0,
        });
    }
}
