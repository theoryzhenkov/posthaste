//! Gmail provider adapter (IMAP + SMTP) implementing [`posthaste_port::Port`].
//!
//! Stateless apart from the reused IMAP connection: all pull continuation
//! state travels in [`posthaste_port::Checkpoint`]. Declares
//! [`posthaste_port::Tier::Versioned`] ordered by `MODSEQ` (CONDSTORE), uses
//! `X-GM-MSGID` / `X-GM-THRID` for stable identity, scans All Mail, Trash, and
//! Spam, mutates labels via `UID STORE ±X-GM-LABELS` and keywords via `UID
//! STORE ±FLAGS`, moves to/from Trash and Spam via `UID MOVE`, destroys via
//! `UID EXPUNGE` (never plain `EXPUNGE`), and sends via SMTP after a
//! server-side `X-GM-RAW` ensure check.
//!
//! @spec docs/kernel/L2-port

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod aux;
mod config;
mod execute;
mod imap;
mod model;
mod pull;
mod smtp;

use posthaste_port::{
    Checkpoint, Chunk, Command, Outcome, Port, Promises, PullError, Tier, Unsent,
};

pub use aux::{GmailIdleSignal, GmailReader};
pub use config::{GmailAuth, GmailConfig, GmailError, TransportSecurity};

/// Stateless Gmail (IMAP + SMTP) adapter for one account.
///
/// @spec docs/kernel/L2-port#7-adapter-strategies
pub struct GmailAdapter {
    config: GmailConfig,
    conn: Option<imap::ImapConn>,
    promises: Promises,
}

impl GmailAdapter {
    /// Connects to Gmail IMAP, authenticates, and verifies `CONDSTORE` and
    /// `X-GM-EXT-1` capabilities.
    pub async fn connect(config: GmailConfig) -> Result<Self, GmailError> {
        let conn = imap::ImapConn::connect(&config).await?;
        let promises = Promises {
            tier: Tier::Versioned,
            max_batch: config.max_batch.max(1),
        };
        Ok(Self {
            config,
            conn: Some(conn),
            promises,
        })
    }

    /// Creates an adapter without opening the IMAP connection yet (it connects
    /// lazily on the first `pull` or `execute`).
    pub fn disconnected(config: GmailConfig) -> Self {
        let promises = Promises {
            tier: Tier::Versioned,
            max_batch: config.max_batch.max(1),
        };
        Self {
            config,
            conn: None,
            promises,
        }
    }
}

impl Port for GmailAdapter {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        pull::pull(&self.config, &mut self.conn, from).await
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        execute::execute(&self.config, &mut self.conn, command).await
    }

    fn promises(&self) -> Promises {
        self.promises
    }
}
