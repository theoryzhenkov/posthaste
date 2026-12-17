//! Single-writer modules: one module per table (or table + child set tables),
//! enforced in CI by `tools/check-table-writers.sh` and `tools/table-writers.map`.
//!
//! @spec docs/kernel/L1-kernel#7-guardrails

pub(crate) mod authored;
pub(crate) mod base_checkpoints;
pub(crate) mod base_mailboxes;
pub(crate) mod base_messages;
pub(crate) mod base_metas;
pub(crate) mod counters;
pub(crate) mod journal;
pub(crate) mod mailbox_requests;
pub(crate) mod notices;
pub(crate) mod patches;
