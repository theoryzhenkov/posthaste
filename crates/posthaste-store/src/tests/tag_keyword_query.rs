// A `tag:` query matches a system keyword regardless of the case it is typed in.
use super::*;
use posthaste_domain_service::SmartMailboxStore;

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
