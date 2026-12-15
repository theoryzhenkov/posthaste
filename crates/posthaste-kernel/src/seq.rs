//! The kernel's one logical clock.

use serde::{Deserialize, Serialize};

/// A position on the kernel's one logical clock. The counter that mints
/// `CallId`s also stamps every sync cycle when it starts and every readback
/// when its outcome is processed, so `Seq` order is the order in which the
/// kernel issued commands and took observations.
///
/// @spec docs/kernel/L1-kernel#observations-and-causality
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Seq(u64);

impl Seq {
    pub const fn as_raw(self) -> u64 {
        self.0
    }

    /// Rebuilds a `Seq` the shell persisted. Only the kernel mints new ones.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// The counter behind [`Seq`]: state of the kernel, never part of an event.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Clock {
    next: u64,
}

impl Clock {
    /// The next position. Saturates rather than wrapping, so an exhausted
    /// counter cannot reuse a position.
    pub(crate) fn mint(&mut self) -> Seq {
        let seq = Seq(self.next);
        self.next = self.next.saturating_add(1);
        seq
    }
}
