//! JMAP provider adapter implementing [`posthaste_port::Port`].
//!
//! Stateless apart from the discovered session and HTTP client: all pull
//! continuation state travels in [`posthaste_port::Checkpoint`]. Declares
//! [`posthaste_port::Tier::Linearizable`], mutates messages strictly through
//! RFC 8621 patch paths (never whole-set writes), and runs server-side ensure
//! checks inside `Send`, `CreateMailbox`, and `DeleteMailbox`.
//!
//! @spec docs/kernel/L2-port

#![forbid(unsafe_code)]
#![warn(clippy::cognitive_complexity)]

mod aux;
mod config;
mod execute;
mod pull;
mod session;
mod wire;

use posthaste_port::{
    Checkpoint, Chunk, Command, Outcome, Port, Promises, PullError, Tier, Unsent,
};

pub use aux::{JmapPushEvent, JmapReader};
pub use config::{JmapAuth, JmapConfig, JmapError};
pub use session::JmapSession;

/// Stateless JMAP adapter for one account.
///
/// @spec docs/kernel/L2-port#7-adapter-strategies
pub struct JmapAdapter {
    client: session::JmapClient,
    promises: Promises,
    pull_page_size: usize,
    sender_email: Option<String>,
    sender_name: Option<String>,
}

impl JmapAdapter {
    /// Discovers the JMAP session and connects to the server.
    pub async fn connect(config: JmapConfig) -> Result<Self, JmapError> {
        let client = session::JmapClient::connect(&config).await?;
        Ok(Self::from_client(client, &config))
    }

    /// Builds an adapter from a pre-discovered [`JmapSession`], skipping
    /// `.well-known/jmap` discovery.
    pub fn from_session(session: JmapSession, config: JmapConfig) -> Result<Self, JmapError> {
        let client = session::JmapClient::from_session(session, &config)?;
        Ok(Self::from_client(client, &config))
    }

    fn from_client(client: session::JmapClient, config: &JmapConfig) -> Self {
        let max_batch = client
            .session()
            .max_objects_in_set
            .min(config.max_batch_cap)
            .max(1);
        let promises = Promises {
            tier: Tier::Linearizable,
            max_batch,
        };
        Self {
            client,
            promises,
            pull_page_size: config.pull_page_size.max(1),
            sender_email: config.sender_email.clone(),
            sender_name: config.sender_name.clone(),
        }
    }

    /// The discovered session coordinates.
    pub fn session(&self) -> &JmapSession {
        self.client.session()
    }

    /// Returns a cloneable, read-only off-pipeline [`JmapReader`] sharing the
    /// discovered session and pooled HTTP client for body/blob fetches and
    /// EventSource push listening (`L2-driver §1`).
    pub fn reader(&self) -> JmapReader {
        JmapReader::from_client(self.client.clone())
    }
}

impl Port for JmapAdapter {
    async fn pull(&mut self, from: Option<Checkpoint>) -> Result<Chunk, PullError> {
        pull::pull(&self.client, from, self.pull_page_size).await
    }

    async fn execute(&mut self, command: Command) -> Result<Outcome, Unsent> {
        execute::execute(
            &self.client,
            command,
            self.sender_email.as_deref(),
            self.sender_name.as_deref(),
        )
        .await
    }

    fn promises(&self) -> Promises {
        self.promises
    }
}
