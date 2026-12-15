// The schema-version flow: no migrations, a database not at the current
// version is deleted and recreated empty. Also the behaviours of the fresh
// schema (FTS triggers, timestamp ordering) that the migrations used to guard.
use super::*;

fn raw(path: &std::path::Path) -> Connection {
    Connection::open(path).expect("raw sqlite open")
}

fn user_version(connection: &Connection) -> i64 {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version")
}

fn scalar<T: rusqlite::types::FromSql>(connection: &Connection, sql: &str) -> T {
    connection.query_row(sql, [], |row| row.get(0)).expect(sql)
}

fn assert_fts_integrity(store: &DatabaseStore) -> Result<(), StoreError> {
    store.write_transaction(|tx| {
        tx.execute(
            "INSERT INTO message_fts(message_fts) VALUES('integrity-check')",
            [],
        )
        .map_err(sql_to_store_error)?;
        Ok(())
    })
}

/// Seeds a store with one message, then stamps the file with `version`.
fn seed_database_at_version(root: &std::path::Path, version: i64) -> std::path::PathBuf {
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    {
        let store = DatabaseStore::open(&db_path, root.join("data")).expect("open");
        setup_source(&store, &account, "Primary").expect("source");
        seed_messages(
            &store,
            &account,
            vec![sample_message("m-1", "inbox", None)],
            "seed",
        )
        .expect("seed");
    }
    raw(&db_path)
        .pragma_update(None, "user_version", version)
        .expect("stamp version");
    db_path
}

#[test]
fn fresh_open_creates_and_stamps_the_current_schema_version() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    drop(DatabaseStore::open(&db_path, root.join("data"))?);
    assert_eq!(user_version(&raw(&db_path)), crate::db::SCHEMA_VERSION);
    Ok(())
}

#[test]
fn a_zero_byte_file_is_created_not_reset() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    fs::write(&db_path, b"").unwrap();

    let (store, report) = DatabaseStore::open_with_repair(&db_path, root.join("data"))?;
    drop(store);

    assert!(report.is_none(), "an empty file is not a repair");
    assert_eq!(user_version(&raw(&db_path)), crate::db::SCHEMA_VERSION);
    Ok(())
}

#[test]
fn reopening_a_current_database_keeps_its_data() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = seed_database_at_version(&root, crate::db::SCHEMA_VERSION);

    drop(DatabaseStore::open(&db_path, root.join("data"))?);

    assert_eq!(
        scalar::<i64>(&raw(&db_path), "SELECT COUNT(*) FROM message"),
        1
    );
    Ok(())
}

#[test]
fn an_older_database_is_reset_empty_at_the_current_version() -> Result<(), StoreError> {
    // v9 was the last migrated version; v5 is an arbitrary older one; v0 is a
    // non-empty file that was never stamped.
    for old_version in [9, 5, 0] {
        let root = temp_root();
        let db_path = seed_database_at_version(&root, old_version);
        // A leftover WAL/SHM pair from the old file must not leak into the new.
        fs::write(root.join("mail.sqlite-wal"), b"stale").unwrap();
        fs::write(root.join("mail.sqlite-shm"), b"stale").unwrap();

        let (store, report) = DatabaseStore::open_with_repair(&db_path, root.join("data"))?;
        drop(store);

        assert!(report.is_none(), "v{old_version}: a reset is not a repair");
        let connection = raw(&db_path);
        assert_eq!(
            user_version(&connection),
            crate::db::SCHEMA_VERSION,
            "v{old_version}"
        );
        assert_eq!(
            scalar::<i64>(&connection, "SELECT COUNT(*) FROM message"),
            0,
            "v{old_version}: the old rows are gone"
        );
        assert_eq!(
            scalar::<i64>(&connection, "SELECT COUNT(*) FROM source_projection"),
            0,
            "v{old_version}"
        );
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert!(leftovers.is_empty(), "no backup is kept: {leftovers:?}");
    }
    Ok(())
}

#[test]
fn an_older_database_does_not_salvage_its_op_log() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = seed_database_at_version(&root, 9);
    raw(&db_path)
        .execute(
            "INSERT INTO outbox_operation (
                 id, account_id, entity_kind, entity_id, kind, payload,
                 state, created_at, updated_at
             ) VALUES ('op-1', 'primary', 'message', 'm-1', 'setKeywords', '{}',
                       'pending', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [],
        )
        .expect("seed op");

    drop(DatabaseStore::open(&db_path, root.join("data"))?);

    assert_eq!(
        scalar::<i64>(&raw(&db_path), "SELECT COUNT(*) FROM outbox_operation"),
        0
    );
    Ok(())
}

#[test]
fn downgrade_guard_refuses_a_newer_database_without_resetting_it() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = seed_database_at_version(&root, 9999);

    let error = DatabaseStore::open_with_repair(&db_path, root.join("data"))
        .map(|_| ())
        .expect_err("a newer database must refuse to open");
    assert!(
        matches!(error, StoreError::Conflict(_)),
        "downgrade guard must be Conflict (never Corruption): {error:?}"
    );
    // Untouched: neither reset nor quarantined.
    let connection = raw(&db_path);
    assert_eq!(user_version(&connection), 9999);
    assert_eq!(
        scalar::<i64>(&connection, "SELECT COUNT(*) FROM message"),
        1
    );
    Ok(())
}

#[test]
fn fts_update_triggers_are_column_scoped_and_the_index_stays_consistent() -> Result<(), StoreError>
{
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    setup_source(&store, &account, "Primary")?;
    seed_messages(
        &store,
        &account,
        vec![
            sample_message("m-1", "inbox", None),
            sample_message("m-2", "inbox", None),
        ],
        "seed",
    )?;

    let connection = raw(&db_path);
    for trigger in ["message_fts_au", "message_body_fts_au"] {
        let sql: String = scalar(
            &connection,
            &format!("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = '{trigger}'"),
        );
        assert!(
            sql.contains("UPDATE OF"),
            "{trigger} must be column-scoped: {sql}"
        );
    }
    assert_fts_integrity(&store)?;
    Ok(())
}

#[test]
fn stored_timestamps_sort_chronologically_as_text() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    setup_source(&store, &account, "Primary")?;
    // Written out of chronological order, with and without fractional seconds
    // and a non-UTC offset (which the Timestamp type normalizes to UTC).
    let received = [
        ("m-1", "2026-01-01T00:00:00Z"),
        ("m-2", "2026-01-01T00:00:00.5Z"),
        ("m-3", "2026-01-01T00:00:00.123456789Z"),
        ("m-4", "2026-01-01T02:00:01+02:00"),
        ("m-5", "2025-12-31T23:59:59Z"),
    ];
    seed_messages(
        &store,
        &account,
        received
            .iter()
            .map(|(id, at)| MessageRecord {
                received_at: Timestamp::test(at),
                ..sample_message(id, "inbox", None)
            })
            .collect(),
        "seed",
    )?;

    let connection = raw(&db_path);
    let mut statement = connection
        .prepare("SELECT id FROM message ORDER BY received_at, id")
        .expect("prepare");
    let order: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(order, ["m-5", "m-1", "m-3", "m-2", "m-4"]);
    Ok(())
}

#[test]
fn unparsable_stored_received_at_reads_as_corruption() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    setup_source(&store, &account, "Primary")?;
    seed_messages(
        &store,
        &account,
        vec![sample_message("m-1", "inbox", None)],
        "seed",
    )?;
    raw(&db_path)
        .execute("UPDATE message SET received_at = 'garbage'", [])
        .expect("corrupt");

    let result = store.list_message_page(
        &account,
        None,
        10,
        None,
        MessageSortField::Date,
        SortDirection::Desc,
    );
    assert!(
        matches!(result, Err(StoreError::Corruption(_))),
        "{result:?}"
    );
    Ok(())
}
