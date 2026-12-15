//! The closed vocabulary of Posthaste: id newtypes, keywords, mailbox roles,
//! and timestamps.
//!
//! This crate is pure: no clock, no randomness, no I/O, no async runtime. It is
//! a dependency of `posthaste-kernel`, whose purity is enforced transitively
//! (`just backend check-kernel-pure`). Anything that needs the wall clock
//! (`Timestamp::now`) or an RNG (generated ids) lives in
//! `posthaste-domain-model`.
//!
//! @spec docs/kernel/L1-kernel#3-the-units

mod ids;
mod timestamp;
mod vocab;

pub use ids::*;
pub use timestamp::*;
pub use vocab::*;
