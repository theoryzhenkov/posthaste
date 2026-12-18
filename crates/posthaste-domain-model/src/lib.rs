//! Pure application-shell domain types for Posthaste: config/settings,
//! read-model summaries and queries, automation rules, rev-log entries,
//! smart mailboxes, provider OAuth profiles, and service/gateway errors.
//!
//! Core mail-kernel primitives live in `posthaste-vocab`, `posthaste-algebra`,
//! `posthaste-port`, `posthaste-planner`, `posthaste-send`, and
//! `posthaste-kernel`. This crate holds the serde-only shell types shared by
//! `posthaste-config`, `posthaste-query-grammar`, `posthaste-client-models`,
//! and `posthaste-client-backend`.

mod cache;
mod clock;
mod config;
mod generated_id;
mod model;
mod provider;
mod validation;

pub use cache::*;
pub use clock::*;
pub use config::*;
pub use generated_id::*;
pub use model::*;
pub use posthaste_vocab::*;
pub use provider::*;
pub use validation::*;
