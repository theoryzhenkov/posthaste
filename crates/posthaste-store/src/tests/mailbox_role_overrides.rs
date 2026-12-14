use super::*;

#[test]
fn mailbox_role_override_survives_full_mailbox_snapshot() -> Result<(), StoreError> {
    let root = temp_root();
    let store = DatabaseStore::open(root.join("mail.sqlite"), root.join("data"))?;
    let account = AccountId::test("primary");
    setup_source(&store, &account, "Primary")?;

    let batch = SyncBatch {
        mailboxes: vec![
            posthaste_domain_model::MailboxRecord {
                id: MailboxId::test("inbox"),
                name: "Inbox".to_string(),
                role: Some(MailboxRole::Inbox),
                unread_emails: 0,
                total_emails: 0,
            },
            posthaste_domain_model::MailboxRecord {
                id: MailboxId::test("all-mail"),
                name: "All Mail".to_string(),
                role: None,
                unread_emails: 0,
                total_emails: 0,
            },
        ],
        messages: Vec::new(),
        imap_mailbox_states: Vec::new(),
        imap_message_locations: Vec::new(),
        deleted_imap_message_locations: Vec::new(),
        deleted_mailbox_ids: Vec::new(),
        absence_deleted_imap_message_locations: Vec::new(),
        absence_deleted_message_ids: Vec::new(),
        deleted_message_ids: Vec::new(),
        replace_all_mailboxes: true,
        replace_all_messages: false,
        cursors: Vec::new(),
    };

    store.apply_sync_batch(&account, &batch)?;
    store.set_mailbox_role_override(
        &account,
        &MailboxId::test("all-mail"),
        Some(MailboxRole::Archive),
        None,
    )?;
    store.apply_sync_batch(&account, &batch)?;

    let mailboxes = store.list_mailboxes(&account)?;
    assert_eq!(
        mailboxes
            .iter()
            .find(|mailbox| mailbox.id.as_str() == "all-mail")
            .and_then(|mailbox| mailbox.role),
        Some(MailboxRole::Archive)
    );
    Ok(())
}

#[test]
fn mailbox_role_override_can_clear_discovered_previous_owner() -> Result<(), StoreError> {
    let root = temp_root();
    let store = DatabaseStore::open(root.join("mail.sqlite"), root.join("data"))?;
    let account = AccountId::test("primary");
    setup_source(&store, &account, "Primary")?;

    let batch = SyncBatch {
        mailboxes: vec![
            posthaste_domain_model::MailboxRecord {
                id: MailboxId::test("server-archive"),
                name: "Archive".to_string(),
                role: Some(MailboxRole::Archive),
                unread_emails: 0,
                total_emails: 0,
            },
            posthaste_domain_model::MailboxRecord {
                id: MailboxId::test("all-mail"),
                name: "All Mail".to_string(),
                role: None,
                unread_emails: 0,
                total_emails: 0,
            },
        ],
        messages: Vec::new(),
        imap_mailbox_states: Vec::new(),
        imap_message_locations: Vec::new(),
        deleted_imap_message_locations: Vec::new(),
        deleted_mailbox_ids: Vec::new(),
        absence_deleted_imap_message_locations: Vec::new(),
        absence_deleted_message_ids: Vec::new(),
        deleted_message_ids: Vec::new(),
        replace_all_mailboxes: true,
        replace_all_messages: false,
        cursors: Vec::new(),
    };

    store.apply_sync_batch(&account, &batch)?;
    store.set_mailbox_role_override(
        &account,
        &MailboxId::test("all-mail"),
        Some(MailboxRole::Archive),
        Some(&MailboxId::test("server-archive")),
    )?;
    store.apply_sync_batch(&account, &batch)?;

    let mailboxes = store.list_mailboxes(&account)?;
    assert_eq!(
        mailboxes
            .iter()
            .find(|mailbox| mailbox.id.as_str() == "server-archive")
            .and_then(|mailbox| mailbox.role),
        None
    );
    assert_eq!(
        mailboxes
            .iter()
            .find(|mailbox| mailbox.id.as_str() == "all-mail")
            .and_then(|mailbox| mailbox.role),
        Some(MailboxRole::Archive)
    );
    Ok(())
}

#[test]
fn mailbox_role_override_rejects_duplicate_role_without_clear() -> Result<(), StoreError> {
    let root = temp_root();
    let store = DatabaseStore::open(root.join("mail.sqlite"), root.join("data"))?;
    let account = AccountId::test("primary");
    setup_source(&store, &account, "Primary")?;

    store.apply_sync_batch(
        &account,
        &SyncBatch {
            mailboxes: vec![
                posthaste_domain_model::MailboxRecord {
                    id: MailboxId::test("server-archive"),
                    name: "Archive".to_string(),
                    role: Some(MailboxRole::Archive),
                    unread_emails: 0,
                    total_emails: 0,
                },
                posthaste_domain_model::MailboxRecord {
                    id: MailboxId::test("all-mail"),
                    name: "All Mail".to_string(),
                    role: None,
                    unread_emails: 0,
                    total_emails: 0,
                },
            ],
            messages: Vec::new(),
            imap_mailbox_states: Vec::new(),
            imap_message_locations: Vec::new(),
            deleted_imap_message_locations: Vec::new(),
            deleted_mailbox_ids: Vec::new(),
            absence_deleted_imap_message_locations: Vec::new(),
            absence_deleted_message_ids: Vec::new(),
            deleted_message_ids: Vec::new(),
            replace_all_mailboxes: true,
            replace_all_messages: false,
            cursors: Vec::new(),
        },
    )?;

    let error = store
        .set_mailbox_role_override(
            &account,
            &MailboxId::test("all-mail"),
            Some(MailboxRole::Archive),
            None,
        )
        .expect_err("duplicate role should be rejected");

    assert!(
        matches!(error, StoreError::Conflict(message) if message.contains(MailboxRole::Archive.as_str()))
    );
    Ok(())
}

#[test]
fn stored_unknown_mailbox_role_reads_as_none() -> Result<(), StoreError> {
    let root = temp_root();
    let db_path = root.join("mail.sqlite");
    let account = AccountId::test("primary");
    {
        let store = DatabaseStore::open(&db_path, root.join("data"))?;
        setup_source(&store, &account, "Primary")?;
        store.apply_sync_batch(
            &account,
            &SyncBatch {
                mailboxes: vec![
                    posthaste_domain_model::MailboxRecord {
                        id: MailboxId::test("inbox"),
                        name: "Inbox".to_string(),
                        role: Some(MailboxRole::Inbox),
                        unread_emails: 0,
                        total_emails: 0,
                    },
                    posthaste_domain_model::MailboxRecord {
                        id: MailboxId::test("starred"),
                        name: "Starred".to_string(),
                        role: None,
                        unread_emails: 0,
                        total_emails: 0,
                    },
                ],
                messages: Vec::new(),
                imap_mailbox_states: Vec::new(),
                imap_message_locations: Vec::new(),
                deleted_imap_message_locations: Vec::new(),
                deleted_mailbox_ids: Vec::new(),
                absence_deleted_imap_message_locations: Vec::new(),
                absence_deleted_message_ids: Vec::new(),
                deleted_message_ids: Vec::new(),
                replace_all_mailboxes: true,
                replace_all_messages: false,
                cursors: Vec::new(),
            },
        )?;
    }
    {
        // A role the old lenient sync stored verbatim from a provider.
        Connection::open(&db_path)
            .expect("raw open")
            .execute(
                "UPDATE mailbox SET role = 'important' WHERE id = 'starred'",
                [],
            )
            .expect("seed unknown role");
    }

    let store = DatabaseStore::open(&db_path, root.join("data"))?;
    let roles = store
        .list_mailboxes(&account)?
        .into_iter()
        .map(|mailbox| (mailbox.id.to_string(), mailbox.role))
        .collect::<std::collections::BTreeMap<_, _>>();

    assert_eq!(roles["starred"], None);
    assert_eq!(roles["inbox"], Some(MailboxRole::Inbox));
    Ok(())
}
