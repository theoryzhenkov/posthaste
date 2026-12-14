// v7: legacy non-canonical keyword rows are rewritten once on open, so the
// list read, the tag list and the keyword SQL filter all see the same set.
use super::*;
use posthaste_domain_model::Keyword;
use posthaste_domain_service::{MessageListStore, SmartMailboxStore, TagReadStore};

fn keyword_condition(value: &str) -> MailQueryRule {
    MailQueryRule {
        root: MailQueryGroup {
            operator: MailQueryGroupOperator::All,
            negated: false,
            nodes: vec![MailQueryRuleNode::Condition(MailQueryCondition {
                field: MailQueryField::Keyword,
                operator: MailQueryOperator::Equals,
                negated: false,
                value: MailQueryValue::String(value.to_string()),
            })],
        },
    }
}

#[test]
fn legacy_keyword_rows_are_canonical_after_migration() -> Result<(), StoreError> {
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
                sample_message("m-1", "inbox", None),
                sample_message("m-2", "inbox", None),
            ],
            "seed",
        )?;
    }
    {
        // Rewind to v6 and write rows the old code could have stored. m-1
        // loses its only valid `$seen` row (so it must come out unread); m-2
        // gains `Work` next to an existing lowercase `work`, which must merge.
        let connection = Connection::open(&db_path).expect("raw open");
        connection
            .execute_batch(
                "DELETE FROM message_keyword;
                 INSERT INTO message_keyword (account_id, message_id, keyword) VALUES
                   ('primary', 'm-1', 'Work'),
                   ('primary', 'm-1', '$Junk'),
                   ('primary', 'm-1', 'Project X'),
                   ('primary', 'm-1', ''),
                   ('primary', 'm-2', '$seen'),
                   ('primary', 'm-2', '$Flagged'),
                   ('primary', 'm-2', 'work'),
                   ('primary', 'm-2', 'Work');
                 UPDATE message SET is_read = 1, is_flagged = 0;
                 PRAGMA user_version = 6;",
            )
            .expect("seed legacy rows");
    }

    let store = DatabaseStore::open(&db_path, root.join("data"))?;

    let listed = store.list_messages(&account, None)?;
    let keywords = |id: &str| {
        listed
            .iter()
            .find(|message| message.id.as_str() == id)
            .map(|message| message.keywords.clone())
            .expect("message listed")
    };
    assert_eq!(keywords("m-1"), Keyword::test_set(["$junk", "work"]));
    assert_eq!(
        keywords("m-2"),
        Keyword::test_set(["$flagged", "$seen", "work"])
    );
    let flags = |id: &str| {
        let message = listed.iter().find(|m| m.id.as_str() == id).expect("listed");
        (message.is_read, message.is_flagged)
    };
    assert_eq!(flags("m-1"), (false, false));
    assert_eq!(flags("m-2"), (true, true));

    let tags = store.list_tags(&account)?;
    assert_eq!(
        tags,
        vec![TagSummary {
            name: "work".to_string(),
            unread_messages: 1,
            total_messages: 2,
        }]
    );

    for (value, expected) in [("work", 2), ("WORK", 2), ("$junk", 1), ("Project X", 0)] {
        let matched = store.query_messages_by_rule(&keyword_condition(value))?;
        assert_eq!(matched.len(), expected, "keyword filter {value:?}");
    }
    Ok(())
}

#[test]
fn a_tag_query_matches_a_system_keyword_regardless_of_case() -> Result<(), StoreError> {
    let root = temp_root();
    let store = DatabaseStore::open(root.join("mail.sqlite"), root.join("data"))?;
    let account = AccountId::test("primary");
    setup_source(&store, &account, "Primary")?;
    seed_messages(
        &store,
        &account,
        vec![sample_message("seen-one", "inbox", None)],
        "seed",
    )?;

    let rule = posthaste_query_grammar::parse_query("tag:$Seen").map_err(StoreError::Failure)?;
    let matched = store.query_messages_by_rule(&rule)?;

    assert_eq!(matched.len(), 1);
    Ok(())
}
