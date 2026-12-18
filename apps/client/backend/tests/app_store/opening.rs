//! Opening the app plane next to the kernel's, and planner statistics.

use super::*;

#[test]
fn an_in_memory_kernel_store_has_no_file_to_share() {
    let kernel = KernelStore::open_in_memory().unwrap();
    assert!(matches!(
        AppStore::open(&kernel),
        Err(AppStoreError::InMemoryKernelStore)
    ));
}

#[test]
fn app_tables_survive_a_reopen_and_leave_the_kernel_schema_valid() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("mail.sqlite");
    {
        let (kernel, _) = KernelStore::open(&path).unwrap();
        let app = AppStore::open(&kernel).unwrap();
        app.set_role_override(&a1(), &mailbox_id("later"), MailboxRole::Snooze)
            .unwrap();
        app.snooze(&a1(), &pid("m1"), 42).unwrap();
    }
    let (kernel, outcome) = KernelStore::open(&path).unwrap();
    // The app plane does not look like an older kernel schema.
    assert_eq!(outcome, OpenOutcome::Existing);
    let app = AppStore::open(&kernel).unwrap();
    assert_eq!(
        app.role_override(&a1(), &mailbox_id("later")).unwrap(),
        Some(MailboxRole::Snooze)
    );
    assert_eq!(app.due_snoozes(42).unwrap().len(), 1);
    // A second store on the same file shares the tables.
    let second = AppStore::open(&kernel).unwrap();
    assert!(second.clear_snooze(&a1(), &pid("m1")).unwrap());
    assert!(app.due_snoozes(42).unwrap().is_empty());
}

#[test]
fn optimize_records_planner_statistics_and_changes_no_answer() {
    let harness = Harness::seeded();
    let statistics = || -> i64 {
        let reader = harness.kernel.open_read_connection().unwrap().unwrap();
        let recorded: bool = reader
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if !recorded {
            return 0;
        }
        reader
            .query_row(
                "SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'base_message_metas'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    let answers = || {
        (
            harness.matching(vec![eq(F::SourceId, "a1"), eq(F::MailboxId, "inbox")]),
            ids(&harness.thread("t1")),
            harness.count("inbox"),
        )
    };
    let before = answers();
    assert_eq!(statistics(), 0);

    harness.app.optimize().unwrap();
    assert!(statistics() > 0);
    assert_eq!(answers(), before);
    // Running it again is harmless.
    harness.app.optimize().unwrap();
    assert_eq!(answers(), before);
}
