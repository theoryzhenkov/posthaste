//! The send machine: L2-authored-mail §3, one arm of one `match` per table row.
//!
//! @spec docs/kernel/L2-authored-mail#3-the-send-machine

use posthaste_vocab::MessageIdHeader;

use crate::authored::{
    Authored, FailReason, Hold, HoldRequest, Issuing, Send, SendFiling, Uncertainty,
};
use crate::cx::Cx;
use crate::event::{Notice, ProviderCommand, SendOutcome};
use crate::instant::Instant;

/// What can move the send machine.
pub(crate) enum SendEvent<'a> {
    Edit,
    Send(Option<HoldRequest>),
    CancelSend,
    RetrySend,
    Discard,
    Tick,
    Restarted,
    /// The answer to the call `Dispatching` holds.
    Outcome(&'a SendOutcome),
    /// An answer of a wrong kind for that call.
    Misfit,
    /// A Sent copy of the entity was observed.
    SentCopyObserved,
}

/// Why an event moved nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Declined {
    /// The table has no row for the event in this state.
    NoRow,
    /// The row exists but the scope is unsettled: possible from this instant.
    NotBefore(Instant),
}

impl Hold {
    fn passed(self, cx: &Cx<'_>) -> bool {
        match self {
            Self::Monotonic(at) => cx.at.mono >= at,
            Self::Wall(at) => cx.at.wall >= at,
        }
    }
}

impl Authored {
    /// Applies the §3 row for `(send, event)`; the third element is rule 1 of
    /// the causal rule, so each "commands may be issued" row is an arm.
    pub(crate) fn send_event(
        &mut self,
        event: SendEvent<'_>,
        cx: &mut Cx<'_>,
    ) -> Result<(), Declined> {
        let cap = cx.config.send_attempt_cap;
        let issuing = self.copies.observations.issuing(cx.at.mono);
        let next = match (self.send.clone(), event, issuing) {
            (Send::Composing, SendEvent::Send(Some(HoldRequest::UndoWindow)), _) => Send::Held {
                due: Hold::Monotonic(cx.at.mono.saturating_add_millis(cx.config.undo_window_ms)),
            },
            (Send::Composing, SendEvent::Send(Some(HoldRequest::Until(at))), _) => Send::Held {
                due: Hold::Wall(at),
            },
            (Send::Composing, SendEvent::Send(None), Issuing::Open) => self.dispatch(1, cx),
            (Send::Composing, SendEvent::Send(None), Issuing::NotBefore(settle_at)) => Send::Held {
                due: Hold::Monotonic(settle_at),
            },
            (Send::Composing | Send::Failed { .. }, SendEvent::Edit, _) => Send::Composing,
            (Send::Held { .. }, SendEvent::CancelSend, _) => Send::Composing,
            (Send::Held { due }, SendEvent::Tick, Issuing::Open) if due.passed(cx) => {
                self.dispatch(1, cx)
            }
            (
                Send::Held {
                    due: Hold::Monotonic(_),
                },
                SendEvent::Restarted,
                _,
            ) => Send::Held {
                due: Hold::Monotonic(cx.at.mono.saturating_add_millis(cx.config.undo_window_ms)),
            },
            (
                Send::Dispatching { .. },
                SendEvent::Outcome(SendOutcome::Accepted { filing, readback }),
                _,
            ) => {
                let seen = cx.mint();
                self.observe_readback(cx.id, readback, seen);
                Send::Delivered { filing: *filing }
            }
            (
                Send::Dispatching { attempt, .. },
                SendEvent::Outcome(SendOutcome::NotDispatched { readback, .. }),
                _,
            ) if attempt < cap => {
                let seen = cx.mint();
                self.observe_readback(cx.id, readback, seen);
                Send::Retrying {
                    attempt,
                    at: cx.backoff_deadline(attempt),
                }
            }
            (
                Send::Dispatching { .. },
                SendEvent::Outcome(SendOutcome::NotDispatched { readback, .. }),
                _,
            ) => {
                let seen = cx.mint();
                self.observe_readback(cx.id, readback, seen);
                self.fail(FailReason::AttemptsExhausted, cx)
            }
            (
                Send::Dispatching { .. },
                SendEvent::Outcome(SendOutcome::Rejected { reason, readback }),
                _,
            ) => {
                let seen = cx.mint();
                self.observe_readback(cx.id, readback, seen);
                self.fail(FailReason::Rejected(reason.clone()), cx)
            }
            (Send::Dispatching { .. }, SendEvent::Outcome(SendOutcome::Unknown { cause }), _) => {
                self.unknown_outcome(cx);
                self.uncertain(cause.clone(), cx)
            }
            (Send::Dispatching { .. }, SendEvent::Misfit, _) => {
                self.unknown_outcome(cx);
                self.uncertain(Uncertainty::Misfit, cx)
            }
            // The scope's settling is set by the restart as a whole.
            (Send::Dispatching { .. }, SendEvent::Restarted, _) => {
                self.uncertain(Uncertainty::Restarted, cx)
            }
            (Send::Retrying { attempt, at }, SendEvent::Tick, Issuing::Open)
                if cx.at.mono >= at =>
            {
                self.dispatch(attempt.saturating_add(1), cx)
            }
            (Send::Retrying { attempt, .. }, SendEvent::Restarted, _) => Send::Retrying {
                attempt,
                at: cx.backoff_deadline(attempt),
            },
            (Send::Uncertain { .. } | Send::Failed { .. }, SendEvent::RetrySend, Issuing::Open) => {
                self.dispatch(1, cx)
            }
            (
                Send::Uncertain { .. } | Send::Failed { .. },
                SendEvent::RetrySend,
                Issuing::NotBefore(at),
            ) => return Err(Declined::NotBefore(at)),
            // Not `Dispatching`: its call is still in flight, and a command the
            // kernel stops waiting for could still land (a retry after an
            // earlier attempt's copy was seen). The answer resolves it, and
            // this row fires in whatever state the answer leaves.
            (
                Send::Retrying { .. }
                | Send::Uncertain { .. }
                | Send::Failed { .. }
                | Send::Discarded,
                SendEvent::SentCopyObserved,
                _,
            ) => Send::Delivered {
                filing: SendFiling::Provider,
            },
            (
                Send::Composing | Send::Uncertain { .. } | Send::Failed { .. },
                SendEvent::Discard,
                _,
            ) => Send::Discarded,
            _ => return Err(Declined::NoRow),
        };
        self.send = next;
        Ok(())
    }

    /// `Dispatching { attempt }` with its `Execute(Send)`.
    fn dispatch(&self, attempt: u32, cx: &mut Cx<'_>) -> Send {
        let call = cx.execute(ProviderCommand::Send {
            id: cx.id.clone(),
            message_id: MessageIdHeader::from_local(cx.id),
            content: self.content.clone(),
        });
        Send::Dispatching { attempt, call }
    }

    fn fail(&self, reason: FailReason, cx: &mut Cx<'_>) -> Send {
        cx.notify(Notice::SendFailed { id: cx.id.clone() });
        Send::Failed { reason }
    }

    fn uncertain(&self, cause: Uncertainty, cx: &mut Cx<'_>) -> Send {
        cx.notify(Notice::SendUncertain { id: cx.id.clone() });
        Send::Uncertain { cause }
    }
}
