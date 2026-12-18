use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use imap_codec::decode::{Decoder, GreetingDecodeError, ResponseDecodeError};
use imap_codec::imap_types::response::{Code, Data, Response, Status, StatusBody, StatusKind};
use imap_codec::imap_types::IntoStatic;
use imap_codec::{GreetingCodec, ResponseCodec};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::config::{GmailAuth, GmailConfig, GmailError, TransportSecurity};

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Phase-aware IMAP command error so callers distinguish pre-send failures
/// (`Unsent`) from post-send connection drops (`Unknown`) and server refusals.
#[derive(Debug)]
pub(crate) enum WireError {
    /// Failed before the command bytes reached the server.
    PreSend,
    /// Failed after the command was written; the connection must be dropped.
    PostSend(String),
    /// Server explicitly answered `NO` or `BAD` to the command.
    Refused(StatusBody<'static>),
}

/// Parsed response to one tagged IMAP command.
#[derive(Debug)]
pub(crate) struct CommandReply {
    pub data: Vec<Data<'static>>,
    pub untagged_status: Vec<StatusBody<'static>>,
    pub status: StatusBody<'static>,
}

const MAX_IDLE_WAIT: Duration = Duration::from_secs(29 * 60);

/// One response read while a connection is in `IDLE`.
enum IdleEvent {
    Continue,
    Changed,
    Tagged(StatusBody<'static>),
    Other,
}

/// One reusable, authenticated IMAP connection. Holds no mail state beyond the
/// wire buffer and tag counter (`port-stateless`).
pub(crate) struct ImapConn {
    stream: Stream,
    read_buf: Vec<u8>,
    next_tag: u64,
    timeout: Duration,
    max_response_bytes: usize,
}

impl ImapConn {
    pub(crate) async fn connect(config: &GmailConfig) -> Result<Self, GmailError> {
        let tcp = tokio::time::timeout(
            config.timeout,
            TcpStream::connect((config.imap_host.as_str(), config.imap_port)),
        )
        .await
        .map_err(|_| GmailError::Connect {
            host: config.imap_host.clone(),
            port: config.imap_port,
            reason: "connection timed out".to_string(),
        })?
        .map_err(|err| GmailError::Connect {
            host: config.imap_host.clone(),
            port: config.imap_port,
            reason: err.to_string(),
        })?;

        let stream = match config.imap_security {
            TransportSecurity::Plain => Stream::Plain(tcp),
            TransportSecurity::Tls => Stream::Tls(Box::new(
                upgrade_tls(tcp, &config.imap_host, config.timeout).await?,
            )),
            TransportSecurity::StartTls => Stream::Plain(tcp),
        };

        let mut conn = Self {
            stream,
            read_buf: Vec::with_capacity(8192),
            next_tag: 0,
            timeout: config.timeout,
            max_response_bytes: config.max_response_bytes,
        };

        conn.read_greeting().await?;

        if config.imap_security == TransportSecurity::StartTls {
            conn.command("STARTTLS")
                .await
                .map_err(|err| GmailError::Protocol(format!("STARTTLS failed: {err:?}")))?;
            let Stream::Plain(tcp) = conn.stream else {
                unreachable!("StartTls starts in Plain");
            };
            let tls = upgrade_tls(tcp, &config.imap_host, config.timeout).await?;
            conn.stream = Stream::Tls(Box::new(tls));
            conn.read_buf.clear();
        }

        conn.authenticate(config).await?;
        conn.verify_gmail_capabilities().await?;
        Ok(conn)
    }

    async fn read_greeting(&mut self) -> Result<(), GmailError> {
        let codec = GreetingCodec::default();
        loop {
            match codec.decode(&self.read_buf) {
                Ok((rem, _greeting)) => {
                    let consumed = self.read_buf.len() - rem.len();
                    self.read_buf.drain(..consumed);
                    return Ok(());
                }
                Err(GreetingDecodeError::Incomplete) => {
                    self.read_more().await.map_err(GmailError::Protocol)?;
                }
                Err(GreetingDecodeError::Failed) => {
                    return Err(GmailError::Protocol("invalid IMAP greeting".to_string()));
                }
            }
        }
    }

    async fn authenticate(&mut self, config: &GmailConfig) -> Result<(), GmailError> {
        match config.auth {
            GmailAuth::Password => {
                let raw = format!("\0{}\0{}", config.username, config.secret);
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
                self.authenticate_sasl("PLAIN", &b64).await
            }
            GmailAuth::OAuth2 => {
                let raw = format!(
                    "user={}\x01auth=Bearer {}\x01\x01",
                    config.username, config.secret
                );
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
                self.authenticate_sasl("XOAUTH2", &b64).await
            }
        }
    }

    async fn authenticate_sasl(
        &mut self,
        mechanism: &str,
        payload_b64: &str,
    ) -> Result<(), GmailError> {
        let tag = self.alloc_tag();
        let line = format!("{tag} AUTHENTICATE {mechanism}\r\n");
        self.write_all(line.as_bytes())
            .await
            .map_err(|err| GmailError::Protocol(format!("write AUTHENTICATE: {err}")))?;

        let mut sent_payload = false;
        loop {
            let response = self.read_response().await.map_err(GmailError::Protocol)?;
            match response {
                Response::CommandContinuationRequest(_) if !sent_payload => {
                    let reply = format!("{payload_b64}\r\n");
                    self.write_all(reply.as_bytes()).await.map_err(|err| {
                        GmailError::Protocol(format!("write SASL payload: {err}"))
                    })?;
                    sent_payload = true;
                }
                Response::Status(Status::Tagged(tagged)) if tagged.tag.as_ref() == tag => {
                    return match tagged.body.kind {
                        StatusKind::Ok => Ok(()),
                        StatusKind::No | StatusKind::Bad => {
                            Err(GmailError::Auth(tagged.body.text.as_ref().to_string()))
                        }
                    };
                }
                _ => {}
            }
        }
    }

    async fn verify_gmail_capabilities(&mut self) -> Result<(), GmailError> {
        let reply = self
            .command("CAPABILITY")
            .await
            .map_err(|err| GmailError::Protocol(format!("CAPABILITY failed: {err:?}")))?;

        let mut caps: Vec<String> = Vec::new();
        for data in &reply.data {
            if let Data::Capability(list) = data {
                caps.extend(list.as_ref().iter().map(ToString::to_string));
            }
        }
        if let Some(Code::Capability(list)) = &reply.status.code {
            caps.extend(list.as_ref().iter().map(ToString::to_string));
        }

        let has = |needle: &str| caps.iter().any(|c| c.eq_ignore_ascii_case(needle));
        if !has("CONDSTORE") {
            return Err(GmailError::MissingCapability("CONDSTORE"));
        }
        if !has("X-GM-EXT-1") {
            return Err(GmailError::MissingCapability("X-GM-EXT-1"));
        }
        Ok(())
    }

    /// Sends one tagged IMAP command and collects all untagged data/status
    /// responses until the matching tagged completion line arrives.
    pub(crate) async fn command(&mut self, body: &str) -> Result<CommandReply, WireError> {
        let tag = self.alloc_tag();
        let line = format!("{tag} {body}\r\n");
        self.write_all(line.as_bytes())
            .await
            .map_err(|_| WireError::PreSend)?;

        let mut data = Vec::new();
        let mut untagged_status = Vec::new();
        let mut command_bytes = 0usize;
        loop {
            let (response, consumed) = self
                .read_response_counted()
                .await
                .map_err(WireError::PostSend)?;
            command_bytes = command_bytes.saturating_add(consumed);
            if command_bytes > self.max_response_bytes {
                return Err(WireError::PostSend(format!(
                    "IMAP command reply exceeded limit of {} bytes",
                    self.max_response_bytes
                )));
            }
            match response {
                Response::Data(item) => data.push(item),
                Response::Status(Status::Untagged(status)) => untagged_status.push(status),
                Response::Status(Status::Tagged(tagged)) if tagged.tag.as_ref() == tag => {
                    return match tagged.body.kind {
                        StatusKind::Ok => Ok(CommandReply {
                            data,
                            untagged_status,
                            status: tagged.body,
                        }),
                        StatusKind::No | StatusKind::Bad => Err(WireError::Refused(tagged.body)),
                    };
                }
                Response::Status(Status::Bye(bye)) => {
                    return Err(WireError::PostSend(format!("BYE: {}", bye.text.as_ref())));
                }
                _ => {}
            }
        }
    }

    /// Sets the cumulative per-command response byte limit (and the read
    /// buffer ceiling) for subsequent commands.
    pub(crate) fn set_max_response_bytes(&mut self, limit: usize) {
        self.max_response_bytes = limit;
    }

    /// Runs one RFC 2177 `IDLE` on the selected mailbox: waits up to `wait`
    /// for an untagged `EXISTS`/`EXPUNGE`/`FETCH`, then sends `DONE` and reads
    /// the tagged completion. Returns whether a change was announced.
    pub(crate) async fn idle_once(&mut self, wait: Duration) -> Result<bool, WireError> {
        let tag = self.alloc_tag();
        self.write_all(format!("{tag} IDLE\r\n").as_bytes())
            .await
            .map_err(|_| WireError::PreSend)?;
        let mut used = 0usize;
        let mut changed = false;
        loop {
            match self.next_idle_event(&tag, &mut used).await? {
                IdleEvent::Continue => break,
                IdleEvent::Changed => changed = true,
                IdleEvent::Tagged(body) => return Err(WireError::Refused(body)),
                IdleEvent::Other => {}
            }
        }
        changed |= self.idle_wait(&tag, wait, &mut used).await?;
        self.write_all(b"DONE\r\n")
            .await
            .map_err(WireError::PostSend)?;
        loop {
            match self.next_idle_event(&tag, &mut used).await? {
                IdleEvent::Changed => changed = true,
                IdleEvent::Tagged(body) if body.kind == StatusKind::Ok => return Ok(changed),
                IdleEvent::Tagged(body) => return Err(WireError::Refused(body)),
                IdleEvent::Continue | IdleEvent::Other => {}
            }
        }
    }

    /// Waits (until `wait` elapses) for a change notification while idling.
    /// Per-read timeouts are lifted for the duration so only `wait` bounds it;
    /// `wait` is capped at 29 minutes (RFC 2177 §3 re-issue interval).
    async fn idle_wait(
        &mut self,
        tag: &str,
        wait: Duration,
        used: &mut usize,
    ) -> Result<bool, WireError> {
        let wait = wait.min(MAX_IDLE_WAIT);
        let deadline = tokio::time::Instant::now() + wait;
        let saved = self.timeout;
        self.timeout = wait.saturating_add(saved);
        let result = loop {
            let event = tokio::time::timeout_at(deadline, self.next_idle_event(tag, used)).await;
            match event {
                Err(_) => break Ok(false),
                Ok(Err(err)) => break Err(err),
                Ok(Ok(IdleEvent::Changed)) => break Ok(true),
                Ok(Ok(IdleEvent::Tagged(_))) => {
                    break Err(WireError::PostSend("server ended IDLE early".to_string()))
                }
                Ok(Ok(IdleEvent::Continue | IdleEvent::Other)) => {}
            }
        };
        self.timeout = saved;
        result
    }

    /// Reads one response during `IDLE`, charging it against the command's
    /// `max_response_bytes` budget.
    async fn next_idle_event(
        &mut self,
        tag: &str,
        used: &mut usize,
    ) -> Result<IdleEvent, WireError> {
        let (response, consumed) = self
            .read_response_counted()
            .await
            .map_err(WireError::PostSend)?;
        *used = used.saturating_add(consumed);
        if *used > self.max_response_bytes {
            return Err(WireError::PostSend(format!(
                "IMAP IDLE responses exceeded limit of {} bytes",
                self.max_response_bytes
            )));
        }
        Ok(match response {
            Response::CommandContinuationRequest(_) => IdleEvent::Continue,
            Response::Data(Data::Exists(_) | Data::Expunge(_) | Data::Fetch { .. }) => {
                IdleEvent::Changed
            }
            Response::Status(Status::Tagged(tagged)) if tagged.tag.as_ref() == tag => {
                IdleEvent::Tagged(tagged.body)
            }
            Response::Status(Status::Bye(bye)) => {
                return Err(WireError::PostSend(format!("BYE: {}", bye.text.as_ref())));
            }
            _ => IdleEvent::Other,
        })
    }

    fn alloc_tag(&mut self) -> String {
        self.next_tag += 1;
        format!("A{:04}", self.next_tag)
    }

    async fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        tokio::time::timeout(self.timeout, async {
            self.stream.write_all(bytes).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| "IMAP write timed out".to_string())?
        .map_err(|err| err.to_string())
    }

    async fn read_response(&mut self) -> Result<Response<'static>, String> {
        let (response, _) = self.read_response_counted().await?;
        Ok(response)
    }

    async fn read_response_counted(&mut self) -> Result<(Response<'static>, usize), String> {
        let codec = ResponseCodec::default();
        loop {
            match codec.decode(&self.read_buf) {
                Ok((rem, response)) => {
                    let owned = response.into_static();
                    let consumed = self.read_buf.len() - rem.len();
                    self.read_buf.drain(..consumed);
                    return Ok((owned, consumed));
                }
                Err(ResponseDecodeError::Incomplete | ResponseDecodeError::LiteralFound { .. }) => {
                    self.read_more().await?;
                }
                Err(ResponseDecodeError::Failed) => {
                    let preview =
                        String::from_utf8_lossy(&self.read_buf[..self.read_buf.len().min(120)]);
                    return Err(format!("failed to decode IMAP response near {preview:?}"));
                }
            }
        }
    }

    async fn read_more(&mut self) -> Result<(), String> {
        let mut tmp = [0u8; 8192];
        let n = tokio::time::timeout(self.timeout, self.stream.read(&mut tmp))
            .await
            .map_err(|_| "IMAP read timed out".to_string())?
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Err("IMAP connection closed unexpectedly".to_string());
        }
        if self.read_buf.len().saturating_add(n) > self.max_response_bytes {
            return Err(format!(
                "IMAP response exceeded limit of {} bytes",
                self.max_response_bytes
            ));
        }
        self.read_buf.extend_from_slice(&tmp[..n]);
        Ok(())
    }
}

async fn upgrade_tls(
    tcp: TcpStream,
    host: &str,
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, GmailError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|err| GmailError::Tls {
                host: host.to_string(),
                reason: err.to_string(),
            })?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_config));
    let server_name = ServerName::try_from(host.to_string()).map_err(|err| GmailError::Tls {
        host: host.to_string(),
        reason: err.to_string(),
    })?;
    tokio::time::timeout(timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| GmailError::Tls {
            host: host.to_string(),
            reason: "TLS handshake timed out".to_string(),
        })?
        .map_err(|err| GmailError::Tls {
            host: host.to_string(),
            reason: err.to_string(),
        })
}

/// Ensures an active IMAP connection is available in `slot`, reconnecting if
/// needed. Connection failures return `Err(())` (caller maps to `Unreachable`
/// or `Unsent`).
pub(crate) async fn ensure_connected<'a>(
    config: &GmailConfig,
    slot: &'a mut Option<ImapConn>,
) -> Result<&'a mut ImapConn, GmailError> {
    if slot.is_none() {
        *slot = Some(ImapConn::connect(config).await?);
    }
    Ok(slot.as_mut().expect("just connected"))
}

/// Formats an IMAP quoted string, escaping `\` and `"`.
pub(crate) fn imap_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Formats a Gmail label token for `X-GM-LABELS` (`\Inbox`, `\Sent`, ... stay
/// unquoted system labels; custom labels are IMAP-quoted).
pub(crate) fn gmail_label_token(label: &str) -> String {
    if label.starts_with('\\') && !label.contains([' ', '"', '(', ')']) {
        label.to_string()
    } else {
        imap_quote(label)
    }
}

/// Selected mailbox metadata extracted from `SELECT`/`EXAMINE (CONDSTORE)`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SelectedFolder {
    pub uid_validity: u32,
    pub highest_modseq: u64,
    pub exists: u32,
}

pub(crate) fn parse_selected(reply: &CommandReply) -> SelectedFolder {
    let mut out = SelectedFolder::default();
    for data in &reply.data {
        if let Data::Exists(n) = data {
            out.exists = *n;
        }
    }
    for status in reply
        .untagged_status
        .iter()
        .chain(std::iter::once(&reply.status))
    {
        match status.code {
            Some(Code::UidValidity(v)) => out.uid_validity = v.get(),
            Some(Code::HighestModSeq(m)) => out.highest_modseq = m.get(),
            _ => {}
        }
    }
    out
}
