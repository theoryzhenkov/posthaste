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
            (1..=6)
                .map(|n| sample_message(&format!("m-{n}"), "inbox", None))
                .collect(),
            "seed",
        )?;
    }
    {
        let connection = Connection::open(&db_path).expect("raw open");
        connection
            .execute_batch(
                "UPDATE message SET received_at = '2026-01-01T00:00:00Z' WHERE id = 'm-1';
                 UPDATE message SET received_at = '2026-01-01T00:00:00.5Z' WHERE id = 'm-2';
                 UPDATE message SET received_at = '2026-01-01T00:00:00.123456789Z' WHERE id = 'm-3';
                 UPDATE message SET received_at = '2026-01-01T02:00:01+02:00' WHERE id = 'm-4';
                 UPDATE message SET received_at = '2025-12-31T23:59:59Z' WHERE id = 'm-5';
                 UPDATE message SET received_at = 'not-a-date' WHERE id = 'm-6';
                 PRAGMA user_version = 8;",
            )
            .expect("seed legacy rows");
    }

    let _store = DatabaseStore::open(&db_path, root.join("data"))?;

    let connection = Connection::open(&db_path).expect("raw open");
    let rows: std::collections::HashMap<_, _> = received(&connection).into_iter().collect();
    assert_eq!(rows["m-1"], "2026-01-01T00:00:00.000Z");
    assert_eq!(rows["m-2"], "2026-01-01T00:00:00.500Z");
    assert_eq!(rows["m-3"], "2026-01-01T00:00:00.123Z");
    assert_eq!(rows["m-4"], "2026-01-01T00:00:01.000Z");
    assert_eq!(rows["m-5"], "2025-12-31T23:59:59.000Z");
    // Unparsable values are left for a read to report as corruption.
    assert_eq!(rows["m-6"], "not-a-date");

    let mut statement = connection
        .prepare("SELECT id FROM message WHERE id <> 'm-6' ORDER BY received_at, id")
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
