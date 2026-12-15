mod sql;

use super::*;

/// The store's schema version, stamped into SQLite's `PRAGMA user_version`.
///
/// There is no migration chain: the local database is a rebuildable projection
/// (mail re-syncs from the provider), so a database at any other version is
/// reset rather than upgraded. Bump this on ANY change to the schema SQL.
/// Versions 0-9 belonged to the retired migration chain; keep this above them.
pub(crate) const SCHEMA_VERSION: i64 = 10;

/// What [`inspect_schema`] found in an opened database file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SchemaState {
    /// No schema objects at all (a new or zero-byte file).
    Empty,
    /// Stamped with [`SCHEMA_VERSION`].
    Current,
    /// Holds data stamped with an older version (0 = never stamped); must be
    /// reset.
    Stale(i64),
}

/// Classifies an opened database. A NEWER version is refused with
/// [`StoreError::Conflict`] -- deliberately NOT `Corruption`, so the repair
/// path never quarantines a database written by a newer build.
pub(crate) fn inspect_schema(connection: &Connection) -> Result<SchemaState, StoreError> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql_to_store_error)?;
    if version > SCHEMA_VERSION {
        return Err(StoreError::Conflict(format!(
            "database schema version {version} is newer than this build supports \
             ({SCHEMA_VERSION}); refusing to open (downgrade guard)"
        )));
    }
    let empty: bool = connection
        .query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master)",
            [],
            |row| row.get(0),
        )
        .map_err(sql_to_store_error)?;
    Ok(if empty {
        SchemaState::Empty
    } else if version == SCHEMA_VERSION {
        SchemaState::Current
    } else {
        SchemaState::Stale(version)
    })
}

/// Creates the current schema in an empty database and stamps
/// [`SCHEMA_VERSION`]. Tables use `(account_id, ...)` composite keys to
/// enforce the account-scoping invariant.
///
/// @spec docs/L1-sync#sqlite-schema
/// @spec docs/L0-accounts#the-invariant
pub(crate) fn create_schema(connection: &mut Connection) -> Result<(), StoreError> {
    let tx = connection.transaction().map_err(sql_to_store_error)?;
    tx.execute_batch(sql::SCHEMA_SQL)
        .map_err(sql_to_store_error)?;
    tx.execute_batch(sql::EFFECTIVE_VIEWS_SQL)
        .map_err(sql_to_store_error)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(sql_to_store_error)?;
    tx.commit().map_err(sql_to_store_error)
}
