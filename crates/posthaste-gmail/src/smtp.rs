use lettre::message::{header, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use posthaste_port::{Content, Reason, SendOutcome, Unsent};
use posthaste_vocab::MessageIdHeader;
use pulldown_cmark::{html, Event, Options, Parser, Tag, TagEnd};

use crate::config::{GmailAuth, GmailConfig, TransportSecurity};

/// Submits one authored message over SMTP, classifying any failure by dispatch
/// phase:
///
/// - Pre-write connect/TLS/client error -> `Err(Unsent)`.
/// - Explicit 4xx completion code -> `SendOutcome::NotDispatched`.
/// - Explicit 5xx completion code (or invalid address) -> `SendOutcome::Rejected`.
/// - Mid/post-DATA socket drop or timeout -> `SendOutcome::Unknown`.
pub(crate) async fn send_message(
    config: &GmailConfig,
    message_id: &MessageIdHeader,
    content: &Content,
) -> Result<SendOutcome, Unsent> {
    let message = match build_message(config, message_id, content) {
        Ok(msg) => msg,
        Err(reason) => return Ok(SendOutcome::Rejected(reason)),
    };
    let transport = match build_transport(config) {
        Ok(t) => t,
        Err(reason) => return Ok(SendOutcome::NotDispatched(reason)),
    };

    match transport.send(message).await {
        Ok(_) => Ok(SendOutcome::Accepted),
        Err(err) => classify_smtp_error(err),
    }
}

fn build_message(
    config: &GmailConfig,
    message_id: &MessageIdHeader,
    content: &Content,
) -> Result<Message, Reason> {
    let from = match content
        .headers
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => parse_address_line(raw)?,
        None => parse_mailbox(config.sender_name.as_deref(), &config.sender_email)?,
    };
    let mut builder = Message::builder()
        .from(from)
        .subject(content.subject.clone())
        .message_id(Some(message_id.as_str().to_string()));
    if let Some(in_reply_to) = content
        .headers
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.in_reply_to(in_reply_to.to_string());
    }
    if let Some(references) = content
        .headers
        .references
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.references(references.to_string());
    }

    for raw in &content.to {
        builder = builder.to(parse_address_line(raw)?);
    }
    for raw in &content.cc {
        builder = builder.cc(parse_address_line(raw)?);
    }
    for raw in &content.bcc {
        builder = builder.bcc(parse_address_line(raw)?);
    }

    let html_body = render_markdown(&content.body);
    let body = MultiPart::alternative()
        .singlepart(
            SinglePart::builder()
                .header(header::ContentType::TEXT_PLAIN)
                .body(content.body.clone()),
        )
        .singlepart(
            SinglePart::builder()
                .header(header::ContentType::TEXT_HTML)
                .body(html_body),
        );

    builder
        .multipart(body)
        .map_err(|err| Reason(format!("failed to build RFC 5322 message: {err}")))
}

fn build_transport(config: &GmailConfig) -> Result<AsyncSmtpTransport<Tokio1Executor>, Reason> {
    let builder = match config.smtp_security {
        TransportSecurity::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&config.smtp_host)
            .map_err(|err| Reason(err.to_string()))?,
        TransportSecurity::StartTls => {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.smtp_host)
                .map_err(|err| Reason(err.to_string()))?
        }
        TransportSecurity::Plain => {
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(config.smtp_host.clone())
        }
    };
    let credentials = Credentials::new(config.username.clone(), config.secret.clone());
    let mechanisms = match config.auth {
        GmailAuth::Password => vec![Mechanism::Plain, Mechanism::Login],
        GmailAuth::OAuth2 => vec![Mechanism::Xoauth2],
    };
    Ok(builder
        .port(config.smtp_port)
        .credentials(credentials)
        .authentication(mechanisms)
        .timeout(Some(config.send_timeout))
        .build())
}

fn classify_smtp_error(err: lettre::transport::smtp::Error) -> Result<SendOutcome, Unsent> {
    let text = err.to_string();
    if err.is_permanent() {
        return Ok(SendOutcome::Rejected(Reason(text)));
    }
    if err.is_transient() {
        return Ok(SendOutcome::NotDispatched(Reason(text)));
    }
    if err.is_client()
        || err.is_transport_shutdown()
        || text.starts_with("Connection error")
        || text.starts_with("tls error")
    {
        return Err(Unsent);
    }
    Ok(SendOutcome::Unknown)
}

fn parse_address_line(raw: &str) -> Result<Mailbox, Reason> {
    let trimmed = raw.trim();
    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if lt < gt {
            let name = trimmed[..lt].trim().trim_matches('"').trim();
            let email = trimmed[lt + 1..gt].trim();
            return parse_mailbox((!name.is_empty()).then_some(name), email);
        }
    }
    parse_mailbox(None, trimmed)
}

fn parse_mailbox(name: Option<&str>, email: &str) -> Result<Mailbox, Reason> {
    let addr = email
        .parse::<Address>()
        .map_err(|err| Reason(format!("invalid email address {email:?}: {err}")))?;
    let name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(Mailbox::new(name, addr))
}

fn render_markdown(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let parser = Parser::new_ext(markdown, options).filter_map(|event| match event {
        Event::Html(html) | Event::InlineHtml(html) => Some(Event::Text(html)),
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        event => Some(event),
    });
    let mut out = String::new();
    html::push_html(&mut out, parser);
    format!("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>{out}</body></html>")
}
