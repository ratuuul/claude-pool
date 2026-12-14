use futures_util::StreamExt;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";
const DEFAULT_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";
const DEFAULT_SEC_CH_UA: &str =
    "\"Chromium\";v=\"158\", \"Google Chrome\";v=\"158\", \"Not?A_Brand\";v=\"24\"";
const DEFAULT_CLIENT_CAPABILITIES: &str = "mfa_sms_v1, mfa_email_v1, greeting_timed_line_v1";
const IDENTITY_CACHE_TTL: Duration = Duration::from_secs(600);

/// Per-account request headers captured from the real in-app login session.
///
/// Nothing here is hardcoded from an old capture: every value (user agent,
/// `anthropic-client-build`, `anthropic-client-sha`, device id, client hints)
/// is read from requests the Claude web app itself makes inside the login
/// window.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SessionHeaders {
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

impl SessionHeaders {
    pub fn from_captured(map: &HashMap<String, String>, cookie: &str) -> Self {
        let device_id = map
            .get("anthropic-device-id")
            .cloned()
            .or_else(|| cookie_value(cookie, "anthropic-device-id"));

        let mut extra = HashMap::new();
        for (key, value) in map {
            // The user agent and device id have dedicated fields; everything
            // else that is safe to replay is kept exactly as captured.
            if key != "user-agent" && key != "anthropic-device-id" && is_capturable_header(key) {
                extra.insert(key.clone(), value.clone());
            }
        }

        Self {
            user_agent: map.get("user-agent").cloned(),
            device_id,
            extra,
        }
    }

    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// True when the session lacks the web client's build identity. Claude's
    /// anti-abuse layer treats such a reduced client as bot traffic after one
    /// completion, so the app refreshes it from the public shell document.
    pub fn needs_identity(&self) -> bool {
        !self.extra.contains_key("anthropic-client-build")
            || !self.extra.contains_key("anthropic-client-sha")
            || !self.extra.contains_key("anthropic-client-version")
            || !self.extra.contains_key("anthropic-client-capabilities")
            || self.device_id.is_none()
    }

    /// Fill in the client identity values read from claude.ai's shell HTML.
    /// Captured values from a real login always win; defaults are only added
    /// when a header is missing.
    pub fn apply_identity(&mut self, identity: &ClientIdentity) {
        let defaults = [
            ("anthropic-client-build", identity.build.as_deref()),
            ("anthropic-client-sha", identity.sha.as_deref()),
            ("anthropic-client-version", identity.version.as_deref()),
        ];
        for (name, value) in defaults {
            if let Some(value) = value {
                self.extra
                    .entry(name.to_string())
                    .or_insert_with(|| value.to_string());
            }
        }
        self.extra
            .entry("anthropic-client-capabilities".to_string())
            .or_insert_with(|| DEFAULT_CLIENT_CAPABILITIES.to_string());
        if self.device_id.is_none() {
            self.device_id = Some(uuid::Uuid::new_v4().to_string());
        }
    }
}

/// Values scraped from claude.ai's public shell document. The web client sends
/// these as request headers; without them the API rate-limits the session after
/// roughly one completion even though the cookie is valid.
#[derive(Debug, Clone, Default)]
pub struct ClientIdentity {
    /// `data-build-timestamp`, sent as `anthropic-client-build`.
    pub build: Option<String>,
    /// `data-git-hash`, sent as `anthropic-client-sha`.
    pub sha: Option<String>,
    /// `data-version`, sent as `anthropic-client-version`.
    pub version: Option<String>,
}

static IDENTITY_CACHE: OnceLock<Mutex<Option<(Instant, ClientIdentity)>>> = OnceLock::new();

fn identity_cache() -> &'static Mutex<Option<(Instant, ClientIdentity)>> {
    IDENTITY_CACHE.get_or_init(|| Mutex::new(None))
}

fn html_attr(html: &str, name: &str) -> Option<String> {
    let needle = format!("data-{name}=\"");
    let start = html.find(&needle)? + needle.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    let value = &rest[..end];
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Accept what a user can realistically copy out of a browser's DevTools:
/// a full `Cookie:` header, a `sessionKey=...` pair, or just the value.
/// Returns a normalized cookie string, or `None` when no session key can be
/// found.
pub fn normalize_session_cookie(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Tolerate someone copying the whole header line.
    let without_prefix = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("cookie:") {
        trimmed[7..].trim()
    } else {
        trimmed
    };

    // Newlines and semicolons both separate cookies when copied by hand.
    let parts: Vec<&str> = without_prefix
        .split([';', '\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }

    let has_session = parts.iter().any(|part| {
        part.strip_prefix("sessionKey=")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    });
    if has_session {
        return Some(parts.join("; "));
    }

    // A bare value (no `name=value` pairs) is the session key itself.
    if parts.len() == 1 && !parts[0].contains('=') {
        return Some(format!("sessionKey={}", parts[0]));
    }
    None
}

pub fn cookie_value(cookie: &str, name: &str) -> Option<String> {
    cookie.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if key == name {
            Some(value.to_string())
        } else {
            None
        }
    })
}

/// Cookies the web app can legitimately reissue. Ordinary traffic refreshes
/// `__cf_bm` only; absorbing `sessionKey*` as well means any future rotation is
/// persisted instead of the stored jar silently diverging from the browser.
const REISSUABLE_COOKIES: &[&str] = &[
    "sessionKey",
    "sessionKeyLC",
    "sessionKeyV3",
    "sessionKeyV3LC",
    "cf_clearance",
    "__cf_bm",
    "anthropic-device-id",
    "lastActiveOrg",
];

fn parse_set_cookie(header: &str) -> Option<(String, String)> {
    // The pair is the first segment; everything after `;` is attributes.
    let pair = header.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), value.trim().to_string()))
}

/// Replacing by name keeps an existing cookie order and just refreshes values.
pub fn merge_cookie_header(existing: &str, updates: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = existing
        .split(';')
        .filter_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            let name = name.trim();
            if name.is_empty() {
                None
            } else {
                Some((name.to_string(), value.trim().to_string()))
            }
        })
        .collect();
    for (name, value) in updates {
        match pairs
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            Some(slot) => slot.1 = value.clone(),
            None => pairs.push((name.clone(), value.clone())),
        }
    }
    pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Load the public shell once and collect any cookies Claude reissued. Normal
/// traffic only refreshes `__cf_bm`, and today `sessionKey` is not rotated at
/// all; if the server ever starts rotating it, this is where the new value is
/// captured and handed to `merge_cookie_header`.
pub async fn fetch_reissued_cookies(
    client: &reqwest::Client,
    auth: Auth<'_>,
) -> Vec<(String, String)> {
    let resp = match request_headers(
        client
            .get("https://claude.ai/")
            .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        auth,
    )
    .send()
    .await
    {
        Ok(resp) => resp,
        Err(_) => return Vec::new(),
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let mut updates = Vec::new();
    for header in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        let Ok(text) = header.to_str() else {
            continue;
        };
        let Some((name, value)) = parse_set_cookie(text) else {
            continue;
        };
        if REISSUABLE_COOKIES.contains(&name.as_str()) && !value.is_empty() && value != "\"\"" {
            updates.push((name, value));
        }
    }
    updates
}

/// Header names worth replaying on API requests. Cookies are read from the
/// cookie store, never from captured headers.
pub fn is_capturable_header(name: &str) -> bool {
    matches!(
        name,
        "user-agent"
            | "accept-language"
            | "anthropic-client-platform"
            | "anthropic-client-build"
            | "anthropic-client-sha"
            | "anthropic-client-version"
            | "anthropic-client-capabilities"
            | "anthropic-device-id"
            | "anthropic-beta"
            | "sec-fetch-site"
            | "sec-fetch-mode"
            | "sec-fetch-dest"
            | "priority"
    ) || name.starts_with("sec-ch-ua")
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("RATE_LIMITED")]
    RateLimited { retry_after: Option<u64> },
    #[error("SESSION_EXPIRED")]
    SessionExpired,
    #[error("CHALLENGE")]
    Challenge,
    #[error("CONVERSATION_NOT_FOUND")]
    ConversationNotFound,
    #[error("{0}")]
    Other(String),
}

impl From<reqwest::Error> for TransportError {
    fn from(e: reqwest::Error) -> Self {
        TransportError::Other(e.to_string())
    }
}

impl TransportError {
    /// User-facing, secret-free description.
    pub fn friendly(&self) -> String {
        match self {
            TransportError::RateLimited { .. } => {
                "This account is rate limited. Try again after the limit resets.".into()
            }
            TransportError::SessionExpired => {
                "Account session expired. Remove the account and log in again.".into()
            }
            TransportError::Challenge => {
                "Claude blocked the request (Cloudflare). Try again later.".into()
            }
            TransportError::ConversationNotFound => "Remote conversation no longer exists.".into(),
            TransportError::Other(msg) => format!(
                "Claude request failed: {}",
                msg.chars().take(240).collect::<String>()
            ),
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn is_challenge(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("cloudflare") || lower.contains("just a moment") || lower.contains("cf-chl")
}

/// Only an explicit auth failure should log the account out. Other 403s (a
/// rejected payload, a disabled endpoint, a permission check) must not mark a
/// perfectly good session as expired.
fn is_session_invalid(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("account_session_invalid")
        || lower.contains("invalid authorization")
        || lower.contains("session_expired")
        || lower.contains("session expired")
        || lower.contains("authentication_error")
}

fn api_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.pointer("/message"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| truncate(body, 240))
}

fn status_error(status: u16, body: &str, retry_after: Option<u64>) -> TransportError {
    match status {
        401 => TransportError::SessionExpired,
        403 => {
            if is_challenge(body) {
                TransportError::Challenge
            } else if is_session_invalid(body) {
                TransportError::SessionExpired
            } else {
                TransportError::Other(format!("HTTP 403: {}", api_error_message(body)))
            }
        }
        404 => TransportError::ConversationNotFound,
        429 => TransportError::RateLimited { retry_after },
        _ => TransportError::Other(format!("HTTP {}: {}", status, api_error_message(body))),
    }
}

/// `Retry-After` is usually seconds; parse that form only. An HTTP-date would
/// require date math we do not need here.
fn retry_after_secs(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Cookie plus captured headers for one account session.
#[derive(Clone, Copy)]
pub struct Auth<'a> {
    pub cookie: &'a str,
    pub headers: Option<&'a SessionHeaders>,
}

impl<'a> Auth<'a> {
    pub fn new(cookie: &'a str, headers: Option<&'a SessionHeaders>) -> Self {
        Self { cookie, headers }
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("failed to build HTTP client")
}

fn request_headers(builder: reqwest::RequestBuilder, auth: Auth) -> reqwest::RequestBuilder {
    let cookie = auth.cookie;
    let session = auth.headers;
    let user_agent = session
        .and_then(|s| s.user_agent.clone())
        .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());

    let mut builder = builder
        .header("Cookie", cookie)
        .header("User-Agent", user_agent)
        .header("Origin", "https://claude.ai")
        .header("Referer", "https://claude.ai/");

    // The real web client always sends these. A session that only has a bare
    // cookie is treated as bot traffic after one completion, so provide
    // browser-like defaults whenever the captured login did not supply them.
    for (name, default) in [
        ("accept-language", DEFAULT_ACCEPT_LANGUAGE),
        ("sec-ch-ua", DEFAULT_SEC_CH_UA),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Linux\""),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "cors"),
        ("sec-fetch-dest", "empty"),
        ("priority", "u=1, i"),
        ("anthropic-client-capabilities", DEFAULT_CLIENT_CAPABILITIES),
    ] {
        let present = session.map(|s| s.extra.contains_key(name)).unwrap_or(false);
        if !present {
            builder = builder.header(name, default);
        }
    }

    let device_id = session
        .and_then(|s| s.device_id.clone())
        .or_else(|| cookie_value(cookie, "anthropic-device-id"));
    if let Some(device_id) = device_id {
        builder = builder.header("anthropic-device-id", device_id);
    }

    if let Some(session) = session {
        for (name, value) in &session.extra {
            if !name.eq_ignore_ascii_case("anthropic-client-platform")
                && !name.eq_ignore_ascii_case("anthropic-device-id")
                && !name.eq_ignore_ascii_case("anthropic-client-capabilities")
            {
                builder = builder.header(name, value);
            }
        }
        if let Some(platform) = session.extra.get("anthropic-client-platform") {
            builder = builder.header("anthropic-client-platform", platform);
        }
        if let Some(capabilities) = session.extra.get("anthropic-client-capabilities") {
            builder = builder.header("anthropic-client-capabilities", capabilities);
        }
    }

    if !session
        .map(|s| s.extra.contains_key("anthropic-client-platform"))
        .unwrap_or(false)
    {
        builder = builder.header("anthropic-client-platform", "web_claude_ai");
    }

    builder
}

/// Resolve the organization UUID for a session.
pub async fn fetch_org_id(
    client: &reqwest::Client,
    auth: Auth<'_>,
) -> Result<String, TransportError> {
    let resp = request_headers(
        client
            .get("https://claude.ai/api/organizations")
            .header("Accept", "application/json"),
        auth,
    )
    .send()
    .await?;

    let status = resp.status().as_u16();
    let retry_after = retry_after_secs(&resp);
    let body = resp.text().await?;
    tracing::debug!(status, "organizations request");
    if !(200..300).contains(&status) {
        return Err(status_error(status, &body, retry_after));
    }

    let value: Value = serde_json::from_str(&body)
        .map_err(|e| TransportError::Other(format!("invalid organizations response: {e}")))?;
    let org = value
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|o| o.get("uuid").or_else(|| o.get("id")))
        .and_then(|v| v.as_str())
        .ok_or_else(|| TransportError::Other("no organization found for this session".into()))?;
    Ok(org.to_string())
}

/// Read the web client's build identity from claude.ai's shell document.
///
/// The shell is public to a logged-in session and contains
/// `data-git-hash`, `data-build-timestamp` and `data-version`. Sending those as
/// the `anthropic-client-*` headers is what separates a normal web client from
/// a reduced one that Claude rate-limits after a single message.
pub async fn fetch_client_identity(
    client: &reqwest::Client,
    auth: Auth<'_>,
) -> Result<ClientIdentity, TransportError> {
    let resp = request_headers(
        client
            .get("https://claude.ai/")
            .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        auth,
    )
    .send()
    .await?;

    let status = resp.status().as_u16();
    let retry_after = retry_after_secs(&resp);
    let body = resp.text().await?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &body, retry_after));
    }

    let identity = ClientIdentity {
        build: html_attr(&body, "build-timestamp"),
        sha: html_attr(&body, "git-hash"),
        version: html_attr(&body, "version"),
    };
    if identity.build.is_none() && identity.sha.is_none() {
        return Err(TransportError::Other(
            "client identity not found in the Claude shell".into(),
        ));
    }
    tracing::debug!(
        build = ?identity.build,
        sha = ?identity.sha,
        version = ?identity.version,
        "client identity resolved"
    );
    Ok(identity)
}

/// Cached variant of [`fetch_client_identity`]. The shell identity changes only
/// on a deploy, so a short process-wide cache avoids an extra request per turn.
pub async fn fetch_client_identity_cached(
    client: &reqwest::Client,
    auth: Auth<'_>,
) -> Result<ClientIdentity, TransportError> {
    if let Ok(guard) = identity_cache().lock() {
        if let Some((at, identity)) = guard.as_ref() {
            if at.elapsed() < IDENTITY_CACHE_TTL {
                return Ok(identity.clone());
            }
        }
    }

    let identity = fetch_client_identity(client, auth).await?;
    if let Ok(mut guard) = identity_cache().lock() {
        *guard = Some((Instant::now(), identity.clone()));
    }
    Ok(identity)
}

/// Stable identity of the Claude account behind a session. Used to decide
/// whether a cookie jar found in a local browser belongs to an account already
/// stored by the app; a jar is only adopted when the email matches.
#[derive(Debug, Clone, Default)]
pub struct AccountIdentity {
    pub email: Option<String>,
    pub label: Option<String>,
}

/// Read the account identity for a session. Best-effort: a challenge or a
/// transient error yields `None` rather than an error.
pub async fn fetch_account_identity(
    client: &reqwest::Client,
    auth: Auth<'_>,
) -> Option<AccountIdentity> {
    let resp = request_headers(
        client
            .get("https://claude.ai/api/account")
            .header("Accept", "application/json"),
        auth,
    )
    .send()
    .await
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value: Value = resp.json().await.ok()?;
    let email = value
        .get("email_address")
        .or_else(|| value.get("email"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string);
    let name = value
        .get("full_name")
        .or_else(|| value.get("name"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty());
    let label = match (name, email.as_deref()) {
        (Some(name), Some(email)) => Some(format!("{name} ({email})")),
        (Some(name), None) => Some(name.to_string()),
        (None, Some(email)) => Some(email.to_string()),
        (None, None) => None,
    };
    Some(AccountIdentity { email, label })
}

/// Best-effort account label (email / name) for a session. Purely cosmetic:
/// failure never blocks adding the account.
pub async fn fetch_account_profile(client: &reqwest::Client, auth: Auth<'_>) -> Option<String> {
    fetch_account_identity(client, auth)
        .await
        .and_then(|identity| identity.label)
}

pub struct StreamOutcome {
    pub text: String,
    /// Conversation id reported by the server, when it differs from the one we
    /// requested (e.g. server-side creation).
    pub remote_conversation_id: Option<String>,
    pub limit_exhausted: bool,
    /// True when the user stopped generation before the stream finished.
    pub stopped: bool,
}

/// Everything needed for one completion turn.
pub struct CompletionRequest<'a> {
    pub org_id: &'a str,
    pub conv_id: &'a str,
    pub prompt: &'a str,
    pub model: &'a str,
    /// `low`, `medium` or `high`; clamped to a supported value.
    pub effort: &'a str,
    pub auth: Auth<'a>,
    /// Set only when the remote conversation does not exist yet: the server
    /// will create it from the UUID in the URL.
    pub create_params: bool,
    /// Cooperative cancellation flag set by the stop button.
    pub cancel: Option<&'a AtomicBool>,
}

/// Build the completion body. `create_conversation_params` must only be
/// present when this turn is responsible for creating the thread.
fn completion_payload(prompt: &str, model: &str, effort: &str, create_params: bool) -> Value {
    let effort = crate::models::normalize_effort(effort);
    let mut payload = serde_json::json!({
        "prompt": prompt,
        "timezone": "UTC",
        "locale": "en-US",
        "model": model,
        "effort": effort,
        "rendering_mode": "messages",
        "thinking_mode": "auto",
        "attachments": [],
        "files": [],
        "tools": [],
        "sync_sources": [],
        "turn_message_uuids": {
            "human_message_uuid": uuid::Uuid::new_v4().to_string(),
            "assistant_message_uuid": uuid::Uuid::new_v4().to_string()
        }
    });
    if create_params {
        payload["create_conversation_params"] = serde_json::json!({
            "name": "",
            "model": model,
            "include_conversation_preferences": true,
            "paprika_mode": "auto"
        });
    }
    payload
}

/// Stream a completion, invoking `on_delta` for every text chunk.
///
/// `create_params` is only set when the remote conversation does not exist yet
/// (the explicit create call failed), in which case the completion endpoint
/// creates it from the UUID embedded in the URL, exactly like the web client.
pub async fn stream_completion<F: FnMut(&str), G: FnMut(&str)>(
    client: &reqwest::Client,
    req: CompletionRequest<'_>,
    mut on_delta: F,
    mut on_thinking: G,
) -> Result<StreamOutcome, TransportError> {
    let CompletionRequest {
        org_id,
        conv_id,
        prompt,
        model,
        effort,
        auth,
        create_params,
        cancel,
    } = req;
    let url = format!(
        "https://claude.ai/api/organizations/{}/chat_conversations/{}/completion",
        org_id, conv_id
    );
    let payload = completion_payload(prompt, model, effort, create_params);

    let resp = request_headers(
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .header("Accept-Encoding", "identity")
            .json(&payload),
        auth,
    )
    .send()
    .await?;

    let status = resp.status().as_u16();
    let retry_after = retry_after_secs(&resp);
    tracing::debug!(
        status,
        conv_id,
        create = create_params,
        "completion request"
    );
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        tracing::warn!(
            status,
            body = %crate::logging::redact(&truncate(&body, 500)),
            "completion request rejected"
        );
        return Err(status_error(status, &body, retry_after));
    }

    let mut parser = SseParser::default();
    let mut text = String::new();
    let mut remote_id = None;
    let mut limit_exhausted = false;
    let mut done = false;
    let mut stopped = false;

    let mut stream = resp.bytes_stream();
    loop {
        if cancel
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            stopped = true;
            break;
        }

        // Time out the read so a stop request is observed even while the
        // server is quiet between chunks.
        let next = tokio::time::timeout(Duration::from_millis(400), stream.next()).await;
        let chunk = match next {
            Ok(Some(chunk)) => chunk?,
            Ok(None) => break,
            Err(_) => continue,
        };

        for event in parser.push(&chunk) {
            match event {
                SseEvent::Delta(delta) => {
                    text.push_str(&delta);
                    on_delta(&delta);
                }
                SseEvent::Thinking(thought) => on_thinking(&thought),
                SseEvent::ConversationReady(id) => remote_id = Some(id),
                SseEvent::LimitExhausted => limit_exhausted = true,
                SseEvent::Error(message) => {
                    if message.to_ascii_lowercase().contains("rate") {
                        return Err(TransportError::RateLimited { retry_after: None });
                    }
                    return Err(TransportError::Other(message));
                }
                SseEvent::Done => done = true,
            }
        }
        if done {
            break;
        }
    }

    tracing::debug!(
        conv_id,
        chars = text.len(),
        stopped,
        limit_exhausted,
        "completion stream finished"
    );

    if text.is_empty() && !stopped {
        if limit_exhausted {
            return Err(TransportError::RateLimited { retry_after: None });
        }
        return Err(TransportError::Other(
            "Claude returned an empty response".into(),
        ));
    }

    Ok(StreamOutcome {
        text,
        remote_conversation_id: remote_id,
        limit_exhausted,
        stopped,
    })
}

// ------------------------------------------------------------------ SSE parser

#[derive(Debug, PartialEq, Eq)]
pub enum SseEvent {
    Delta(String),
    /// A thinking summary or streamed reasoning fragment. Not part of the
    /// answer text; the UI shows it in the waiting indicator.
    Thinking(String),
    ConversationReady(String),
    LimitExhausted,
    Error(String),
    Done,
}

#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some((pos, sep_len)) = next_separator(&self.buf) {
            let block: Vec<u8> = self.buf.drain(..pos + sep_len).collect();
            let block = String::from_utf8_lossy(&block);
            events.extend(parse_block(&block));
        }
        events
    }
}

fn next_separator(buf: &[u8]) -> Option<(usize, usize)> {
    let a = find(buf, b"\n\n").map(|i| (i, 2));
    let b = find(buf, b"\r\n\r\n").map(|i| (i, 4));
    match (a, b) {
        (Some(x), Some(y)) => Some(if x.0 <= y.0 { x } else { y }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_block(block: &str) -> Vec<SseEvent> {
    let mut data_lines = Vec::new();
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return Vec::new();
    }
    let data = data_lines.join("\n");
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return Vec::new();
    };
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match kind {
        "content_block_delta" => {
            let delta = value.get("delta");
            let delta_type = delta
                .and_then(|d| d.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match delta_type {
                "thinking_delta" => delta
                    .and_then(|d| d.get("thinking"))
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .map(|t| vec![SseEvent::Thinking(t.to_string())])
                    .unwrap_or_default(),
                "thinking_summary_delta" => delta
                    .and_then(|d| d.pointer("/summary/summary"))
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .map(|t| vec![SseEvent::Thinking(t.to_string())])
                    .unwrap_or_default(),
                _ => delta
                    .and_then(|d| d.get("text"))
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .map(|t| vec![SseEvent::Delta(t.to_string())])
                    .unwrap_or_default(),
            }
        }
        "conversation_ready" => {
            let id = value
                .get("conversation_id")
                .or_else(|| value.pointer("/conversation/uuid"))
                .or_else(|| value.get("uuid"))
                .and_then(|v| v.as_str());
            match id {
                Some(id) => vec![SseEvent::ConversationReady(id.to_string())],
                None => Vec::new(),
            }
        }
        "message_limit" => {
            if limit_exhausted(&value) {
                vec![SseEvent::LimitExhausted]
            } else {
                Vec::new()
            }
        }
        "error" => {
            let message = value
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .or_else(|| value.get("message").and_then(|v| v.as_str()))
                .unwrap_or("stream error");
            vec![SseEvent::Error(message.to_string())]
        }
        "message_stop" | "done" => vec![SseEvent::Done],
        _ => Vec::new(),
    }
}

/// Recursively check a message_limit payload for exhausted usage.
fn limit_exhausted(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, val)| {
            (key == "status" && val.as_str() == Some("exhausted"))
                || (key == "remaining" && val.as_i64() == Some(0))
                || limit_exhausted(val)
        }),
        Value::Array(items) => items.iter().any(limit_exhausted),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DEFAULT_MODEL;

    #[test]
    fn completion_payload_uses_selected_model_and_clamps_effort() {
        let payload = completion_payload("hi", "claude-sonnet-5-5", "high", false);
        assert_eq!(payload["model"], "claude-sonnet-5-5");
        assert_eq!(payload["effort"], "high");

        // The web selector's extra levels are intentionally not exposed.
        let payload = completion_payload("hi", "claude-haiku-5-5", "max", false);
        assert_eq!(payload["effort"], crate::models::DEFAULT_EFFORT);
    }

    #[test]
    fn parses_deltas_across_chunk_boundaries() {
        let mut parser = SseParser::default();
        let first = b"data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"Hel\"}}\n\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"";
        let events = parser.push(first);
        assert_eq!(events, vec![SseEvent::Delta("Hel".into())]);

        let second = b"lo\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let events = parser.push(second);
        assert_eq!(events, vec![SseEvent::Delta("lo".into()), SseEvent::Done]);
    }

    #[test]
    fn parses_crlf_and_multiline_data() {
        let mut parser = SseParser::default();
        let events = parser.push(
            b"event: content_block_delta\r\ndata: {\"type\":\"content_block_delta\",\r\ndata: \"delta\":{\"text\":\"ok\"}}\r\n\r\n",
        );
        assert_eq!(events, vec![SseEvent::Delta("ok".into())]);
    }

    #[test]
    fn detects_exhausted_limit_payloads() {
        let exhausted = serde_json::json!({
            "type": "message_limit",
            "message_limit": { "windows": { "5h": { "status": "exhausted" } } }
        });
        assert!(limit_exhausted(&exhausted));

        let available = serde_json::json!({
            "type": "message_limit",
            "message_limit": { "remaining": 3 }
        });
        assert!(!limit_exhausted(&available));
    }

    #[test]
    fn extracts_conversation_id_from_ready_event() {
        let events = parse_block(
            "data: {\"type\":\"conversation_ready\",\"conversation_id\":\"abc-123\"}\n",
        );
        assert_eq!(events, vec![SseEvent::ConversationReady("abc-123".into())]);
    }

    #[test]
    fn parses_text_and_thinking_deltas() {
        let text = parse_block(
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n",
        );
        assert_eq!(text, vec![SseEvent::Delta("Hello".into())]);

        let summary = parse_block(
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_summary_delta\",\"summary\":{\"summary\":\"Weighed the options.\"}}}\n",
        );
        assert_eq!(
            summary,
            vec![SseEvent::Thinking("Weighed the options.".into())]
        );

        let reasoning = parse_block(
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Hmm\"}}\n",
        );
        assert_eq!(reasoning, vec![SseEvent::Thinking("Hmm".into())]);
    }

    #[test]
    fn permission_403_does_not_expire_the_session() {
        assert!(matches!(
            status_error(
                403,
                r#"{"type":"error","error":{"type":"permission_error","message":"Endpoint not enabled"}}"#,
                None
            ),
            TransportError::Other(message) if message.contains("Endpoint not enabled")
        ));
    }

    #[test]
    fn auth_403_still_expires_the_session() {
        assert_eq!(
            status_error(
                403,
                r#"{"type":"error","error":{"type":"permission_error","message":"Invalid authorization"}}"#,
                None
            ),
            TransportError::SessionExpired
        );
        assert_eq!(
            status_error(403, r#"{"error":{"type":"account_session_invalid"}}"#, None),
            TransportError::SessionExpired
        );
    }

    #[test]
    fn rate_limit_errors_carry_retry_after() {
        assert_eq!(
            status_error(429, "", Some(12)),
            TransportError::RateLimited {
                retry_after: Some(12)
            }
        );
        assert_eq!(
            status_error(429, "", None),
            TransportError::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn parses_client_identity_from_shell_html() {
        let html = r#"<html data-build-id="abc" data-git-hash="deadbeef" data-build-timestamp="12345" data-version="1.0.0">"#;
        assert_eq!(html_attr(html, "git-hash").as_deref(), Some("deadbeef"));
        assert_eq!(html_attr(html, "build-timestamp").as_deref(), Some("12345"));
        assert_eq!(html_attr(html, "version").as_deref(), Some("1.0.0"));
        assert_eq!(html_attr(html, "missing"), None);
        assert_eq!(html_attr(r#"<html data-empty="">"#, "empty"), None);
    }

    #[test]
    fn identity_fills_missing_headers_without_overwriting_captured() {
        let mut session = SessionHeaders::default();
        session
            .extra
            .insert("anthropic-client-build".into(), "captured".into());
        assert!(session.needs_identity());

        let identity = ClientIdentity {
            build: Some("fresh".into()),
            sha: Some("sha-1".into()),
            version: Some("1.0.0".into()),
        };
        session.apply_identity(&identity);

        assert_eq!(
            session
                .extra
                .get("anthropic-client-build")
                .map(String::as_str),
            Some("captured")
        );
        assert_eq!(
            session
                .extra
                .get("anthropic-client-sha")
                .map(String::as_str),
            Some("sha-1")
        );
        assert_eq!(
            session
                .extra
                .get("anthropic-client-capabilities")
                .map(String::as_str),
            Some(DEFAULT_CLIENT_CAPABILITIES)
        );
        assert!(session.device_id.is_some());
        assert!(!session.needs_identity());
    }

    #[test]
    fn captures_only_replayable_headers() {
        let mut map = HashMap::new();
        map.insert("user-agent".to_string(), "TestAgent/1.0".to_string());
        map.insert("anthropic-client-build".to_string(), "123456".to_string());
        map.insert("anthropic-client-sha".to_string(), "deadbeef".to_string());
        map.insert(
            "anthropic-client-platform".to_string(),
            "web_claude_ai".to_string(),
        );
        map.insert("anthropic-device-id".to_string(), "device-1".to_string());
        map.insert("accept-language".to_string(), "en-US".to_string());
        map.insert("cookie".to_string(), "sessionKey=secret".to_string());
        map.insert("authorization".to_string(), "Bearer secret".to_string());
        map.insert("content-length".to_string(), "42".to_string());

        let session = SessionHeaders::from_captured(&map, "sessionKey=abc");
        assert_eq!(session.user_agent.as_deref(), Some("TestAgent/1.0"));
        assert_eq!(session.device_id.as_deref(), Some("device-1"));
        assert_eq!(
            session
                .extra
                .get("anthropic-client-build")
                .map(String::as_str),
            Some("123456")
        );
        assert_eq!(
            session
                .extra
                .get("anthropic-client-sha")
                .map(String::as_str),
            Some("deadbeef")
        );
        assert!(!session.extra.contains_key("anthropic-device-id"));
        assert!(!session.extra.contains_key("cookie"));
        assert!(!session.extra.contains_key("authorization"));
        assert!(!session.extra.contains_key("content-length"));

        let roundtrip = SessionHeaders::from_json(&session.to_json()).unwrap();
        assert_eq!(roundtrip.device_id, session.device_id);
        assert_eq!(
            roundtrip.extra.get("anthropic-client-build"),
            session.extra.get("anthropic-client-build")
        );
    }

    #[test]
    fn normalizes_pasted_session_cookies() {
        assert_eq!(
            normalize_session_cookie("sessionKey=abc").as_deref(),
            Some("sessionKey=abc")
        );
        assert_eq!(
            normalize_session_cookie("Cookie: sessionKey=abc; foo=bar").as_deref(),
            Some("sessionKey=abc; foo=bar")
        );
        assert_eq!(
            normalize_session_cookie("sessionKey=abc\nfoo=bar\n").as_deref(),
            Some("sessionKey=abc; foo=bar")
        );
        assert_eq!(
            normalize_session_cookie("  bare-value  ").as_deref(),
            Some("sessionKey=bare-value")
        );
        assert!(normalize_session_cookie("").is_none());
        assert!(normalize_session_cookie("foo=bar").is_none());
        assert!(normalize_session_cookie("sessionKey=").is_none());
    }

    #[test]
    fn device_id_falls_back_to_cookie_value() {
        let map = HashMap::new();
        let session = SessionHeaders::from_captured(
            &map,
            "sessionKey=abc; anthropic-device-id=device-from-cookie",
        );
        assert_eq!(session.device_id.as_deref(), Some("device-from-cookie"));
        assert_eq!(
            cookie_value("sessionKey=a; foo=b", "foo").as_deref(),
            Some("b")
        );
    }

    #[test]
    fn existing_thread_does_not_ask_server_to_create_a_conversation() {
        let payload = completion_payload("hello", DEFAULT_MODEL, "medium", false);
        assert!(payload.get("create_conversation_params").is_none());
        assert_eq!(payload["prompt"], "hello");
        assert_eq!(payload["model"], DEFAULT_MODEL);

        let human = payload["turn_message_uuids"]["human_message_uuid"]
            .as_str()
            .unwrap();
        let assistant = payload["turn_message_uuids"]["assistant_message_uuid"]
            .as_str()
            .unwrap();
        assert_ne!(human, assistant);
        assert!(uuid::Uuid::parse_str(human).is_ok());
        assert!(uuid::Uuid::parse_str(assistant).is_ok());
    }

    #[test]
    fn merges_reissued_cookies_by_name() {
        let merged = merge_cookie_header(
            "sessionKey=old; cf_clearance=a; anthropic-device-id=d",
            &[
                ("sessionKey".to_string(), "new".to_string()),
                ("__cf_bm".to_string(), "bm".to_string()),
            ],
        );
        assert!(merged.contains("sessionKey=new"));
        assert!(!merged.contains("sessionKey=old"));
        assert!(merged.contains("cf_clearance=a"));
        assert!(merged.contains("anthropic-device-id=d"));
        assert!(merged.contains("__cf_bm=bm"));
    }

    #[test]
    fn parses_set_cookie_pairs() {
        assert_eq!(
            parse_set_cookie("sessionKey=abc; Path=/; HttpOnly"),
            Some(("sessionKey".to_string(), "abc".to_string()))
        );
        assert!(parse_set_cookie("not-a-pair").is_none());
        assert!(parse_set_cookie("=value").is_none());
    }

    #[test]
    fn new_thread_carries_creation_params() {
        let payload = completion_payload("hello", DEFAULT_MODEL, "medium", true);
        let params = &payload["create_conversation_params"];
        assert_eq!(params["model"], DEFAULT_MODEL);
        assert_eq!(params["name"], "");
        assert_eq!(params["include_conversation_preferences"], true);
        assert_eq!(payload["prompt"], "hello");
    }
}
