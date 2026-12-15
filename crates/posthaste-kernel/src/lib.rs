//! The Posthaste mail kernel: pure state machines that decide every mail
//! lifecycle. `Kernel::step` takes one stamped event and returns the next state
//! and the effects the shell must carry out; the kernel never performs them.
//!
//! `#![no_std]` (plus `alloc`): kernel source cannot name `std` clocks, files,
//! or randomly seeded hash maps. No async runtime, I/O, SQL, clock, or RNG,
//! transitively (`clippy.toml`, `tools/check-kernel-pure.sh`). Time enters only
//! as the [`Clocks`] stamp of an event; deadlines pass only on `Tick`.
//!
//! Slice 3a covers authored mail. Intents (3b) extend [`Command`],
//! [`ProviderCommand`] and [`Retirement`]; sync and `view()` (3c) fill in
//! [`RemoteDelta`] and [`BaseDiff`].
//!
//! @spec docs/kernel/L1-kernel
//! @spec docs/kernel/L2-authored-mail

#![no_std]

extern crate alloc;
#[cfg(test)]
#[macro_use]
extern crate std;

mod authored;
mod config;
mod copies;
mod cx;
mod cycles;
mod event;
mod instant;
mod kernel;
mod observe;
mod send;
mod seq;

#[cfg(test)]
mod tests;

pub use authored::{
    Authored, Body, Content, Copies, CopyCommand, CopyOp, CopyState, Current, FailReason, Hold,
    HoldRequest, Observations, Observed, Rev, Send, SendFiling, StuckReason, Uncertainty,
};
pub use config::Config;
pub use copies::{desired, reconcile, Desired};
pub use event::{
    BaseDiff, CallId, Checkpoint, Clocks, Command, CommandKind, CompleteIdSet, CopyOutcome,
    DeltaOutcome, Effect, Event, Notice, ProviderCommand, ProviderOutcome, Readback, RejectReason,
    Rejected, RemoteDelta, RemoteMessage, Retired, Retirement, Scope, SendOutcome, Step, Transient,
};
pub use instant::Instant;
pub use kernel::{Deadlines, Kernel};
pub use posthaste_vocab::{LocalId, ProviderId};
pub use seq::Seq;

use serde::{Deserialize, Serialize};

/// Reference to a message the kernel reasons about: remote mail by provider
/// id, authored mail by its stable local identity.
///
/// @spec docs/kernel/L1-kernel#5-identity
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum MessageRef {
    Remote(ProviderId),
    Authored(LocalId),
}
