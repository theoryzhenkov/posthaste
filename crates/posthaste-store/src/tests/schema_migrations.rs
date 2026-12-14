// M84 / NS2 Slice 0: the versioned-migration flow. The legacy fixture is a
// CURRENT database synthetically downgraded to v0 (counter columns + counter
// triggers restored, `user_version` zeroed) — the class of test whose absence
// let the effective-views CREATE order break legacy opens during NS1.
use super::*;

fn raw(path: &std::path::Path) -> Connection {
    Connection::open(path).expect("raw sqlite open")
}

fn user_version(connection: &Connection) -> i64 {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version")
}

fn mailbox_has_column(connection: &Connection, column: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('mailbox') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )
        .expect("column probe")
}

fn trigger_exists(connection: &Connection, name: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
        .expect("trigger probe")
}

/// Rewind a current-shape database to the pre-M84 (v0) world: counter columns
/// back on `mailbox`, the counter-maintenance triggers present, version 0.
fn downgrade_to_v0(path: &std::path::Path) {
    let connection = raw(path);
    connection
        .execute_batch(
            "ALTER TABLE mailbox ADD COLUMN unread_emails INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE mailbox ADD COLUMN total_emails INTEGER NOT NULL DEFAULT 0;
             CREATE TRIGGER mailbox_counters_message_mailbox_ai
             AFTER INSERT ON message_mailbox BEGIN
                 UPDATE mailbox SET total_emails = total_emails + 1
                  WHERE account_id = new.account_id AND id = new.mailbox_id;
             END;
             CREATE TRIGGER mailbox_counters_message_mailbox_ad
             AFTER DELETE ON message_mailbox BEGIN
                 UPDATE mailbox SET total_emails = total_emails - 1
                  WHERE account_id = old.account_id AND id = old.mailbox_id;
             END;
             CREATE TRIGGER mailbox_counters_message_read_au
             AFTER UPDATE OF is_read ON message BEGIN
                 UPDATE mailbox SET unread_emails = unread_emails WHERE 0;
             END;
             ALTER TABLE outbox_operation ADD COLUMN depends_on TEXT;
             PRAGMA user_version = 0;",
        )
        .expect("synthetic v0 downgrade");
    // A first-outbox-design legacy row parked as `conflicted` (pre-v2), with a
    // chain edge (pre-v3): the read-time fudge that used to recover the state
    // is gone; migration v2 must rewrite it durably, and migration v3 must
    // drop the `depends_on` column.
    connection
        .execute(
            "INSERT INTO outbox_operation (
                 id, account_id, entity_kind, entity_id, kind, payload,
                 state, attempts, last_error, depends_on, send_at,
                 hold_until_mono, payload_version, created_at, updated_at
             ) VALUES ('op-legacy', 'primary', 'message', 'message-1', 'setKeywords',
                       '{}', 'conflicted', 0, NULL, NULL, NULL, NULL, 1,
                       '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("seed legacy conflicted row");
}

#[test]
fn fresh_open_stamps_the_current_schema_version() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    drop(store);
    assert_eq!(user_version(&raw(&db_path)), crate::db::SCHEMA_VERSION);
    Ok(())
}

#[test]
fn legacy_v0_database_migrates_once_on_open() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");

    // Build a working store, seed it, then rewind it to v0.
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        let account = AccountId::test("primary");
        setup_source(&store, &account, "Primary")?;
        seed_messages(
            &store,
            &account,
            vec![sample_message("message-1", "inbox", None)],
            "seed",
        )?;
    }
    downgrade_to_v0(&db_path);

    // Reopen: migration v1 must run — triggers dropped, columns dropped,
    // version stamped — and the store must remain fully functional.
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    let account = AccountId::test("primary");
    let mailboxes = store.list_mailboxes(&account)?;
    assert!(
        mailboxes
            .iter()
            .any(|mailbox| mailbox.id.as_str() == "inbox" && mailbox.total_emails == 1),
        "migrated store serves live counts: {mailboxes:?}"
    );
    drop(store);

    let connection = raw(&db_path);
    assert_eq!(user_version(&connection), crate::db::SCHEMA_VERSION);
    assert!(!mailbox_has_column(&connection, "unread_emails"));
    assert!(!mailbox_has_column(&connection, "total_emails"));
    for trigger in [
        "mailbox_counters_message_mailbox_ai",
        "mailbox_counters_message_mailbox_ad",
        "mailbox_counters_message_read_au",
    ] {
        assert!(
            !trigger_exists(&connection, trigger),
            "migration v1 drops {trigger}"
        );
    }
    // v2: the legacy `conflicted` row was durably rewritten to `pending` —
    // the strict state parser (no read-time fudge) can read it.
    let state: String = connection
        .query_row(
            "SELECT state FROM outbox_operation WHERE id = 'op-legacy'",
            [],
            |row| row.get(0),
        )
        .expect("legacy row present");
    assert_eq!(state, "pending", "migration v2 recovers conflicted rows");
    // v3 (D174): dependency chains are gone — the column with them.
    let has_depends_on: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM pragma_table_info('outbox_operation') WHERE name = 'depends_on'
             )",
            [],
            |row| row.get(0),
        )
        .expect("column probe");
    assert!(!has_depends_on, "migration v3 drops depends_on");
    Ok(())
}

/// v4: the out-of-order DATE RECEIVED bug. Pre-fix IMAP ingestion stored the
/// Date header with its original UTC offset; TEXT sort then diverged from
/// chronological order (a `…+02:00` value lexically outranks an earlier-alphabet
/// `…Z` value naming a LATER instant). The migration must rewrite every stored
/// value to the canonical `…Z` shape, after which Date-DESC keyset pagination —
/// including across a cursor seam — walks true chronological order.
#[test]
fn v4_normalizes_offset_received_at_and_restores_date_sort_order() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        let account = AccountId::test("primary");
        setup_source(&store, &account, "Primary")?;
        seed_messages(
            &store,
            &account,
            vec![
                sample_message("m-newest", "inbox", None),
                sample_message("m-mid", "inbox", None),
                sample_message("m-oldest", "inbox", None),
            ],
            "seed",
        )?;
    }
    {
        // Rewind to v3 with the legacy mixed-offset values. Chronologically
        // (UTC): m-newest 11:40Z > m-mid 11:23Z > m-oldest 04:32Z. Lexically
        // the offset forms sort "13:23:00+02:00" > "11:40:00Z" >
        // "06:32:00+02:00" — m-mid outranks m-newest, the dogfood shape.
        let connection = raw(&db_path);
        for (id, legacy) in [
            ("m-newest", "2026-07-17T11:40:00Z"),
            ("m-mid", "2026-07-17T13:23:00+02:00"),
            ("m-oldest", "2026-07-17T06:32:00+02:00"),
        ] {
            connection
                .execute(
                    "UPDATE message SET received_at = ?1 WHERE id = ?2",
                    [legacy, id],
                )
                .expect("plant legacy offset value");
        }
        connection
            .execute(
                "UPDATE conversation SET latest_received_at = '2026-07-17T13:23:00+02:00'",
                [],
            )
            .expect("plant legacy conversation value");
        connection
            .pragma_update(None, "user_version", 3)
            .expect("rewind to v3");
    }

    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    let account = AccountId::test("primary");
    // Walk Date-DESC one row per page so every boundary is a cursor seam.
    let mut order = Vec::new();
    let mut cursor = None;
    loop {
        let page = store.list_message_page(
            &account,
            None,
            1,
            cursor.as_ref(),
            MessageSortField::Date,
            SortDirection::Desc,
        )?;
        order.extend(page.items.iter().map(|item| item.id.as_str().to_string()));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        order,
        vec!["m-newest", "m-mid", "m-oldest"],
        "Date DESC across cursor seams must be chronological after v4"
    );
    drop(store);

    let connection = raw(&db_path);
    assert_eq!(user_version(&connection), crate::db::SCHEMA_VERSION);
    for (table, column) in [
        ("message", "received_at"),
        ("message_overlay", "received_at"),
        ("conversation", "latest_received_at"),
    ] {
        let stragglers: i64 = connection
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} NOT LIKE '%Z'"),
                [],
                |row| row.get(0),
            )
            .expect("straggler probe");
        assert_eq!(stragglers, 0, "v4 normalizes {table}.{column}");
    }
    let normalized: String = connection
        .query_row(
            "SELECT received_at FROM message WHERE id = 'm-mid'",
            [],
            |row| row.get(0),
        )
        .expect("m-mid present");
    // v4 folds +02:00 into UTC; the later v9 gives it the canonical width.
    assert_eq!(
        normalized, "2026-07-17T11:23:00.000Z",
        "+02:00 folded into UTC"
    );
    Ok(())
}

/// Rewind a current-shape database to the genuinely-old v4 world: the
/// `outbox_operation` columns that arrived additively (`payload_version`,
/// `send_at`, `hold_until_mono`) and their partial indexes stripped back off,
/// `user_version` set to 4. This reproduces the on-disk shape of a database
/// that predates those columns — the shape the v0 downgrade fixtures do NOT
/// reproduce, because they leave the current `outbox_operation` intact.
fn downgrade_to_v4_pre_additive_outbox(path: &std::path::Path) {
    let connection = raw(path);
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS idx_outbox_send_at;
             DROP INDEX IF EXISTS idx_outbox_hold_until_mono;
             ALTER TABLE outbox_operation DROP COLUMN payload_version;
             ALTER TABLE outbox_operation DROP COLUMN send_at;
             ALTER TABLE outbox_operation DROP COLUMN hold_until_mono;
             PRAGMA user_version = 4;",
        )
        .expect("synthetic pre-additive v4 downgrade");
}

fn outbox_has_column(connection: &Connection, column: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('outbox_operation') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )
        .expect("column probe")
}

/// v5 on a GENUINELY-OLD database: one whose `outbox_operation` predates the
/// additive `payload_version`/`send_at`/`hold_until_mono` columns the PARK
/// insert names. The migration runs before `init_schema`'s additive pass, so it
/// must ensure those columns itself — otherwise the PARK insert fails, the v5
/// transaction aborts, and the database refuses to open. A stranded draft pin
/// (no owning op, no base row) must still come back as a recoverable Failed
/// draftCreate content op.
#[test]
fn v5_parks_stranded_pin_on_a_pre_additive_outbox_database() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");

    // Build a current-shape store, then rewind it to the genuinely-old v4 shape
    // (additive outbox columns and their indexes removed).
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        let account = AccountId::test("primary");
        setup_source(&store, &account, "Primary")?;
    }
    downgrade_to_v4_pre_additive_outbox(&db_path);
    // Precondition: the columns v5's PARK insert names really are gone.
    {
        let connection = raw(&db_path);
        assert_eq!(user_version(&connection), 4);
        for column in ["payload_version", "send_at", "hold_until_mono"] {
            assert!(
                !outbox_has_column(&connection, column),
                "the pre-additive fixture must not carry {column}"
            );
        }
    }

    // Seed a stranded pre-slice-3 draft pin: a non-tombstone overlay row with a
    // `draft_id`, no owning op, and no same-id base row — content that exists
    // nowhere else, so v5 must PARK it.
    raw(&db_path)
        .execute(
            "INSERT INTO message_overlay (
                 account_id, id, thread_id, subject, from_name, from_email,
                 to_json, received_at, references_json, draft_id, tombstone
             ) VALUES ('primary', 'draft-stranded', 'draft-stranded', 'Recovered draft',
                       'Me', 'me@example.com', '[{\"email\":\"ada@example.com\"}]',
                       '2026-05-01T09:00:00Z', '[]', 'draft-stranded', 0)",
            [],
        )
        .expect("seed stranded draft pin");

    // (1) The database opens successfully through the normal path — the v5
    // migration ensured its own columns before the PARK insert.
    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    let account = AccountId::test("primary");

    // (2) The stranded pin came back as a recoverable Failed draftCreate content
    // op, surfaced through the unchanged pendingOperations path.
    let pending = store.list_pending_operations(&account)?;
    let recovered = pending
        .iter()
        .find(|op| op.id.as_str() == "recovered-primary-draft-stranded")
        .expect("the stranded draft is parked as a recovered content op");
    assert_eq!(
        recovered.kind,
        OperationKind::DraftCreate,
        "the parked op is a draftCreate"
    );
    assert_eq!(
        recovered.state,
        OperationState::Failed,
        "the parked op is Failed (recoverable, foldable, discardable)"
    );

    // The overlay pin itself was deleted (replay re-materializes it from the op).
    drop(store);
    let connection = raw(&db_path);
    assert_eq!(user_version(&connection), crate::db::SCHEMA_VERSION);
    let overlay_remaining: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM message_overlay WHERE id = 'draft-stranded'",
            [],
            |row| row.get(0),
        )
        .expect("overlay probe");
    assert_eq!(overlay_remaining, 0, "the stale overlay copy was deleted");
    Ok(())
}

/// Rewind a current-shape database to the v5 world: no recipient columns, and
/// `message_effective` published over the narrower column list.
fn downgrade_to_v5_pre_recipient_columns(path: &std::path::Path) {
    let connection = raw(path);
    // The view must go first — SQLite refuses to drop a column a view names.
    connection
        .execute_batch("DROP VIEW IF EXISTS message_effective")
        .expect("drop view");
    for table in ["message", "message_overlay"] {
        for column in ["cc_json", "bcc_json", "reply_to_json"] {
            connection
                .execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                .expect("drop recipient column");
        }
    }
    connection
        .execute_batch(
            "CREATE VIEW message_effective AS
                 SELECT m.account_id, m.id, m.thread_id, m.conversation_id,
                        m.remote_blob_id, m.subject, m.normalized_subject,
                        m.from_name, m.from_email, m.to_json, m.preview,
                        m.received_at, m.has_attachment, m.size, m.is_read,
                        m.is_flagged, m.rfc_message_id, m.in_reply_to,
                        m.references_json, m.draft_id, m.list_unsubscribe
                 FROM message m
                 WHERE NOT EXISTS (
                     SELECT 1 FROM message_overlay o
                     WHERE o.account_id = m.account_id AND o.id = m.id
                 )
                 UNION ALL
                 SELECT o.account_id, o.id, o.thread_id, o.conversation_id,
                        o.remote_blob_id, o.subject, o.normalized_subject,
                        o.from_name, o.from_email, o.to_json, o.preview,
                        o.received_at, o.has_attachment, o.size, o.is_read,
                        o.is_flagged, o.rfc_message_id, o.in_reply_to,
                        o.references_json, o.draft_id, o.list_unsubscribe
                 FROM message_overlay o
                 WHERE o.tombstone = 0;
             PRAGMA user_version = 5;",
        )
        .expect("republish the v5-shape view");
}

/// v6 republishes `message_effective`. The columns arrive additively via
/// `ensure_column`, but the view over them is created `IF NOT EXISTS` — so
/// without the migration an upgraded database would keep the old column list
/// and every list read (which resolves the recipients through the view) would
/// fail on a missing column. This is the regression that guards it.
#[test]
fn v6_republishes_the_effective_view_over_the_recipient_columns() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        setup_source(&store, &account, "Primary")?;
        seed_messages(
            &store,
            &account,
            vec![sample_message("message-1", "inbox", None)],
            "seed",
        )?;
    }
    downgrade_to_v5_pre_recipient_columns(&db_path);

    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    assert_eq!(user_version(&raw(&db_path)), crate::db::SCHEMA_VERSION);
    // The read that goes through the view: it would raise "no such column"
    // against the stale definition.
    let rows = store.list_messages(&account, Some(&MailboxId::test("inbox")))?;
    assert_eq!(rows.len(), 1, "the upgraded database still serves its mail");
    assert!(
        rows[0].cc.is_empty(),
        "a pre-column row reads as no-recipients, not as an error"
    );
    Ok(())
}

#[test]
fn downgrade_guard_refuses_a_newer_database_without_quarantining_it() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    drop(DatabaseStore::open(&db_path, root.join("data"))?);
    raw(&db_path)
        .pragma_update(None, "user_version", 9999)
        .expect("bump version");

    let error = DatabaseStore::open_with_repair(&db_path, root.join("data"))
        .map(|_| ())
        .expect_err("a newer database must refuse to open");
    assert!(
        matches!(error, StoreError::Conflict(_)),
        "downgrade guard must be Conflict (never Corruption): {error:?}"
    );
    // The file must be untouched — the repair path must NOT quarantine a
    // database written by a newer build.
    assert!(db_path.exists(), "newer database left in place");
    assert_eq!(
        user_version(&raw(&db_path)),
        9999,
        "newer database unmodified"
    );
    Ok(())
}
