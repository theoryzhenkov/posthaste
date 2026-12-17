use std::collections::BTreeMap;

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

/// Static coordinates discovered from a JMAP session document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JmapSession {
    pub api_url: String,
    pub account_id: String,
    pub max_objects_in_set: usize,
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
    Auth(u16),
}

pub(crate) struct JmapClient {
    http: Client,
    auth_header: HeaderValue,
    session: JmapSession,
}

impl JmapClient {
    pub(crate) async fn connect(config: &JmapConfig) -> Result<Self, JmapError> {
        let http = build_http_client(config)?;
        let auth_header = build_auth_header(&config.auth)?;
        let session = discover_session(&http, &config.url, &auth_header).await?;
        Ok(Self {
            http,
            auth_header,
            session,
        })
    }

    pub(crate) fn from_session(
        session: JmapSession,
        config: &JmapConfig,
    ) -> Result<Self, JmapError> {
        let http = build_http_client(config)?;
        let auth_header = build_auth_header(&config.auth)?;
        Ok(Self {
            http,
            auth_header,
            session,
        })
    }

    pub(crate) fn session(&self) -> &JmapSession {
        &self.session
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.session.account_id
    }

    /// Sends one JMAP request (`using` + `methodCalls`) and parses the
    /// `methodResponses` list.
    pub(crate) async fn call(
        &self,
        using: &[&str],
        method_calls: Vec<Value>,
    ) -> Result<Vec<MethodResponse>, CallError> {
        let payload = json!({
            "using": using,
            "methodCalls": method_calls,
        });
        let body = serde_json::to_vec(&payload).map_err(|_| CallError::PreSend)?;

        let response = self
            .http
            .post(&self.session.api_url)
            .header(AUTHORIZATION, self.auth_header.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(classify_reqwest_error)?;

        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(CallError::Auth(status.as_u16()));
        }
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(CallError::PostSend(format!("HTTP {status}: {text}")));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|err| CallError::PostSend(err.to_string()))?;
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

fn build_http_client(config: &JmapConfig) -> Result<Client, JmapError> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Client::builder()
        .timeout(config.timeout)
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
) -> Result<JmapSession, JmapError> {
    let mut current = session_discovery_url(raw_url)?;
    let origin_host = current.host_str().map(str::to_string);

    for _ in 0..=MAX_REDIRECTS {
        let response = http
            .get(current.clone())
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
            let body = response.text().await.unwrap_or_default();
            return Err(JmapError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|err| JmapError::Connect(err.to_string()))?;
        return parse_session(&bytes);
    }
    Err(JmapError::TooManyRedirects)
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
