//! The planner and the mailbox unit: the patch plane, user changes, batched
//! commands chosen at claim time, settling with write-through, and online-only
//! mailbox management.
//!
//! This crate is pure: no I/O, clock, randomness, or async runtime, and it never
//! reads the store. Every function takes an explicit [`Input`] holding exactly
//! the rows it needs and returns plain data: rows to upsert or delete,
//! write-through facts, notices, and at most one [`posthaste_port::Command`].
//!
//! @spec docs/kernel/L2-planner

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod config;
pub mod mailbox;
mod patch;
mod plan;
mod settle;

pub use config::*;
pub use patch::*;
pub use plan::*;
pub use settle::*;
