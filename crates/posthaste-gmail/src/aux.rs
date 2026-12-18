//! Read-only off-pipeline Gmail helpers (`docs/kernel/L2-driver §1`):
//!
//! - [`GmailReader::fetch_body`] fetches one message's raw RFC 822 source with
//!   `BODY.PEEK[]` (never setting `\Seen`) and parses bodies, attachments, and
//!   `List-Unsubscribe` headers on demand, without touching the base plane.
//! - [`GmailReader::idle_once`] runs one RFC 2177 `IDLE` on All Mail so a push
//!   listener only needs to call `DriverHandle::request_pull()`.
//!
//! The reader owns its own IMAP connection, separate from [`crate::GmailAdapter`],
//! and only ever opens mailboxes with `EXAMINE`.

use std::time::Duration;

use imap_codec::imap_types::fetch::MessageDataItem;
use imap_codec::imap_types::response::Data;
use mail_parser::{Message, MessageParser, MessagePart, MimeHeaders};
use posthaste_port::{FetchedAttachment, FetchedBody};
use posthaste_vocab::{BlobId, ProviderId};

use crate::config::{GmailConfig, GmailError};
use crate::execute::{discover_layout, search_gmail_msgids};
use crate::imap::{ensure_connected, imap_quote, parse_selected, ImapConn, WireError};

/// Outcome of one `IDLE` wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GmailIdleSignal {
    /// The server announced a change; the caller should request a pull.
    Changed,
    /// The wait elapsed without a change notification.
    TimedOut,
}

/// Read-only off-pipeline Gmail helper with its own IMAP connection.
pub struct GmailReader {
    config: GmailConfig,
    conn: Option<ImapConn>,
}

impl GmailReader {
    /// Creates a reader; it connects lazily on first use.
    pub fn new(config: GmailConfig) -> Self {
        Self { config, conn: None }
    }

    /// Fetches and parses one message's immutable body by `X-GM-MSGID`,
    /// searching All Mail, Trash, then Spam.
    pub async fn fetch_body(
        &mut self,
        provider_id: &ProviderId,
    ) -> Result<FetchedBody, GmailError> {
        let conn = ensure_connected(&self.config, &mut self.conn).await?;
        conn.set_max_response_bytes(self.config.max_blob_bytes);
        let raw = match fetch_raw(conn, provider_id).await {
            Ok(raw) => raw,
            Err(err) => return Err(self.wire_error(err)),
        };
        let raw = raw.ok_or_else(|| GmailError::NotFound(provider_id.as_str().to_string()))?;
        Ok(parse_raw_message(provider_id, raw))
    }

    /// `EXAMINE`s All Mail and waits up to `timeout` for a change notification.
    pub async fn idle_once(&mut self, timeout: Duration) -> Result<GmailIdleSignal, GmailError> {
        let conn = ensure_connected(&self.config, &mut self.conn).await?;
        conn.set_max_response_bytes(self.config.max_response_bytes);
        match examine_and_idle(conn, timeout).await {
            Ok(true) => Ok(GmailIdleSignal::Changed),
            Ok(false) => Ok(GmailIdleSignal::TimedOut),
            Err(err) => Err(self.wire_error(err)),
        }
    }

    /// Maps a wire failure, dropping the connection unless the server merely
    /// refused the command (so the next call reconnects cleanly).
    fn wire_error(&mut self, err: WireError) -> GmailError {
        match err {
            WireError::Refused(status) => GmailError::Protocol(status.text.as_ref().to_string()),
            WireError::PreSend => {
                self.conn = None;
                GmailError::Protocol("IMAP write failed".to_string())
            }
            WireError::PostSend(msg) => {
                self.conn = None;
                GmailError::Protocol(msg)
            }
        }
    }
}

async fn examine_and_idle(conn: &mut ImapConn, timeout: Duration) -> Result<bool, WireError> {
    let layout = discover_layout(conn).await?;
    conn.command(&format!("EXAMINE {}", imap_quote(&layout.all_mail)))
        .await?;
    conn.idle_once(timeout).await
}

/// Locates the message and returns its full raw source, or `None` if absent.
async fn fetch_raw(
    conn: &mut ImapConn,
    provider_id: &ProviderId,
) -> Result<Option<Vec<u8>>, WireError> {
    let layout = discover_layout(conn).await?;
    for folder in [&layout.all_mail, &layout.trash, &layout.spam] {
        let reply = conn
            .command(&format!("EXAMINE {}", imap_quote(folder)))
            .await?;
        if parse_selected(&reply).exists == 0 {
            continue;
        }
        let hits = search_gmail_msgids(conn, std::slice::from_ref(provider_id)).await?;
        let Some((_, uid)) = hits.into_iter().find(|(pid, _)| pid == provider_id) else {
            continue;
        };
        let reply = conn
            .command(&format!("UID FETCH {uid} (BODY.PEEK[])"))
            .await?;
        return Ok(reply.data.iter().find_map(full_body_literal));
    }
    Ok(None)
}

fn full_body_literal(data: &Data<'_>) -> Option<Vec<u8>> {
    let Data::Fetch { items, .. } = data else {
        return None;
    };
    items.as_ref().iter().find_map(|item| match item {
        MessageDataItem::BodyExt {
            section: None,
            data,
            ..
        } => data.0.as_ref().map(|bytes| bytes.as_ref().to_vec()),
        _ => None,
    })
}

fn parse_raw_message(provider_id: &ProviderId, raw: Vec<u8>) -> FetchedBody {
    let mut body = MessageParser::default()
        .parse(&raw)
        .map(|msg| parsed_body(provider_id, &msg))
        .unwrap_or_default();
    body.raw_mime = Some(raw);
    body
}

fn parsed_body(provider_id: &ProviderId, msg: &Message<'_>) -> FetchedBody {
    FetchedBody {
        body_html: join_parts(msg.html_bodies().filter(|p| p.is_text_html())),
        body_text: join_parts(
            msg.text_bodies()
                .filter(|p| p.is_text() && !p.is_text_html()),
        ),
        raw_mime: None,
        attachments: msg
            .attachments()
            .enumerate()
            .filter_map(|(idx, part)| attachment(provider_id, idx, part))
            .collect(),
        list_unsubscribe: header_text(msg, "List-Unsubscribe"),
        list_unsubscribe_post: header_text(msg, "List-Unsubscribe-Post"),
    }
}

fn join_parts<'a>(parts: impl Iterator<Item = &'a MessagePart<'a>>) -> Option<String> {
    let joined = parts
        .filter_map(MessagePart::text_contents)
        .collect::<Vec<_>>()
        .join("\n");
    (!joined.is_empty()).then_some(joined)
}

fn header_text(msg: &Message<'_>, name: &str) -> Option<String> {
    let unfolded = msg
        .header_raw(name)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!unfolded.is_empty()).then_some(unfolded)
}

fn attachment(
    provider_id: &ProviderId,
    idx: usize,
    part: &MessagePart<'_>,
) -> Option<FetchedAttachment> {
    let blob_id = BlobId::new(format!("{}:part:{idx}", provider_id.as_str())).ok()?;
    let mime_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{sub}", ct.ctype()),
            None => ct.ctype().to_string(),
        })
        .map_or_else(
            || "application/octet-stream".to_string(),
            |t| t.to_ascii_lowercase(),
        );
    let bytes = part.contents().to_vec();
    Some(FetchedAttachment {
        blob_id,
        name: part.attachment_name().map(str::to_string),
        mime_type,
        size: bytes.len() as u64,
        cid: part.content_id().map(str::to_string),
        is_inline: part.content_disposition().is_some_and(|cd| cd.is_inline()),
        bytes: Some(bytes),
    })
}
