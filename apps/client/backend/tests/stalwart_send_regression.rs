//! Regression test for the send-lands-in-Drafts bug: a live-JMAP send with NO
//! prior draft whose provider submission must file into `Sent` and NEVER leave
//! a lingering copy in `Drafts`.
//!
//! Drives the REAL mail kernel pipeline (`UserEvent::Compose` + `SendEvent::Send`
//! -> `posthaste-driver` -> `posthaste-jmap::JmapAdapter` -> Stalwart) and
//! asserts that the authored entity retires cleanly onto its `Sent` copy with
//! zero notices and nothing left in `Drafts`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use posthaste_domain_model::AccountDriver;
use posthaste_driver::{Connector, Driver, DriverConfig, DriverState};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig};
use posthaste_kernel::UserEvent;
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ContentHeaders, Outcome, Port, Promises, PullError, Unsent,
};
use posthaste_send::{Event as SendEvent, When};
use posthaste_testkit::{Harness, StalwartFixture};
use posthaste_vocab::{AccountId, LocalId, MailboxRole};

const SUBJECT: &str = "send regression self-send";

struct CountingJmap {
    inner: JmapAdapter,
    pulls: Arc<AtomicU64>,
}

impl Port for CountingJmap {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        let chunk = self.inner.pull(from).await?;
        self.pulls.fetch_add(1, Ordering::SeqCst);
        Ok(chunk)
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        self.inner.execute(command).await
    }

    fn promises(&self) -> Promises {
        self.inner.promises()
    }
}

struct JmapConnector {
    config: JmapConfig,
    pulls: Arc<AtomicU64>,
}

impl Connector for JmapConnector {
    type Port = CountingJmap;

    async fn connect(&mut self) -> Result<CountingJmap, String> {
        let inner = JmapAdapter::connect(self.config.clone())
            .await
            .map_err(|err| err.to_string())?;
        Ok(CountingJmap {
            inner,
            pulls: Arc::clone(&self.pulls),
        })
    }
}

#[tokio::test]
async fn jmap_send_without_prior_draft_settles_into_sent_and_leaves_drafts_empty() {
    if std::env::var("POSTHASTE_STALWART_INTEGRATION").as_deref() != Ok("1") {
        eprintln!("skipping Stalwart integration; set POSTHASTE_STALWART_INTEGRATION=1");
        return;
    }
    let stalwart = StalwartFixture::start();
    let harness = Harness::new();
    harness.save_account(
        "jmap-stalwart",
        "Stalwart JMAP",
        AccountDriver::Jmap,
        stalwart.jmap_transport(),
    );
    let account = AccountId::test("jmap-stalwart");
    let pulls = Arc::new(AtomicU64::new(0));
    let mut cfg = JmapConfig::new(
        &stalwart.http_url,
        JmapAuth::Basic {
            username: "dev".to_string(),
            password: stalwart.password.clone(),
        },
    );
    cfg.sender_email = Some(stalwart.email());
    cfg.sender_name = Some("Dev Account".to_string());

    let (handle, _task) = Driver::spawn(
        account.clone(),
        Arc::clone(&harness.store),
        JmapConnector {
            config: cfg,
            pulls: Arc::clone(&pulls),
        },
        DriverConfig {
            sync_interval: None,
            ..DriverConfig::default()
        },
    );

    // Wait for initial pull to settle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !(pulls.load(Ordering::SeqCst) > 0 && handle.snapshot().state == DriverState::Idle) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "initial pull timed out"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Compose + Send with no prior saved draft.
    let local = LocalId::new("send-reg-1").expect("valid local id");
    handle
        .submit_user(UserEvent::Compose {
            local: local.clone(),
            content: Content {
                to: vec![format!("Dev Account <{}>", stalwart.email())],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: SUBJECT.to_string(),
                body: "sent through the live JMAP kernel adapter".to_string(),
                attachments: Vec::new(),
                headers: Box::new(ContentHeaders {
                    from: Some(format!("Dev Account <{}>", stalwart.email())),
                    in_reply_to: None,
                    references: None,
                }),
            },
        })
        .expect("compose accepted");
    handle
        .submit_user(UserEvent::Send {
            local: local.clone(),
            event: SendEvent::Send { when: When::Now },
        })
        .expect("send accepted");

    // Wait until the send executes, then pull until the Sent copy lands and
    // retires the authored message cleanly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "send did not retire cleanly; authored={:?}, notices={:?}",
            harness.store.authored_messages(&account),
            harness.store.notices(&account),
        );
        let authored = harness.store.authored_messages(&account).expect("authored");
        if authored.is_empty() && handle.snapshot().state == DriverState::Idle {
            break;
        }
        let before = pulls.load(Ordering::SeqCst);
        handle.request_pull();
        while pulls.load(Ordering::SeqCst) == before && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let notices = harness.store.notices(&account).expect("notices");
    assert!(
        notices.is_empty(),
        "send should raise no notices: {notices:?}"
    );

    let mailboxes = harness.store.view_mailboxes(&account).expect("mailboxes");
    let role_of = |mailbox_id: &posthaste_vocab::MailboxId| -> Option<MailboxRole> {
        mailboxes
            .iter()
            .find(|mb| mb.mailbox_id.as_ref() == Some(mailbox_id))
            .and_then(|mb| mb.role)
    };
    let found: Vec<_> = harness
        .messages(&account)
        .into_iter()
        .filter(|m| m.meta.subject == SUBJECT)
        .collect();
    assert!(
        !found.is_empty(),
        "the sent message must be visible in base after sync"
    );
    let mut landed_in_sent = false;
    for message in &found {
        let roles: Vec<MailboxRole> = message
            .state
            .mailboxes
            .iter()
            .filter_map(&role_of)
            .collect();
        assert!(
            !roles.contains(&MailboxRole::Drafts),
            "sent message must NOT be filed in Drafts (roles: {roles:?})"
        );
        landed_in_sent |= roles.contains(&MailboxRole::Sent);
    }
    assert!(landed_in_sent, "outgoing copy must settle into Sent");

    handle.shutdown();
}
