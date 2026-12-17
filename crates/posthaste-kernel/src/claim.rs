use std::collections::BTreeMap;

use posthaste_algebra::MessageState;
use posthaste_planner::mailbox::{self, MailboxInput, MailboxRequest};
use posthaste_planner::{rekey, Input, PatchRow, PatchWrite};
use posthaste_port::{Command, MailboxRequestId};
use posthaste_send::{Entity, Retirement, Write};
use posthaste_vocab::{Clocks, MessageRef, ProviderId};

use crate::writes::overlay_rows;
use crate::{Config, JournalWrite, Writes};

/// The rows a claim needs. Evidence is read after any pull, so these are the
/// rows as the pull left them.
///
/// @spec docs/kernel/L2-driver#2-the-loop
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClaimInput {
    /// The journal row, if any. A claim with a row present does nothing: one
    /// command in flight.
    pub journal: Option<Command>,
    /// Every authored message, each with the lowest Sent copy base shows for
    /// it (in the Sent mailbox, no `$draft`, carrying its `Message-ID`).
    pub entities: Vec<Entity>,
    /// Every pending mailbox request.
    pub requests: BTreeMap<MailboxRequestId, MailboxRequest>,
    /// Every patch row.
    pub rows: BTreeMap<MessageRef, PatchRow>,
    /// The present base state of every `Remote` row target and of every Sent
    /// copy named by `entities`; a target missing here is gone.
    pub messages: BTreeMap<ProviderId, MessageState>,
}

/// Polls send, then mailboxes, then patches; applies evidence, retirements
/// and the rekeys of retired authored messages; takes the first command and
/// journals it. A claim never decides a command earlier than this.
///
/// @spec docs/kernel/L2-driver#2-the-loop
pub fn claim(input: &ClaimInput, config: &Config, now: &Clocks) -> Writes {
    if input.journal.is_some() {
        return Writes::default();
    }
    let sends = posthaste_send::poll(&input.entities, now);
    let mut rows = input.rows.clone();
    let mut patches = Vec::new();
    for write in &sends.writes {
        if let Write::Remove {
            local,
            retirement: Retirement::Adopted { copy },
        } = write
        {
            let authored = rows.get(&MessageRef::Authored(local.clone()));
            let copy_row = rows.get(&MessageRef::Remote(copy.clone()));
            let moved = rekey(authored, copy, copy_row);
            overlay_rows(&mut rows, &moved);
            patches.extend(moved);
        }
    }
    let boxes = mailbox::poll(
        &MailboxInput {
            requests: input.requests.clone(),
            ..MailboxInput::default()
        },
        now.mono,
    );
    let plan = posthaste_planner::poll(
        &Input {
            messages: input.messages.clone(),
            rows,
            ..Input::default()
        },
        &config.planner,
        now.mono,
    );
    patches.extend(
        plan.retire
            .into_iter()
            .map(|(target, why)| PatchWrite::Delete(target, why)),
    );
    let command = sends.command.or(boxes.command).or(plan.command);
    Writes {
        patches,
        authored: sends.writes,
        journal: command.map_or(JournalWrite::Keep, JournalWrite::Claim),
        deadline: [sends.deadline, boxes.deadline, plan.deadline]
            .into_iter()
            .flatten()
            .min(),
        ..Writes::default()
    }
}
