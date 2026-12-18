//! Shared helpers for `posthaste-testkit` integration tests.
//!
//! Each file in `tests/` is its own test binary, so shared helpers live here
//! and are pulled in via `#[path = "common/mod.rs"] mod common;`.
//!
//! The mock-Gmail suites drive the mail kernel stack directly: a [`Harness`]
//! (config repository + `KernelStore`) with an `ImapSmtp` account pointed at a
//! [`GmailImapFixture`], run by a real `posthaste-driver` loop over a real
//! `posthaste-gmail` adapter — the same pieces the app assembles.

// Each test binary compiles this module independently and uses a different
// subset of the helpers.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use posthaste_algebra::{Delta, MessageState};
use posthaste_domain_model::AccountDriver;
use posthaste_driver::{Connector, Driver, DriverConfig, DriverHandle, DriverState};
use posthaste_gmail::{GmailAdapter, GmailAuth, GmailConfig, TransportSecurity};
use posthaste_kernel::UserEvent;
use posthaste_kernel_store::KernelStore;
use posthaste_planner::UserChange;
use posthaste_port::{Checkpoint, Chunk, Command, Outcome, Port, Promises, PullError, Unsent};
use posthaste_send::SendState;
use posthaste_testkit::{GmailImapFixture, Harness, ViewMessage};
use posthaste_vocab::{AccountId, LocalId, MailboxId, MessageRef, ProviderId};

/// How long a driver may take to reach a waited-for state before the test
/// fails with a diagnostic.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// The adapter config for an account on `fixture`: plain loopback IMAP + SMTP.
/// `listing_interval` is how many delta pulls pass between complete listings
/// (the adapter's expunge reconciliation); `1` makes every pull a listing.
pub fn gmail_config(fixture: &GmailImapFixture, listing_interval: u32) -> GmailConfig {
    GmailConfig {
        imap_host: "127.0.0.1".to_string(),
        imap_port: fixture.port(),
        imap_security: TransportSecurity::Plain,
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: fixture.smtp_port(),
        smtp_security: TransportSecurity::Plain,
        sender_name: Some("Gmail Dev".to_string()),
        timeout: Duration::from_secs(5),
        send_timeout: Duration::from_secs(5),
        listing_interval,
        ..GmailConfig::gmail(fixture.username(), fixture.password(), GmailAuth::Password)
    }
}

/// A [`Port`] that counts the pulls its inner adapter completed, so a test can
/// tell "the pull I asked for has happened" apart from an earlier one.
struct CountingPort {
    inner: GmailAdapter,
    pulls: Arc<AtomicU64>,
}

impl Port for CountingPort {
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

/// Connects a real [`GmailAdapter`] to the fixture for the driver.
struct FixtureConnector {
    config: GmailConfig,
    pulls: Arc<AtomicU64>,
}

impl Connector for FixtureConnector {
    type Port = CountingPort;

    async fn connect(&mut self) -> Result<CountingPort, String> {
        let inner = GmailAdapter::connect(self.config.clone())
            .await
            .map_err(|error| error.to_string())?;
        Ok(CountingPort {
            inner,
            pulls: Arc::clone(&self.pulls),
        })
    }
}

/// One account driven by a live `posthaste-driver` loop against a fixture.
/// The loop is shut down on drop.
pub struct Account {
    pub id: AccountId,
    pub handle: DriverHandle,
    pub store: Arc<KernelStore>,
    pulls: Arc<AtomicU64>,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

/// Save an `ImapSmtp` account against the fixture, spawn its driver over a
/// real [`GmailAdapter`], and wait for the initial full pull (which lands the
/// fixture's mailboxes and messages in base). Every pull is a complete
/// listing; see [`connect_account_with`] to choose the listing interval.
pub async fn connect_account(harness: &Harness, fixture: &GmailImapFixture, id: &str) -> Account {
    connect_account_with(harness, fixture, id, 1).await
}

/// [`connect_account`] with an explicit adapter `listing_interval`.
pub async fn connect_account_with(
    harness: &Harness,
    fixture: &GmailImapFixture,
    id: &str,
    listing_interval: u32,
) -> Account {
    harness.save_account(id, id, AccountDriver::ImapSmtp, fixture.imap_transport());
    let account_id = AccountId::test(id);
    let pulls = Arc::new(AtomicU64::new(0));
    let (handle, _task) = Driver::spawn(
        account_id.clone(),
        Arc::clone(&harness.store),
        FixtureConnector {
            config: gmail_config(fixture, listing_interval),
            pulls: Arc::clone(&pulls),
        },
        DriverConfig {
            // No periodic pull: every pull in a test is one it asked for.
            sync_interval: None,
            ..DriverConfig::default()
        },
    );
    let account = Account {
        id: account_id,
        handle,
        store: Arc::clone(&harness.store),
        pulls,
    };
    account.wait_for_pull(0, "the initial pull").await;
    account
}

impl Account {
    /// One explicit pull through the live adapter, awaited until the driver
    /// has ingested it and run every claim it enabled.
    pub async fn sync(&self) {
        let before = self.pulls.load(Ordering::SeqCst);
        self.handle.request_pull();
        self.wait_for_pull(before, "a requested pull").await;
    }

    /// Waits until a pull newer than `before` completed and the driver is idle
    /// again. The driver is `Pulling` from before the pull returns until it
    /// has ingested the chunk and exhausted its claims, so `Idle` after the
    /// counter moved means all of that is done.
    async fn wait_for_pull(&self, before: u64, what: &str) {
        self.wait_until(what, || {
            self.pulls.load(Ordering::SeqCst) > before
                && self.handle.snapshot().state == DriverState::Idle
        })
        .await;
    }

    /// Commits a user event through the driver handle (one kernel `user`
    /// transaction, then a wake), expecting it to be accepted.
    pub fn submit(&self, event: UserEvent) {
        self.handle
            .submit_user(event)
            .expect("user event should be accepted");
    }

    /// Asks for `delta` on one remote message and waits until the driver has
    /// pushed it and the patch settled applied: nothing pending, in flight, or
    /// refused — the mutation-confirmed invariant.
    pub async fn change(&self, message: &ProviderId, delta: Delta) {
        self.submit(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(message.clone())],
            delta,
        }));
        self.settle_patches().await;
    }

    /// Asks to permanently delete one remote message and waits for the patch
    /// to settle applied.
    pub async fn destroy(&self, message: &ProviderId) {
        self.submit(UserEvent::Change(UserChange::Destroy {
            targets: vec![MessageRef::Remote(message.clone())],
        }));
        self.settle_patches().await;
    }

    /// Waits until the patch plane is empty and no command is in flight, then
    /// asserts the kernel raised no notice (a rejected or exhausted change
    /// leaves the plane too, but with a notice).
    pub async fn settle_patches(&self) {
        self.wait_until("every patch to settle", || {
            self.store
                .pending_patches(&self.id)
                .expect("patches should load")
                .is_empty()
                && self
                    .store
                    .journal(&self.id)
                    .expect("journal should load")
                    .is_none()
                && self.handle.snapshot().state == DriverState::Idle
        })
        .await;
        self.assert_no_notices();
    }

    /// Asserts the kernel recorded no notice for this account.
    pub fn assert_no_notices(&self) {
        let notices = self.store.notices(&self.id).expect("notices should load");
        assert!(
            notices.is_empty(),
            "no change or send may be rejected, exhausted, or uncertain: {notices:#?}"
        );
    }

    /// The send state of the authored message `local`, or `None` once it has
    /// retired from the authored plane.
    pub fn send_state(&self, local: &LocalId) -> Option<SendState> {
        self.store
            .authored_messages(&self.id)
            .expect("authored messages should load")
            .into_iter()
            .find(|authored| authored.local == *local)
            .map(|authored| authored.send)
    }

    /// Waits until the authored message `local` is in `state`.
    pub async fn wait_for_send_state(&self, local: &LocalId, state: SendState) {
        self.wait_until(&format!("{local} to become {state:?}"), || {
            self.send_state(local).as_ref() == Some(&state)
        })
        .await;
    }

    /// Polls `done` until it holds, panicking with the driver and store state
    /// if it does not within [`SETTLE_TIMEOUT`].
    pub async fn wait_until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}\n driver: {:?}\n journal: {:?}\n patches: {:#?}\n authored: {:#?}\n notices: {:#?}",
                self.handle.snapshot(),
                self.store.journal(&self.id),
                self.store.pending_patches(&self.id),
                self.store.authored_messages(&self.id),
                self.store.notices(&self.id),
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

/// The kernel `MailboxId` of a fixture mailbox. The Gmail adapter uses the
/// IMAP mailbox name as the id; this also checks base actually shows it.
pub fn mailbox_id(harness: &Harness, account: &AccountId, name: &str) -> MailboxId {
    let id = MailboxId::test(name);
    let known = harness
        .store
        .view_mailboxes(account)
        .expect("mailboxes should load");
    assert!(
        known
            .iter()
            .any(|mailbox| mailbox.mailbox_id.as_ref() == Some(&id)),
        "mailbox {name} should be discovered, got: {known:#?}"
    );
    id
}

/// The messages the kernel view currently shows in the fixture mailbox `name`.
pub fn messages_in(harness: &Harness, account: &AccountId, name: &str) -> Vec<ViewMessage> {
    harness.messages_in(account, &mailbox_id(harness, account, name))
}

/// The subjects the kernel view currently shows in the fixture mailbox `name`.
pub fn subjects_in(harness: &Harness, account: &AccountId, name: &str) -> Vec<String> {
    messages_in(harness, account, name)
        .into_iter()
        .map(|message| message.meta.subject)
        .collect()
}

/// A message state naming only mailboxes (by fixture mailbox name).
pub fn mailboxes(harness: &Harness, account: &AccountId, names: &[&str]) -> MessageState {
    MessageState {
        mailboxes: names
            .iter()
            .map(|name| mailbox_id(harness, account, name))
            .collect(),
        keywords: Default::default(),
    }
}

/// Commands the server saw while `mailbox` was selected, matching `needle`.
pub fn commands_in(commands: &[String], mailbox: &str, needle: &str) -> Vec<usize> {
    commands
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with(&format!("{mailbox}: ")) && line.contains(needle))
        .map(|(index, _)| index)
        .collect()
}

/// No mailbox-wide expunge anywhere on the wire: plain `EXPUNGE` (RFC 4315
/// footgun — removes other clients' `\Deleted` messages too) and `CLOSE` are
/// both forbidden; only the UID-scoped `UID EXPUNGE` may appear.
pub fn assert_no_mailbox_wide_expunge(commands: &[String]) {
    for line in commands {
        assert!(
            !line.contains("EXPUNGE") || line.contains("UID EXPUNGE"),
            "plain EXPUNGE must never be issued, got: {line}"
        );
        assert!(
            !line.contains(" CLOSE"),
            "CLOSE-based expunge must never be issued, got: {line}"
        );
    }
}
