//! `AppStore` against a real file-backed `KernelStore`: the read queries over
//! the views, live optimism through kernel transactions, the authored-mail
//! projection, the body cache and full-text index, and the small app tables.
//!
//! Kernel state is only ever built through the kernel's own transactions, so
//! every assertion here is about what the two stores show together.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::Duration;

use posthaste_algebra::{Delta, Fact, MessageState, Version};
use posthaste_client_backend::store::{
    AppStore, AppStoreError, BackfillProgress, BackfillStatus, DueSnooze, FtsSync, NewRevStep,
    DUE_SNOOZE_BATCH_LIMIT, MAX_PAGE_LIMIT, MAX_REV_LOG_HISTORY, OUTBOX_SCOPE,
};
use posthaste_domain_model::{
    DateUnit, DateValue, MailQueryCondition, MailQueryField, MailQueryGroup,
    MailQueryGroupOperator, MailQueryOperator, MailQueryRule, MailQueryRuleNode, MailQueryValue,
    MessageCursor, MessageSortField, MessageSummary, Recipient, SortDirection,
};
use posthaste_kernel::{Config, UserEvent};
use posthaste_kernel_store::{KernelStore, OpenOutcome};
use posthaste_planner::UserChange;
use posthaste_port::{
    AttachmentRef, Checkpoint, Chunk, Command, Content, ContentHeaders, FetchedAttachment,
    FetchedBody, MailboxMeta, MessageMeta, Opaque, Outcome, Promises, Reason, SendOutcome, Tier,
};
use posthaste_send::{Event, When};
use posthaste_vocab::{
    AccountId, Backoff, BlobId, Clocks, Instant, Keyword, LocalId, MailboxId, MailboxRole,
    MessageId, MessageIdHeader, MessageRef, ProviderId, ThreadId, Timestamp,
};
use serde_json::json;
use tempfile::TempDir;

use MailQueryField as F;
use MailQueryOperator as Op;

#[path = "app_store/authored.rs"]
mod authored;
#[path = "app_store/bodies.rs"]
mod bodies;
#[path = "app_store/local_tables.rs"]
mod local_tables;
#[path = "app_store/mail_list.rs"]
mod mail_list;
#[path = "app_store/opening.rs"]
mod opening;
#[path = "app_store/optimism.rs"]
mod optimism;
#[path = "app_store/rules.rs"]
mod rules;

// ---- fixtures ---------------------------------------------------------------

fn account(id: &str) -> AccountId {
    AccountId::new(id).unwrap()
}

fn a1() -> AccountId {
    account("a1")
}

fn pid(id: &str) -> ProviderId {
    ProviderId::new(id).unwrap()
}

fn lid(id: &str) -> LocalId {
    LocalId::new(id).unwrap()
}

fn mailbox_id(id: &str) -> MailboxId {
    MailboxId::new(id).unwrap()
}

fn message_id(id: &str) -> MessageId {
    MessageId::new(id).unwrap()
}

fn at(unix_seconds: i64) -> Timestamp {
    Timestamp::from_unix_timestamp(unix_seconds).unwrap()
}

fn clocks(seconds: u64) -> Clocks {
    Clocks {
        mono: Instant::from_nanos(seconds * 1_000_000_000),
        wall: at(i64::try_from(seconds).unwrap()),
    }
}

fn config() -> Config {
    let backoff = Backoff {
        base: Duration::from_secs(1),
        max: Duration::from_secs(8),
    };
    Config {
        planner: posthaste_planner::Config {
            attempt_cap: 2,
            backoff,
            batch_limit: 8,
        },
        send: posthaste_send::Config {
            undo_window: Duration::from_secs(5),
            attempt_cap: 2,
            backoff,
        },
        tier: Tier::Versioned,
    }
}

fn state(mailboxes: &[&str], keywords: &[&str]) -> MessageState {
    MessageState {
        mailboxes: mailboxes.iter().map(|id| mailbox_id(id)).collect(),
        keywords: keywords
            .iter()
            .map(|keyword| Keyword::new(keyword).unwrap())
            .collect(),
    }
}

/// One message as a provider reports it.
#[derive(Clone)]
struct Mail {
    id: &'static str,
    mailboxes: Vec<&'static str>,
    keywords: Vec<&'static str>,
    meta: MessageMeta,
}

fn mail(id: &'static str, mailboxes: &[&'static str], date: i64) -> Mail {
    Mail {
        id,
        mailboxes: mailboxes.to_vec(),
        keywords: Vec::new(),
        meta: MessageMeta {
            subject: id.to_string(),
            from: vec!["Sender <sender@example.com>".to_string()],
            to: vec!["me@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            date: at(date),
            preview: format!("preview of {id}"),
            size: 100,
            has_attachment: false,
            thread_id: ThreadId::new(format!("t-{id}")).unwrap(),
            blob_id: BlobId::new(format!("blob-{id}")).unwrap(),
            message_id: Some(format!("{id}@example.com")),
            in_reply_to: None,
            authored_local_id: None,
        },
    }
}

impl Mail {
    fn keywords(mut self, keywords: &[&'static str]) -> Self {
        self.keywords = keywords.to_vec();
        self
    }

    fn subject(mut self, subject: &str) -> Self {
        self.meta.subject = subject.to_string();
        self
    }

    fn sender(mut self, sender: &str) -> Self {
        self.meta.from = vec![sender.to_string()];
        self
    }

    fn to(mut self, to: &[&str]) -> Self {
        self.meta.to = to.iter().map(ToString::to_string).collect();
        self
    }

    fn thread(mut self, thread: &str) -> Self {
        self.meta.thread_id = ThreadId::new(thread).unwrap();
        self
    }

    fn size(mut self, size: u64) -> Self {
        self.meta.size = size;
        self
    }

    fn attachment(mut self) -> Self {
        self.meta.has_attachment = true;
        self
    }

    fn rfc_message_id(mut self, message_id: &str) -> Self {
        self.meta.message_id = Some(message_id.to_string());
        self
    }
}

struct Harness {
    kernel: KernelStore,
    app: AppStore,
    names: BTreeMap<AccountId, String>,
    version: Cell<u64>,
    // Dropped last, after both stores have closed their connections.
    _dir: TempDir,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let (kernel, outcome) = KernelStore::open(dir.path().join("mail.sqlite")).unwrap();
        assert_eq!(outcome, OpenOutcome::Created);
        let app = AppStore::open(&kernel).unwrap();
        Self {
            kernel,
            app,
            names: BTreeMap::from([(a1(), "Work".to_string())]),
            version: Cell::new(0),
            _dir: dir,
        }
    }

    /// Five messages over six mailboxes in account `a1`.
    fn seeded() -> Self {
        let harness = Self::new();
        harness.ingest_mailboxes(
            &a1(),
            &[
                ("inbox", "Inbox", Some(MailboxRole::Inbox)),
                ("arch", "Archive", Some(MailboxRole::Archive)),
                ("sent", "Sent", Some(MailboxRole::Sent)),
                ("drafts", "Drafts", Some(MailboxRole::Drafts)),
                ("trash", "Trash", Some(MailboxRole::Trash)),
                ("proj", "Projects", None),
            ],
        );
        harness.ingest(
            &a1(),
            &[
                mail("m1", &["inbox"], 1000)
                    .keywords(&["$seen"])
                    .subject("Budget report")
                    .sender("Alice Adams <alice@example.com>")
                    .to(&["Bob <bob@example.com>"])
                    .thread("t1")
                    .size(100),
                mail("m2", &["inbox"], 2000)
                    .keywords(&["$flagged"])
                    .subject("apple pie")
                    .sender("bob@example.com")
                    .to(&["carol@example.com", "Dave D <dave@example.com>"])
                    .thread("t1")
                    .size(2000)
                    .attachment(),
                mail("m3", &["inbox", "proj"], 3000)
                    .keywords(&["$seen", "$flagged", "work"])
                    .subject("Zebra crossing")
                    .sender("Carol <carol@example.com>")
                    .size(300),
                mail("m4", &["arch"], 4000)
                    .subject("meeting notes")
                    .sender("Dave <dave@example.com>")
                    .size(400)
                    .attachment(),
                mail("m5", &["inbox"], 5000)
                    .keywords(&["$seen"])
                    .subject("50% off_sale")
                    .sender("Erin <erin@example.com>")
                    .size(500),
            ],
        );
        harness
    }

    fn next_version(&self) -> Version {
        self.version.set(self.version.get() + 1);
        Version(self.version.get())
    }

    fn run_ingest(
        &self,
        account: &AccountId,
        messages: Vec<Fact<ProviderId, MessageState>>,
        mailboxes: Vec<Fact<MailboxId, MailboxMeta>>,
        metas: Vec<(ProviderId, MessageMeta)>,
    ) {
        let version = self.next_version();
        let chunk = Chunk {
            messages,
            mailboxes,
            metas,
            listing: None,
            checkpoint: Checkpoint {
                provider: Opaque(format!("state-{}", version.0)),
                seq: version.0,
            },
            more: false,
        };
        let promises = Promises {
            tier: Tier::Versioned,
            max_batch: 8,
        };
        self.kernel.run_ingest(account, &chunk, &promises).unwrap();
    }

    fn ingest_mailboxes(
        &self,
        account: &AccountId,
        mailboxes: &[(&str, &str, Option<MailboxRole>)],
    ) {
        let version = self.next_version();
        let facts = mailboxes
            .iter()
            .map(|(id, name, role)| Fact::Present {
                id: mailbox_id(id),
                value: MailboxMeta {
                    name: (*name).to_string(),
                    parent: None,
                    role: *role,
                },
                version,
            })
            .collect();
        self.run_ingest(account, Vec::new(), facts, Vec::new());
    }

    fn ingest(&self, account: &AccountId, mails: &[Mail]) {
        let version = self.next_version();
        let facts = mails
            .iter()
            .map(|mail| Fact::Present {
                id: pid(mail.id),
                value: state(&mail.mailboxes, &mail.keywords),
                version,
            })
            .collect();
        let metas = mails
            .iter()
            .map(|mail| (pid(mail.id), mail.meta.clone()))
            .collect();
        self.run_ingest(account, facts, Vec::new(), metas);
    }

    fn ingest_gone(&self, account: &AccountId, id: &str) {
        let version = self.next_version();
        let gone = Fact::Gone {
            id: pid(id),
            version,
        };
        self.run_ingest(account, vec![gone], Vec::new(), Vec::new());
    }

    fn user(&self, event: UserEvent, seconds: u64) {
        self.kernel
            .run_user(&a1(), event, &config(), &clocks(seconds))
            .unwrap();
    }

    fn change(&self, target: MessageRef, delta: Delta) {
        self.user(
            UserEvent::Change(UserChange::Change {
                targets: vec![target],
                delta,
            }),
            0,
        );
    }

    fn page(
        &self,
        rule: &MailQueryRule,
        limit: usize,
        cursor: Option<&MessageCursor>,
        sort: MessageSortField,
        direction: SortDirection,
    ) -> Result<posthaste_domain_model::MessagePage, AppStoreError> {
        self.app
            .query_mail_list(rule, &self.names, limit, cursor, sort, direction)
    }

    /// Every message matching `rule`, oldest first.
    fn list(&self, rule: &MailQueryRule) -> Vec<MessageSummary> {
        let page = self
            .page(
                rule,
                MAX_PAGE_LIMIT,
                None,
                MessageSortField::Date,
                SortDirection::Asc,
            )
            .unwrap();
        assert!(page.next_cursor.is_none());
        page.items
    }

    fn matching(&self, nodes: Vec<MailQueryRuleNode>) -> Vec<String> {
        ids(&self.list(&all(nodes)))
    }

    /// Walks every window of a sorted list and returns the ids in order.
    fn traverse(
        &self,
        rule: &MailQueryRule,
        limit: usize,
        sort: MessageSortField,
        direction: SortDirection,
    ) -> Vec<String> {
        let mut seen = Vec::new();
        let mut cursor: Option<MessageCursor> = None;
        for _ in 0..50 {
            let page = self
                .page(rule, limit, cursor.as_ref(), sort, direction)
                .unwrap();
            assert!(page.items.len() <= limit);
            seen.extend(ids(&page.items));
            match page.next_cursor {
                Some(next) => {
                    assert_eq!(page.items.len(), limit, "a cursor follows a full window");
                    cursor = Some(next);
                }
                None => return seen,
            }
        }
        panic!("pagination did not terminate: {seen:?}");
    }

    /// `(total, unread)` of one mailbox.
    fn count(&self, mailbox: &str) -> (i64, i64) {
        let counts = self.app.query_mailbox_counts(&a1()).unwrap();
        let row = counts
            .iter()
            .find(|row| row.id.as_str() == mailbox)
            .unwrap_or_else(|| panic!("no mailbox {mailbox}"));
        (row.total_emails, row.unread_emails)
    }

    fn role_of(&self, mailbox: &str) -> Option<MailboxRole> {
        let counts = self.app.query_mailbox_counts(&a1()).unwrap();
        counts
            .iter()
            .find(|row| row.id.as_str() == mailbox)
            .unwrap_or_else(|| panic!("no mailbox {mailbox}"))
            .role
    }

    fn thread(&self, thread: &str) -> Vec<MessageSummary> {
        let view = self
            .app
            .query_thread(&a1(), &ThreadId::new(thread).unwrap(), "Work")
            .unwrap();
        assert_eq!(view.id.as_str(), thread);
        view.messages
    }
}

fn ids(items: &[MessageSummary]) -> Vec<String> {
    items.iter().map(|item| item.id.to_string()).collect()
}

fn keywords(item: &MessageSummary) -> Vec<&str> {
    item.keywords.iter().map(Keyword::as_str).collect()
}

fn mailboxes(item: &MessageSummary) -> Vec<&str> {
    item.mailbox_ids.iter().map(MailboxId::as_str).collect()
}

// ---- rule builders ----------------------------------------------------------

fn node(field: F, operator: Op, value: MailQueryValue) -> MailQueryRuleNode {
    MailQueryRuleNode::Condition(MailQueryCondition {
        field,
        operator,
        negated: false,
        value,
    })
}

fn text(field: F, operator: Op, value: &str) -> MailQueryRuleNode {
    node(field, operator, MailQueryValue::String(value.to_string()))
}

fn eq(field: F, value: &str) -> MailQueryRuleNode {
    text(field, Op::Equals, value)
}

fn contains(field: F, value: &str) -> MailQueryRuleNode {
    text(field, Op::Contains, value)
}

fn one_of(field: F, values: &[&str]) -> MailQueryRuleNode {
    node(
        field,
        Op::In,
        MailQueryValue::Strings(values.iter().map(ToString::to_string).collect()),
    )
}

fn is(field: F, value: bool) -> MailQueryRuleNode {
    node(field, Op::Equals, MailQueryValue::Bool(value))
}

fn not(node: MailQueryRuleNode) -> MailQueryRuleNode {
    match node {
        MailQueryRuleNode::Condition(condition) => {
            MailQueryRuleNode::Condition(MailQueryCondition {
                negated: !condition.negated,
                ..condition
            })
        }
        MailQueryRuleNode::Group(group) => MailQueryRuleNode::Group(MailQueryGroup {
            negated: !group.negated,
            ..group
        }),
    }
}

fn group(operator: MailQueryGroupOperator, nodes: Vec<MailQueryRuleNode>) -> MailQueryRuleNode {
    MailQueryRuleNode::Group(MailQueryGroup {
        operator,
        negated: false,
        nodes,
    })
}

fn any(nodes: Vec<MailQueryRuleNode>) -> MailQueryRuleNode {
    group(MailQueryGroupOperator::Any, nodes)
}

fn all(nodes: Vec<MailQueryRuleNode>) -> MailQueryRule {
    MailQueryRule {
        root: MailQueryGroup {
            operator: MailQueryGroupOperator::All,
            negated: false,
            nodes,
        },
    }
}

fn everything() -> MailQueryRule {
    all(Vec::new())
}
