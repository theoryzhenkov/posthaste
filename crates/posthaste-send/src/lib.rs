//! The send unit: mail the user writes, held under one `LocalId` from the first
//! keystroke until base shows its Sent copy, and the one explicit state machine
//! of the core.
//!
//! This crate is pure: no I/O, clock, randomness, or async runtime, and it never
//! reads the store. Time arrives as a [`posthaste_vocab::Clocks`] stamp;
//! delivery evidence arrives in the [`Entity`] the store loads.
//!
//! @spec docs/kernel/L2-authored-mail

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod machine;
mod state;

pub use machine::*;
pub use state::*;
