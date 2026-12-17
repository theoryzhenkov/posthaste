use posthaste_kernel::UserRejection;
use thiserror::Error;

/// Failure while opening, reading, or committing to the kernel SQLite store.
///
/// @spec docs/backend/L1-backend#4-the-store
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database schema version {found} is newer than supported version {supported}")]
    NewerSchema { found: u32, supported: u32 },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
}

/// Failure of a user transaction: either a domain rejection (which wrote
/// nothing) or a store error.
#[derive(Debug, Error)]
pub enum UserError {
    #[error("user event rejected: {0:?}")]
    Rejected(UserRejection),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What [`crate::KernelStore::open`] did with the database file on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenOutcome {
    /// Opened an existing database at the current schema version.
    Existing,
    /// Created a new database file from scratch.
    Created,
    /// Deleted an older-schema database file and recreated it fresh (base will
    /// re-sync; no migrations per docs/backend/L1-backend §4).
    Recreated { previous_version: u32 },
}

pub(crate) fn u64_to_i64(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value)
        .map_err(|_| StoreError::Corrupt(format!("integer {value} exceeds SQLite i64 range")))
}

pub(crate) fn i64_to_u64(value: i64, field: &str) -> Result<u64, StoreError> {
    u64::try_from(value)
        .map_err(|_| StoreError::Corrupt(format!("negative integer {value} for {field}")))
}

pub(crate) fn instant_to_i64(at: posthaste_vocab::Instant) -> i64 {
    i64::try_from(at.as_nanos()).unwrap_or(i64::MAX)
}
