//! What a transition may touch besides the entity: the event's stamp, the
//! config, the logical clock, and the effect list.

use alloc::vec::Vec;

use posthaste_vocab::LocalId;

use crate::config::Config;
use crate::event::{CallId, Clocks, Effect, Notice, ProviderCommand};
use crate::instant::Instant;
use crate::seq::{Clock, Seq};

pub(crate) struct Cx<'a> {
    pub id: &'a LocalId,
    pub at: &'a Clocks,
    pub config: &'a Config,
    pub(crate) clock: &'a mut Clock,
    pub(crate) effects: &'a mut Vec<Effect>,
}

impl Cx<'_> {
    pub(crate) fn mint(&mut self) -> Seq {
        self.clock.mint()
    }

    /// Mints a `CallId` and emits `Execute` for it.
    pub(crate) fn execute(&mut self, command: ProviderCommand) -> CallId {
        let call = CallId::from_seq(self.mint());
        self.effects.push(Effect::Execute(call, command));
        call
    }

    pub(crate) fn notify(&mut self, notice: Notice) {
        self.effects.push(Effect::Notify(notice));
    }

    /// `now + backoff(attempt)` on the monotonic clock.
    pub(crate) fn backoff_deadline(&self, attempt: u32) -> Instant {
        self.at
            .mono
            .saturating_add_millis(self.config.backoff_ms(attempt))
    }

    /// `now + T`: before this a command with an unknown outcome may still land.
    pub(crate) fn settle_deadline(&self) -> Instant {
        self.at.mono.saturating_add_millis(self.config.settle_ms)
    }
}
