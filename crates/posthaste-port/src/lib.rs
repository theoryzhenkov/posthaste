//! The provider port: what every adapter speaks. Pulls return versioned facts,
//! `execute` runs one [`Command`] and answers with one [`Outcome`], and
//! [`Promises`] declare the account's ordering tier.
//!
//! This crate is types only: no I/O, clock, randomness, or async runtime. The
//! one trait, [`Port`], is the seam adapters implement; its `async fn`s need no
//! runtime here.
//!
//! @spec docs/kernel/L2-port

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod command;
mod pull;

pub use command::*;
pub use pull::*;
