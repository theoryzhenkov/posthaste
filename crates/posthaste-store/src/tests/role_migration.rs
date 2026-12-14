// v8: mailbox roles outside the vocabulary are NULLed once on open, so a stale
// provider-supplied role stops matching `in:<role>` queries immediately instead
// of waiting for the mailbox to change in a (delta-only) sync.
use super::*;

fn stale_roles(connection: &Connection) -> Vec<(String, Option<String>)> {
    let mut statement = connection
        .prepare("SELECT id, role FROM mailbox ORDER BY id")
        .expect("prepare");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

#[test]
fn stale_unknown_mailbox_roles_are_nulled_and_stop_matching_queries() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        setup_source(&store, &account, "Primary")?;
        seed_messages(
            &store,
            &account,
            vec![
                sample_message("m-1", "archive", None),
                sample_message("m-2", "inbox", None),
            ],
            "seed",
        )?;
    }
    {
        // Rewind to v7 and give `archive` a role the old lenient sync stored.
        let connection = Connection::open(&db_path).expect("raw open");
        connection
            .execute_batch(
                "UPDATE mailbox SET role = 'important' WHERE id = 'archive';
                 PRAGMA user_version = 7;",
            )
            .expect("seed stale row");
        assert_eq!(
            stale_roles(&connection),
            [
                ("archive".to_string(), Some("important".to_string())),
                ("inbox".to_string(), Some("inbox".to_string())),
            ]
        );
    }

    let store = DatabaseStore::open(&db_path, root.join("data"))?;

    assert_eq!(
        stale_roles(&Connection::open(&db_path).expect("raw open")),
        [
            ("archive".to_string(), None),
            ("inbox".to_string(), Some("inbox".to_string())),
        ]
    );
    let matches = |query: &str| -> Result<usize, StoreError> {
        let rule = posthaste_query_grammar::parse_query(query).map_err(StoreError::Failure)?;
        Ok(store.query_messages_by_rule(&rule)?.len())
    };
    assert_eq!(matches("in:important")?, 0);
    assert_eq!(matches("in:inbox")?, 1);
    Ok(())
}
