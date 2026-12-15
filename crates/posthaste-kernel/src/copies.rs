//! Provider copies: what the entity wants (`desired`), what to do about it
//! (`reconcile`, which needs a `Current` witness), the copy op that runs one
//! command at a time, and retirement.
//!
//! @spec docs/kernel/L2-authored-mail#4-copies
//! @spec docs/kernel/L2-authored-mail#6-retirement

use posthaste_vocab::{LocalId, MessageIdHeader};

use crate::authored::{
    Authored, CopyCommand, CopyOp, CopyState, Current, Observations, Rev, Send, SendFiling,
    StuckReason,
};
use crate::cx::Cx;
use crate::event::{CopyOutcome, Notice, ProviderCommand, Readback, Retirement};
use crate::observe::classify_row;

/// The copies an entity wants, a function of `send` and `content.rev`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Desired {
    /// Held, Dispatching, Retrying: leave the copies as they are.
    AsIs,
    /// Composing, Uncertain, Failed: exactly one draft copy, at this rev.
    OneDraft(Rev),
    /// Delivered (provider files) and Discarded: no draft copies. A Sent copy is
    /// awaited, never created.
    NoDrafts,
    /// Delivered (client files): no draft copies, and a Sent copy.
    NoDraftsFileSent,
}

/// The §4 desired-copies table.
pub fn desired(send: &Send, rev: Rev) -> Desired {
    match send {
        Send::Composing | Send::Uncertain { .. } | Send::Failed { .. } => Desired::OneDraft(rev),
        Send::Held { .. } | Send::Dispatching { .. } | Send::Retrying { .. } => Desired::AsIs,
        Send::Delivered {
            filing: SendFiling::Client,
        } => Desired::NoDraftsFileSent,
        Send::Delivered {
            filing: SendFiling::Provider,
        }
        | Send::Discarded => Desired::NoDrafts,
    }
}

/// The §4 reconcile order: save, then destroy the lowest unwanted draft id,
/// then file the Sent copy; otherwise the copies have converged. Saving first
/// means a saved draft always has a copy on the provider. A Sent copy is never
/// destroyed.
///
/// Every choice is a decision on absence or on a mutable property, so the
/// observed copies arrive as a `Current` witness.
pub fn reconcile(desired: Desired, observed: Current<'_>) -> Option<CopyCommand> {
    match desired {
        Desired::AsIs => None,
        Desired::OneDraft(rev) => {
            // The lowest id at the wanted rev stays; every other draft copy
            // (another rev, rev-less, or a second one at this rev) is unwanted.
            let kept = observed
                .drafts()
                .find(|(_, held)| *held == Some(rev))
                .map(|(id, _)| id);
            match kept {
                None => Some(CopyCommand::SaveDraft { rev }),
                Some(kept) => observed
                    .drafts()
                    .map(|(id, _)| id)
                    .find(|id| *id != kept)
                    .cloned()
                    .map(CopyCommand::DestroyCopy),
            }
        }
        Desired::NoDrafts => lowest_draft(observed),
        Desired::NoDraftsFileSent => lowest_draft(observed)
            .or_else(|| observed.sent().is_none().then_some(CopyCommand::FileSent)),
    }
}

fn lowest_draft(observed: Current<'_>) -> Option<CopyCommand> {
    observed
        .drafts()
        .next()
        .map(|(id, _)| CopyCommand::DestroyCopy(id.clone()))
}

/// What can move the copy op.
pub(crate) enum OpEvent<'a> {
    Outcome(&'a CopyOutcome),
    /// An answer of a wrong kind for the copy call.
    Misfit,
    Tick,
    Restarted,
    /// `User(RetryCopy)` or `User(Edit)`.
    Unstick,
}

impl CopyCommand {
    /// Whether `readback` is what this command reads back.
    fn answered_by(&self, local: &LocalId, readback: &Readback) -> bool {
        let reads_back = |wanted: &dyn Fn(CopyState) -> bool| {
            readback
                .present
                .iter()
                .any(|row| classify_row(local, row).is_some_and(wanted))
        };
        match self {
            Self::SaveDraft { rev } => reads_back(&|state| state == CopyState::Draft(Some(*rev))),
            Self::DestroyCopy(copy) => readback.removed.contains(copy),
            Self::FileSent => reads_back(&|state| state == CopyState::Sent),
        }
    }
}

impl Authored {
    /// What reconciling the copies would do now. `None` while the observations
    /// are not `Current`: nothing may be decided from them.
    pub(crate) fn reconcile_now(&self) -> Option<CopyCommand> {
        let observed = self.copies.current()?;
        reconcile(desired(&self.send, self.content.rev), observed)
    }

    /// The §4 copy-op table, one arm per row. `false`: no row; nothing changed.
    pub(crate) fn op_event(&mut self, event: OpEvent<'_>, cx: &mut Cx<'_>) -> bool {
        let cap = cx.config.copy_attempt_cap;
        let next = match (self.copies.op.clone(), event) {
            (
                CopyOp::InFlight { command, .. },
                OpEvent::Outcome(CopyOutcome::Done { readback }),
            ) if command.answered_by(cx.id, readback) => {
                let seen = cx.mint();
                self.observe_readback(cx.id, readback, seen);
                CopyOp::Idle
            }
            (
                CopyOp::InFlight { attempt, .. },
                OpEvent::Outcome(CopyOutcome::NotApplied { .. }),
            ) if attempt < cap => CopyOp::Backoff {
                attempt,
                at: cx.backoff_deadline(attempt),
            },
            (CopyOp::InFlight { .. }, OpEvent::Outcome(CopyOutcome::NotApplied { .. })) => {
                self.stick(StuckReason::AttemptsExhausted, cx)
            }
            (CopyOp::InFlight { .. }, OpEvent::Outcome(CopyOutcome::Rejected { reason })) => {
                self.stick(StuckReason::Rejected(reason.clone()), cx)
            }
            // An answer that does not fit its call is unknown, like a lost one.
            (
                CopyOp::InFlight { .. },
                OpEvent::Outcome(CopyOutcome::Done { .. } | CopyOutcome::Unknown { .. })
                | OpEvent::Misfit,
            ) => {
                self.unknown_outcome(cx);
                CopyOp::Idle
            }
            (CopyOp::InFlight { .. }, OpEvent::Restarted) => CopyOp::Idle,
            (CopyOp::Backoff { attempt, at }, OpEvent::Tick) if cx.at.mono >= at => {
                match self.reconcile_now() {
                    Some(command) => self.issue(command, attempt.saturating_add(1), cx),
                    None => CopyOp::Idle,
                }
            }
            (CopyOp::Backoff { attempt, .. }, OpEvent::Restarted) => CopyOp::Backoff {
                attempt,
                at: cx.backoff_deadline(attempt),
            },
            (CopyOp::Stuck { .. }, OpEvent::Unstick | OpEvent::Restarted) => CopyOp::Idle,
            _ => return false,
        };
        self.copies.op = next;
        true
    }

    /// An outcome of unknown result: the scope is unsettled until `now + T`.
    pub(crate) fn unknown_outcome(&mut self, cx: &mut Cx<'_>) {
        let since = cx.mint();
        self.copies
            .observations
            .unknown(since, cx.settle_deadline());
    }

    /// A restart: anything in flight is unknown, and a bound taken before the
    /// crash is taken again from this stamp.
    pub(crate) fn rearm_settling(&mut self, in_flight: bool, cx: &mut Cx<'_>) {
        if in_flight || matches!(self.copies.observations, Observations::Unsettled { .. }) {
            let since = cx.mint();
            self.copies.observations.rearm(since, cx.settle_deadline());
        }
    }

    /// The first row of the copy-op table: an `Idle` op issues what reconciling
    /// returns.
    pub(crate) fn issue_if_idle(&mut self, cx: &mut Cx<'_>) {
        if let CopyOp::Idle = self.copies.op {
            if let Some(command) = self.reconcile_now() {
                self.copies.op = self.issue(command, 1, cx);
            }
        }
    }

    fn issue(&self, command: CopyCommand, attempt: u32, cx: &mut Cx<'_>) -> CopyOp {
        let id = cx.id.clone();
        let wire = match &command {
            CopyCommand::SaveDraft { rev } => {
                debug_assert_eq!(*rev, self.content.rev);
                ProviderCommand::SaveDraft {
                    id,
                    content: self.content.clone(),
                }
            }
            CopyCommand::DestroyCopy(copy) => ProviderCommand::DestroyCopy {
                id,
                copy: copy.clone(),
            },
            CopyCommand::FileSent => ProviderCommand::FileSent {
                message_id: MessageIdHeader::from_local(&id),
                id,
                content: self.content.clone(),
            },
        };
        let call = cx.execute(wire);
        CopyOp::InFlight {
            command,
            attempt,
            call,
        }
    }

    fn stick(&self, reason: StuckReason, cx: &mut Cx<'_>) -> CopyOp {
        cx.notify(Notice::CopyStuck {
            id: cx.id.clone(),
            reason: reason.clone(),
        });
        CopyOp::Stuck { reason }
    }

    /// §6: `Delivered` or `Discarded`, an idle op, converged copies. "Nothing
    /// is left" is a decision on absence, so it takes the `Current` witness.
    pub(crate) fn retirement(&self, observed: Current<'_>) -> Option<Retirement> {
        if !matches!(self.copies.op, CopyOp::Idle) {
            return None;
        }
        if reconcile(desired(&self.send, self.content.rev), observed).is_some() {
            return None;
        }
        match &self.send {
            Send::Delivered { .. } => observed
                .sent()
                .map(|sent| Retirement::Adopted { sent: sent.clone() }),
            Send::Discarded => Some(Retirement::Destroyed),
            _ => None,
        }
    }
}
