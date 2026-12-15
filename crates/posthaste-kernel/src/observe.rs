//! Observing copies: classify a base row against an entity by exact lookup and
//! record it under the per-object ordering rule.
//!
//! @spec docs/kernel/L2-authored-mail#4-copies
//! @spec docs/kernel/L1-kernel#observations-and-causality

use posthaste_vocab::{Keyword, LocalId, MailboxRole, MessageIdHeader, ProviderId};

use crate::authored::{Authored, Copies, CopyState, Observations, Observed};
use crate::cycles::Cycle;
use crate::event::{CompleteIdSet, Readback, RemoteMessage, Scope};
use crate::seq::Seq;

/// The §4 "Observing" classification, in order: a Sent copy, a draft copy, or
/// not a copy. `recorded` is what the entity already knows of this row's id: an
/// adopted foreign draft has none of our headers, but its id is recorded.
fn classify(
    local: &LocalId,
    row: &RemoteMessage,
    recorded: Option<CopyState>,
) -> Option<CopyState> {
    let carries_message_id = row
        .message_id
        .as_deref()
        .is_some_and(|raw| MessageIdHeader::from_local(local).matches(raw));
    let draft_keyword = row.keywords.contains(&Keyword::DRAFT);
    if row.roles.contains(&MailboxRole::Sent) && !draft_keyword && carries_message_id {
        return Some(CopyState::Sent);
    }
    let in_drafts = draft_keyword || row.roles.contains(&MailboxRole::Drafts);
    let ours = row.authored_local_id.as_ref() == Some(local)
        || carries_message_id
        || matches!(recorded, Some(CopyState::Draft(_)));
    (in_drafts && ours).then_some(CopyState::Draft(row.authored_rev))
}

/// Classification of a row with no record of its id.
pub(crate) fn classify_row(local: &LocalId, row: &RemoteMessage) -> Option<CopyState> {
    classify(local, row, None)
}

impl Copies {
    /// Records `state` for `id` unless the held record is newer: an older
    /// observation never replaces a newer one, whether it reports presence,
    /// properties, or absence. Equal `Seq`s are one cycle's deltas, delivered
    /// in order, so the later one wins.
    fn record(&mut self, id: &ProviderId, state: CopyState, seen: Seq) {
        match self.objects.get(id) {
            Some(held) if held.seen > seen => {}
            _ => {
                self.objects
                    .insert(id.clone(), Observed { value: state, seen });
            }
        }
    }

    fn recorded(&self, id: &ProviderId) -> Option<CopyState> {
        self.objects.get(id).map(|held| held.value)
    }

    /// Drops the `Gone` records a cycle that started at `started` has
    /// outlived: no fetch older than the cycle can still arrive.
    pub(crate) fn forget_gone_before(&mut self, started: Seq) {
        self.objects
            .retain(|_, held| !(held.value == CopyState::Gone && held.seen < started));
    }
}

impl Authored {
    /// A cycle completed: a cycle that started at or after `settle_at` settles
    /// the scope, and no fetch older than it can still arrive to resurrect a
    /// copy recorded gone before it.
    pub(crate) fn cycle_completed(&mut self, done: Cycle) {
        if let Observations::Unsettled { settle_at, .. } = self.copies.observations {
            if done.started >= settle_at {
                self.copies.observations = Observations::Current;
            }
        }
        self.copies.forget_gone_before(done.seq);
    }

    /// One row, from a fetch or a readback, observed at `seen`.
    pub(crate) fn observe_row(&mut self, local: &LocalId, row: &RemoteMessage, seen: Seq) {
        let recorded = self.copies.recorded(&row.id);
        match (classify(local, row, recorded), recorded) {
            (Some(state), _) => self.copies.record(&row.id, state, seen),
            // A recorded copy that now classifies as neither is gone.
            (None, Some(CopyState::Draft(_) | CopyState::Sent)) => {
                self.copies.record(&row.id, CopyState::Gone, seen);
            }
            (None, Some(CopyState::Gone) | None) => {}
        }
    }

    /// An authoritative removal in a fetch. Ids of no copy of ours are not
    /// recorded: a removal says nothing about them.
    pub(crate) fn observe_removed(&mut self, removed: &ProviderId, seen: Seq) {
        if self.copies.recorded(removed).is_some() {
            self.copies.record(removed, CopyState::Gone, seen);
        }
    }

    /// Absence from a complete id set, for the recorded copies in its scope.
    pub(crate) fn observe_absent(&mut self, scope: Scope, keep: &CompleteIdSet, seen: Seq) {
        let covers = |role| match scope {
            Scope::Account => true,
            Scope::Mailbox(mailbox) => mailbox == role,
        };
        let absent: alloc::vec::Vec<ProviderId> = self
            .copies
            .objects
            .iter()
            .filter(|(id, held)| {
                let role = match held.value {
                    CopyState::Draft(_) => MailboxRole::Drafts,
                    CopyState::Sent => MailboxRole::Sent,
                    CopyState::Gone => return false,
                };
                covers(role) && !keep.0.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in absent {
            self.copies.record(&id, CopyState::Gone, seen);
        }
    }

    /// What a command did to its scope. Unlike a fetch's removals, a readback's
    /// are our own: they are recorded even for an id never observed, so an older
    /// fetch showing the object cannot bring it back.
    pub(crate) fn observe_readback(&mut self, local: &LocalId, readback: &Readback, seen: Seq) {
        for row in &readback.present {
            self.observe_row(local, row, seen);
        }
        for id in &readback.removed {
            self.copies.record(id, CopyState::Gone, seen);
        }
    }
}
