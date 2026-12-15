//! Sync cycles ([L2-sync §5](docs/kernel/L2-sync.md)): stamped when they
//! start, with a `Seq` and a monotonic reading.

use serde::{Deserialize, Serialize};

use crate::event::Rejected;
use crate::instant::Instant;
use crate::seq::Seq;

/// A sync cycle between its start and completion marker.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Cycle {
    /// The cycle's start `Seq`: the `Seq` of every row it delivers.
    pub seq: Seq,
    /// The monotonic reading at its start.
    pub started: Instant,
}

/// The cycle that is running, if any.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Cycles {
    running: Option<Cycle>,
}

impl Cycles {
    /// A start abandons a running cycle: the shell cancelled it, and it never
    /// completes.
    pub(crate) fn start(&mut self, cycle: Cycle) {
        self.running = Some(cycle);
    }

    pub(crate) fn running(&self) -> Result<Cycle, Rejected> {
        self.running.ok_or(Rejected::NoCycleRunning)
    }

    pub(crate) fn complete(&mut self) -> Result<Cycle, Rejected> {
        self.running.take().ok_or(Rejected::NoCycleRunning)
    }

    /// A cycle running at a crash never completes; the shell starts a new one.
    pub(crate) fn restarted(&mut self) {
        self.running = None;
    }
}
