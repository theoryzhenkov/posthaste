use std::time::Duration;

use thiserror::Error;

/// Authentication credentials for a JMAP server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JmapAuth {
    Basic { username: String, password: String },
    Bearer(String),
}

/// Configuration for connecting [`crate::JmapAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JmapConfig {
    /// Server base URL (e.g. `https://jmap.example.com`) or direct session URL.
    pub url: String,
    pub auth: JmapAuth,
    /// Per-request HTTP timeout for pull and metadata calls.
    pub timeout: Duration,
    /// Per-request HTTP timeout for `Send` submissions.
    pub send_timeout: Duration,
    /// Maximum JMAP JSON response payload size in bytes before rejecting.
    pub max_response_bytes: usize,
    /// Maximum blob/body download payload size in bytes before rejecting.
    pub max_blob_bytes: usize,
    /// Maximum emails fetched per `pull` chunk.
    pub pull_page_size: usize,
    /// Upper bound on `Promises::max_batch` (further bounded by the server's
    /// `maxObjectsInSet` capability).
    pub max_batch_cap: usize,
    /// Optional explicit sender email when selecting among multiple JMAP
    /// identities.
    pub sender_email: Option<String>,
    /// Optional explicit sender display name override.
    pub sender_name: Option<String>,
}

impl JmapConfig {
    /// Creates a config with sensible defaults (30s request timeout, 60s send
    /// timeout, 16 MiB response cap, 100-item pages, 64-item max batch).
    pub fn new(url: impl Into<String>, auth: JmapAuth) -> Self {
        Self {
            url: url.into(),
            auth,
            timeout: Duration::from_secs(30),
            send_timeout: Duration::from_secs(60),
            max_response_bytes: 16 * 1024 * 1024,
            max_blob_bytes: 50 * 1024 * 1024,
            pull_page_size: 100,
            max_batch_cap: 64,
            sender_email: None,
            sender_name: None,
        }
    }
}

/// Errors returned while discovering a JMAP session or building the client.
#[derive(Debug, Error)]
pub enum JmapError {
    #[error("invalid JMAP URL {url:?}: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("failed to build HTTP client: {0}")]
    HttpClient(String),
    #[error("failed to connect to JMAP server: {0}")]
    Connect(String),
    #[error("JMAP authentication failed (HTTP {0})")]
    Unauthorized(u16),
    #[error("JMAP session request failed (HTTP {status}): {body}")]
    HttpStatus { status: u16, body: String },
    #[error("invalid JMAP session document: {0}")]
    InvalidSession(String),
    #[error("JMAP session has no mail account")]
    NoMailAccount,
    #[error("too many redirects while discovering JMAP session")]
    TooManyRedirects,
    #[error("JMAP redirect pointed to a different host ({0})")]
    CrossHostRedirect(String),
}
