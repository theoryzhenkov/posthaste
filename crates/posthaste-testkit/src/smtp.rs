//! Plain (unencrypted, loopback-only) SMTP submission for fixtures that need
//! to put real messages into a provider under test.

use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

/// Where and as whom [`deliver_injected`] submits.
pub(crate) struct PlainSmtp<'a> {
    pub host: &'a str,
    pub port: u16,
    pub username: &'a str,
    pub password: &'a str,
    /// The envelope and header address used as both sender and recipient.
    pub address: &'a str,
}

/// SMTP-submits `count` self-addressed messages (`Injected message {i}` /
/// `Injected body {i}`) over one pooled plain-text connection, authenticating
/// with `AUTH PLAIN` (falling back to `LOGIN`). Panics on any failure: a
/// fixture that cannot deliver is an environment failure, not a test outcome.
pub(crate) async fn deliver_injected(smtp: &PlainSmtp<'_>, count: usize) {
    let address: Address = smtp
        .address
        .parse()
        .unwrap_or_else(|error| panic!("inject address {:?} is invalid: {error}", smtp.address));
    let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(smtp.host)
        .port(smtp.port)
        .credentials(Credentials::new(
            smtp.username.to_string(),
            smtp.password.to_string(),
        ))
        .authentication(vec![Mechanism::Plain, Mechanism::Login])
        .build();
    for index in 0..count {
        let message = Message::builder()
            .from(Mailbox::new(Some("Injector".to_string()), address.clone()))
            .to(Mailbox::new(Some("Dev".to_string()), address.clone()))
            .subject(format!("Injected message {index}"))
            .body(format!("Injected body {index}"))
            .unwrap_or_else(|error| panic!("inject message {index} should build: {error}"));
        transport
            .send(message)
            .await
            .unwrap_or_else(|error| panic!("inject message {index} should deliver: {error:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GmailImapFixture, MAILBOX_SENT};

    /// The injection helper speaks real ESMTP (EHLO / AUTH / MAIL / RCPT /
    /// DATA) against the mock submission endpoint: every message is accepted,
    /// in order, with its subject intact.
    #[tokio::test]
    async fn deliver_injected_submits_each_message_over_plain_smtp() {
        let gmail = GmailImapFixture::start_condstore_only().await;
        let username = gmail.username();
        let password = gmail.password();

        deliver_injected(
            &PlainSmtp {
                host: "127.0.0.1",
                port: gmail.smtp_port(),
                username: &username,
                password: &password,
                address: &username,
            },
            3,
        )
        .await;

        assert_eq!(gmail.smtp_submission_count(), 3);
        assert_eq!(
            gmail.mailbox_subjects(MAILBOX_SENT),
            vec![
                "Injected message 0".to_string(),
                "Injected message 1".to_string(),
                "Injected message 2".to_string(),
            ]
        );
    }
}
