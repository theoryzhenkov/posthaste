use std::time::Duration;

use thiserror::Error;

/// Transport security mode for IMAP or SMTP connections.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportSecurity {
    /// Implicit TLS (e.g. IMAP 993, SMTPS 465).
    Tls,
    /// Plaintext upgrade via `STARTTLS` (e.g. IMAP 143, SMTP 587).
    StartTls,
    /// Unencrypted TCP (loopback tests only).
    Plain,
}

/// Authentication mechanism for Gmail IMAP and SMTP.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GmailAuth {
    /// App password (`AUTHENTICATE PLAIN` / SMTP `PLAIN`).
    Password,
    /// OAuth 2.0 bearer access token (`AUTHENTICATE XOAUTH2`).
    OAuth2,
}

/// Configuration for [`crate::GmailAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GmailConfig {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: TransportSecurity,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: TransportSecurity,
    pub username: String,
    pub secret: String,
    pub auth: GmailAuth,
    pub sender_email: String,
    pub sender_name: Option<String>,
    /// Per-command IMAP deadline.
    pub timeout: Duration,
    /// Per-message SMTP submission deadline.
    pub send_timeout: Duration,
    /// Maximum cumulative IMAP response bytes accepted for one command.
    pub max_response_bytes: usize,
    /// Maximum raw message bytes accepted by the off-pipeline body fetch.
    pub max_blob_bytes: usize,
    /// Maximum messages per `Change` or `Destroy` batch.
    pub max_batch: usize,
    /// UIDs fetched per `UID FETCH` slice during full pulls.
    pub pull_page_size: usize,
    /// Emit a complete `Listing` every N delta pulls to reconcile expunges.
    pub listing_interval: u32,
}

impl GmailConfig {
    /// Builds a config for standard Gmail endpoints (`imap.gmail.com:993`,
    /// `smtp.gmail.com:465`, implicit TLS).
    pub fn gmail(email: impl Into<String>, secret: impl Into<String>, auth: GmailAuth) -> Self {
        let email = email.into();
        Self {
            imap_host: "imap.gmail.com".to_string(),
            imap_port: 993,
            imap_security: TransportSecurity::Tls,
            smtp_host: "smtp.gmail.com".to_string(),
            smtp_port: 465,
            smtp_security: TransportSecurity::Tls,
            username: email.clone(),
            secret: secret.into(),
            auth,
            sender_email: email,
            sender_name: None,
            timeout: Duration::from_secs(30),
            send_timeout: Duration::from_secs(60),
            max_response_bytes: 32 * 1024 * 1024,
            max_blob_bytes: 50 * 1024 * 1024,
            max_batch: 64,
            pull_page_size: 100,
            listing_interval: 10,
        }
    }
}

/// Errors returned while connecting or verifying a Gmail IMAP session.
#[derive(Debug, Error)]
pub enum GmailError {
    #[error("failed to connect to IMAP server {host}:{port}: {reason}")]
    Connect {
        host: String,
        port: u16,
        reason: String,
    },
    #[error("TLS handshake failed for {host}: {reason}")]
    Tls { host: String, reason: String },
    #[error("IMAP protocol error: {0}")]
    Protocol(String),
    #[error("IMAP authentication rejected: {0}")]
    Auth(String),
    #[error("server missing required capability {0}")]
    MissingCapability(&'static str),
    #[error("message {0} not found")]
    NotFound(String),
}
