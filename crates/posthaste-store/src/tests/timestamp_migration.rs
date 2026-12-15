// v9: every stored instant is rewritten to the canonical fixed-width form
// (`YYYY-MM-DDTHH:MM:SS.mmmZ`) so TEXT ordering is chronological ordering.
use super::*;

fn received(connection: &Connection) -> Vec<(String, String)> {
    let mut statement = connection
        .prepare("SELECT id, received_at FROM message ORDER BY id")
        .expect("prepare");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

const LEGACY_WIDE_FTS_TRIGGERS: &str = "
    DROP TRIGGER message_fts_au;
    DROP TRIGGER message_body_fts_au;
    CREATE TRIGGER message_fts_au AFTER UPDATE ON message BEGIN
        INSERT INTO message_fts(message_fts, rowid, subject, from_name, from_email, preview, body)
        VALUES ('delete', old.rowid, old.subject, old.from_name, old.from_email, old.preview,
                (SELECT body_text FROM message_body
                  WHERE account_id = old.account_id AND message_id = old.id));
        INSERT INTO message_fts(rowid, subject, from_name, from_email, preview, body)
        VALUES (new.rowid, new.subject, new.from_name, new.from_email, new.preview,
                (SELECT body_text FROM message_body
                  WHERE account_id = new.account_id AND message_id = new.id));
    END;
    CREATE TRIGGER message_body_fts_au AFTER UPDATE ON message_body
    WHEN EXISTS (SELECT 1 FROM message m
                  WHERE m.account_id = new.account_id AND m.id = new.message_id)
    BEGIN
        INSERT INTO message_fts(message_fts, rowid, subject, from_name, from_email, preview, body)
        SELECT 'delete', m.rowid, m.subject, m.from_name, m.from_email, m.preview, old.body_text
        FROM message m WHERE m.account_id = old.account_id AND m.id = old.message_id;
        INSERT INTO message_fts(rowid, subject, from_name, from_email, preview, body)
        SELECT m.rowid, m.subject, m.from_name, m.from_email, m.preview, new.body_text
        FROM message m WHERE m.account_id = new.account_id AND m.id = new.message_id;
    END;
";

fn insert_outbox(connection: &Connection, id: &str, send_at: Option<&str>, created_at: &str) {
    connection
        .execute(
            "INSERT INTO outbox_operation (
                 id, account_id, entity_kind, entity_id, kind, payload,
                 payload_version, state, attempts, send_at, created_at, updated_at
             ) VALUES (?1, 'primary', 'draft', ?1, 'send', '{}', 1, 'pending', 0, ?2, ?3, ?3)",
            params![id, send_at, created_at],
        )
        .expect("seed outbox op");
}

fn scalar(connection: &Connection, sql: &str) -> String {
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

#[test]
fn v9_canonicalizes_legacy_timestamps_and_preserves_chronology() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        setup_source(&store, &account, "Primary")?;
        seed_messages(
            &store,
            &account,
            (1..=8)
                .map(|n| sample_message(&format!("m-{n}"), "inbox", None))
                .collect(),
            "seed",
        )?;
        store.tombstone_overlay_message(&account, &MessageId::test("m-8"))?;
    }
    {
        let connection = Connection::open(&db_path).expect("raw open");
        connection
            .execute_batch(LEGACY_WIDE_FTS_TRIGGERS)
            .expect("wide triggers");
        connection
            .execute_batch(
                "UPDATE message SET received_at = '2026-01-01T00:00:00Z' WHERE id = 'm-1';
                 UPDATE message SET received_at = '2026-01-01T00:00:00.5Z' WHERE id = 'm-2';
                 UPDATE message SET received_at = '2026-01-01T00:00:00.123456789Z' WHERE id = 'm-3';
                 UPDATE message SET received_at = '2026-01-01T02:00:01+02:00' WHERE id = 'm-4';
                 UPDATE message SET received_at = '2025-12-31T23:59:59Z' WHERE id = 'm-5';
                 UPDATE message SET received_at = '20250-01-01T00:00:00Z' WHERE id = 'm-6';
                 UPDATE message SET received_at = '' WHERE id = 'm-7';
                 UPDATE message_overlay SET received_at = '' WHERE id = 'm-8' AND tombstone = 1;
                 INSERT INTO event_log (account_id, topic, occurred_at, payload)
                     VALUES ('primary', 't', '2026-02-03T04:05:06.7Z', '{}');
                 PRAGMA user_version = 8;",
            )
            .expect("seed legacy rows");
        insert_outbox(
            &connection,
            "op-offset",
            Some("2026-03-01T12:00:00+02:00"),
            "2026-03-01T00:00:00.25Z",
        );
        insert_outbox(&connection, "op-none", None, "2026-03-01T00:00:00Z");
        insert_outbox(
            &connection,
            "op-bad",
            Some("whenever"),
            "2026-03-01T00:00:00Z",
        );
    }

    let store = DatabaseStore::open(&db_path, root.join("data"))?;

    let connection = Connection::open(&db_path).expect("raw open");
    let rows: std::collections::HashMap<_, _> = received(&connection).into_iter().collect();
    assert_eq!(rows["m-1"], "2026-01-01T00:00:00.000Z");
    assert_eq!(rows["m-2"], "2026-01-01T00:00:00.500Z");
    assert_eq!(rows["m-3"], "2026-01-01T00:00:00.123Z");
    assert_eq!(rows["m-4"], "2026-01-01T00:00:01.000Z");
    assert_eq!(rows["m-5"], "2025-12-31T23:59:59.000Z");
    // Unparsable provider-derived values become the epoch rather than failing
    // every list query forever.
    assert_eq!(rows["m-6"], "1970-01-01T00:00:00.000Z");
    assert_eq!(rows["m-7"], "1970-01-01T00:00:00.000Z");
    assert_eq!(
        scalar(
            &connection,
            "SELECT received_at FROM message_overlay WHERE id = 'm-8'"
        ),
        "1970-01-01T00:00:00.000Z"
    );
    assert_eq!(
        scalar(
            &connection,
            "SELECT occurred_at FROM event_log WHERE topic = 't'"
        ),
        "2026-02-03T04:05:06.700Z"
    );
    assert_eq!(
        scalar(
            &connection,
            "SELECT send_at FROM outbox_operation WHERE id = 'op-offset'"
        ),
        "2026-03-01T10:00:00.000Z"
    );
    assert_eq!(
        scalar(
            &connection,
            "SELECT created_at FROM outbox_operation WHERE id = 'op-offset'"
        ),
        "2026-03-01T00:00:00.250Z"
    );
    // Nullable columns keep NULL; an unparsable outbox value is preserved.
    let null_send_at: Option<String> = connection
        .query_row(
            "SELECT send_at FROM outbox_operation WHERE id = 'op-none'",
            [],
            |row| row.get(0),
        )
        .expect("op-none");
    assert_eq!(null_send_at, None);
    assert_eq!(
        scalar(
            &connection,
            "SELECT send_at FROM outbox_operation WHERE id = 'op-bad'"
        ),
        "whenever"
    );

    let mut statement = connection
        .prepare("SELECT id FROM message WHERE id IN ('m-1','m-2','m-3','m-4','m-5') ORDER BY received_at, id")
        .expect("prepare");
    let order: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(order, ["m-5", "m-1", "m-3", "m-2", "m-4"]);

    // A bad provider date no longer fails listing.
    let page = store.list_message_page(
        &account,
        None,
        50,
        None,
        MessageSortField::Date,
        SortDirection::Desc,
    )?;
    assert_eq!(page.items.len(), 7, "the tombstoned message stays hidden");

    // The FTS update triggers were narrowed (the migration and init_schema agree).
    for trigger in ["message_fts_au", "message_body_fts_au"] {
        let sql = scalar(
            &connection,
            &format!("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = '{trigger}'"),
        );
        assert!(
            sql.contains("UPDATE OF"),
            "{trigger} must be column-scoped: {sql}"
        );
    }
    assert_fts_integrity(&store)?;

    // Idempotent: reopening changes nothing.
    drop(store);
    let before = received(&Connection::open(&db_path).expect("raw open"));
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    assert_eq!(
        received(&Connection::open(&db_path).expect("raw open")),
        before
    );
    assert_fts_integrity(&store)?;
    Ok(())
}

/// The set-based fractional rewrite must agree with `Timestamp` exactly:
/// truncation (not rounding) to milliseconds, zero-padding short fractions.
#[test]
fn v9_fractional_rewrite_matches_timestamp_parsing() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    drop(DatabaseStore::open(&db_path, root.join("data"))?);
    let raws = [
        "2026-02-03T04:05:06.1Z",
        "2026-02-03T04:05:06.12Z",
        "2026-02-03T04:05:06.123Z",
        "2026-02-03T04:05:06.1239Z",
        "2026-02-03T04:05:06.99999Z",
        "2026-02-03T04:05:06.999999999Z",
        "2026-02-03T04:05:06.000000001Z",
        "2026-02-03T04:05:06.0Z",
        "2026-12-31T23:59:59.9996Z",
    ];
    {
        let connection = Connection::open(&db_path).expect("raw open");
        for raw in raws {
            connection
                .execute(
                    "INSERT INTO event_log (account_id, topic, occurred_at, payload)
                     VALUES ('primary', ?1, ?1, '{}')",
                    [raw],
                )
                .expect("seed");
        }
        connection
            .execute_batch("PRAGMA user_version = 8")
            .expect("rewind");
    }
    drop(DatabaseStore::open(&db_path, root.join("data"))?);

    let connection = Connection::open(&db_path).expect("raw open");
    for raw in raws {
        let stored: String = connection
            .query_row(
                "SELECT occurred_at FROM event_log WHERE topic = ?1",
                [raw],
                |row| row.get(0),
            )
            .expect("row");
        let expected = raw.parse::<Timestamp>().expect("parses").to_string();
        assert_eq!(stored, expected, "{raw}");
    }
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
    Connection::open(&db_path)
        .expect("raw open")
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
