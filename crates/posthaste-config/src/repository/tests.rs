use super::*;
use posthaste_domain_model::Timestamp;
use std::fs;

use posthaste_domain_model::{AccountId, AccountSettings, AppSettings};
use posthaste_domain_service::ConfigRepository;

use crate::test_support::temp_root;

fn mock_source(id: &str, name: &str) -> AccountSettings {
    AccountSettings {
        id: AccountId::test(id),
        name: name.to_string(),
        full_name: None,
        signature: None,
        email_patterns: Vec::new(),
        driver: posthaste_domain_model::AccountDriver::Mock,
        enabled: true,
        appearance: None,
        transport: Default::default(),
        created_at: Timestamp::test("2026-03-31T00:00:00Z"),
        updated_at: Timestamp::test("2026-03-31T00:00:00Z"),
    }
}

#[test]
fn empty_config_root_creates_empty_snapshot() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    let snapshot = repo.load_snapshot().unwrap();

    assert!(snapshot.sources.is_empty());
    assert!(snapshot.smart_mailboxes.is_empty());
    assert_eq!(snapshot.app_settings, AppSettings::default());
}

#[test]
fn initialize_defaults_creates_smart_mailbox_files() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.initialize_defaults().unwrap();

    assert!(root.join("app.toml").exists());
    assert!(root.join("smart-mailboxes/default-inbox.toml").exists());
    assert!(root.join("smart-mailboxes/default-all-mail.toml").exists());

    let snapshot = repo.load_snapshot().unwrap();
    assert_eq!(snapshot.smart_mailboxes.len(), 7);
}

#[test]
fn source_crud_round_trips() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    let source = AccountSettings {
        id: AccountId::test("test"),
        name: "Test".to_string(),
        full_name: None,
        signature: None,
        email_patterns: Vec::new(),
        driver: posthaste_domain_model::AccountDriver::Mock,
        enabled: true,
        appearance: None,
        transport: Default::default(),
        created_at: Timestamp::test("2026-03-31T00:00:00Z"),
        updated_at: Timestamp::test("2026-03-31T00:00:00Z"),
    };

    repo.save_source(&source).unwrap();
    assert!(root.join("sources/test.toml").exists());

    let loaded = repo.get_source(&AccountId::test("test")).unwrap().unwrap();
    assert_eq!(loaded.name, "Test");

    repo.delete_source(&AccountId::test("test")).unwrap();
    assert!(!root.join("sources/test.toml").exists());
    assert!(repo.get_source(&AccountId::test("test")).unwrap().is_none());
}

#[test]
fn insert_source_rejects_duplicate_without_overwriting() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    let source = AccountSettings {
        id: AccountId::test("test"),
        name: "Test".to_string(),
        full_name: None,
        signature: None,
        email_patterns: Vec::new(),
        driver: posthaste_domain_model::AccountDriver::Mock,
        enabled: true,
        appearance: None,
        transport: Default::default(),
        created_at: Timestamp::test("2026-03-31T00:00:00Z"),
        updated_at: Timestamp::test("2026-03-31T00:00:00Z"),
    };
    repo.insert_source(&source).unwrap();

    let mut duplicate = source;
    duplicate.name = "Updated".to_string();
    let error = repo
        .insert_source(&duplicate)
        .expect_err("duplicate source insert should fail");

    assert!(matches!(error, ConfigError::Conflict(_)));
    let loaded = repo.get_source(&AccountId::test("test")).unwrap().unwrap();
    assert_eq!(loaded.name, "Test");
}

// spec: docs/authority-server/L1#config-snapshot-validation
#[test]
fn reload_rejects_semantic_validation_errors_and_preserves_snapshot() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.save_source(&mock_source("primary", "Primary"))
        .unwrap();

    fs::write(
        root.join("app.toml"),
        "schema_version = 1\ndefault_source_id = \"missing\"\n",
    )
    .unwrap();
    fs::write(
        root.join("sources/broken.toml"),
        r#"
id = "broken"
name = " "
driver = "mock"
enabled = true
"#,
    )
    .unwrap();

    let error = repo
        .reload()
        .expect_err("semantic validation errors should reject reload")
        .to_string();

    assert!(
        error.contains("default account 'missing' does not exist"),
        "error should mention dangling default account: {error}"
    );
    assert!(
        error.contains("account name is required"),
        "error should mention invalid source: {error}"
    );
    let snapshot = repo.load_snapshot().unwrap();
    assert_eq!(snapshot.sources, vec![mock_source("primary", "Primary")]);
    assert_eq!(snapshot.app_settings.default_account_id, None);
}

#[test]
fn unsafe_file_id_is_rejected() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    let bad_content = r#"
id = "bad..id"
name = "Test"
driver = "mock"
enabled = true
"#;
    fs::write(root.join("sources/bad..id.toml"), bad_content).unwrap();

    let error = repo
        .reload()
        .expect_err("unsafe ids should reject config reload")
        .to_string();
    assert!(
        error.contains("unsafe characters"),
        "error should mention unsafe id: {error}"
    );
}

#[test]
fn filename_id_mismatch_is_rejected() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    // Write a source file with mismatched filename/id
    let bad_content = r#"
id = "real-id"
name = "Test"
driver = "mock"
enabled = true
"#;
    fs::write(root.join("sources/wrong-name.toml"), bad_content).unwrap();

    let result = repo.reload();
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("wrong-name"),
        "error should mention filename: {err}"
    );
    assert!(err.contains("real-id"), "error should mention id: {err}");
}

#[test]
fn reload_detects_added_source() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    // Externally write a source file
    let content = r#"
id = "new-source"
name = "New Source"
driver = "mock"
enabled = true
"#;
    fs::write(root.join("sources/new-source.toml"), content).unwrap();

    let diff = repo.reload().unwrap();
    assert_eq!(diff.added_sources, vec![AccountId::test("new-source")]);
    assert!(diff.removed_sources.is_empty());
    assert!(diff.changed_sources.is_empty());
}

#[test]
fn malformed_app_toml_is_rejected() {
    let root = temp_root();
    fs::write(root.join("app.toml"), "not = [valid").unwrap();

    let err = match TomlConfigRepository::open(&*root) {
        Ok(_) => panic!("repository open should fail for malformed app.toml"),
        Err(err) => err.to_string(),
    };

    assert!(err.contains("app.toml"), "error should mention file: {err}");
}

#[test]
fn smart_mailbox_crud_round_trips() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();

    let mailbox = default_smart_mailboxes().into_iter().next().unwrap();
    repo.save_smart_mailbox(&mailbox).unwrap();

    let loaded = repo.get_smart_mailbox(&mailbox.id).unwrap().unwrap();
    assert_eq!(loaded.name, mailbox.name);
    assert_eq!(loaded.rule, mailbox.rule);

    repo.delete_smart_mailbox(&mailbox.id).unwrap();
    assert!(repo.get_smart_mailbox(&mailbox.id).unwrap().is_none());
}

#[test]
fn save_source_preserves_user_comments_across_a_resave() {
    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.save_source(&mock_source("acct", "First")).unwrap();

    // A user (or an LLM) hand-edits the source file with a comment.
    let path = root.join("sources/acct.toml");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("# my account notes\n{original}")).unwrap();

    // A UI save (rename) must not clobber the comment (lossless write).
    repo.save_source(&mock_source("acct", "Renamed")).unwrap();

    let after = fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("# my account notes"),
        "comment dropped:\n{after}"
    );
    assert!(after.contains("Renamed"), "rename not applied:\n{after}");
    assert!(
        !after.contains("\"First\""),
        "stale name lingered:\n{after}"
    );

    // And it still round-trips with no data loss.
    let loaded = repo.get_source(&AccountId::test("acct")).unwrap().unwrap();
    assert_eq!(loaded.name, "Renamed");
}

#[test]
fn open_accepts_a_legacy_automation_tag_that_is_not_a_keyword() {
    // A tag written before keywords were validated ("Project X" has a space)
    // must not stop the backend from starting; the strict check is on save.
    let root = temp_root();
    fs::write(
        root.join("app.toml"),
        r#"
schema_version = 1

[[automations]]
id = "legacy-tag"
name = "Legacy tag"
triggers = ["message_arrived"]

[automations.condition]
operator = "all"

[[automations.actions]]
kind = "apply_tag"
tag = "Project X"
"#,
    )
    .unwrap();

    let repo = TomlConfigRepository::open(&*root).expect("a legacy tag must not fail open");

    let rules = repo.load_snapshot().unwrap().app_settings.automation_rules;
    assert_eq!(rules.len(), 1);
}

/// Collects formatted tracing output so a test can assert a warning fired.
#[derive(Clone, Default)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn unknown_smart_mailbox_role_loads_as_none_with_a_warning() {
    use tracing_subscriber::util::SubscriberInitExt;

    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.initialize_defaults().unwrap();
    fs::write(
        root.join("smart-mailboxes/legacy-view.toml"),
        "id = \"legacy-view\"\nname = \"Legacy\"\nrole = \"important\"\n\n[rule]\n",
    )
    .unwrap();

    let logs = LogBuffer::default();
    let guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let snapshot = TomlConfigRepository::open(&*root)
        .expect("an unknown role must not fail config load")
        .load_snapshot()
        .unwrap();
    drop(guard);

    let legacy = snapshot
        .smart_mailboxes
        .iter()
        .find(|mailbox| mailbox.id.as_str() == "legacy-view")
        .expect("the file still loads");
    assert_eq!(legacy.role, None);
    // The other files are unaffected.
    assert_eq!(snapshot.smart_mailboxes.len(), 8);
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("config.smart_mailbox.role_unknown") && output.contains("important"),
        "expected a role warning, got: {output}"
    );
}

#[test]
fn unknown_mailbox_role_rule_value_loads_with_a_warning() {
    use tracing_subscriber::util::SubscriberInitExt;

    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.initialize_defaults().unwrap();
    fs::write(
        root.join("smart-mailboxes/legacy-rule.toml"),
        "id = \"legacy-rule\"\nname = \"Legacy\"\n\n[rule]\n\n[[rule.nodes]]\n\
         type = \"condition\"\nfield = \"mailbox_role\"\noperator = \"equals\"\n\
         value = \"important\"\n",
    )
    .unwrap();

    let logs = LogBuffer::default();
    let guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let snapshot = TomlConfigRepository::open(&*root)
        .expect("an unknown role value must not fail config load")
        .load_snapshot()
        .unwrap();
    drop(guard);

    let legacy = snapshot
        .smart_mailboxes
        .iter()
        .find(|mailbox| mailbox.id.as_str() == "legacy-rule")
        .expect("the file still loads");
    assert_eq!(legacy.rule.root.nodes.len(), 1, "the condition is kept");
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("config.smart_mailbox.role_unknown") && output.contains("important"),
        "expected a role warning, got: {output}"
    );
}

#[test]
fn invalid_smart_mailbox_timestamp_loads_as_epoch_with_a_warning() {
    use tracing_subscriber::util::SubscriberInitExt;

    let root = temp_root();
    let repo = TomlConfigRepository::open(&*root).unwrap();
    repo.initialize_defaults().unwrap();
    fs::write(
        root.join("smart-mailboxes/bad-stamp.toml"),
        "id = \"bad-stamp\"\nname = \"Stamp\"\ncreated_at = \"yesterday\"\n\
         updated_at = \"2026-03-31T02:00:00+02:00\"\n\n[rule]\n",
    )
    .unwrap();

    let logs = LogBuffer::default();
    let guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let snapshot = TomlConfigRepository::open(&*root)
        .expect("an invalid timestamp must not fail config load")
        .load_snapshot()
        .unwrap();
    drop(guard);

    let stamped = snapshot
        .smart_mailboxes
        .iter()
        .find(|mailbox| mailbox.id.as_str() == "bad-stamp")
        .expect("the file still loads");
    assert_eq!(stamped.created_at, Timestamp::UNIX_EPOCH);
    assert_eq!(stamped.updated_at.to_string(), "2026-03-31T00:00:00.000Z");
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("config.timestamp.invalid") && output.contains("yesterday"),
        "expected a timestamp warning, got: {output}"
    );
}
