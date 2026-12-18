//! Read-only off-pipeline JMAP helpers (`docs/kernel/L2-driver §1`):
//!
//! - [`JmapReader::fetch_body`] and [`JmapReader::download_blob`] fetch
//!   immutable message bodies and attachment blobs on demand without touching
//!   the base plane or serializing behind the driver loop.
//! - [`JmapReader::upload_blob`] uploads compose attachments to the server's
//!   `uploadUrl`.
//! - [`JmapReader::wait_push_event`] opens the JMAP EventSource stream and
//!   resolves when the server announces a state change (so the push listener
//!   only calls `DriverHandle::request_pull()`).

use std::collections::BTreeMap;
use std::time::Duration;

use posthaste_port::{FetchedAttachment, FetchedBody};
use posthaste_vocab::{BlobId, ProviderId};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;

use crate::config::{JmapConfig, JmapError};
use crate::session::{read_bounded_bytes, CallError, JmapClient, JmapSession, CAP_CORE, CAP_MAIL};
use crate::wire::find_response;

const MAX_PUSH_LINE_BYTES: usize = 64 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// Outcome of waiting for one JMAP EventSource push notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JmapPushEvent {
    /// Server reported a `StateChange` event; the caller should wake the driver
    /// via `DriverHandle::request_pull()`.
    StateChanged,
    /// The EventSource stream closed cleanly (caller should reconnect with
    /// backoff).
    Eof,
}

/// Cloneable, read-only off-pipeline JMAP helper for body/blob fetches and
/// EventSource push listening. Holds its own pooled HTTP client and never
/// writes base state.
#[derive(Clone)]
pub struct JmapReader {
    client: JmapClient,
}

impl JmapReader {
    pub(crate) fn from_client(client: JmapClient) -> Self {
        Self { client }
    }

    /// Discovers the JMAP session and constructs an independent reader.
    pub async fn connect(config: JmapConfig) -> Result<Self, JmapError> {
        let client = JmapClient::connect(&config).await?;
        Ok(Self { client })
    }

    /// Builds a reader from a pre-discovered [`JmapSession`].
    pub fn from_session(session: JmapSession, config: JmapConfig) -> Result<Self, JmapError> {
        let client = JmapClient::from_session(session, &config)?;
        Ok(Self { client })
    }

    /// The discovered session coordinates.
    pub fn session(&self) -> &JmapSession {
        self.client.session()
    }

    /// Fetches a message's immutable text/HTML body, attachment descriptors,
    /// `List-Unsubscribe` headers, and (when `downloadUrl` is advertised) raw
    /// RFC 822 source.
    pub async fn fetch_body(
        &self,
        provider_id: &ProviderId,
        blob_id: &BlobId,
    ) -> Result<FetchedBody, JmapError> {
        let calls = vec![json!(["Email/get", {
            "accountId": self.client.account_id(),
            "ids": [provider_id.as_str()],
            "properties": [
                "textBody",
                "htmlBody",
                "bodyValues",
                "attachments",
                "header:List-Unsubscribe:asText",
                "header:List-Unsubscribe-Post:asText",
            ],
            "fetchTextBodyValues": true,
            "fetchHTMLBodyValues": true,
            "maxBodyValueBytes": self.client.max_blob_bytes(),
        }, "b0"])];

        let responses = self
            .client
            .call(&[CAP_CORE, CAP_MAIL], calls)
            .await
            .map_err(call_to_jmap_error)?;
        let Some(resp) = find_response(&responses, "b0") else {
            return Err(JmapError::Connect(
                "missing Email/get response for body fetch".to_string(),
            ));
        };
        let parsed: BodyGetResponse = serde_json::from_value(resp.args.clone())
            .map_err(|err| JmapError::Connect(format!("invalid Email/get body payload: {err}")))?;
        let Some(email) = parsed.list.into_iter().next() else {
            return Err(JmapError::HttpStatus {
                status: 404,
                body: format!("message {} not found", provider_id.as_str()),
            });
        };

        let raw_mime = if self.client.session().download_url.is_some() {
            self.download_blob(blob_id).await.ok()
        } else {
            None
        };
        Ok(build_fetched_body(email, raw_mime))
    }

    /// Downloads an immutable blob by id using the session's `downloadUrl`
    /// template, enforcing `max_blob_bytes`.
    pub async fn download_blob(&self, blob_id: &BlobId) -> Result<Vec<u8>, JmapError> {
        let Some(template) = self.client.session().download_url.as_deref() else {
            return Err(JmapError::InvalidSession(
                "JMAP session advertises no downloadUrl".to_string(),
            ));
        };
        let url = expand_download_url(template, self.client.account_id(), blob_id.as_str());
        let response = self
            .client
            .http()
            .get(&url)
            .timeout(self.client.timeout())
            .header(AUTHORIZATION, self.client.auth_header().clone())
            .send()
            .await
            .map_err(|err| JmapError::Connect(err.to_string()))?;
        let status = response.status();
        check_aux_status(status, response, self.client.max_blob_bytes()).await
    }

    /// Uploads a compose attachment blob to the session's `uploadUrl` and
    /// returns the server-assigned [`BlobId`].
    pub async fn upload_blob(
        &self,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<BlobId, JmapError> {
        let Some(template) = self.client.session().upload_url.as_deref() else {
            return Err(JmapError::InvalidSession(
                "JMAP session advertises no uploadUrl".to_string(),
            ));
        };
        let url = template.replace("{accountId}", self.client.account_id());
        let response = self
            .client
            .http()
            .post(&url)
            .timeout(self.client.timeout())
            .header(AUTHORIZATION, self.client.auth_header().clone())
            .header(CONTENT_TYPE, content_type)
            .body(bytes)
            .send()
            .await
            .map_err(|err| JmapError::Connect(err.to_string()))?;
        let status = response.status();
        let body = check_aux_status(status, response, self.client.max_response_bytes()).await?;
        let parsed: UploadResponse = serde_json::from_slice(&body)
            .map_err(|err| JmapError::Connect(format!("invalid upload response: {err}")))?;
        BlobId::new(parsed.blob_id)
            .map_err(|err| JmapError::Connect(format!("invalid uploaded blobId: {err}")))
    }

    /// Opens the JMAP EventSource stream (`eventSourceUrl`) and waits up to
    /// `read_deadline` for a `state` notification (or stream EOF).
    pub async fn wait_push_event(
        &self,
        types: &[&str],
        ping_secs: u32,
        read_deadline: Duration,
    ) -> Result<JmapPushEvent, JmapError> {
        let Some(template) = self.client.session().event_source_url.as_deref() else {
            return Err(JmapError::InvalidSession(
                "JMAP session advertises no eventSourceUrl".to_string(),
            ));
        };
        let types_csv = if types.is_empty() {
            "*".to_string()
        } else {
            types.join(",")
        };
        let url = template
            .replace("{types}", &types_csv)
            .replace("{closeafter}", "no")
            .replace("{ping}", &ping_secs.to_string());

        let mut response = self
            .client
            .http()
            .get(&url)
            .timeout(read_deadline)
            .header(AUTHORIZATION, self.client.auth_header().clone())
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|err| JmapError::Connect(err.to_string()))?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(JmapError::Unauthorized(status.as_u16()));
        }
        if !status.is_success() {
            let body = read_error_body(response).await;
            return Err(JmapError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        read_sse_until_state(&mut response).await
    }
}

async fn read_sse_until_state(
    response: &mut reqwest::Response,
) -> Result<JmapPushEvent, JmapError> {
    let mut buf = Vec::<u8>::new();
    let mut is_state_event = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| JmapError::Connect(err.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_PUSH_LINE_BYTES {
            return Err(JmapError::Connect(
                "SSE event exceeded size limit".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(ev) = trimmed.strip_prefix("event:") {
                is_state_event = ev.trim() == "state";
            } else if let Some(data) = trimmed.strip_prefix("data:") {
                if is_state_event || data.contains("StateChange") {
                    return Ok(JmapPushEvent::StateChanged);
                }
            } else if trimmed.is_empty() {
                is_state_event = false;
            }
        }
    }
    Ok(JmapPushEvent::Eof)
}

async fn check_aux_status(
    status: StatusCode,
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, JmapError> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(JmapError::Unauthorized(status.as_u16()));
    }
    if !status.is_success() {
        let body = read_error_body(response).await;
        return Err(JmapError::HttpStatus {
            status: status.as_u16(),
            body,
        });
    }
    read_bounded_bytes(response, max_bytes)
        .await
        .map_err(JmapError::Connect)
}

async fn read_error_body(response: reqwest::Response) -> String {
    read_bounded_bytes(response, MAX_ERROR_BYTES)
        .await
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn call_to_jmap_error(err: CallError) -> JmapError {
    match err {
        CallError::PreSend => JmapError::Connect("connection failed before send".to_string()),
        CallError::Auth => JmapError::Unauthorized(401),
        CallError::PostSend(msg) => JmapError::Connect(msg),
    }
}

fn expand_download_url(template: &str, account_id: &str, blob_id: &str) -> String {
    template
        .replace("{accountId}", account_id)
        .replace("{blobId}", blob_id)
        .replace("{name}", "blob")
        .replace("{type}", "application/octet-stream")
}

#[derive(Deserialize)]
struct UploadResponse {
    #[serde(rename = "blobId")]
    blob_id: String,
}

#[derive(Deserialize)]
struct BodyGetResponse {
    #[serde(default)]
    list: Vec<RawBodyEmail>,
}

#[derive(Deserialize)]
struct RawBodyEmail {
    #[serde(rename = "textBody", default)]
    text_body: Vec<RawBodyPart>,
    #[serde(rename = "htmlBody", default)]
    html_body: Vec<RawBodyPart>,
    #[serde(rename = "bodyValues", default)]
    body_values: BTreeMap<String, RawBodyValue>,
    #[serde(default)]
    attachments: Vec<RawAttachmentPart>,
    #[serde(rename = "header:List-Unsubscribe:asText", default)]
    list_unsubscribe: Option<String>,
    #[serde(rename = "header:List-Unsubscribe-Post:asText", default)]
    list_unsubscribe_post: Option<String>,
}

#[derive(Deserialize)]
struct RawBodyPart {
    #[serde(rename = "partId", default)]
    part_id: Option<String>,
}

#[derive(Deserialize)]
struct RawBodyValue {
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct RawAttachmentPart {
    #[serde(rename = "blobId", default)]
    blob_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "type", default)]
    mime_type: Option<String>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    disposition: Option<String>,
}

fn build_fetched_body(email: RawBodyEmail, raw_mime: Option<Vec<u8>>) -> FetchedBody {
    let body_text = collect_body_text(&email.text_body, &email.body_values);
    let body_html = collect_body_text(&email.html_body, &email.body_values);
    let attachments = email
        .attachments
        .into_iter()
        .filter_map(convert_attachment)
        .collect();
    FetchedBody {
        body_html,
        body_text,
        raw_mime,
        attachments,
        list_unsubscribe: email.list_unsubscribe.filter(|s| !s.trim().is_empty()),
        list_unsubscribe_post: email.list_unsubscribe_post.filter(|s| !s.trim().is_empty()),
    }
}

fn collect_body_text(
    parts: &[RawBodyPart],
    values: &BTreeMap<String, RawBodyValue>,
) -> Option<String> {
    let mut joined = String::new();
    for part in parts {
        if let Some(pid) = part.part_id.as_deref() {
            if let Some(val) = values.get(pid) {
                if !joined.is_empty() {
                    joined.push('\n');
                }
                joined.push_str(&val.value);
            }
        }
    }
    (!joined.is_empty()).then_some(joined)
}

fn convert_attachment(part: RawAttachmentPart) -> Option<FetchedAttachment> {
    let blob_id = part.blob_id.and_then(|raw| BlobId::new(raw).ok())?;
    let is_inline = part
        .disposition
        .as_deref()
        .is_some_and(|d| d.eq_ignore_ascii_case("inline"));
    Some(FetchedAttachment {
        blob_id,
        name: part.name,
        mime_type: part
            .mime_type
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        size: part.size,
        cid: part.cid,
        is_inline,
        bytes: None,
    })
}
