use std::collections::BTreeMap;

use posthaste_algebra::{Entry, MessageState};
use posthaste_planner::mailbox::{MailboxRequest, MailboxWrite};
use posthaste_planner::{PatchRow, PatchWrite};
use posthaste_port::{Checkpoint, Command, MailboxMeta, MailboxRequestId, MessageMeta, Notice};
use posthaste_send::{Authored, Write};
use posthaste_vocab::{Instant, MailboxId, MessageRef, ProviderId};

/// What a transaction does to the journal.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum JournalWrite {
    #[default]
    Keep,
    /// Record the claimed command.
    Claim(Command),
    /// Delete the row: the command is settled.
    Clear,
}

/// Everything a transaction writes, for the store to apply in one write
/// transaction. Within a list, apply in order (a rekey deletes a row then
/// upserts its replacement). A key in `messages` or `mailboxes` is the entry
/// base holds afterwards.
///
/// @spec docs/kernel/L2-driver#2-the-loop
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Writes {
    pub messages: BTreeMap<ProviderId, Entry<MessageState>>,
    pub mailboxes: BTreeMap<MailboxId, Entry<MailboxMeta>>,
    /// New immutable message data, stored once.
    pub metas: Vec<(ProviderId, MessageMeta)>,
    pub patches: Vec<PatchWrite>,
    pub requests: Vec<MailboxWrite>,
    pub authored: Vec<Write>,
    pub journal: JournalWrite,
    pub notices: Vec<Notice>,
    pub checkpoint: Option<Checkpoint>,
    /// The driver wants a pull before the next claim.
    pub pull_wanted: bool,
    /// The earliest unit deadline still in the future (claim only).
    pub deadline: Option<Instant>,
}

pub(crate) fn overlay_rows(rows: &mut BTreeMap<MessageRef, PatchRow>, writes: &[PatchWrite]) {
    for write in writes {
        match write {
            PatchWrite::Upsert(row) => {
                rows.insert(row.target.clone(), row.clone());
            }
            PatchWrite::Delete(target, _) => {
                rows.remove(target);
            }
        }
    }
}

pub(crate) fn overlay_requests(
    requests: &mut BTreeMap<MailboxRequestId, MailboxRequest>,
    writes: &[MailboxWrite],
) {
    for write in writes {
        match write {
            MailboxWrite::Upsert(request) => {
                requests.insert(request.request, request.clone());
            }
            MailboxWrite::Delete(id) => {
                requests.remove(id);
            }
        }
    }
}

pub(crate) fn overlay_authored(entities: &mut Vec<Authored>, writes: &[Write]) {
    for write in writes {
        match write {
            Write::Upsert(next) => {
                entities.retain(|a| a.local != next.local);
                entities.push(next.clone());
            }
            Write::Remove { local, .. } => entities.retain(|a| a.local != *local),
        }
    }
}

/// The present base states of `entries`.
pub(crate) fn present(
    entries: &BTreeMap<ProviderId, Entry<MessageState>>,
) -> BTreeMap<ProviderId, MessageState> {
    entries
        .iter()
        .filter_map(|(id, entry)| match entry {
            Entry::Present { value, .. } => Some((id.clone(), value.clone())),
            Entry::Gone { .. } => None,
        })
        .collect()
}
