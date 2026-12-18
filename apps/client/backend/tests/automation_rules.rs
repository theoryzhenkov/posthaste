//! End-to-end tests for automation rules and durable backfill jobs through the
//! real mail-kernel backend (`AppState` + HTTP `/api/command` & `/api/query` +
//! `Mock` driver).

use std::sync::Arc;
use std::time::Duration;

use posthaste_client_backend::{serve, AppPaths, AppState, BuildOptions, ServerHandle};
use posthaste_config::SecretStore;
use posthaste_domain_model::{
    AccountDriver, AccountId, AccountSettings, AccountTransportSettings, SecretRef,
    SecretStoreError, Timestamp,
};
use serde_json::{json, Value};

struct NoopSecretStore;

impl SecretStore for NoopSecretStore {
    fn resolve(&self, _secret_ref: &SecretRef) -> Result<String, SecretStoreError> {
        Err(SecretStoreError::Unavailable("test".to_string()))
    }
    fn save(&self, _secret_ref: &SecretRef, _value: &str) -> Result<(), SecretStoreError> {
        Ok(())
    }
    fn update(&self, _secret_ref: &SecretRef, _value: &str) -> Result<(), SecretStoreError> {
        Ok(())
    }
    fn delete(&self, _secret_ref: &SecretRef) -> Result<(), SecretStoreError> {
        Ok(())
    }
}

struct Server {
    state: AppState,
    server: ServerHandle,
    token: String,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn spawn(account_ids: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::with_roots(dir.path().join("config"), dir.path().join("state"));
        let mut options = BuildOptions::at(paths);
        options.secret_store = Some(Arc::new(NoopSecretStore));
        let state = AppState::assemble(options).await.expect("assemble backend");
        for id in account_ids {
            let account = AccountSettings {
                id: AccountId::test(*id),
                name: (*id).to_string(),
                full_name: Some((*id).to_string()),
                signature: None,
                email_patterns: vec![format!("{id}@example.test")],
                driver: AccountDriver::Mock,
                enabled: true,
                appearance: None,
                transport: AccountTransportSettings::default(),
                created_at: Timestamp::UNIX_EPOCH,
                updated_at: Timestamp::UNIX_EPOCH,
            };
            state
                .config
                .save_source(&account)
                .expect("save mock account");
            state.supervisor.start_account(&account).await;
        }
        let token = "automation-test-token".to_string();
        let server = serve(state.clone(), 0, token.clone())
            .await
            .expect("bind server");
        let srv = Self {
            state,
            server,
            token,
            http: reqwest::Client::new(),
            _dir: dir,
        };
        // Wait for initial sync to populate seeded mock messages on every account.
        for id in account_ids {
            srv.wait_until("initial mock sync", || async {
                let rows = srv.mail_list(id).await;
                !rows.is_empty()
            })
            .await;
        }
        srv
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let res = self
            .http
            .post(format!("http://{}{path}", self.server.addr))
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("HTTP request");
        let status = res.status();
        let text = res.text().await.expect("body");
        assert!(status.is_success(), "{path} failed ({status}): {text}");
        serde_json::from_str(&text).expect("JSON response")
    }

    async fn query(&self, query: Value) -> Value {
        self.post("/api/query", query).await["data"].clone()
    }

    async fn command(&self, id: &str, command: Value) -> Value {
        self.post("/api/command", json!({ "id": id, "command": command }))
            .await
    }

    async fn mail_list(&self, account_id: &str) -> Vec<Value> {
        self.query(json!({ "mailList": { "accountId": account_id, "limit": 50 } }))
            .await["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn find_message(&self, account_id: &str, message_id: &str) -> Value {
        self.mail_list(account_id)
            .await
            .into_iter()
            .find(|row| row["id"].as_str() == Some(message_id))
            .unwrap_or_else(|| panic!("message {message_id} missing on {account_id}"))
    }

    async fn wait_until<F, Fut>(&self, what: &str, mut pred: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !pred().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn apply_rules(&self, cmd_id: &str, rules: Value, force_backfill: bool) {
        let mut settings = self.query(json!({ "appSettings": {} })).await["settings"].clone();
        settings["automationRules"] = rules;
        self.command(
            cmd_id,
            json!({
                "updateSettings": {
                    "settings": settings,
                    "forceBackfill": force_backfill,
                }
            }),
        )
        .await;
    }

    async fn shutdown(self) {
        self.server.abort();
        self.state.shutdown().await;
    }
}

fn rule_json(id: &str, conditions: Value, actions: Value) -> Value {
    json!({
        "id": id,
        "name": id,
        "enabled": true,
        "triggers": ["messageArrived"],
        "backfill": true,
        "condition": {
            "root": {
                "operator": "all",
                "negated": false,
                "nodes": conditions,
            }
        },
        "actions": actions,
    })
}

fn cond(field: &str, operator: &str, value: Value) -> Value {
    json!({
        "type": "condition",
        "field": field,
        "operator": operator,
        "negated": false,
        "value": value,
    })
}

#[tokio::test]
async fn global_rule_applies_only_to_matching_account() {
    let srv = Server::spawn(&["primary", "secondary"]).await;

    srv.apply_rules(
        "cmd-rule-scope",
        json!([rule_json(
            "tag-alice-primary",
            json!([
                cond("sourceId", "equals", json!("primary")),
                cond("fromEmail", "contains", json!("alice@example.com")),
            ]),
            json!([{ "kind": "applyTag", "tag": "vip" }]),
        )]),
        true,
    )
    .await;

    srv.wait_until("primary em-001 tagged vip", || async {
        let row = srv.find_message("primary", "em-001").await;
        row["keywords"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|kw| kw.as_str() == Some("vip"))
    })
    .await;

    let secondary_row = srv.find_message("secondary", "em-001").await;
    let secondary_has_vip = secondary_row["keywords"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|kw| kw.as_str() == Some("vip"));
    assert!(
        !secondary_has_vip,
        "secondary account must not match source=primary rule"
    );

    srv.shutdown().await;
}

#[tokio::test]
async fn keyword_and_move_actions_apply_via_backfill_and_force_reset() {
    let srv = Server::spawn(&["primary"]).await;

    // em-002 in MockState starts unread in [mb-inbox, mb-archive] (from marcus@example.com).
    srv.apply_rules(
        "cmd-rule-actions-1",
        json!([rule_json(
            "marcus-triage",
            json!([
                cond("mailboxRole", "equals", json!("inbox")),
                cond("fromEmail", "contains", json!("marcus@example.com")),
            ]),
            json!([
                { "kind": "markRead" },
                { "kind": "flag" },
                { "kind": "applyTag", "tag": "staffing" },
                { "kind": "moveToMailbox", "mailboxId": "mb-archive" },
            ]),
        ),]),
        true,
    )
    .await;

    srv.wait_until("em-002 triaged by rule", || async {
        let row = srv.find_message("primary", "em-002").await;
        let kws: Vec<&str> = row["keywords"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mbs: Vec<&str> = row["mailboxIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        kws.contains(&"$seen")
            && kws.contains(&"$flagged")
            && kws.contains(&"staffing")
            && mbs == vec!["mb-archive"]
    })
    .await;

    // Now test removal actions (removeTag, unflag, markUnread) via forceBackfill.
    srv.apply_rules(
        "cmd-rule-actions-2",
        json!([rule_json(
            "marcus-undo",
            json!([cond("fromEmail", "contains", json!("marcus@example.com"))]),
            json!([
                { "kind": "removeTag", "tag": "staffing" },
                { "kind": "unflag" },
                { "kind": "markUnread" },
            ]),
        ),]),
        true,
    )
    .await;

    srv.wait_until("em-002 reversed by second rule", || async {
        let row = srv.find_message("primary", "em-002").await;
        let kws: Vec<&str> = row["keywords"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        !kws.contains(&"$seen") && !kws.contains(&"$flagged") && !kws.contains(&"staffing")
    })
    .await;

    srv.shutdown().await;
}
