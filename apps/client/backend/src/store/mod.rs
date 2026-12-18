//! `AppStore`: the client backend's companion to the kernel store. It lives in
//! the kernel's SQLite file and holds what the mail core does not: the body
//! cache, the full-text index, local mailbox roles, snoozes, the undo history,
//! the address book, and automation backfill jobs. It also answers the API's
//! read queries over the kernel's views.
//!
//! Ownership (docs/backend/L1-backend §4): every `app_*` table has one writer
//! module here, listed in `tools/table-writers.map`, and this module never
//! writes a kernel table. Writes go through one serialized connection; reads
//! use a separate read-only WAL connection and never wait behind a writer.
//!
//! Every method blocks on SQLite; async callers run them off the runtime.
//!
//! @spec docs/backend/L1-backend#4-the-store
//! @spec docs/backend/L1-backend#8-query-evaluation

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use posthaste_domain_model::{
    MailQueryRule, MailboxSummary, MessageCursor, MessageDetail, MessagePage, MessageSortField,
    Recipient, RevLogSnapshot, RevLogStep, SortDirection, ThreadView,
};
use posthaste_kernel_store::KernelStore;
use posthaste_port::FetchedBody;
use posthaste_vocab::{
    AccountId, BlobId, MailboxId, MailboxRole, MessageId, ProviderId, ThreadId, Timestamp,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use thiserror::Error;

mod address;
mod address_book;
mod backfill;
mod bodies;
mod fts;
mod queries;
mod rev_log;
mod role_overrides;
mod rows;
mod rule_sql;
mod snooze;

pub use address_book::AddressBookEntry;
pub use backfill::{BackfillJob, BackfillProgress, BackfillStatus};
pub use bodies::{CachedAttachment, CachedBody};
pub use fts::FtsSync;
pub use queries::MAX_PAGE_LIMIT;
pub use rev_log::{NewRevStep, MAX_REV_LOG_HISTORY};
pub use rule_sql::OUTBOX_SCOPE;
pub use snooze::{DueSnooze, DUE_SNOOZE_BATCH_LIMIT};

/// DDL for the app tables and views.
const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Failure while opening, reading, or writing the app store.
#[derive(Debug, Error)]
pub enum AppStoreError {
    /// The app store shares the kernel's database file; an in-memory kernel
    /// store has none.
    #[error("the kernel store is in-memory; the app store needs its database file")]
    InMemoryKernelStore,
    #[error(transparent)]
    Kernel(#[from] posthaste_kernel_store::StoreError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    /// A stored value does not parse back into its type.
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
    /// The caller's rule, cursor, or value cannot be evaluated.
    #[error("invalid query: {0}")]
    InvalidQuery(String),
}

/// The app plane of the kernel's database.
///
/// @spec docs/backend/L1-backend#4-the-store
pub struct AppStore {
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
}

impl AppStore {
    /// Opens the app plane in `kernel_store`'s database file, creating its
    /// tables and replacing its views. The kernel store is opened first, so
    /// its open path has already reset a database from an older schema.
    pub fn open(kernel_store: &KernelStore) -> Result<Self, AppStoreError> {
        let path = kernel_store
            .path()
            .ok_or(AppStoreError::InMemoryKernelStore)?;
        let mut writer = Connection::open(path)?;
        writer.pragma_update(None, "foreign_keys", "ON")?;
        writer.pragma_update(None, "busy_timeout", 5000_i64)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        writer.pragma_update(None, "synchronous", "NORMAL")?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA_SQL)?;
        tx.commit()?;

        let reader = kernel_store
            .open_read_connection()?
            .ok_or(AppStoreError::InMemoryKernelStore)?;
        address::register(&reader)?;
        rule_sql::register_regexp(&reader)?;
        Ok(Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
        })
    }

    /// Runs `work` in one `BEGIN IMMEDIATE` transaction on the writer.
    fn write<T>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, AppStoreError>,
    ) -> Result<T, AppStoreError> {
        let mut connection = lock(&self.writer)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = work(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Runs `work` in one read transaction, so a query made of several
    /// statements sees a single snapshot.
    fn read<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, AppStoreError>,
    ) -> Result<T, AppStoreError> {
        let mut connection = lock(&self.reader)?;
        let tx = connection.transaction()?;
        let value = work(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Refreshes the query planner's statistics for tables that have none or
    /// have changed size tenfold (`PRAGMA optimize`). It writes SQLite's own
    /// statistics table and no row of any plane.
    ///
    /// Every index of the shared database leads with the account id. Without
    /// statistics the planner takes that column to be selective, so a thread
    /// or mailbox lookup walks the whole account instead of using its index.
    /// Call this once the first sync has filled base, and now and then after.
    pub fn optimize(&self) -> Result<(), AppStoreError> {
        // 0x10000: consider every table, not only those this connection read.
        lock(&self.writer)?.execute_batch("PRAGMA optimize = 0x10002;")?;
        Ok(())
    }

    // ---- body cache -------------------------------------------------------

    /// Caches a fetched body and its attachments, and indexes its text.
    /// Message content is immutable, so a part a later fetch omits is kept.
    pub fn store_body(
        &self,
        account: &AccountId,
        id: &ProviderId,
        body: &FetchedBody,
        fetched_at: Timestamp,
    ) -> Result<(), AppStoreError> {
        self.write(|tx| {
            bodies::store(tx, account, id, body, fetched_at)?;
            fts::index_message(tx, account, id)
        })
    }

    /// The cached body of a message, if it was fetched.
    pub fn message_body(
        &self,
        account: &AccountId,
        id: &ProviderId,
    ) -> Result<Option<CachedBody>, AppStoreError> {
        self.read(|conn| bodies::read(conn, account, id))
    }

    /// The cached raw MIME of a message, if it was fetched.
    pub fn raw_mime(
        &self,
        account: &AccountId,
        id: &ProviderId,
    ) -> Result<Option<Vec<u8>>, AppStoreError> {
        self.read(|conn| bodies::read_raw_mime(conn, account, id))
    }

    /// The attachment a blob belongs to, with its bytes when they are cached.
    /// When several messages carry the blob, the lowest message id answers.
    pub fn find_attachment_by_blob(
        &self,
        account: &AccountId,
        blob: &BlobId,
    ) -> Result<Option<CachedAttachment>, AppStoreError> {
        self.read(|conn| bodies::find_attachment_by_blob(conn, account, blob))
    }

    /// Caches the bytes of every attachment carrying `blob`. Returns how many
    /// attachment rows took them.
    pub fn set_attachment_bytes(
        &self,
        account: &AccountId,
        blob: &BlobId,
        bytes: &[u8],
    ) -> Result<usize, AppStoreError> {
        self.write(|tx| bodies::set_attachment_bytes(tx, account, blob, bytes))
    }

    // ---- full-text index --------------------------------------------------

    /// Brings the account's full-text index in line with base: indexes
    /// messages that have none and drops messages base no longer shows.
    /// Idempotent; work is proportional to the account's message count.
    pub fn sync_fts(&self, account: &AccountId) -> Result<FtsSync, AppStoreError> {
        self.write(|tx| fts::sync_account(tx, account))
    }

    // ---- local mailbox roles ----------------------------------------------

    /// The local role override of a mailbox, if it has one.
    pub fn role_override(
        &self,
        account: &AccountId,
        mailbox: &MailboxId,
    ) -> Result<Option<MailboxRole>, AppStoreError> {
        self.read(|conn| role_overrides::get(conn, account, mailbox))
    }

    /// Gives `mailbox` the role locally, taking it from any mailbox that held
    /// it by override.
    pub fn set_role_override(
        &self,
        account: &AccountId,
        mailbox: &MailboxId,
        role: MailboxRole,
    ) -> Result<(), AppStoreError> {
        self.write(|tx| role_overrides::set(tx, account, mailbox, role))
    }

    /// Removes a mailbox's local role, so its provider role shows again.
    /// Returns whether it had one.
    pub fn clear_role_override(
        &self,
        account: &AccountId,
        mailbox: &MailboxId,
    ) -> Result<bool, AppStoreError> {
        self.write(|tx| role_overrides::clear(tx, account, mailbox))
    }

    // ---- snooze -----------------------------------------------------------

    /// Records when a snoozed message returns, replacing an earlier time.
    pub fn snooze(
        &self,
        account: &AccountId,
        id: &ProviderId,
        until_unix: i64,
    ) -> Result<(), AppStoreError> {
        self.write(|tx| snooze::upsert(tx, account, id, until_unix))
    }

    /// Forgets a message's return time. Returns whether it had one.
    pub fn clear_snooze(
        &self,
        account: &AccountId,
        id: &ProviderId,
    ) -> Result<bool, AppStoreError> {
        self.write(|tx| snooze::clear(tx, account, id))
    }

    /// Snoozes due at `now_unix`, earliest first, across all accounts: at
    /// most [`DUE_SNOOZE_BATCH_LIMIT`] per call.
    pub fn due_snoozes(&self, now_unix: i64) -> Result<Vec<DueSnooze>, AppStoreError> {
        self.read(|conn| snooze::due(conn, now_unix))
    }

    // ---- undo history -----------------------------------------------------

    /// Appends a step as the topmost applied one, dropping the undone steps
    /// above the cursor and the oldest beyond [`MAX_REV_LOG_HISTORY`].
    pub fn append_rev_step(
        &self,
        account: &AccountId,
        step: &NewRevStep<'_>,
        created_at: Timestamp,
    ) -> Result<RevLogStep, AppStoreError> {
        self.write(|tx| rev_log::append(tx, account, step, created_at))
    }

    /// Moves the cursor below the topmost applied step and returns that step,
    /// the one to revert. `None` when nothing is applied.
    pub fn rev_step_back(&self, account: &AccountId) -> Result<Option<RevLogStep>, AppStoreError> {
        self.write(|tx| rev_log::step_back(tx, account))
    }

    /// Moves the cursor onto the first undone step and returns it, the one to
    /// re-apply. `None` when nothing is undone.
    pub fn rev_step_forward(
        &self,
        account: &AccountId,
    ) -> Result<Option<RevLogStep>, AppStoreError> {
        self.write(|tx| rev_log::step_forward(tx, account))
    }

    /// The account's steps in order, with the cursor and the redo tail.
    pub fn rev_log_snapshot(&self, account: &AccountId) -> Result<RevLogSnapshot, AppStoreError> {
        self.read(|conn| rev_log::snapshot(conn, account))
    }

    // ---- address book -----------------------------------------------------

    /// Records that the addresses were used at `used_at`.
    pub fn record_addresses(
        &self,
        account: &AccountId,
        addresses: &[Recipient],
        used_at: Timestamp,
    ) -> Result<(), AppStoreError> {
        self.write(|tx| address_book::record(tx, account, addresses, used_at))
    }

    /// The account's addresses, most recently used first.
    pub fn list_addresses(
        &self,
        account: &AccountId,
        limit: usize,
    ) -> Result<Vec<AddressBookEntry>, AppStoreError> {
        self.read(|conn| address_book::list(conn, account, limit))
    }

    // ---- automation backfill jobs -----------------------------------------

    /// Records a new pending job for a rule.
    pub fn create_backfill_job(
        &self,
        account: &AccountId,
        rule_id: &str,
        started_at: Timestamp,
    ) -> Result<BackfillJob, AppStoreError> {
        self.write(|tx| backfill::create(tx, account, rule_id, started_at))
    }

    /// Records a job's progress at `now` and returns the job; `None` when no
    /// job has the id.
    pub fn update_backfill_job(
        &self,
        id: i64,
        progress: &BackfillProgress,
        now: Timestamp,
    ) -> Result<Option<BackfillJob>, AppStoreError> {
        self.write(|tx| backfill::update(tx, id, progress, now))
    }

    /// The account's jobs, oldest first.
    pub fn list_backfill_jobs(
        &self,
        account: &AccountId,
    ) -> Result<Vec<BackfillJob>, AppStoreError> {
        self.read(|conn| backfill::list(conn, account))
    }

    // ---- queries over the views -------------------------------------------

    /// One window of the messages matching `rule`, ordered by `sort_field`
    /// and then by account and message id. `limit` is clamped to
    /// `1..=`[`MAX_PAGE_LIMIT`]. `account_names` supplies the source name of
    /// each account; an account missing from it is named by its id.
    pub fn query_mail_list(
        &self,
        rule: &MailQueryRule,
        account_names: &BTreeMap<AccountId, String>,
        limit: usize,
        cursor: Option<&MessageCursor>,
        sort_field: MessageSortField,
        direction: SortDirection,
    ) -> Result<MessagePage, AppStoreError> {
        let list = queries::MailList {
            rule,
            account_names,
            limit,
            cursor,
            sort_field,
            direction,
        };
        self.read(|conn| queries::mail_list(conn, &list))
    }

    /// The messages of a thread, oldest first.
    pub fn query_thread(
        &self,
        account: &AccountId,
        thread: &ThreadId,
        account_name: &str,
    ) -> Result<ThreadView, AppStoreError> {
        self.read(|conn| queries::thread(conn, account, thread, account_name))
    }

    /// The account's mailboxes with live total and unread counts.
    pub fn query_mailbox_counts(
        &self,
        account: &AccountId,
    ) -> Result<Vec<MailboxSummary>, AppStoreError> {
        self.read(|conn| queries::mailbox_counts(conn, account))
    }

    /// One message with its cached body. `id` is a provider id or the
    /// `LocalId` of an authored message.
    pub fn query_message_detail(
        &self,
        account: &AccountId,
        id: &MessageId,
        account_name: &str,
    ) -> Result<Option<MessageDetail>, AppStoreError> {
        self.read(|conn| queries::message_detail(conn, account, id, account_name))
    }

    /// The account's tags: its keywords that are not system keywords.
    pub fn query_tags(&self, account: &AccountId) -> Result<Vec<String>, AppStoreError> {
        self.read(|conn| queries::tags(conn, account))
    }
}

fn lock(connection: &Mutex<Connection>) -> Result<MutexGuard<'_, Connection>, AppStoreError> {
    connection
        .lock()
        .map_err(|_| AppStoreError::Corrupt("app store connection mutex poisoned".into()))
}

/// A stored value that failed to parse back into its type.
fn corrupt(what: &str, error: impl std::fmt::Display) -> AppStoreError {
    AppStoreError::Corrupt(format!("{what}: {error}"))
}
