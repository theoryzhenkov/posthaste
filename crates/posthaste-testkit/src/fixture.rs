//! Declarative TOML fixtures.
//!
//! A [`Fixture`] declares accounts and their messages (with optional field
//! overrides) in TOML. [`Harness::load_fixture_toml`](crate::Harness::load_fixture_toml)
//! parses it and drives the programmatic account-save / `seed_messages_typed`
//! helpers, so a scenario is one declarative block instead of imperative
//! setup.
//!
//! Only `driver = "mock"` is supported today; JMAP / provider-state fixtures
//! land with the live read-path (see `docs/eph/PLAN-L2-testkit-roadmap`).

use std::collections::BTreeSet;

use posthaste_algebra::MessageState;
use posthaste_port::MessageMeta;
use posthaste_vocab::{
    BlobId, Keyword, MailboxId, MessageIdHeader, ProviderId, ThreadId, Timestamp,
};

use crate::{id, ts};

/// A parsed fixture: a set of accounts with their messages.
#[derive(Debug, serde::Deserialize)]
pub struct Fixture {
    #[serde(default)]
    pub accounts: Vec<FixtureAccount>,
}

impl Fixture {
    /// Parse a fixture from a TOML string.
    pub fn parse(toml: &str) -> Result<Self, FixtureError> {
        Ok(toml::from_str(toml)?)
    }
}

/// An account declared in a fixture.
#[derive(Debug, serde::Deserialize)]
pub struct FixtureAccount {
    pub id: String,
    #[serde(default)]
    pub driver: FixtureDriver,
    #[serde(default)]
    pub messages: Vec<FixtureMessage>,
}

/// A message declared in a fixture. Every field except `id` and `mailbox`
/// defaults to the seeded-message baseline ([`default_seed`]); declaring a
/// field overrides just that field.
#[derive(Debug, Default, serde::Deserialize)]
pub struct FixtureMessage {
    pub id: String,
    pub mailbox: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub from_name: Option<String>,
    #[serde(default)]
    pub from_email: Option<String>,
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(default)]
    pub received_at: Option<Timestamp>,
    #[serde(default)]
    pub size: Option<u64>,
    /// Replaces the default `["$seen"]` keywords. `[]` clears them (unread).
    #[serde(default)]
    pub keywords: Option<BTreeSet<Keyword>>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub rfc_message_id: Option<String>,
}

/// One seeded message in kernel terms: its provider id, the mailbox/keyword
/// state of its base fact, and its immutable meta.
pub(crate) struct SeedMessage {
    pub id: ProviderId,
    pub state: MessageState,
    pub meta: MessageMeta,
}

impl FixtureMessage {
    /// Build the kernel seed (fact state + meta) from this spec, layering
    /// overrides on the [`default_seed`] baseline.
    pub(crate) fn into_seed(self) -> SeedMessage {
        let mut seed = default_seed(&self.id, &self.mailbox);
        if let Some(subject) = self.subject {
            seed.meta.subject = subject;
        }
        if self.from_name.is_some() || self.from_email.is_some() {
            let name = self.from_name.as_deref().unwrap_or(DEFAULT_FROM_NAME);
            let email = self.from_email.as_deref().unwrap_or(DEFAULT_FROM_EMAIL);
            seed.meta.from = vec![format_address(name, email)];
        }
        if let Some(preview) = self.preview {
            seed.meta.preview = preview;
        }
        if let Some(received_at) = self.received_at {
            seed.meta.date = received_at;
        }
        if let Some(size) = self.size {
            seed.meta.size = size;
        }
        if let Some(keywords) = self.keywords {
            seed.state.keywords = keywords;
        }
        if let Some(thread_id) = self.thread_id {
            seed.meta.thread_id = id::<ThreadId>(thread_id);
        }
        if let Some(rfc_message_id) = self.rfc_message_id {
            seed.meta.message_id = Some(MessageIdHeader::normalize(&rfc_message_id).to_string());
        }
        seed
    }
}

/// The account driver a fixture requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FixtureDriver {
    /// Mock driver — the working in-process path (default).
    #[default]
    Mock,
    /// JMAP over a `StalwartFixture` — not yet supported (live read-path).
    Jmap,
}

/// Errors raised while parsing or loading a fixture.
#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    /// TOML parse failure.
    #[error("fixture parse failed: {0}")]
    Parse(#[from] toml::de::Error),
    /// File read failure.
    #[error("fixture read failed: {0}")]
    Io(#[from] std::io::Error),
    /// A driver the loader does not (yet) drive.
    #[error("unsupported driver `{driver}`; only `mock` is supported (jmap/provider fixtures land with the live read-path)")]
    UnsupportedDriver { driver: &'static str },
}

const DEFAULT_FROM_NAME: &str = "Alice";
const DEFAULT_FROM_EMAIL: &str = "alice@example.com";

/// `Name <email>`, the address form adapters store in `MessageMeta`.
fn format_address(name: &str, email: &str) -> String {
    format!("{name} <{email}>")
}

/// The default keyword set for a seeded message: `[$seen]` (read). Single
/// source of truth for "a message with no declared keywords is read".
fn default_keywords() -> BTreeSet<Keyword> {
    BTreeSet::from([Keyword::SEEN])
}

/// The seeded-message baseline: a base fact state plus `MessageMeta` with
/// stable defaults that every fixture message starts from before overrides
/// apply. Single source of truth shared by [`FixtureMessage::into_seed`] and
/// the programmatic `seed_messages` tuple helper.
pub(crate) fn default_seed(message_id: &str, mailbox_id: &str) -> SeedMessage {
    SeedMessage {
        id: id::<ProviderId>(message_id),
        state: MessageState {
            mailboxes: BTreeSet::from([id::<MailboxId>(mailbox_id)]),
            keywords: default_keywords(),
        },
        meta: MessageMeta {
            subject: format!("Subject {message_id}"),
            from: vec![format_address(DEFAULT_FROM_NAME, DEFAULT_FROM_EMAIL)],
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            date: ts("2026-03-31T10:00:00Z"),
            preview: "Preview".to_string(),
            size: 42,
            has_attachment: false,
            thread_id: id::<ThreadId>(format!("thread-{message_id}")),
            blob_id: id::<BlobId>(format!("blob-{message_id}")),
            message_id: Some(format!("{message_id}@example.test")),
            in_reply_to: None,
            authored_local_id: None,
        },
    }
}
