//! The Stateright model of the mail pipeline (docs/kernel/L1-kernel §9
//! `model-checked`): the real kernel transactions of `posthaste-kernel` against
//! an in-memory store and a provider model, explored under every interleaving of
//! the user, the driver, faults, a foreign writer and time.
//!
//! Layout:
//!
//! - [`ids`]: the small world (messages, mailboxes, keywords, one authored message).
//! - [`provider`]: the provider model, obeying the promises of docs/kernel/L2-port §2.
//! - [`store`]: the in-memory store, its writer, and the per-transaction loaders.
//! - [`model`]: state, actions, and the Stateright `Model`.
//! - [`props`]: the safety properties, named after the spec assertions.
//! - [`liveness`]: the bounded drain.
//! - [`report`] and [`scenarios`]: running scenarios and describing what they found.
//!
//! Every scenario runs in both ordering tiers. Dev tooling only: nothing
//! depends on this crate.
//!
//! @spec docs/kernel/L1-kernel#9-assertions

pub mod ids;
pub mod liveness;
pub mod model;
pub mod props;
pub mod provider;
pub mod report;
pub mod scenarios;
pub mod store;
