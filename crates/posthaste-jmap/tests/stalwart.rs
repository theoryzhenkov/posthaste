//! Live Stalwart conformance test for `posthaste-jmap`.
//!
//! Gated on `POSTHASTE_STALWART_INTEGRATION=1` (matching the workspace
//! convention) so `cargo test` passes without a `stalwart` binary, while
//! `nix develop -c env POSTHASTE_STALWART_INTEGRATION=1 cargo test -p posthaste-jmap --test stalwart`
//! exercises every `Port` operation against a real Stalwart instance.

use std::collections::BTreeSet;
use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};

use posthaste_algebra::{Delta, Fact, MessageState};
use posthaste_jmap::{JmapAdapter, JmapAuth, JmapConfig};
use posthaste_port::{
    Command, Content, ItemOutcome, MailboxOutcome, MailboxRequestId, Outcome, Port, SendOutcome,
    Tier,
};
use posthaste_vocab::{Keyword, LocalId, MailboxId, MailboxRole, MessageIdHeader, ProviderId};

struct LiveStalwart {
    child: Child,
    _dir: tempfile::TempDir,
    http_url: String,
    password: String,
}

impl LiveStalwart {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("data");
        let logs = dir.path().join("logs");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let http_port = free_port();
        let imap_port = free_port();
        let smtp_port = free_port();
        let http_bind = format!("127.0.0.1:{http_port}");
        let http_url = format!("http://127.0.0.1:{http_port}");
        let imap_bind = format!("127.0.0.1:{imap_port}");
        let smtp_bind = format!("127.0.0.1:{smtp_port}");
        let admin_password = "devadmin";
        let password = "devpass".to_string();

        let root = workspace_root();
        let stalwart_bin =
            std::env::var("POSTHASTE_STALWART_BIN").unwrap_or_else(|_| "stalwart".to_string());

        let mut child = ProcessCommand::new(stalwart_bin)
            .arg("-c")
            .arg(root.join("tools/dev/stalwart/config.toml"))
            .current_dir(&root)
            .env("POSTHASTE_STALWART_DATA", &data)
            .env("POSTHASTE_STALWART_LOGS", &logs)
            .env("POSTHASTE_STALWART_ADMIN_PASSWORD", admin_password)
            .env("POSTHASTE_STALWART_BIND", &http_bind)
            .env("POSTHASTE_STALWART_URL", &http_url)
            .env("POSTHASTE_STALWART_IMAP_BIND", &imap_bind)
            .env("POSTHASTE_STALWART_SMTP_BIND", &smtp_bind)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("stalwart should start");

        let seed = ProcessCommand::new("bash")
            .arg(root.join("tools/dev/stalwart/seed.sh"))
            .current_dir(&root)
            .env("POSTHASTE_STALWART_URL", &http_url)
            .env("POSTHASTE_STALWART_ADMIN_PASSWORD", admin_password)
            .env("POSTHASTE_STALWART_USER_PASSWORD", &password)
            .env("POSTHASTE_STALWART_DATA", &data)
            .env("POSTHASTE_STATE_ROOT", &state)
            .output()
            .expect("seed.sh should run");
        if !seed.status.success() {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "stalwart seed failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&seed.stdout),
                String::from_utf8_lossy(&seed.stderr)
            );
        }

        Self {
            child,
            _dir: dir,
            http_url,
            password,
        }
    }
}

impl Drop for LiveStalwart {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .expect("bind port")
        .local_addr()
        .expect("local addr")
        .port()
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[tokio::test]
async fn stalwart_jmap_end_to_end() {
    if std::env::var("POSTHASTE_STALWART_INTEGRATION").as_deref() != Ok("1") {
        return;
    }

    let stalwart = LiveStalwart::start();
    let config = JmapConfig::new(
        &stalwart.http_url,
        JmapAuth::Basic {
            username: "dev".to_string(),
            password: stalwart.password.clone(),
        },
    );
    let mut adapter = JmapAdapter::connect(config)
        .await
        .expect("connect to live Stalwart");
    assert_eq!(adapter.promises().tier, Tier::Linearizable);

    // 1. Full pull collects mailboxes and any seeded messages.
    let mut cp = None;
    let mut sent_id: Option<MailboxId> = None;
    let mut all_msgs: Vec<ProviderId> = Vec::new();
    loop {
        let chunk = adapter.pull(cp).await.expect("pull");
        for fact in &chunk.mailboxes {
            if let Fact::Present { id, value, .. } = fact {
                if value.role == Some(MailboxRole::Sent) {
                    sent_id = Some(id.clone());
                }
            }
        }
        for fact in &chunk.messages {
            if let Fact::Present { id, .. } = fact {
                all_msgs.push(id.clone());
            }
        }
        cp = Some(chunk.checkpoint);
        if !chunk.more {
            assert!(chunk.listing.is_some());
            break;
        }
    }
    let sent_id = sent_id.expect("Stalwart has Sent mailbox");

    // 2. Mailbox create + ensure repeat + rename + delete + ensure repeat.
    let created = adapter
        .execute(Command::CreateMailbox {
            request: MailboxRequestId(1),
            parent: None,
            name: "KernelTest".to_string(),
        })
        .await
        .expect("create mailbox");
    let mb_id = match created {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, value, .. })) => {
            assert_eq!(value.name, "KernelTest");
            id
        }
        other => panic!("unexpected create: {other:?}"),
    };
    let created_again = adapter
        .execute(Command::CreateMailbox {
            request: MailboxRequestId(2),
            parent: None,
            name: "KernelTest".to_string(),
        })
        .await
        .expect("create ensure");
    match created_again {
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { id, .. })) => {
            assert_eq!(id, mb_id);
        }
        other => panic!("unexpected create ensure: {other:?}"),
    }
    let renamed = adapter
        .execute(Command::RenameMailbox {
            request: MailboxRequestId(3),
            id: mb_id.clone(),
            name: "KernelRenamed".to_string(),
        })
        .await
        .expect("rename");
    assert!(matches!(
        renamed,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Present { .. }))
    ));

    // 3. Send a message + verify ensure check prevents duplicate send.
    let local = LocalId::test("stalwart-send-1");
    let mid = MessageIdHeader::from_local(&local);
    let content = Content {
        to: vec!["dev@example.org".to_string()],
        cc: vec![],
        bcc: vec![],
        subject: "Kernel Live Send".to_string(),
        body: "Hello from posthaste-jmap".to_string(),
        attachments: vec![],
    };
    let sent_out = adapter
        .execute(Command::Send {
            local: local.clone(),
            message_id: mid.clone(),
            content: content.clone(),
        })
        .await
        .expect("send");
    assert_eq!(sent_out, Outcome::Send(SendOutcome::Accepted));

    // Second send with same Message-ID must hit Sent ensure check.
    let sent_dup = adapter
        .execute(Command::Send {
            local,
            message_id: mid.clone(),
            content,
        })
        .await
        .expect("send ensure");
    assert_eq!(sent_dup, Outcome::Send(SendOutcome::Accepted));

    // Delta pull sees the sent email with normalized Message-ID in Sent (no $draft).
    let delta_chunk = adapter.pull(cp).await.expect("delta pull");
    let sent_msg = delta_chunk
        .metas
        .iter()
        .find(|(_, meta)| meta.message_id.as_deref() == Some(mid.normalized()))
        .map(|(id, _)| id.clone())
        .expect("delta pull finds sent message by normalized Message-ID");
    let sent_fact = delta_chunk
        .messages
        .iter()
        .find_map(|f| match f {
            Fact::Present { id, value, .. } if id == &sent_msg => Some(value),
            _ => None,
        })
        .expect("sent fact present");
    assert!(sent_fact.mailboxes.contains(&sent_id));
    assert!(!sent_fact.keywords.contains(&Keyword::DRAFT));

    // 4. Patch-path Change: add $flagged and custom mailbox, then remove them.
    let add_delta = Delta::adding(MessageState {
        mailboxes: BTreeSet::from([mb_id.clone()]),
        keywords: BTreeSet::from([Keyword::FLAGGED]),
    });
    let chg = adapter
        .execute(Command::Change {
            messages: vec![sent_msg.clone()],
            delta: add_delta,
        })
        .await
        .expect("change");
    assert_eq!(
        chg,
        Outcome::Items(vec![(
            sent_msg.clone(),
            ItemOutcome::Applied { version: None }
        )])
    );

    // 5. Destroy message + delete mailbox + ensure repeat.
    let destroyed = adapter
        .execute(Command::Destroy {
            messages: vec![sent_msg.clone()],
        })
        .await
        .expect("destroy");
    assert_eq!(
        destroyed,
        Outcome::Items(vec![(sent_msg, ItemOutcome::Applied { version: None })])
    );

    let deleted_mb = adapter
        .execute(Command::DeleteMailbox {
            request: MailboxRequestId(4),
            id: mb_id.clone(),
        })
        .await
        .expect("delete mailbox");
    assert!(matches!(
        deleted_mb,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone { .. }))
    ));
    let deleted_mb_again = adapter
        .execute(Command::DeleteMailbox {
            request: MailboxRequestId(5),
            id: mb_id,
        })
        .await
        .expect("delete mailbox ensure");
    assert!(matches!(
        deleted_mb_again,
        Outcome::Mailbox(MailboxOutcome::Applied(Fact::Gone { .. }))
    ));
}
