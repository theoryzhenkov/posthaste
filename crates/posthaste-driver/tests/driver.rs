use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use posthaste_algebra::{CompleteIdSet, Delta, Fact, MessageState, RemoveAbsent, Version};
use posthaste_driver::{Connector, Driver, DriverConfig, DriverState};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig};
use posthaste_kernel::UserEvent;
use posthaste_kernel_store::{KernelStore, UserError};
use posthaste_planner::mailbox::MailboxOp;
use posthaste_planner::UserChange;
use posthaste_port::{
    Checkpoint, Chunk, Command, Content, ItemOutcome, Listing, MailboxMeta, MailboxOutcome,
    MessageMeta, Notice, Opaque, Outcome, Port, Promises, PullError, SendOutcome, Tier, Unsent,
};
use posthaste_send::{Event as SendEvent, Rejection as SendRejection, SendState, When};
use posthaste_vocab::{
    AccountId, Backoff, BlobId, Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader,
    MessageRef, ProviderId, ThreadId, Timestamp,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Notify};

fn account() -> AccountId {
    AccountId::test("acc-1")
}

fn fast_config(_tier: Tier) -> DriverConfig {
    DriverConfig {
        planner: posthaste_planner::Config {
            batch_limit: 8,
            attempt_cap: 3,
            backoff: Backoff {
                base: Duration::from_secs(2),
                max: Duration::from_secs(10),
            },
        },
        send: posthaste_send::Config {
            undo_window: Duration::from_secs(5),
            attempt_cap: 3,
            backoff: Backoff {
                base: Duration::from_secs(2),
                max: Duration::from_secs(10),
            },
        },
        sync_interval: None,
        reconnect_backoff: Backoff {
            base: Duration::from_secs(2),
            max: Duration::from_secs(10),
        },
    }
}

fn dummy_meta(id: &str, mid: Option<&str>) -> MessageMeta {
    MessageMeta {
        subject: format!("Subj {id}"),
        from: vec!["alice@example.test".to_string()],
        to: vec!["bob@example.test".to_string()],
        cc: vec![],
        bcc: vec![],
        reply_to: vec![],
        date: Timestamp::UNIX_EPOCH,
        preview: String::new(),
        size: 100,
        has_attachment: false,
        thread_id: ThreadId::test(format!("t-{id}")),
        blob_id: BlobId::test(format!("b-{id}")),
        message_id: mid.map(str::to_string),
        in_reply_to: None,
        authored_local_id: None,
    }
}

fn sample_content() -> Content {
    Content {
        to: vec!["bob@example.test".to_string()],
        subject: "Hello".to_string(),
        body: "World".to_string(),
        ..Content::default()
    }
}

// ---- Scripted mock Port + Connector -----------------------------------------

type ExecHook = Box<dyn FnMut(&Command) -> Result<Outcome, Unsent> + Send>;
type PullHook = Box<dyn FnMut(Option<Checkpoint>) -> Result<Chunk, PullError> + Send>;

struct MockProvider {
    tier: Tier,
    online: bool,
    connect_attempts: usize,
    pulls: Vec<Option<Checkpoint>>,
    executed: Vec<Command>,
    pull_queue: VecDeque<PullHook>,
    exec_queue: VecDeque<ExecHook>,
    messages: BTreeMap<ProviderId, MessageState>,
    mailboxes: BTreeMap<MailboxId, MailboxMeta>,
    metas: BTreeMap<ProviderId, MessageMeta>,
    version: u64,
    /// Optional gate to pause a command inside `execute()` so a test can
    /// submit concurrent user actions while `Sending`.
    exec_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    activity: Arc<Notify>,
}

impl MockProvider {
    fn seeded(tier: Tier) -> Arc<Mutex<Self>> {
        let mut mailboxes = BTreeMap::new();
        mailboxes.insert(
            MailboxId::test("inbox"),
            MailboxMeta {
                name: "Inbox".to_string(),
                parent: None,
                role: Some(MailboxRole::Inbox),
            },
        );
        mailboxes.insert(
            MailboxId::test("archive"),
            MailboxMeta {
                name: "Archive".to_string(),
                parent: None,
                role: Some(MailboxRole::Archive),
            },
        );
        mailboxes.insert(
            MailboxId::test("sent"),
            MailboxMeta {
                name: "Sent".to_string(),
                parent: None,
                role: Some(MailboxRole::Sent),
            },
        );

        let mut messages = BTreeMap::new();
        let mut metas = BTreeMap::new();
        for id in ["m1", "m2"] {
            let pid = ProviderId::test(id);
            messages.insert(
                pid.clone(),
                MessageState {
                    mailboxes: BTreeSet::from([MailboxId::test("inbox")]),
                    keywords: BTreeSet::new(),
                },
            );
            metas.insert(pid, dummy_meta(id, Some(&format!("{id}@example.test"))));
        }

        Arc::new(Mutex::new(Self {
            tier,
            online: true,
            connect_attempts: 0,
            pulls: Vec::new(),
            executed: Vec::new(),
            pull_queue: VecDeque::new(),
            exec_queue: VecDeque::new(),
            messages,
            mailboxes,
            metas,
            version: 1,
            exec_gate: None,
            activity: Arc::new(Notify::new()),
        }))
    }

    fn full_chunk(&mut self) -> Chunk {
        self.version += 1;
        let v = Version(self.version);
        let messages = self
            .messages
            .iter()
            .map(|(id, state)| Fact::Present {
                id: id.clone(),
                value: state.clone(),
                version: v,
            })
            .collect();
        let mailboxes = self
            .mailboxes
            .iter()
            .map(|(id, meta)| Fact::Present {
                id: id.clone(),
                value: meta.clone(),
                version: v,
            })
            .collect();
        let metas = self
            .metas
            .iter()
            .map(|(id, m)| (id.clone(), m.clone()))
            .collect();
        let listing = Listing {
            messages: RemoveAbsent {
                keep: CompleteIdSet::new(self.messages.keys().cloned().collect()),
                as_of: v,
            },
            mailboxes: RemoveAbsent {
                keep: CompleteIdSet::new(self.mailboxes.keys().cloned().collect()),
                as_of: v,
            },
        };
        Chunk {
            messages,
            mailboxes,
            metas,
            listing: Some(listing),
            checkpoint: Checkpoint {
                provider: Opaque(format!("v{}", self.version)),
                seq: self.version,
            },
            more: false,
        }
    }

    fn default_execute(&mut self, cmd: &Command) -> Result<Outcome, Unsent> {
        self.version += 1;
        let v = Version(self.version);
        let ver_opt = (self.tier == Tier::Versioned).then_some(v);
        match cmd {
            Command::Change { messages, delta } => {
                let mut out = Vec::new();
                for id in messages {
                    if let Some(st) = self.messages.get_mut(id) {
                        *st = posthaste_algebra::apply(st, delta);
                    }
                    out.push((id.clone(), ItemOutcome::Applied { version: ver_opt }));
                }
                Ok(Outcome::Items(out))
            }
            Command::Destroy { messages } => {
                let mut out = Vec::new();
                for id in messages {
                    self.messages.remove(id);
                    out.push((id.clone(), ItemOutcome::Applied { version: ver_opt }));
                }
                Ok(Outcome::Items(out))
            }
            Command::Send {
                local, message_id, ..
            } => {
                let pid = ProviderId::test(format!("sent-{}", local.as_str()));
                self.messages.insert(
                    pid.clone(),
                    MessageState {
                        mailboxes: BTreeSet::from([MailboxId::test("sent")]),
                        keywords: BTreeSet::from([Keyword::SEEN]),
                    },
                );
                self.metas.insert(
                    pid,
                    dummy_meta(local.as_str(), Some(message_id.normalized())),
                );
                Ok(Outcome::Send(SendOutcome::Accepted))
            }
            Command::CreateMailbox { parent, name, .. } => {
                let id = MailboxId::test(format!("mb-{name}"));
                let meta = MailboxMeta {
                    name: name.clone(),
                    parent: parent.clone(),
                    role: None,
                };
                self.mailboxes.insert(id.clone(), meta.clone());
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                    id,
                    value: meta,
                    version: v,
                })))
            }
            Command::RenameMailbox { id, name, .. } => {
                let meta = MailboxMeta {
                    name: name.clone(),
                    parent: None,
                    role: None,
                };
                self.mailboxes.insert(id.clone(), meta.clone());
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present {
                    id: id.clone(),
                    value: meta,
                    version: v,
                })))
            }
            Command::DeleteMailbox { id, .. } => {
                self.mailboxes.remove(id);
                Ok(Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone {
                    id: id.clone(),
                    version: v,
                })))
            }
        }
    }
}

struct MockConnector {
    provider: Arc<Mutex<MockProvider>>,
}

struct MockPort {
    provider: Arc<Mutex<MockProvider>>,
    promises: Promises,
}

impl Connector for MockConnector {
    type Port = MockPort;

    async fn connect(&mut self) -> Result<Self::Port, String> {
        let mut p = self.provider.lock().unwrap();
        p.connect_attempts += 1;
        p.activity.notify_waiters();
        if !p.online {
            return Err("network offline".to_string());
        }
        Ok(MockPort {
            provider: self.provider.clone(),
            promises: Promises {
                tier: p.tier,
                max_batch: 8,
            },
        })
    }
}

impl Port for MockPort {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        let mut p = self.provider.lock().unwrap();
        p.pulls.push(from.clone());
        let res = if let Some(mut hook) = p.pull_queue.pop_front() {
            hook(from)
        } else {
            Ok(p.full_chunk())
        };
        p.activity.notify_waiters();
        res
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        let gate = {
            let mut p = self.provider.lock().unwrap();
            p.executed.push(command.clone());
            p.activity.notify_waiters();
            p.exec_gate.take()
        };
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.await;
        }
        let mut p = self.provider.lock().unwrap();
        let res = if let Some(mut hook) = p.exec_queue.pop_front() {
            hook(&command)
        } else {
            p.default_execute(&command)
        };
        p.activity.notify_waiters();
        res
    }

    fn promises(&self) -> Promises {
        self.promises
    }
}

async fn wait_for_idle(handle: &posthaste_driver::DriverHandle, min_gen: u64) {
    let mut rx = handle.subscribe();
    loop {
        let snap = rx.borrow().clone();
        if snap.state == DriverState::Idle && snap.generation >= min_gen {
            return;
        }
        rx.changed().await.expect("driver alive");
    }
}

async fn wait_for_offline(handle: &posthaste_driver::DriverHandle) {
    let mut rx = handle.subscribe();
    loop {
        if matches!(rx.borrow().state, DriverState::Offline { .. }) {
            return;
        }
        rx.changed().await.expect("driver alive");
    }
}

// ---- Tests ------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn pull_user_batch_execute_and_settle_converge_view() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        fast_config(Tier::Linearizable),
    );

    // Wait for initial pull to finish.
    wait_for_idle(&handle, 2).await;
    assert_eq!(store.view_all_messages(&account()).unwrap().len(), 2);

    // Submit identical delta on m1 and m2 -> planner batches into one Change.
    let delta = Delta::adding(MessageState {
        mailboxes: BTreeSet::new(),
        keywords: BTreeSet::from([Keyword::SEEN]),
    });
    let (_, g) = handle
        .submit_user(UserEvent::Change(UserChange::Change {
            targets: vec![
                MessageRef::Remote(ProviderId::test("m1")),
                MessageRef::Remote(ProviderId::test("m2")),
            ],
            delta,
        }))
        .unwrap();

    // View reflects user change immediately before execute even finishes.
    assert!(store
        .view_message(&account(), &ProviderId::test("m1"))
        .unwrap()
        .unwrap()
        .keywords
        .contains(&Keyword::SEEN));

    // Wait for claim + execute + settle to finish.
    wait_for_idle(&handle, g + 2).await;
    assert!(store.journal(&account()).unwrap().is_none());
    {
        let p = provider.lock().unwrap();
        assert_eq!(p.executed.len(), 1, "m1 and m2 should batch into 1 Change");
        assert!(matches!(
            &p.executed[0],
            Command::Change { messages, .. } if messages.len() == 2
        ));
    }

    handle.shutdown();
    task.join().await.unwrap();
    assert_eq!(handle.snapshot().state, DriverState::Stopped);
}

#[tokio::test(start_paused = true)]
async fn fixed_unit_order_runs_send_then_mailbox_then_patch() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);
    // Start offline so all 3 units accumulate before the first claim.
    provider.lock().unwrap().online = false;

    let mut cfg = fast_config(Tier::Linearizable);
    cfg.send.undo_window = Duration::ZERO;
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        cfg,
    );
    wait_for_offline(&handle).await;

    // Seed base via a quick online pull, then take offline to stage all 3.
    provider.lock().unwrap().online = true;
    handle.reconnect();
    wait_for_idle(&handle, 2).await;

    // Hold execution on first command? Even simpler: submit all 3 while
    // driver is briefly paused inside a pull! Or submit Patch, Mailbox, Send
    // in reverse order while offline, then reconnect.
    // Force offline by making next pull unreachable.
    provider
        .lock()
        .unwrap()
        .pull_queue
        .push_back(Box::new(|_| Err(PullError::Unreachable)));
    provider.lock().unwrap().online = false;
    handle.request_pull();
    wait_for_offline(&handle).await;

    // Stage Patch FIRST, Mailbox SECOND, Send THIRD while offline.
    handle
        .submit_user(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(ProviderId::test("m1"))],
            delta: Delta::adding(MessageState {
                mailboxes: BTreeSet::new(),
                keywords: BTreeSet::from([Keyword::FLAGGED]),
            }),
        }))
        .unwrap();
    handle
        .submit_user(UserEvent::Mailbox(MailboxOp::Create {
            parent: None,
            name: "Projects".to_string(),
        }))
        .unwrap();
    handle
        .submit_user(UserEvent::Compose {
            local: LocalId::test("s1"),
            content: sample_content(),
        })
        .unwrap();
    let (_, g) = handle
        .submit_user(UserEvent::Send {
            local: LocalId::test("s1"),
            event: SendEvent::Send {
                when: When::UndoWindow,
            },
        })
        .unwrap();

    // Nothing was claimed while offline (claim-when-reachable).
    assert!(provider.lock().unwrap().executed.is_empty());

    // Come online -> driver pulls then claims in fixed order: Send, Mailbox, Change.
    provider.lock().unwrap().online = true;
    handle.reconnect();

    // Wait until all 3 commands have executed and settled.
    loop {
        if provider.lock().unwrap().executed.len() >= 3
            && handle.snapshot().state == DriverState::Idle
            && handle.generation() > g
        {
            break;
        }
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
    }

    let executed = provider.lock().unwrap().executed.clone();
    assert!(matches!(executed[0], Command::Send { .. }), "1st: Send");
    assert!(
        matches!(executed[1], Command::CreateMailbox { .. }),
        "2nd: Mailbox"
    );
    assert!(matches!(executed[2], Command::Change { .. }), "3rd: Patch");

    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn undo_window_deadline_and_cancel_while_sending_rejected() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        fast_config(Tier::Linearizable), // 5s undo window
    );
    wait_for_idle(&handle, 2).await;

    // 1. Compose + Send, then cancel before the 5s undo window expires.
    let l1 = LocalId::test("undo-1");
    handle
        .submit_user(UserEvent::Compose {
            local: l1.clone(),
            content: sample_content(),
        })
        .unwrap();
    handle
        .submit_user(UserEvent::Send {
            local: l1.clone(),
            event: SendEvent::Send {
                when: When::UndoWindow,
            },
        })
        .unwrap();

    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(provider.lock().unwrap().executed.is_empty());

    handle
        .submit_user(UserEvent::Send {
            local: l1,
            event: SendEvent::CancelSend,
        })
        .expect("cancel during Held succeeds");

    // 2. Compose + Send l2, gate execute so we can test CancelSend during Sending.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    provider.lock().unwrap().exec_gate = Some((entered_tx, release_rx));

    let l2 = LocalId::test("send-2");
    handle
        .submit_user(UserEvent::Compose {
            local: l2.clone(),
            content: sample_content(),
        })
        .unwrap();
    handle
        .submit_user(UserEvent::Send {
            local: l2.clone(),
            event: SendEvent::Send {
                when: When::UndoWindow,
            },
        })
        .unwrap();

    // Advance virtual time past the 5s undo window -> driver wakes and claims l2.
    tokio::time::advance(Duration::from_secs(6)).await;
    entered_rx.await.expect("driver entered execute()");

    // CancelSend while Sending MUST be rejected (L2-driver §3).
    let cancel_err = handle
        .submit_user(UserEvent::Send {
            local: l2.clone(),
            event: SendEvent::CancelSend,
        })
        .unwrap_err();
    assert!(matches!(
        cancel_err,
        UserError::Rejected(posthaste_kernel::UserRejection::Send(
            SendRejection::AlreadySending
        ))
    ));

    release_tx.send(()).unwrap();
    loop {
        if handle.snapshot().state == DriverState::Idle {
            let authored = store.authored_messages(&account()).unwrap();
            if authored
                .iter()
                .any(|a| a.local == l2 && a.send == SendState::Delivered)
            {
                break;
            }
        }
        tokio::task::yield_now().await;
    }

    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unsent_reverts_claim_without_counting_attempt_and_reconnects() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);
    let mut cfg = fast_config(Tier::Linearizable);
    cfg.send.undo_window = Duration::ZERO;

    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        cfg,
    );
    wait_for_idle(&handle, 2).await;

    // First execute returns Err(Unsent); reconnect succeeds after 2s backoff.
    provider
        .lock()
        .unwrap()
        .exec_queue
        .push_back(Box::new(|_| Err(Unsent)));

    let local = LocalId::test("unsent-1");
    handle
        .submit_user(UserEvent::Compose {
            local: local.clone(),
            content: sample_content(),
        })
        .unwrap();
    handle
        .submit_user(UserEvent::Send {
            local: local.clone(),
            event: SendEvent::Send {
                when: When::UndoWindow,
            },
        })
        .unwrap();

    // Driver drops to Offline after Unsent and reverts Send to Held(attempt: 0).
    wait_for_offline(&handle).await;
    assert!(store.journal(&account()).unwrap().is_none());
    let authored = store.authored_messages(&account()).unwrap();
    assert!(matches!(
        authored.first().map(|a| &a.send),
        Some(SendState::Held { attempt: 0, .. })
    ));

    // Advance past 2s reconnect backoff -> reconnects, pulls, executes and delivers.
    tokio::time::advance(Duration::from_secs(3)).await;
    loop {
        if handle.snapshot().state == DriverState::Idle
            && store
                .authored_messages(&account())
                .unwrap()
                .iter()
                .any(|a| a.local == local && a.send == SendState::Delivered)
        {
            break;
        }
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
    }

    assert_eq!(provider.lock().unwrap().executed.len(), 2);
    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn crash_recovery_settles_journaled_send_as_uncertain_and_never_resends() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);

    // Simulate state left behind by a crash mid-Send: Authored in Sending + journal row.
    let local = LocalId::test("crash-send");
    let mid = MessageIdHeader::from_local(&local);
    let mut cfg = fast_config(Tier::Linearizable);
    cfg.send.undo_window = Duration::ZERO;
    let kcfg = posthaste_kernel::Config {
        planner: cfg.planner,
        send: cfg.send,
        tier: Tier::Linearizable,
    };
    let now = posthaste_vocab::Clocks {
        mono: posthaste_vocab::Instant::ZERO,
        wall: Timestamp::UNIX_EPOCH,
    };
    store
        .run_user(
            &account(),
            UserEvent::Compose {
                local: local.clone(),
                content: sample_content(),
            },
            &kcfg,
            &now,
        )
        .unwrap();
    store
        .run_user(
            &account(),
            UserEvent::Send {
                local: local.clone(),
                event: SendEvent::Send {
                    when: When::UndoWindow,
                },
            },
            &kcfg,
            &now,
        )
        .unwrap();
    let claimed = store.run_claim(&account(), &kcfg, &now).unwrap();
    assert!(matches!(claimed.command, Some(Command::Send { .. })));
    assert!(store.journal(&account()).unwrap().is_some());

    // Start a fresh driver on the crashed store.
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        cfg,
    );
    wait_for_idle(&handle, 2).await;

    // Startup restart settled the journal as Unknown -> Send became Uncertain
    // with a SendUncertain notice, and the driver NEVER auto-resent it!
    assert!(store.journal(&account()).unwrap().is_none());
    assert!(provider.lock().unwrap().executed.is_empty());
    let authored = store.authored_messages(&account()).unwrap();
    assert_eq!(authored[0].send, SendState::Uncertain);
    assert!(store.notices(&account()).unwrap().iter().any(|n| n.notice
        == Notice::SendUncertain {
            local: local.clone()
        }));

    // Now the provider reveals the Sent copy arrived on the next pull ->
    // evidence moves Uncertain -> Delivered -> Adopted automatically!
    {
        let mut p = provider.lock().unwrap();
        let pid = ProviderId::test("sent-copy-crash");
        p.messages.insert(
            pid.clone(),
            MessageState {
                mailboxes: BTreeSet::from([MailboxId::test("sent")]),
                keywords: BTreeSet::from([Keyword::SEEN]),
            },
        );
        p.metas
            .insert(pid, dummy_meta("crash", Some(mid.normalized())));
    }
    handle.request_pull();
    loop {
        if store.authored_messages(&account()).unwrap().is_empty()
            && handle.snapshot().state == DriverState::Idle
        {
            break;
        }
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
    }
    assert!(provider.lock().unwrap().executed.is_empty());

    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pull_reset_relists_from_none_without_losing_local_patches() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Versioned);
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        fast_config(Tier::Versioned),
    );
    wait_for_idle(&handle, 2).await;
    assert_eq!(store.view_all_messages(&account()).unwrap().len(), 2);

    // Next delta pull returns Reset; remove m2 remotely before the full pull.
    {
        let mut p = provider.lock().unwrap();
        p.messages.remove(&ProviderId::test("m2"));
        p.pull_queue.push_back(Box::new(|_| Err(PullError::Reset)));
    }
    let g_before = handle.generation();
    handle.request_pull();
    wait_for_idle(&handle, g_before + 1).await;

    // Driver issued a Reset-triggered pull from None, removing m2 via Listing.
    let pulls = provider.lock().unwrap().pulls.clone();
    assert_eq!(pulls.last(), Some(&None));
    let visible = store.view_all_messages(&account()).unwrap();
    assert!(visible.contains_key(&ProviderId::test("m1")));
    assert!(!visible.contains_key(&ProviderId::test("m2")));

    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn sync_timer_and_level_triggered_wakes() {
    let store = Arc::new(KernelStore::open_in_memory().unwrap());
    let provider = MockProvider::seeded(Tier::Linearizable);
    let mut cfg = fast_config(Tier::Linearizable);
    cfg.sync_interval = Some(Duration::from_secs(30));

    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        MockConnector {
            provider: provider.clone(),
        },
        cfg,
    );
    wait_for_idle(&handle, 2).await;
    assert_eq!(provider.lock().unwrap().pulls.len(), 1);

    // 50 rapid wakes coalesce (wake-is-level) without triggering pulls.
    for _ in 0..50 {
        handle.wake();
    }
    tokio::task::yield_now().await;
    assert_eq!(provider.lock().unwrap().pulls.len(), 1);

    // Advancing 30s fires the sync timer and pulls once.
    let g_before = handle.generation();
    tokio::time::advance(Duration::from_secs(31)).await;
    wait_for_idle(&handle, g_before + 1).await;
    assert_eq!(provider.lock().unwrap().pulls.len(), 2);

    handle.shutdown();
    task.join().await.unwrap();
}

#[tokio::test]
async fn driver_runs_real_jmap_adapter_over_file_backed_store() {
    struct JmapState {
        mailboxes: BTreeSet<String>,
        keywords: BTreeSet<String>,
        email_state: u64,
    }
    struct JmapConn {
        url: String,
    }
    impl Connector for JmapConn {
        type Port = JmapAdapter;
        async fn connect(&mut self) -> Result<Self::Port, String> {
            let cfg = JmapConfig::new(&self.url, JmapAuth::Bearer("tok".to_string()));
            JmapAdapter::connect(cfg).await.map_err(|e| e.to_string())
        }
    }

    let state = Arc::new(Mutex::new(JmapState {
        mailboxes: BTreeSet::from(["mb-inbox".to_string()]),
        keywords: BTreeSet::new(),
        email_state: 1,
    }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new()
        .route(
            "/.well-known/jmap",
            get({
                let base_url = base_url.clone();
                move || {
                    let api_url = format!("{base_url}/api");
                    async move {
                        Json(json!({
                            "apiUrl": api_url,
                            "primaryAccounts": { "urn:ietf:params:jmap:mail": "a1" },
                            "capabilities": { "urn:ietf:params:jmap:core": { "maxObjectsInSet": 16 } },
                        }))
                    }
                }
            }),
        )
        .route(
            "/api",
            post(|State(st): State<Arc<Mutex<JmapState>>>, Json(req): Json<Value>| async move {
                let mut g = st.lock().unwrap();
                let mut responses = Vec::new();
                for call in req["methodCalls"].as_array().unwrap() {
                    let name = call[0].as_str().unwrap();
                    let args = &call[1];
                    let cid = call[2].as_str().unwrap();
                    let resp = match name {
                        "Mailbox/get" => json!(["Mailbox/get", {
                            "accountId": "a1",
                            "state": "m1",
                            "list": [
                                { "id": "mb-inbox", "name": "Inbox", "parentId": null, "role": "inbox" },
                                { "id": "mb-archive", "name": "Archive", "parentId": null, "role": "archive" }
                            ]
                        }, cid]),
                        "Email/query" => json!(["Email/query", {
                            "accountId": "a1", "queryState": "q1", "position": 0, "total": 1, "ids": ["e1"]
                        }, cid]),
                        "Email/get" => {
                            let mbs: serde_json::Map<String, Value> = g.mailboxes.iter().map(|m| (m.clone(), Value::Bool(true))).collect();
                            let kws: serde_json::Map<String, Value> = g.keywords.iter().map(|k| (k.clone(), Value::Bool(true))).collect();
                            json!(["Email/get", {
                                "accountId": "a1",
                                "state": format!("e{}", g.email_state),
                                "list": [{
                                    "id": "e1", "blobId": "b1", "threadId": "t1",
                                    "mailboxIds": mbs, "keywords": kws, "size": 42,
                                    "receivedAt": "2026-12-01T00:00:00Z", "subject": "Live"
                                }]
                            }, cid])
                        }
                        "Email/set" => {
                            if let Some(patch) = args["update"]["e1"].as_object() {
                                for (k, v) in patch {
                                    if let Some(mb) = k.strip_prefix("mailboxIds/") {
                                        if v.as_bool() == Some(true) { g.mailboxes.insert(mb.to_string()); }
                                        else if v.is_null() { g.mailboxes.remove(mb); }
                                    } else if let Some(kw) = k.strip_prefix("keywords/") {
                                        if v.as_bool() == Some(true) { g.keywords.insert(kw.to_string()); }
                                        else if v.is_null() { g.keywords.remove(kw); }
                                    }
                                }
                                g.email_state += 1;
                            }
                            json!(["Email/set", {
                                "accountId": "a1", "newState": format!("e{}", g.email_state),
                                "updated": { "e1": null }
                            }, cid])
                        }
                        _ => json!(["error", { "type": "unknownMethod" }, cid]),
                    };
                    responses.push(resp);
                }
                Json(json!({ "methodResponses": responses }))
            }),
        )
        .with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let (store, _) = KernelStore::open(dir.path().join("kernel.db")).unwrap();
    let store = Arc::new(store);
    let (handle, task) = Driver::spawn(
        account(),
        store.clone(),
        JmapConn { url: base_url },
        fast_config(Tier::Linearizable),
    );
    wait_for_idle(&handle, 2).await;

    // Archive e1 and mark seen via DriverHandle::submit_user.
    let delta = Delta::new(
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test("mb-archive")]),
            keywords: BTreeSet::from([Keyword::SEEN]),
        },
        MessageState {
            mailboxes: BTreeSet::from([MailboxId::test("mb-inbox")]),
            keywords: BTreeSet::new(),
        },
    )
    .unwrap();
    let (_, g) = handle
        .submit_user_async(UserEvent::Change(UserChange::Change {
            targets: vec![MessageRef::Remote(ProviderId::test("e1"))],
            delta,
        }))
        .await
        .unwrap();
    wait_for_idle(&handle, g + 2).await;

    {
        let server_state = state.lock().unwrap();
        assert_eq!(
            server_state.mailboxes,
            BTreeSet::from(["mb-archive".to_string()])
        );
        assert_eq!(server_state.keywords, BTreeSet::from(["$seen".to_string()]));
    }

    handle.shutdown();
    task.join().await.unwrap();
}
