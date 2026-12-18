use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{redirect, Client, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::config::{JmapAuth, JmapConfig, JmapError};

pub const CAP_CORE: &str = "urn:ietf:params:jmap:core";
pub const CAP_MAIL: &str = "urn:ietf:params:jmap:mail";
pub const CAP_SUBMISSION: &str = "urn:ietf:params:jmap:submission";

const DEFAULT_MAX_OBJECTS_IN_SET: usize = 64;
const MAX_REDIRECTS: usize = 5;
const MAX_SESSION_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Static coordinates discovered from a JMAP session document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JmapSession {
    pub api_url: String,
    pub account_id: String,
    pub max_objects_in_set: usize,
    pub download_url: Option<String>,
    pub upload_url: Option<String>,
    pub event_source_url: Option<String>,
}

/// Outcome of a low-level JMAP HTTP POST, preserving pre-send vs post-send
/// phase for [`posthaste_port::Unsent`] vs `Unknown`.
#[derive(Debug)]
pub(crate) enum CallError {
    /// Failed before the request was written to the connection (DNS, TCP
    /// connect, TLS handshake). Nothing happened on the server.
    PreSend,
    /// Failed after the request may have been transmitted, or the server
    /// answered with an unusable HTTP status or body.
    PostSend(String),
    /// Server returned an explicit HTTP 401/403 authentication failure before
    /// processing the JMAP request.
    Auth,
}

#[derive(Clone)]
pub(crate) struct JmapClient {
    http: Client,
    auth_header: HeaderValue,
    session: JmapSession,
    timeout: Duration,
    send_timeout: Duration,
    max_response_bytes: usize,
    max_blob_bytes: usize,
}

impl JmapClient {
    pub(crate) async fn connect(config: &JmapConfig) -> Result<Self, JmapError> {
        let http = build_http_client()?;
        let auth_header = build_auth_header(&config.auth)?;
        let session_limit = config.max_response_bytes.min(MAX_SESSION_BYTES);
        let session = discover_session(
            &http,
            &config.url,
            &auth_header,
            config.timeout,
            session_limit,
        )
        .await?;
        Ok(Self {
            http,
            auth_header,
            session,
            timeout: config.timeout,
            send_timeout: config.send_timeout,
            max_response_bytes: config.max_response_bytes,
            max_blob_bytes: config.max_blob_bytes,
        })
    }

    pub(crate) fn from_session(
        session: JmapSession,
        config: &JmapConfig,
    ) -> Result<Self, JmapError> {
        let http = build_http_client()?;
        let auth_header = build_auth_header(&config.auth)?;
        Ok(Self {
            http,
            auth_header,
            session,
            timeout: config.timeout,
            send_timeout: config.send_timeout,
            max_response_bytes: config.max_response_bytes,
            max_blob_bytes: config.max_blob_bytes,
        })
    }

    pub(crate) fn session(&self) -> &JmapSession {
        &self.session
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.session.account_id
    }

    pub(crate) fn http(&self) -> &Client {
        &self.http
    }

    pub(crate) fn auth_header(&self) -> &HeaderValue {
        &self.auth_header
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    pub(crate) fn max_blob_bytes(&self) -> usize {
        self.max_blob_bytes
    }

    /// Sends one JMAP request (`using` + `methodCalls`) with the standard
    /// request deadline and parses the `methodResponses` list.
    pub(crate) async fn call(
        &self,
        using: &[&str],
        method_calls: Vec<Value>,
    ) -> Result<Vec<MethodResponse>, CallError> {
        self.call_with_timeout(using, method_calls, self.timeout)
            .await
    }

    /// Sends one JMAP submission request using the send-class deadline.
    pub(crate) async fn call_send(
        &self,
        using: &[&str],
        method_calls: Vec<Value>,
    ) -> Result<Vec<MethodResponse>, CallError> {
        self.call_with_timeout(using, method_calls, self.send_timeout)
            .await
    }

    async fn call_with_timeout(
        &self,
        using: &[&str],
        method_calls: Vec<Value>,
        timeout: Duration,
    ) -> Result<Vec<MethodResponse>, CallError> {
        let payload = json!({
            "using": using,
            "methodCalls": method_calls,
        });
        let body = serde_json::to_vec(&payload).map_err(|_| CallError::PreSend)?;

        let response = self
            .http
            .post(&self.session.api_url)
            .timeout(timeout)
            .header(AUTHORIZATION, self.auth_header.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(classify_reqwest_error)?;

        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(CallError::Auth);
        }
        if !status.is_success() {
            let text = read_bounded_bytes(response, MAX_ERROR_BODY_BYTES)
                .await
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(CallError::PostSend(format!("HTTP {status}: {text}")));
        }

        let bytes = read_bounded_bytes(response, self.max_response_bytes)
            .await
            .map_err(CallError::PostSend)?;
        let parsed: RawJmapResponse = serde_json::from_slice(&bytes)
            .map_err(|err| CallError::PostSend(format!("invalid JMAP JSON: {err}")))?;
        Ok(parsed
            .method_responses
            .into_iter()
            .map(|(name, args, call_id)| MethodResponse {
                name,
                args,
                call_id,
            })
            .collect())
    }
}

#[derive(Debug)]
pub(crate) struct MethodResponse {
    pub name: String,
    pub args: Value,
    pub call_id: String,
}

#[derive(Deserialize)]
struct RawJmapResponse {
    #[serde(rename = "methodResponses")]
    method_responses: Vec<(String, Value, String)>,
}

fn build_http_client() -> Result<Client, JmapError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Client::builder()
        .redirect(redirect::Policy::none())
        .default_headers(headers)
        .build()
        .map_err(|err| JmapError::HttpClient(err.to_string()))
}

fn build_auth_header(auth: &JmapAuth) -> Result<HeaderValue, JmapError> {
    let raw = match auth {
        JmapAuth::Basic { username, password } => {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            format!("Basic {encoded}")
        }
        JmapAuth::Bearer(token) => format!("Bearer {token}"),
    };
    HeaderValue::from_str(&raw).map_err(|err| JmapError::HttpClient(err.to_string()))
}

fn session_discovery_url(raw: &str) -> Result<Url, JmapError> {
    let mut url = Url::parse(raw).map_err(|err| JmapError::InvalidUrl {
        url: raw.to_string(),
        reason: err.to_string(),
    })?;
    if url.path().is_empty() || url.path() == "/" {
        url.set_path("/.well-known/jmap");
    }
    Ok(url)
}

async fn discover_session(
    http: &Client,
    raw_url: &str,
    auth_header: &HeaderValue,
    timeout: Duration,
    max_bytes: usize,
) -> Result<JmapSession, JmapError> {
    let mut current = session_discovery_url(raw_url)?;
    let origin_host = current.host_str().map(str::to_string);

    for _ in 0..=MAX_REDIRECTS {
        let response = http
            .get(current.clone())
            .timeout(timeout)
            .header(AUTHORIZATION, auth_header.clone())
            .send()
            .await
            .map_err(|err| JmapError::Connect(err.to_string()))?;

        let status = response.status();
        if status.is_redirection() {
            current = resolve_same_host_redirect(&current, origin_host.as_deref(), &response)?;
            continue;
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(JmapError::Unauthorized(status.as_u16()));
        }
        if !status.is_success() {
            let body = read_bounded_bytes(response, MAX_ERROR_BODY_BYTES)
                .await
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(JmapError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        let bytes = read_bounded_bytes(response, max_bytes)
            .await
            .map_err(JmapError::InvalidSession)?;
        return parse_session(&bytes);
    }
    Err(JmapError::TooManyRedirects)
}

/// Streams an HTTP response body into memory while enforcing a hard byte cap
/// upfront (via `Content-Length`) and per chunk so a hostile or buggy server
/// cannot trigger unbounded allocation.
pub(crate) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "response Content-Length {len} exceeds limit of {max_bytes} bytes"
            ));
        }
    }
    let initial_cap = response
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response exceeded limit of {max_bytes} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn resolve_same_host_redirect(
    current: &Url,
    origin_host: Option<&str>,
    response: &reqwest::Response,
) -> Result<Url, JmapError> {
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| JmapError::InvalidSession("redirect missing Location header".to_string()))?;
    let next = current
        .join(location)
        .map_err(|err| JmapError::InvalidUrl {
            url: location.to_string(),
            reason: err.to_string(),
        })?;
    if next.host_str() != origin_host {
        return Err(JmapError::CrossHostRedirect(
            next.host_str().unwrap_or_default().to_string(),
        ));
    }
    Ok(next)
}

#[derive(Deserialize)]
struct RawSession {
    #[serde(rename = "apiUrl")]
    api_url: String,
    #[serde(rename = "downloadUrl", default)]
    download_url: Option<String>,
    #[serde(rename = "uploadUrl", default)]
    upload_url: Option<String>,
    #[serde(rename = "eventSourceUrl", default)]
    event_source_url: Option<String>,
    #[serde(rename = "primaryAccounts", default)]
    primary_accounts: BTreeMap<String, String>,
    #[serde(default)]
    accounts: BTreeMap<String, Value>,
    #[serde(default)]
    capabilities: BTreeMap<String, Value>,
}

fn parse_session(bytes: &[u8]) -> Result<JmapSession, JmapError> {
    let raw: RawSession =
        serde_json::from_slice(bytes).map_err(|err| JmapError::InvalidSession(err.to_string()))?;
    if raw.api_url.is_empty() {
        return Err(JmapError::InvalidSession("empty apiUrl".to_string()));
    }
    let account_id = raw
        .primary_accounts
        .get(CAP_MAIL)
        .cloned()
        .or_else(|| raw.accounts.keys().next().cloned())
        .ok_or(JmapError::NoMailAccount)?;
    let max_objects_in_set = raw
        .capabilities
        .get(CAP_CORE)
        .and_then(|core| core.get("maxObjectsInSet"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_OBJECTS_IN_SET);

    Ok(JmapSession {
        api_url: raw.api_url,
        account_id,
        max_objects_in_set,
        download_url: raw.download_url.filter(|s| !s.is_empty()),
        upload_url: raw.upload_url.filter(|s| !s.is_empty()),
        event_source_url: raw.event_source_url.filter(|s| !s.is_empty()),
    })
}

/// Classifies a `reqwest` error by dispatch phase: only a provable pre-send
/// connection setup failure becomes `PreSend` (`Unsent`); everything else
/// (including timeout, mid-body reset, or unknown transport errors) becomes
/// `PostSend` (`Unknown`).
fn classify_reqwest_error(err: reqwest::Error) -> CallError {
    if err.is_connect() || err.is_builder() {
        CallError::PreSend
    } else {
        CallError::PostSend(err.to_string())
    }
}
