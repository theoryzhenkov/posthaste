//! The closed vocabulary of Posthaste: id newtypes, keywords, mailbox roles,
//! and timestamps.
//!
//! This crate is pure: no clock, no randomness, no I/O, no async runtime. It is
//! a dependency of the core's pure crates, whose purity is enforced
//! transitively (`tools/check-pure.sh`). Anything that needs the wall clock
//! (`Timestamp::now`) or an RNG (generated ids) lives in
//! `posthaste-domain-model`.
//!
//! @spec docs/kernel/L1-kernel#3-the-units

#![warn(clippy::cognitive_complexity)]

mod clock;
mod ids;
mod message_id;
mod timestamp;
mod vocab;

pub use clock::*;
pub use ids::*;
pub use message_id::*;
pub use timestamp::*;
pub use vocab::*;
