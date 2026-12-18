//! Live-Stalwart multi-replica convergence and send-path gate test.
//!
//! Runs two independent mail-kernel replicas (`JmapAdapter` + `Driver` +
//! `KernelStore`) against one live Stalwart server and asserts:
//! - Initial sync equivalence and repeated-sync idempotency
//! - Net-delta keyword mutations (`+$flagged`, `-$seen`) converge identically
//! - Net-delta mailbox moves (`+archive`, `-inbox`) converge identically
//! - Permanent destroy converges identically
//! - JMAP self-send (no prior draft) files into `Sent`, NEVER `Drafts`, and
//!   retires the authored row on the sender while appearing in `Sent` on the
//!   peer replica
//! - Plain SMTP delivery (`StalwartFixture::inject`) lands in `Inbox` (NEVER
//!   `Drafts`) and converges identically across both replicas
//!
//! Gated behind `POSTHASTE_STALWART_INTEGRATION=1` (exercised by CI's
//! `send-path-gate` job).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use posthaste_algebra::{Delta, MessageState};
use posthaste_domain_model::AccountDriver;
use posthaste_driver::{Connector, Driver, DriverConfig, DriverHandle, DriverState};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig};
use posthaste_kernel::UserEvent;
use posthaste_kernel_store::KernelStore;
use posthaste_planner::UserChange;
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ContentHeaders, Outcome, Port, Promises, PullError, Unsent,
};
use posthaste_send::{Event as SendEvent, When};
use posthaste_testkit::{Harness, StalwartFixture, ViewMessage};
use posthaste_vocab::{AccountId, Keyword, LocalId, MailboxId, MailboxRole, MessageRef};

const TIMEOUT: Duration = Duration::from_secs(25);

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

struct Replica {
    id: AccountId,
    handle: DriverHandle,
    store: Arc<KernelStore>,
    pulls: Arc<AtomicU64>,
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

impl Replica {
    async fn spawn(harness: &Harness, stalwart: &StalwartFixture, id: &str) -> Self {
        harness.save_account(id, id, AccountDriver::Jmap, stalwart.jmap_transport());
        let account_id = AccountId::test(id);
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
            account_id.clone(),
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
        let replica = Self {
            id: account_id,
            handle,
            store: Arc::clone(&harness.store),
            pulls,
        };
        replica.wait_pull_past(0).await;
        replica
    }

    async fn sync(&self) {
        let before = self.pulls.load(Ordering::SeqCst);
        self.handle.request_pull();
        self.wait_pull_past(before).await;
    }

    async fn wait_pull_past(&self, before: u64) {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while !(self.pulls.load(Ordering::SeqCst) > before
            && self.handle.snapshot().state == DriverState::Idle)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for pull on {}",
                self.id
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn settle_patches(&self) {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while !(self
            .store
            .pending_patches(&self.id)
            .expect("patches")
            .is_empty()
            && self.store.journal(&self.id).expect("journal").is_none()
            && self.handle.snapshot().state == DriverState::Idle)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out settling patches on {}",
                self.id
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let notices = self.store.notices(&self.id).expect("notices");
        assert!(
            notices.is_empty(),
            "unexpected notices on {}: {notices:?}",
            self.id
        );
    }

    fn mailbox_by_role(&self, role: MailboxRole) -> MailboxId {
        self.store
            .view_mailboxes(&self.id)
            .expect("mailboxes")
            .into_iter()
            .find(|mb| mb.role == Some(role))
            .and_then(|mb| mb.mailbox_id)
            .unwrap_or_else(|| panic!("missing mailbox with role {role:?}"))
    }

    fn role_map(&self) -> BTreeMap<MailboxId, String> {
        self.store
            .view_mailboxes(&self.id)
            .expect("mailboxes")
            .into_iter()
            .filter_map(|mb| {
                let id = mb.mailbox_id?;
                let label = mb
                    .role
                    .map_or_else(|| mb.name.to_lowercase(), |r| r.as_str().to_string());
                Some((id, label))
            })
            .collect()
    }

    fn messages(&self, harness: &Harness) -> Vec<ViewMessage> {
        harness.messages(&self.id)
    }

    fn normalized(&self, harness: &Harness) -> Vec<String> {
        let roles = self.role_map();
        let mut lines: Vec<String> = self
            .messages(harness)
            .into_iter()
            .map(|m| {
                let mut mbs: Vec<String> = m
                    .state
                    .mailboxes
                    .iter()
                    .map(|id| roles.get(id).cloned().unwrap_or_else(|| id.to_string()))
                    .collect();
                mbs.sort();
                let seen = m.state.keywords.contains(&Keyword::SEEN);
                let flagged = m.state.keywords.contains(&Keyword::FLAGGED);
                format!(
                    "{}\0{}\0{}\0{}\0{}",
                    m.meta.subject,
                    m.meta.from.first().cloned().unwrap_or_default(),
                    seen,
                    flagged,
                    mbs.join(","),
                )
            })
            .collect();
        lines.sort();
        lines
    }

    fn roles_for_subject(&self, harness: &Harness, subject: &str) -> BTreeSet<String> {
        let roles = self.role_map();
        self.messages(harness)
            .into_iter()
            .filter(|m| m.meta.subject == subject)
            .flat_map(|m| m.state.mailboxes.into_iter())
            .map(|id| roles.get(&id).cloned().unwrap_or_else(|| id.to_string()))
            .collect()
    }

    fn find_subject(&self, harness: &Harness, subject: &str) -> Option<ViewMessage> {
        self.messages(harness)
            .into_iter()
            .find(|m| m.meta.subject == subject)
    }
}

#[tokio::test]
async fn stalwart_jmap_replicas_converge_across_mutations_and_sends() {
    if std::env::var("POSTHASTE_STALWART_INTEGRATION").as_deref() != Ok("1") {
        eprintln!("skipping Stalwart integration; set POSTHASTE_STALWART_INTEGRATION=1");
        return;
    }

    let stalwart = StalwartFixture::start();
    let harness = Harness::new();
    let a = Replica::spawn(&harness, &stalwart, "jmap-a").await;
    let b = Replica::spawn(&harness, &stalwart, "jmap-b").await;

    // 1. Initial sync equivalence & idempotency.
    let initial_a = a.normalized(&harness);
    assert!(
        initial_a.len() >= 8,
        "fixture should contain enough messages across roles, got {}",
        initial_a.len()
    );
    assert_eq!(initial_a, b.normalized(&harness));
    a.sync().await;
    b.sync().await;
    assert_eq!(initial_a, a.normalized(&harness));
    assert_eq!(initial_a, b.normalized(&harness));

    // 2. Keyword delta (+$flagged, -$seen) on A converges identically on B.
    let welcome = a
        .find_subject(&harness, "Welcome to the Posthaste sandbox")
        .expect("welcome message");
    let welcome_id = welcome.id.clone();
    a.handle
        .submit_user(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(welcome_id.clone())],
            delta: Delta::new(
                MessageState {
                    mailboxes: BTreeSet::new(),
                    keywords: BTreeSet::from([Keyword::FLAGGED]),
                },
                MessageState {
                    mailboxes: BTreeSet::new(),
                    keywords: BTreeSet::from([Keyword::SEEN]),
                },
            )
            .expect("disjoint delta"),
        }))
        .expect("flag delta accepted");
    a.settle_patches().await;
    a.sync().await;
    b.sync().await;

    let welcome_b = b
        .find_subject(&harness, "Welcome to the Posthaste sandbox")
        .expect("welcome on B");
    assert!(welcome_b.state.keywords.contains(&Keyword::FLAGGED));
    assert!(!welcome_b.state.keywords.contains(&Keyword::SEEN));
    assert_eq!(a.normalized(&harness), b.normalized(&harness));

    // 3. Net-delta mailbox move (+archive, -inbox) on A converges identically on B.
    let inbox_id = a.mailbox_by_role(MailboxRole::Inbox);
    let archive_id = a.mailbox_by_role(MailboxRole::Archive);
    a.handle
        .submit_user(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(welcome_id)],
            delta: Delta::new(
                MessageState {
                    mailboxes: BTreeSet::from([archive_id]),
                    keywords: BTreeSet::new(),
                },
                MessageState {
                    mailboxes: BTreeSet::from([inbox_id]),
                    keywords: BTreeSet::new(),
                },
            )
            .expect("disjoint delta"),
        }))
        .expect("move delta accepted");
    a.settle_patches().await;
    a.sync().await;
    b.sync().await;
    assert_eq!(
        b.roles_for_subject(&harness, "Welcome to the Posthaste sandbox"),
        BTreeSet::from(["archive".to_string()])
    );
    assert_eq!(a.normalized(&harness), b.normalized(&harness));

    // 4. Destroy on A converges identically on B.
    let doomed = a
        .find_subject(&harness, "Build failure on obsolete branch")
        .expect("trash fixture message");
    a.handle
        .submit_user(UserEvent::Change(UserChange::Destroy {
            targets: vec![MessageRef::Remote(doomed.id)],
        }))
        .expect("destroy accepted");
    a.settle_patches().await;
    a.sync().await;
    b.sync().await;
    assert!(a
        .find_subject(&harness, "Build failure on obsolete branch")
        .is_none());
    assert!(b
        .find_subject(&harness, "Build failure on obsolete branch")
        .is_none());
    assert_eq!(a.normalized(&harness), b.normalized(&harness));

    // 5. JMAP self-send (no prior draft) files into Sent (NEVER Drafts) and
    //    retires the authored entity cleanly.
    let local = LocalId::new("parity-jmap-send-1").expect("local id");
    a.handle
        .submit_user(UserEvent::Compose {
            local: local.clone(),
            content: Content {
                to: vec![format!("Dev Account <{}>", stalwart.email())],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "JMAP parity self-send".to_string(),
                body: "Sent through the JMAP kernel adapter.".to_string(),
                attachments: Vec::new(),
                headers: Box::new(ContentHeaders {
                    from: Some(format!("Dev Account <{}>", stalwart.email())),
                    in_reply_to: None,
                    references: None,
                }),
            },
        })
        .expect("compose accepted");
    a.handle
        .submit_user(UserEvent::Send {
            local,
            event: SendEvent::Send { when: When::Now },
        })
        .expect("send accepted");

    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "JMAP self-send did not settle and converge"
        );
        a.sync().await;
        b.sync().await;
        let a_retired = harness
            .store
            .authored_messages(&a.id)
            .expect("authored")
            .is_empty();
        let b_roles = b.roles_for_subject(&harness, "JMAP parity self-send");
        if a_retired && b_roles.contains("sent") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let jmap_roles = b.roles_for_subject(&harness, "JMAP parity self-send");
    assert!(jmap_roles.contains("sent"), "expected Sent: {jmap_roles:?}");
    assert!(
        !jmap_roles.contains("drafts"),
        "must not linger in Drafts: {jmap_roles:?}"
    );
    assert_eq!(a.normalized(&harness), b.normalized(&harness));

    // 6. Plain SMTP self-delivery via StalwartFixture::inject lands in Inbox
    //    (NEVER Drafts) and converges across both replicas.
    stalwart.inject(1).await;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "SMTP injected message did not arrive in Inbox"
        );
        a.sync().await;
        b.sync().await;
        if b.roles_for_subject(&harness, "Injected message 0")
            .contains("inbox")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let smtp_roles = b.roles_for_subject(&harness, "Injected message 0");
    assert!(
        smtp_roles.contains("inbox"),
        "expected Inbox: {smtp_roles:?}"
    );
    assert!(
        !smtp_roles.contains("drafts"),
        "must not land in Drafts: {smtp_roles:?}"
    );
    assert_eq!(a.normalized(&harness), b.normalized(&harness));
}
