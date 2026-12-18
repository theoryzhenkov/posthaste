//! The kernel SQLite schema, views, and version-checked open path.
//!
//! There are no migrations (docs/backend/L1-backend §4): a database from an
//! older schema is deleted and recreated on open (base re-syncs), and an older
//! binary refuses a newer database cleanly.
//!
//! @spec docs/kernel/L1-kernel#2-the-planes
//! @spec docs/backend/L1-backend#4-the-store

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::{OpenOutcome, StoreError};

/// Current on-disk schema version stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: u32 = 1;

/// Full DDL for the four planes (base, patch, authored, journal) and the
/// stateless SQL views over them.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

pub(crate) fn open_in_memory() -> Result<Connection, StoreError> {
    let conn = Connection::open_in_memory()?;
    configure(&conn, false)?;
    install_schema(&conn)?;
    Ok(conn)
}

pub(crate) fn open_file(path: &Path) -> Result<(Connection, OpenOutcome), StoreError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let conn = Connection::open(path)?;
        let version = user_version(&conn)?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema {
                found: version,
                supported: SCHEMA_VERSION,
            });
        }
        if version == SCHEMA_VERSION {
            configure(&conn, true)?;
            install_schema(&conn)?;
            return Ok((conn, OpenOutcome::Existing));
        }
        let empty = table_count(&conn)? == 0;
        if version == 0 && empty {
            configure(&conn, true)?;
            install_schema(&conn)?;
            return Ok((conn, OpenOutcome::Created));
        }
        drop(conn);
        remove_sqlite_files(path)?;
        let fresh = Connection::open(path)?;
        configure(&fresh, true)?;
        install_schema(&fresh)?;
        return Ok((
            fresh,
            OpenOutcome::Recreated {
                previous_version: version,
            },
        ));
    }

    let conn = Connection::open(path)?;
    configure(&conn, true)?;
    install_schema(&conn)?;
    Ok((conn, OpenOutcome::Created))
}

/// Opens a dedicated read-only SQLite connection to an existing WAL-mode file
/// database so read queries do not contend with the single writer transaction.
pub(crate) fn open_read_only(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

fn configure(conn: &Connection, file_backed: bool) -> Result<(), StoreError> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    if file_backed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    }
    Ok(())
}

fn install_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(SCHEMA_SQL)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

fn user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::Corrupt(format!("invalid PRAGMA user_version {raw}")))
}

fn table_count(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type IN ('table', 'view')",
        [],
        |row| row.get(0),
    )?)
}

fn remove_sqlite_files(path: &Path) -> Result<(), StoreError> {
    for candidate in [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ] {
        if candidate.exists() {
            std::fs::remove_file(candidate)?;
        }
    }
    Ok(())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}
