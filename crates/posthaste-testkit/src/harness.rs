use std::collections::BTreeSet;
use std::sync::Arc;

use posthaste_algebra::{Fact, MessageState, Version};
use posthaste_config::{ConfigRepository, TomlConfigRepository};
use posthaste_domain_model::{AccountDriver, AccountSettings, AccountTransportSettings};
use posthaste_kernel_store::KernelStore;
use posthaste_port::{Checkpoint, Chunk, MailboxMeta, MessageMeta, Opaque, Promises, Tier};
use posthaste_vocab::{
    AccountId, BlobId, LocalId, MailboxId, MailboxRole, ProviderId, ThreadId, Timestamp,
};
use rusqlite::params;

use crate::fixture::{
    Fixture, FixtureAccount, FixtureDriver, FixtureError, FixtureMessage, SeedMessage,
};
use crate::guard::TempDirGuard;
use crate::id;
use crate::paths::temp_root;

/// What a seed declares at connect time: the applier stamps every seeded fact
/// with the next arrival number, so a later seed of the same id always wins.
const SEED_PROMISES: Promises = Promises {
    tier: Tier::Linearizable,
    max_batch: 64,
};

/// Disposable integration harness: a TOML config repository and a mail-kernel
/// SQLite store, both rooted under a fresh temp directory.
///
/// The config repository and the store are exposed so tests can save accounts,
/// run kernel transactions (or hand the store to a `posthaste-driver` loop),
/// and read the effective view directly. The temp root is a [`TempDirGuard`]
/// guard (P6): it is removed on drop, including a panicking unwind, so a
/// failing test leaves nothing behind in `$TMPDIR`.
pub struct Harness {
    pub config: Arc<TomlConfigRepository>,
    pub store: Arc<KernelStore>,
    /// Kept alive only for its Drop side effect (recursive removal, P6).
    _root: TempDirGuard,
}

/// One message as the kernel view shows it: the effective state
/// (`apply(base, patch)`) joined with the immutable meta base stored for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewMessage {
    pub id: ProviderId,
    /// The version of the base entry the view row is computed from (the
    /// provider's own version in the versioned tier, e.g. Gmail `MODSEQ`).
    pub version: u64,
    pub state: MessageState,
    pub meta: MessageMeta,
}

impl Harness {
    /// Opens a fresh disposable config repository + kernel store.
    pub fn new() -> Self {
        let root = temp_root("posthaste-testkit-harness");
        let config_root = root.join("config");
        let state_root = root.join("state");
        let config =
            TomlConfigRepository::open(&config_root).expect("config repository should open");
        config
            .initialize_defaults()
            .expect("config defaults should initialize");
        let (store, _outcome) =
            KernelStore::open(state_root.join("kernel.sqlite")).expect("kernel store should open");
        Self {
            config: Arc::new(config),
            store: Arc::new(store),
            _root: root,
        }
    }

    /// Saves a source account with the given driver and transport settings.
    pub fn save_account(
        &self,
        id: &str,
        name: &str,
        driver: AccountDriver,
        transport: AccountTransportSettings,
    ) {
        self.config
            .save_source(&AccountSettings {
                id: crate::id::<AccountId>(id),
                name: name.to_string(),
                full_name: Some("Dev Account".to_string()),
                signature: None,
                email_patterns: vec!["dev@example.org".to_string()],
                driver,
                enabled: true,
                appearance: None,
                transport,
                created_at: Timestamp::UNIX_EPOCH,
                updated_at: Timestamp::UNIX_EPOCH,
            })
            .expect("account should save");
    }

    /// Seed `(message_id, mailbox_id)` pairs into an account's base plane via
    /// one ingest transaction (bypasses any provider — for unit/integration
    /// setup). Convenience wrapper around
    /// [`seed_messages_typed`](Self::seed_messages_typed) for specs with no
    /// field overrides.
    pub fn seed_messages(&self, account_id: &AccountId, messages: &[(&str, &str)]) {
        let typed: Vec<FixtureMessage> = messages
            .iter()
            .map(|(id, mailbox)| FixtureMessage {
                id: (*id).to_string(),
                mailbox: (*mailbox).to_string(),
                ..FixtureMessage::default()
            })
            .collect();
        self.seed_messages_typed(account_id, typed);
    }

    /// Seed typed fixture messages into an account's base plane via one
    /// `KernelStore::run_ingest` transaction (bypasses any provider). Each
    /// message's declared fields override the `fixture::default_seed`
    /// baseline; every mailbox a message names is seeded alongside it, with
    /// its role parsed from the id (`inbox`, `archive`, ...).
    ///
    /// The seed runs in the linearizable tier, so each call's facts take the
    /// next arrival number and replace an earlier seed of the same message
    /// id. Meta is immutable in the kernel (stored once per message), so
    /// re-seeding an id updates its mailboxes and keywords but not its meta.
    pub fn seed_messages_typed(&self, account_id: &AccountId, messages: Vec<FixtureMessage>) {
        let mailbox_ids: BTreeSet<&str> = messages.iter().map(|m| m.mailbox.as_str()).collect();
        // The applier restamps every version in the linearizable tier; the
        // value given here is never stored.
        let unstamped = Version(0);
        let mailboxes = mailbox_ids
            .iter()
            .map(|mb| Fact::Present {
                id: id::<MailboxId>(*mb),
                value: MailboxMeta {
                    name: (*mb).to_string(),
                    parent: None,
                    role: MailboxRole::parse(mb),
                },
                version: unstamped,
            })
            .collect();
        let seeds: Vec<SeedMessage> = messages
            .into_iter()
            .map(FixtureMessage::into_seed)
            .collect();
        let chunk = Chunk {
            messages: seeds
                .iter()
                .map(|seed| Fact::Present {
                    id: seed.id.clone(),
                    value: seed.state.clone(),
                    version: unstamped,
                })
                .collect(),
            mailboxes,
            metas: seeds.into_iter().map(|seed| (seed.id, seed.meta)).collect(),
            listing: None,
            checkpoint: Checkpoint {
                provider: Opaque("testkit-seed".to_string()),
                seq: 0,
            },
            more: false,
        };
        self.store
            .run_ingest(account_id, &chunk, &SEED_PROMISES)
            .expect("seed chunk should ingest");
    }

    /// Load a declarative TOML [`Fixture`](crate::fixture::Fixture) from a
    /// string, creating each account (mock driver) and seeding its messages.
    /// Returns the created account ids in declaration order.
    pub fn load_fixture_toml(&self, toml: &str) -> Result<Vec<AccountId>, FixtureError> {
        let fixture = Fixture::parse(toml)?;
        let mut accounts = Vec::with_capacity(fixture.accounts.len());
        for account in fixture.accounts {
            let id = self.load_fixture_account(account)?;
            accounts.push(id);
        }
        Ok(accounts)
    }

    /// Load a declarative TOML fixture from a file. See
    /// [`load_fixture_toml`](Self::load_fixture_toml).
    pub fn load_fixture(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Vec<AccountId>, FixtureError> {
        let contents = std::fs::read_to_string(path)?;
        self.load_fixture_toml(&contents)
    }

    fn load_fixture_account(&self, account: FixtureAccount) -> Result<AccountId, FixtureError> {
        match account.driver {
            FixtureDriver::Mock => {
                let id = id::<AccountId>(account.id.as_str());
                self.save_account(
                    &account.id,
                    &account.id,
                    AccountDriver::Mock,
                    AccountTransportSettings::default(),
                );
                if !account.messages.is_empty() {
                    self.seed_messages_typed(&id, account.messages);
                }
                Ok(id)
            }
            FixtureDriver::Jmap => Err(FixtureError::UnsupportedDriver { driver: "jmap" }),
        }
    }

    /// Every message the kernel view shows for `account_id`, in provider-id
    /// order: the effective state from `KernelStore::view_all_messages` joined
    /// with the stored meta. `KernelStore` exposes no meta read (the backend
    /// queries the views with its own SQL), so the meta comes from a read-only
    /// connection over `view_messages` + `base_message_metas`.
    pub fn messages(&self, account_id: &AccountId) -> Vec<ViewMessage> {
        let mut states = self
            .store
            .view_all_messages(account_id)
            .expect("view should read");
        let conn = self
            .store
            .open_read_connection()
            .expect("read connection should open")
            .expect("the harness store is file-backed");
        let mut stmt = conn
            .prepare(
                "SELECT vm.provider_id, vm.version, meta.subject, meta.from_json, meta.to_json,
                        meta.cc_json, meta.bcc_json, meta.reply_to_json, meta.date, meta.preview,
                        meta.size, meta.has_attachment, meta.thread_id, meta.blob_id,
                        meta.message_id, meta.in_reply_to, meta.authored_local_id
                 FROM view_messages vm
                 JOIN base_message_metas meta
                   ON meta.account_id = vm.account_id AND meta.provider_id = vm.provider_id
                 WHERE vm.account_id = ?1
                 ORDER BY vm.provider_id ASC",
            )
            .expect("view query should prepare");
        let rows = stmt
            .query_map(params![account_id.as_str()], |row| {
                let provider_id: String = row.get(0)?;
                let version: i64 = row.get(1)?;
                Ok((provider_id, version, meta_from_row(row)?))
            })
            .expect("view query should run");
        rows.map(|row| {
            let (provider_id, version, meta) = row.expect("view row should decode");
            let id = id::<ProviderId>(provider_id);
            let state = states
                .remove(&id)
                .expect("a view_messages row has an effective state");
            ViewMessage {
                id,
                version: u64::try_from(version).expect("versions are non-negative"),
                state,
                meta,
            }
        })
        .collect()
    }

    /// The messages the kernel view currently shows in `mailbox` for
    /// `account_id`.
    pub fn messages_in(&self, account_id: &AccountId, mailbox: &MailboxId) -> Vec<ViewMessage> {
        self.messages(account_id)
            .into_iter()
            .filter(|message| message.state.mailboxes.contains(mailbox))
            .collect()
    }
}

impl Default for Harness {
    fn default() -> Self {
        Self::new()
    }
}

/// Decodes the meta columns selected by [`Harness::messages`] (indices 2..=16).
fn meta_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageMeta> {
    let size: i64 = row.get(10)?;
    let date: String = row.get(8)?;
    Ok(MessageMeta {
        subject: row.get(2)?,
        from: addresses(row, 3)?,
        to: addresses(row, 4)?,
        cc: addresses(row, 5)?,
        bcc: addresses(row, 6)?,
        reply_to: addresses(row, 7)?,
        date: date.parse().map_err(|error| decode_error(8, error))?,
        preview: row.get(9)?,
        size: u64::try_from(size).map_err(|error| decode_error(10, error))?,
        has_attachment: row.get::<_, i64>(11)? != 0,
        thread_id: ThreadId::new(row.get::<_, String>(12)?)
            .map_err(|error| decode_error(12, error))?,
        blob_id: BlobId::new(row.get::<_, String>(13)?).map_err(|error| decode_error(13, error))?,
        message_id: row.get(14)?,
        in_reply_to: row.get(15)?,
        authored_local_id: row
            .get::<_, Option<String>>(16)?
            .map(LocalId::new)
            .transpose()
            .map_err(|error| decode_error(16, error))?,
    })
}

/// One JSON-encoded address-list column.
fn addresses(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Vec<String>> {
    let raw: String = row.get(index)?;
    serde_json::from_str(&raw).map_err(|error| decode_error(index, error))
}

fn decode_error(
    index: usize,
    error: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}
