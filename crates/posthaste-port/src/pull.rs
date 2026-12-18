use posthaste_algebra::{Fact, MessageState, RemoveAbsent};
use posthaste_vocab::{BlobId, LocalId, MailboxId, MailboxRole, ProviderId, ThreadId, Timestamp};
use serde::{Deserialize, Serialize};

use crate::{Command, Outcome, Unsent};

/// How the account's server orders its changes.
///
/// @spec docs/kernel/L2-port#3-ordering-tiers
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Tier {
    /// Every fact and every `Applied` outcome carries the server's version.
    Versioned,
    /// The applier assigns versions in arrival order.
    Linearizable,
}

/// What an adapter declares at connect time.
///
/// @spec docs/kernel/L2-port#3-ordering-tiers
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Promises {
    pub tier: Tier,
    /// The most messages one `Change` or `Destroy` may name.
    pub max_batch: usize,
}

/// A provider's continuation state, opaque to the core.
///
/// @spec docs/kernel/L2-port#1-the-port
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Opaque(pub String);

/// Where a pull continues from; stored by the applier with the facts it came with.
///
/// @spec docs/kernel/L2-port#1-the-port
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Checkpoint {
    pub provider: Opaque,
    pub seq: u64,
}

/// A complete listing of the account.
///
/// @spec docs/kernel/L2-port#1-the-port
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Listing {
    pub messages: RemoveAbsent<ProviderId>,
    pub mailboxes: RemoveAbsent<MailboxId>,
}

/// A mailbox's name, parent, and role.
///
/// @spec docs/kernel/L2-port#4-facts
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MailboxMeta {
    pub name: String,
    pub parent: Option<MailboxId>,
    pub role: Option<MailboxRole>,
}

/// A message's immutable data, stored once by the applier.
///
/// @spec docs/kernel/L2-port#4-facts
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MessageMeta {
    pub subject: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    #[serde(default)]
    pub bcc: Vec<String>,
    #[serde(default)]
    pub reply_to: Vec<String>,
    pub date: Timestamp,
    pub preview: String,
    pub size: u64,
    pub has_attachment: bool,
    pub thread_id: ThreadId,
    pub blob_id: BlobId,
    /// The `Message-ID`, normalized by `MessageIdHeader::normalize`.
    pub message_id: Option<String>,
    /// The `In-Reply-To` header value, when present.
    #[serde(default)]
    pub in_reply_to: Option<String>,
    /// Projected from `X-Posthaste-Draft-Id`; reserved for draft sync.
    pub authored_local_id: Option<LocalId>,
}

/// One attachment descriptor returned by an off-pipeline body fetch.
///
/// @spec docs/kernel/L2-driver#1-what-runs-concurrently
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FetchedAttachment {
    pub blob_id: BlobId,
    pub name: Option<String>,
    pub mime_type: String,
    pub size: u64,
    pub cid: Option<String>,
    pub is_inline: bool,
    /// Optional bytes populated when parsed directly from raw MIME (e.g. IMAP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Vec<u8>>,
}

/// Immutable body payload returned by a read-only off-pipeline helper
/// (`L2-driver §1`). Never written to the base plane.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FetchedBody {
    pub body_html: Option<String>,
    pub body_text: Option<String>,
    pub raw_mime: Option<Vec<u8>>,
    pub attachments: Vec<FetchedAttachment>,
    pub list_unsubscribe: Option<String>,
    pub list_unsubscribe_post: Option<String>,
}

/// One pull's worth of facts.
///
/// @spec docs/kernel/L2-port#1-the-port
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Chunk {
    pub messages: Vec<Fact<ProviderId, MessageState>>,
    pub mailboxes: Vec<Fact<MailboxId, MailboxMeta>>,
    /// Immutable data, sent with a message's first fact.
    pub metas: Vec<(ProviderId, MessageMeta)>,
    /// Only on the last chunk of a complete listing.
    pub listing: Option<Listing>,
    pub checkpoint: Checkpoint,
    pub more: bool,
}

/// Why a pull produced no chunk.
///
/// @spec docs/kernel/L2-port#1-the-port
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PullError {
    /// Changes nothing.
    Unreachable,
    /// The checkpoint can no longer be continued; pull again from `None`.
    Reset,
}

/// What every provider adapter implements. The one trait of the core meant to
/// have several implementations. Adapters keep no state between calls apart
/// from the connection.
///
/// @spec docs/kernel/L2-port#1-the-port
pub trait Port {
    fn pull(
        &mut self,
        from: Option<Checkpoint>,
    ) -> impl core::future::Future<Output = Result<Chunk, PullError>> + Send;
    fn execute(
        &mut self,
        command: Command,
    ) -> impl core::future::Future<Output = Result<Outcome, Unsent>> + Send;
    /// Fixed per account at connect time.
    fn promises(&self) -> Promises;
}
