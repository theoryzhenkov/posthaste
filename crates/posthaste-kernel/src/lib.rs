//! The kernel: the five transactions of the driver, each a pure function from
//! the rows it needs to the rows to write.
//!
//! - [`user()`]: a user event, routed to the planner, the mailbox unit, or send.
//! - [`ingest()`]: the applier; merges a pulled chunk into base.
//! - [`claim()`]: polls the units in order and journals the first command.
//! - [`settle()`]: hands an outcome (or `Unsent`) to the claiming unit.
//! - [`restart()`]: settles a found journal row as unknown, then re-arms deadlines.
//!
//! This crate is pure: no I/O, clock, randomness, or async runtime, and it never
//! reads the store. Each transaction takes an input struct whose docs state
//! exactly which rows the store must load, and returns a [`Writes`] for the
//! store to apply in order. The model checker and the SQLite store load by the
//! same contract.
//!
//! @spec docs/kernel/L2-driver#2-the-loop

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod claim;
mod config;
mod ingest;
mod restart;
mod settle;
mod user;
mod writes;

pub use claim::*;
pub use config::*;
pub use ingest::*;
pub use restart::*;
pub use settle::*;
pub use user::*;
pub use writes::*;
