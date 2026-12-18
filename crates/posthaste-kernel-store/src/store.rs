//! `KernelStore`: wraps one SQLite connection and executes each of the five
//! kernel transactions atomically via `BEGIN IMMEDIATE`, routing every table
//! write through its single-writer module.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use posthaste_algebra::{MessageState, Version};
use posthaste_kernel::{
    claim, ingest, restart, settle, user, Config, JournalWrite, UserEvent, Writes,
};
use posthaste_planner::mailbox::MailboxRequest;
use posthaste_planner::PatchRow;
use posthaste_port::{Checkpoint, Chunk, Command, MailboxRequestId, Outcome, Promises, Unsent};
use posthaste_send::Authored;
use posthaste_vocab::{
    AccountId, BlobId, Clocks, Instant, LocalId, MailboxId, MessageRef, ProviderId,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::view::{StoredNotice, ViewMailbox};
use crate::{load, schema, view, writers, OpenOutcome, StoreError, UserError};

/// Result of a [`KernelStore::run_claim`] transaction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaimOutcome {
    /// The command claimed and recorded in the journal, if any.
    pub command: Option<Command>,
    /// Earliest unit deadline still in the future.
    pub deadline: Option<Instant>,
    /// Full writes committed by the transaction.
    pub writes: Writes,
}

/// One SQLite database holding all four kernel planes and their stateless SQL
/// views.
///
/// Writes serialize through one `BEGIN IMMEDIATE` writer connection; for
/// file-backed stores in WAL mode, read-only view queries use a separate
/// read-only connection so concurrent readers never stall behind an active
/// write transaction.
///
/// @spec docs/kernel/L1-kernel#2-the-planes
/// @spec docs/backend/L1-backend#4-the-store
pub struct KernelStore {
    writer: Mutex<Connection>,
    reader: Option<Mutex<Connection>>,
    path: Option<PathBuf>,
}

impl KernelStore {
    /// Opens (or creates / recreates on older schema) a file-backed store.
    /// Refuses a database whose schema version is newer than [`crate::SCHEMA_VERSION`].
    pub fn open(path: impl AsRef<Path>) -> Result<(Self, OpenOutcome), StoreError> {
        let path = path.as_ref();
        let (writer, outcome) = schema::open_file(path)?;
        let reader = schema::open_read_only(path)?;
        Ok((
            Self {
                writer: Mutex::new(writer),
                reader: Some(Mutex::new(reader)),
                path: Some(path.to_path_buf()),
            },
            outcome,
        ))
    }

    /// Opens an ephemeral in-memory store with the current schema installed.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = schema::open_in_memory()?;
        Ok(Self {
            writer: Mutex::new(conn),
            reader: None,
            path: None,
        })
    }

    /// Path to the backing SQLite file, or `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Opens a fresh read-only WAL connection to the backing SQLite file for
    /// callers (such as concurrent query evaluators) that want their own
    /// non-blocking reader. Returns `None` for an in-memory store.
    pub fn open_read_connection(&self) -> Result<Option<Connection>, StoreError> {
        self.path.as_deref().map(schema::open_read_only).transpose()
    }

    fn lock_write(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.writer
            .lock()
            .map_err(|_| StoreError::Corrupt("store writer mutex poisoned".into()))
    }

    fn lock_read(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        match &self.reader {
            Some(reader) => reader
                .lock()
                .map_err(|_| StoreError::Corrupt("store reader mutex poisoned".into())),
            None => self.lock_write(),
        }
    }

    // ---- the five kernel transactions -------------------------------------

    /// Commits a user event in one write transaction (L2-driver §3).
    pub fn run_user(
        &self,
        account: &AccountId,
        event: UserEvent,
        config: &Config,
        now: &Clocks,
    ) -> Result<Writes, UserError> {
        let mut conn = self.lock_write()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let input = load::load_user_input(&tx, account, &event)?;
        let is_change = matches!(event, UserEvent::Change(_));
        let is_mailbox = matches!(event, UserEvent::Mailbox(_));
        let writes = user(&input, event, config, now).map_err(UserError::Rejected)?;
        commit_writes(&tx, account, &writes)?;
        if is_change && !writes.patches.is_empty() {
            writers::counters::write(
                &tx,
                account,
                input.next_order.saturating_add(1),
                input.next_request.0,
            )?;
        } else if is_mailbox && !writes.requests.is_empty() {
            writers::counters::write(
                &tx,
                account,
                input.next_order,
                input.next_request.0.saturating_add(1),
            )?;
        }
        tx.commit().map_err(StoreError::from)?;
        Ok(writes)
    }

    /// Merges one pulled chunk into base in one write transaction (L2-port §5).
    pub fn run_ingest(
        &self,
        account: &AccountId,
        chunk: &Chunk,
        promises: &Promises,
    ) -> Result<Writes, StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let input = load::load_ingest_input(&tx, account, chunk)?;
        let writes = ingest(&input, chunk, promises);
        commit_writes(&tx, account, &writes)?;
        tx.commit()?;
        Ok(writes)
    }

    /// Polls send, mailboxes, and patches in order, applies retirements and
    /// rekeys, and journals the first command in one write transaction
    /// (L2-driver §2).
    pub fn run_claim(
        &self,
        account: &AccountId,
        config: &Config,
        now: &Clocks,
    ) -> Result<ClaimOutcome, StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let input = load::load_claim_input(&tx, account)?;
        let writes = claim(&input, config, now);
        commit_writes(&tx, account, &writes)?;
        tx.commit()?;
        let command = match &writes.journal {
            JournalWrite::Claim(cmd) => Some(cmd.clone()),
            JournalWrite::Keep | JournalWrite::Clear => None,
        };
        let deadline = writes.deadline;
        Ok(ClaimOutcome {
            command,
            deadline,
            writes,
        })
    }

    /// Settles the journaled command with its outcome (or `Unsent`) in one
    /// write transaction (L2-driver §2, §4).
    pub fn run_settle(
        &self,
        account: &AccountId,
        command: &Command,
        result: Result<Outcome, Unsent>,
        config: &Config,
        now: &Clocks,
    ) -> Result<Writes, StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let input = load::load_settle_input(&tx, account, command)?;
        let arrival = Version(
            input
                .checkpoint
                .as_ref()
                .map_or(1, |c| c.seq.saturating_add(1)),
        );
        let writes = settle(&input, command, result, config, now, arrival);
        commit_writes(&tx, account, &writes)?;
        tx.commit()?;
        Ok(writes)
    }

    /// Runs startup recovery in one write transaction: settles any journal row
    /// as unknown and re-arms monotonic deadlines (L2-driver §4).
    pub fn run_restart(
        &self,
        account: &AccountId,
        config: &Config,
        now: &Clocks,
    ) -> Result<Writes, StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let input = load::load_restart_input(&tx, account)?;
        let writes = restart(&input, config, now);
        commit_writes(&tx, account, &writes)?;
        tx.commit()?;
        Ok(writes)
    }

    /// Applies a pre-computed [`Writes`] atomically through each table's writer
    /// module (useful for tests and model-checker state loading).
    pub fn apply_writes(&self, account: &AccountId, writes: &Writes) -> Result<(), StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        commit_writes(&tx, account, writes)?;
        tx.commit()?;
        Ok(())
    }

    /// Dismisses one notice by id for `account`.
    pub fn dismiss_notice(&self, account: &AccountId, id: i64) -> Result<(), StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        writers::notices::dismiss(&tx, account, id)?;
        tx.commit()?;
        Ok(())
    }

    // ---- read-only view and state queries ---------------------------------

    /// Effective state of one remote message from `view_messages`,
    /// `view_message_mailboxes`, and `view_message_keywords`.
    pub fn view_message(
        &self,
        account: &AccountId,
        id: &ProviderId,
    ) -> Result<Option<MessageState>, StoreError> {
        let conn = self.lock_read()?;
        view::view_message(&conn, account, id)
    }

    /// Effective state of every visible remote message for `account`.
    pub fn view_all_messages(
        &self,
        account: &AccountId,
    ) -> Result<BTreeMap<ProviderId, MessageState>, StoreError> {
        let conn = self.lock_read()?;
        view::view_all_messages(&conn, account)
    }

    /// Visible remote message count per mailbox, computed live over
    /// `view_message_mailboxes`.
    pub fn view_mailbox_counts(
        &self,
        account: &AccountId,
    ) -> Result<BTreeMap<MailboxId, u64>, StoreError> {
        let conn = self.lock_read()?;
        view::view_mailbox_counts(&conn, account)
    }

    /// Mailboxes with pending creates, renames, and deletes reflected from
    /// `view_mailboxes`.
    pub fn view_mailboxes(&self, account: &AccountId) -> Result<Vec<ViewMailbox>, StoreError> {
        let conn = self.lock_read()?;
        view::view_mailboxes(&conn, account)
    }

    /// Lowest Sent copy in base for an authored message, via `view_sent_copies`.
    pub fn sent_copy(
        &self,
        account: &AccountId,
        local: &LocalId,
    ) -> Result<Option<ProviderId>, StoreError> {
        let conn = self.lock_read()?;
        load::load_sent_copy(&conn, account, local)
    }

    /// All authored messages currently in the authored plane.
    pub fn authored_messages(&self, account: &AccountId) -> Result<Vec<Authored>, StoreError> {
        let conn = self.lock_read()?;
        load::load_all_authored(&conn, account)
    }

    /// All notices currently recorded for `account`.
    pub fn notices(&self, account: &AccountId) -> Result<Vec<StoredNotice>, StoreError> {
        let conn = self.lock_read()?;
        view::view_notices(&conn, account)
    }

    /// Stored checkpoint for `account`, if any.
    pub fn checkpoint(&self, account: &AccountId) -> Result<Option<Checkpoint>, StoreError> {
        let conn = self.lock_read()?;
        load::load_checkpoint(&conn, account)
    }

    /// Currently journaled command for `account`, if any.
    pub fn journal(&self, account: &AccountId) -> Result<Option<Command>, StoreError> {
        let conn = self.lock_read()?;
        load::load_journal(&conn, account)
    }

    /// Pending patch rows for `account`, keyed by message target.
    pub fn pending_patches(
        &self,
        account: &AccountId,
    ) -> Result<BTreeMap<MessageRef, PatchRow>, StoreError> {
        let conn = self.lock_read()?;
        load::load_all_patch_rows(&conn, account)
    }

    /// Pending mailbox requests for `account`, keyed by request id.
    pub fn pending_mailbox_requests(
        &self,
        account: &AccountId,
    ) -> Result<BTreeMap<MailboxRequestId, MailboxRequest>, StoreError> {
        let conn = self.lock_read()?;
        load::load_all_mailbox_requests(&conn, account)
    }

    /// Stored provider blob id for a base message, if present.
    pub fn message_blob_id(
        &self,
        account: &AccountId,
        id: &ProviderId,
    ) -> Result<Option<BlobId>, StoreError> {
        let conn = self.lock_read()?;
        load::load_message_blob_id(&conn, account, id)
    }

    /// Every present (non-gone) base message id for `account`.
    pub fn base_message_ids(&self, account: &AccountId) -> Result<Vec<ProviderId>, StoreError> {
        let conn = self.lock_read()?;
        load::load_present_message_ids(&conn, account)
    }

    /// Best-effort read-only salvage of local work (`authored_messages`,
    /// `patch_rows`, `mailbox_requests`) from a quarantined database file so
    /// it can be re-applied into a freshly opened store via [`Self::apply_writes`].
    pub fn salvage_local_planes(path: &Path) -> Result<Vec<(AccountId, Writes)>, StoreError> {
        let conn = schema::open_read_only(path)?;
        load::salvage_local_planes(&conn)
    }

    /// Removes all kernel-plane rows belonging to `account` in one transaction.
    pub fn delete_account(&self, account: &AccountId) -> Result<(), StoreError> {
        let mut conn = self.lock_write()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        writers::patches::delete_account(&tx, account)?;
        writers::authored::delete_account(&tx, account)?;
        writers::mailbox_requests::delete_account(&tx, account)?;
        writers::journal::delete_account(&tx, account)?;
        writers::notices::delete_account(&tx, account)?;
        writers::base_metas::delete_account(&tx, account)?;
        writers::base_messages::delete_account(&tx, account)?;
        writers::base_mailboxes::delete_account(&tx, account)?;
        writers::base_checkpoints::delete_account(&tx, account)?;
        writers::counters::delete_account(&tx, account)?;
        tx.commit()?;
        Ok(())
    }
}

fn commit_writes(
    tx: &Transaction<'_>,
    account: &AccountId,
    writes: &Writes,
) -> Result<(), StoreError> {
    writers::base_messages::write(tx, account, &writes.messages)?;
    writers::base_mailboxes::write(tx, account, &writes.mailboxes)?;
    writers::base_metas::write(tx, account, &writes.metas)?;
    writers::patches::write(tx, account, &writes.patches)?;
    writers::mailbox_requests::write(tx, account, &writes.requests)?;
    writers::authored::write(tx, account, &writes.authored)?;
    writers::journal::write(tx, account, &writes.journal)?;
    writers::notices::append(tx, account, &writes.notices)?;
    writers::base_checkpoints::write(tx, account, writes.checkpoint.as_ref())?;
    Ok(())
}
