//! The instruction set of the mail core: [`MessageState`], [`Delta`] and
//! [`Patch`], the operations [`apply`], [`compose`], [`residual`], and
//! [`diff`], and the versioned facts that [`join`] merges into base.
//!
//! This crate is pure: no I/O, no clock, no randomness, no async runtime. It is
//! `#![no_std]` and every operation is a total function. The laws are proven by
//! exhaustive enumeration in `tests/`.
//!
//! @spec docs/kernel/L2-algebra

#![no_std]
#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

extern crate alloc;

mod fact;
mod state;

pub use fact::*;
pub use state::*;
