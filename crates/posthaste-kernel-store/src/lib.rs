//! The SQLite store for the mail kernel: schema, single-writer table modules,
//! per-transaction loaders, and stateless SQL views computing `apply(base, patch)`.
//!
//! Each table is written by exactly one module under `writers/`, enforced in CI
//! by `tools/check-table-writers.sh` and `tools/table-writers.map`.
//!
//! @spec docs/kernel/L1-kernel#2-the-planes
//! @spec docs/backend/L1-backend#4-the-store

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod error;
mod load;
mod schema;
mod store;
mod view;
mod writers;

pub use error::{OpenOutcome, StoreError, UserError};
pub use schema::{SCHEMA_SQL, SCHEMA_VERSION};
pub use store::{ClaimOutcome, KernelStore};
pub use view::{MailboxPending, StoredNotice, ViewMailbox};
