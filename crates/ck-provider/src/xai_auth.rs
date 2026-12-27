//! xAI RFC 8628 device login with OIDC discovery, token refresh and credential files
//! (internal/auth/xai, sdk/auth/xai.go, internal/runtime/executor/xai_executor_auth.go).
//!
//! Discovered endpoints must be HTTPS on `x.ai` or a subdomain, decided with Go's
//! `net/url` rules (Go `ValidateOAuthEndpoint`, see xai_url.rs). The discovered token
//! endpoint is saved with the credential and reused for refresh.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use crate::gostr::{GoStr, quote};
use crate::json::{self as gj, GoValue, Kind};
use base64::Engine;
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use ck_config::Config;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Value, json};

use crate::proxy::{GoClients, GoHeaders, Proxy};
use crate::xai_url;

mod decode;
use decode::{DISCOVERY_TYPE, Decoded, Field, REFRESH_TYPE, TOKEN_FIELDS, TOKEN_TYPE, go_unmarshal};
mod record;
pub use record::{
    LoginRecord, credential_file_name, login_record, needs_refresh, refresh, refresh_patch, saved_document,
};
pub(crate) use record::{go_float_v, metadata_string};
mod login;
pub use login::{login, login_with};

pub const DEFAULT_API_BASE_URL: &str = "https://api.x.ai/v1";
pub const CLI_CHAT_PROXY_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
pub const ISSUER: &str = "https://auth.x.ai";
pub const DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
pub const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_POLL_DURATION: Duration = Duration::from_secs(30 * 60);
/// SDK refresh lead (`xaiauth.RefreshLead`).
pub const REFRESH_LEAD: Duration = Duration::from_secs(300);

/// A control-plane failure. Messages never carry tokens.
fn auth_error(status: u16, message: impl Into<String>) -> ExecError {
    ExecError::local(status, FailureScope::Credential, message)
}

/// Go `time.Time.UTC().Format(time.RFC3339)`.
fn rfc3339_utc(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// `ValidateOAuthEndpoint`: HTTPS on `x.ai` or a subdomain. Returns the trimmed input.
pub fn validate_endpoint(raw: &str, field: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(format!("xai discovery {field} is empty"));
    }
    let parsed = xai_url::parse(raw).map_err(|e| format!("xai discovery {field} is invalid: {e}"))?;
    if parsed.scheme != "https" {
        return Err(format!(
            "xai discovery {field} must use https: {}",
            quote(crate::redact::url(raw))
        ));
    }
    let host = parsed.hostname.trim().go_lower();
    if host != "x.ai" && !host.ends_with(".x.ai") {
        return Err(format!("xai discovery {field} host {} is not on x.ai", quote(&host)));
    }
    Ok(raw.to_owned())
}

/// Go `url.QueryEscape`.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Go `url.Values.Encode`: keys sorted.
fn form(pairs: &[(&str, &str)]) -> String {
    let mut pairs = pairs.to_vec();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", query_escape(k), query_escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Discovered OAuth endpoints.
#[derive(Clone, PartialEq, Eq)]
pub struct Discovery {
    pub device_authorization_endpoint: String,
    pub token_endpoint: String,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field(
                "device_authorization_endpoint",
                &crate::redact::url(&self.device_authorization_endpoint),
            )
            .field("token_endpoint", &crate::redact::url(&self.token_endpoint))
            .finish()
    }
}

/// RFC 8628 device authorization response, plus the token endpoint to poll.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: i64,
    pub interval: i64,
    pub token_endpoint: String,
}

impl std::fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceCode")
            .field("device_code", &crate::redact::MASK)
            .field("user_code", &crate::redact::MASK)
            .field("verification_uri", &crate::redact::url(&self.verification_uri))
            .field("verification_uri_complete", &crate::redact::MASK)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .field("token_endpoint", &crate::redact::url(&self.token_endpoint))
            .finish()
    }
}

/// Go `TokenData`. `expire` is RFC 3339 UTC, empty when the server sent no lifetime.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TokenData {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub expire: String,
    pub email: String,
    pub subject: String,
}

impl std::fmt::Debug for TokenData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenData")
            .field("access_token", &crate::redact::MASK)
            .field("refresh_token", &crate::redact::MASK)
            .field("id_token", &crate::redact::MASK)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("expire", &self.expire)
            .field("email", &self.email)
            .field("subject", &self.subject)
            .finish()
    }
}

/// `parseJWTIdentity`: email and subject claims from an ID token, unverified.
pub fn parse_jwt_identity(token: &str) -> (String, String) {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    // base64.URLEncoding: padded, discarded bits may be non-zero, CR and LF are skipped.
    const GO_URL_ENCODING: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
    );
    let mut parts = token.split('.');
    let (Some(_), Some(payload)) = (parts.next(), parts.next()) else {
        return Default::default();
    };
    let padded = format!("{payload}{}", "=".repeat((4 - payload.len() % 4) % 4));
    let padded: String = padded.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    let Ok(raw) = GO_URL_ENCODING.decode(padded) else {
        return Default::default();
    };
    let Some(Ok(claims)) = GoValue::parse_f64(&raw).map(GoValue::into_object) else {
        return Default::default();
    };
    let claim = |k: &str| match claims.get(k) {
        Some(GoValue::String(s)) => s.trim().to_owned(),
        _ => String::new(),
    };
    (claim("email"), claim("sub"))
}

/// `time.Duration(seconds) * time.Second` in nanoseconds, wrapping like Go's int64.
fn go_seconds(seconds: i64) -> i64 {
    seconds.wrapping_mul(1_000_000_000)
}

/// `buildTokenData`. Identity comes from the untrimmed ID token, as in Go.
fn token_data(decoded: &Decoded, now: DateTime<Utc>) -> TokenData {
    let (email, subject) = parse_jwt_identity(&decoded.s("id_token"));
    let expires_in = decoded.i("expires_in");
    let expire = (expires_in > 0).then(|| {
        let at = now
            .checked_add_signed(chrono::Duration::nanoseconds(go_seconds(expires_in)))
            .unwrap_or(now);
        rfc3339_utc(at)
    });
    TokenData {
        access_token: decoded.s("access_token").trim().to_owned(),
        refresh_token: decoded.s("refresh_token").trim().to_owned(),
        id_token: decoded.s("id_token").trim().to_owned(),
        token_type: decoded.s("token_type").trim().to_owned(),
        expires_in,
        expire: expire.unwrap_or_default(),
        email,
        subject,
    }
}

/// The poll interval Go starts with (`PollForToken`).
fn initial_interval(device_interval: i64, min_poll: Option<Duration>) -> Duration {
    let min = min_poll.unwrap_or(DEFAULT_POLL_INTERVAL);
    let interval = go_seconds(device_interval);
    if (min_poll.is_some() && device_interval <= 0) || interval < min.as_nanos() as i64 {
        min
    } else {
        Duration::from_nanos(interval as u64)
    }
}

/// When polling stops, in nanoseconds after the first poll: 30 minutes, or the device
/// code lifetime when that is earlier (Go's wrapped duration can lie in the past).
fn poll_deadline(expires_in: i64) -> i64 {
    let max = MAX_POLL_DURATION.as_nanos() as i64;
    if expires_in > 0 {
        go_seconds(expires_in).min(max)
    } else {
        max
    }
}

/// One xAI OAuth client.
#[derive(Clone)]
pub struct XaiAuth {
    client: wreq::Client,
    discovery_url: String,
    min_poll_interval: Option<Duration>,
    /// Test seam: requests to `https://auth.x.ai` go to this origin instead, after
    /// validation (the Go goldens use the same rewrite in their transport).
    issuer_origin: Option<String>,
}

impl XaiAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self {
            client,
            discovery_url: DISCOVERY_URL.into(),
            min_poll_interval: None,
            issuer_origin: None,
        }
    }

    pub fn with_issuer_origin(mut self, origin: &str) -> Self {
        self.issuer_origin = Some(origin.into());
        self
    }

    /// Where a request for `url` goes. Fails closed when the HTTP client would contact a
    /// different host than Go's `net/url` reads from the same string.
    // ponytail: the request target is the WHATWG form of the URL, so dot segments and
    // backslashes in an accepted path are normalized where Go sends them as given.
    fn target(&self, url: &str) -> Result<String, ()> {
        if !crate::xai_url::same_authority(url) {
            return Err(());
        }
        Ok(match (&self.issuer_origin, url.strip_prefix(ISSUER)) {
            (Some(origin), Some(rest)) => format!("{origin}{rest}"),
            _ => url.to_owned(),
        })
    }

    /// Go's `minPollInterval` test knob.
    pub fn with_min_poll_interval(mut self, interval: Duration) -> Self {
        self.min_poll_interval = Some(interval);
        self
    }

    /// `http.Client.Do` of a form POST: status and the whole body.
    async fn post_form(&self, url: &str, body: String) -> Result<(u16, Bytes), ()> {
        let mut headers = GoHeaders::new();
        headers.set("User-Agent", "Go-http-client/1.1");
        headers.set("Content-Type", "application/x-www-form-urlencoded");
        headers.set("Accept", "application/json");
        let upstream = crate::proxy::send(&self.client, &self.target(url)?, headers, body, Some(HTTP_TIMEOUT))
            .await
            .map_err(|_| ())?;
        let status = upstream.status;
        let body = crate::proxy::read_all(upstream.body, crate::proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|_| ())?;
        Ok((status, body))
    }

    /// `http.Client.Do` of the discovery GET, following redirects as Go does.
    async fn get(&self, url: &str) -> Result<(u16, Bytes), ()> {
        let mut headers = GoHeaders::new();
        headers.set("User-Agent", "Go-http-client/1.1");
        headers.set("Accept", "application/json");
        let upstream = crate::proxy::request(
            &self.client,
            wreq::Method::GET,
            &self.target(url)?,
            headers,
            None,
            Some(HTTP_TIMEOUT),
        )
        .await
        .map_err(|_| ())?;
        let status = upstream.status;
        let body = crate::proxy::read_all(upstream.body, crate::proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|_| ())?;
        Ok((status, body))
    }

    /// `Discover`.
    pub async fn discover(&self) -> Result<Discovery, ExecError> {
        let fail = |m: String| auth_error(502, m);
        let (status, body) = self
            .get(&self.discovery_url)
            .await
            .map_err(|_| fail("xai discovery: request failed".into()))?;
        if status != 200 {
            return Err(fail(format!(
                "xai discovery failed with status {status}: {}",
                String::from_utf8_lossy(&body).trim()
            )));
        }
        let wire = go_unmarshal(
            &body,
            &[
                ("device_authorization_endpoint", Field::Str),
                ("token_endpoint", Field::Str),
            ],
            DISCOVERY_TYPE,
            "",
        )
        .map_err(|e| fail(format!("xai discovery: parse response: {e}")))?;
        let device = validate_endpoint(
            &wire.s("device_authorization_endpoint"),
            "device_authorization_endpoint",
        )
        .map_err(fail)?;
        let token = validate_endpoint(&wire.s("token_endpoint"), "token_endpoint").map_err(fail)?;
        Ok(Discovery {
            device_authorization_endpoint: device,
            token_endpoint: token,
        })
    }

    /// `StartDeviceFlow`.
    pub async fn start_device_flow(&self) -> Result<DeviceCode, ExecError> {
        let discovery = self.discover().await?;
        self.request_device_code(&discovery.device_authorization_endpoint, &discovery.token_endpoint)
            .await
    }

    /// `RequestDeviceCode`.
    pub async fn request_device_code(
        &self,
        device_endpoint: &str,
        token_endpoint: &str,
    ) -> Result<DeviceCode, ExecError> {
        let fail = |m: String| auth_error(502, m);
        let device_endpoint = device_endpoint.trim();
        if device_endpoint.is_empty() {
            return Err(fail(
                "xai device code: device authorization endpoint is required".into(),
            ));
        }
        let (status, body) = self
            .post_form(device_endpoint, form(&[("client_id", CLIENT_ID), ("scope", SCOPE)]))
            .await
            .map_err(|_| fail("xai device code request failed".into()))?;
        if status != 200 {
            return Err(fail(format!(
                "xai device code request failed with status {status}: {}",
                String::from_utf8_lossy(&body).trim()
            )));
        }
        let wire = go_unmarshal(
            &body,
            &[
                ("device_code", Field::Str),
                ("user_code", Field::Str),
                ("verification_uri", Field::Str),
                ("verification_uri_complete", Field::Str),
                ("expires_in", Field::Int),
                ("interval", Field::Int),
            ],
            "xai.DeviceCodeResponse",
            "DeviceCodeResponse",
        )
        .map_err(|e| fail(format!("xai device code: parse response: {e}")))?;
        let code = DeviceCode {
            device_code: wire.s("device_code"),
            user_code: wire.s("user_code"),
            verification_uri: wire.s("verification_uri"),
            verification_uri_complete: wire.s("verification_uri_complete"),
            expires_in: wire.i("expires_in"),
            interval: wire.i("interval"),
            token_endpoint: token_endpoint.trim().to_owned(),
        };
        if code.device_code.trim().is_empty() {
            return Err(fail("xai device code: response missing device_code".into()));
        }
        if code.user_code.trim().is_empty() {
            return Err(fail("xai device code: response missing user_code".into()));
        }
        if code.verification_uri.trim().is_empty() && code.verification_uri_complete.trim().is_empty() {
            return Err(fail("xai device code: response missing verification URI".into()));
        }
        if !crate::sign_in::safe_to_show(
            [&code.verification_uri, &code.verification_uri_complete],
            &code.user_code,
        ) {
            return Err(fail(format!("xai device code: {}", crate::sign_in::UNSAFE_ANSWER)));
        }
        Ok(code)
    }

    /// One `exchangeDeviceCode`: `Ok(Some)` tokens, `Ok(None)` keep polling after
    /// `interval`, `Err` stop.
    async fn exchange(
        &self,
        token_endpoint: &str,
        device_code: &str,
        interval: &mut Duration,
    ) -> Result<Option<TokenData>, ExecError> {
        let fail = |m: String| auth_error(400, m);
        let body = form(&[
            ("client_id", CLIENT_ID),
            ("device_code", device_code.trim()),
            ("grant_type", DEVICE_GRANT),
        ]);
        let (status, body) = self
            .post_form(token_endpoint.trim(), body)
            .await
            .map_err(|_| auth_error(502, "xai device token request failed"))?;
        let wire = go_unmarshal(&body, &TOKEN_FIELDS, TOKEN_TYPE, "")
            .map_err(|e| auth_error(502, format!("xai device token: parse response: {e}")))?;
        match wire.s("error").as_str() {
            "" => {}
            "authorization_pending" => return Ok(None),
            "slow_down" => {
                *interval = interval.saturating_add(self.min_poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL));
                return Ok(None);
            }
            "expired_token" => return Err(fail("xai device code expired".into())),
            "access_denied" => return Err(auth_error(403, "xai device authorization denied")),
            other => {
                let description = wire.s("error_description");
                let description = description.trim();
                return Err(fail(if description.is_empty() {
                    format!("xai device token error: {other}")
                } else {
                    format!("xai device token error: {other}: {description}")
                }));
            }
        }
        if status != 200 {
            return Err(auth_error(
                502,
                format!(
                    "xai device token request failed with status {status}: {}",
                    String::from_utf8_lossy(&body).trim()
                ),
            ));
        }
        if wire.s("access_token").trim().is_empty() {
            return Err(auth_error(502, "xai device token response missing access_token"));
        }
        Ok(Some(token_data(&wire, Utc::now())))
    }

    /// `PollForToken`: the first poll is immediate, then at the device interval (at least
    /// 5s), slower on `slow_down`, until the code or 30 minutes expire.
    pub async fn poll(&self, code: &DeviceCode) -> Result<TokenData, ExecError> {
        let mut token_endpoint = code.token_endpoint.trim().to_owned();
        if token_endpoint.is_empty() {
            token_endpoint = self.discover().await?.token_endpoint;
        }
        let mut interval = initial_interval(code.interval, self.min_poll_interval);
        let start = tokio::time::Instant::now();
        let deadline = poll_deadline(code.expires_in);
        let mut first = true;
        loop {
            if !first {
                tokio::time::sleep(interval).await;
                if start.elapsed().as_nanos() as i64 > deadline {
                    return Err(auth_error(400, "xai device code expired"));
                }
            }
            first = false;
            if let Some(tokens) = self.exchange(&token_endpoint, &code.device_code, &mut interval).await? {
                return Ok(tokens);
            }
        }
    }

    /// `RefreshTokens`, single-flighted per refresh token across the process
    /// (xaiRefreshGroup). Callers that go away do not cancel it.
    pub async fn refresh(&self, refresh_token: &str, token_endpoint: &str) -> Result<TokenData, ExecError> {
        if refresh_token.trim().is_empty() {
            return Err(auth_error(400, "xai token refresh: refresh token is required"));
        }
        let refresh_token = refresh_token.trim().to_owned();
        let mut token_endpoint = token_endpoint.trim().to_owned();
        if token_endpoint.is_empty() {
            token_endpoint = self.discover().await?.token_endpoint;
        }
        type Flight = Shared<BoxFuture<'static, Result<TokenData, ExecError>>>;
        static FLIGHTS: LazyLock<Mutex<HashMap<String, Flight>>> = LazyLock::new(Mutex::default);
        let flight = {
            let mut flights = FLIGHTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match flights.get(&refresh_token) {
                Some(flight) => flight.clone(),
                None => {
                    let auth = self.clone();
                    let key = refresh_token.clone();
                    let task = tokio::spawn(async move {
                        let result = auth.refresh_once(&key, &token_endpoint).await;
                        FLIGHTS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&key);
                        result
                    });
                    let flight = async move {
                        task.await
                            .map_err(|_| auth_error(502, "xai token refresh task failed"))?
                    }
                    .boxed()
                    .shared();
                    flights.insert(refresh_token, flight.clone());
                    flight
                }
            }
        };
        flight.await
    }

    /// `refreshTokensSingleFlight` + `postTokenForm`.
    async fn refresh_once(&self, refresh_token: &str, token_endpoint: &str) -> Result<TokenData, ExecError> {
        let body = form(&[
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ]);
        let (status, body) = self
            .post_form(token_endpoint, body)
            .await
            .map_err(|_| auth_error(502, "xai token request failed"))?;
        if status != 200 {
            // ponytail: Go appends the response body; it is withheld because token
            // endpoints may echo credentials and the message reaches management clients
            // (same choice as the Kimi refresh).
            return Err(auth_error(
                status,
                format!("xai token request failed with status {status}"),
            ));
        }
        let wire = go_unmarshal(&body, &TOKEN_FIELDS[2..], REFRESH_TYPE, "")
            .map_err(|e| auth_error(502, format!("xai token response: parse body: {e}")))?;
        if wire.s("access_token").trim().is_empty() {
            return Err(auth_error(502, "xai token response missing access_token"));
        }
        Ok(token_data(&wire, Utc::now()))
    }
}

#[cfg(test)]
#[path = "xai_auth_tests.rs"]
mod tests;
