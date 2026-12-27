//! Antigravity OAuth (internal/auth/antigravity, sdk/auth/antigravity.go) and the
//! executor's credential preparation (antigravity_executor_auth.go).
//!
//! An Antigravity credential is a Google OAuth token plus the Cloud Code project it
//! works in. Requests wait for the project ID (Go's `RequestAuthPreparer`): it comes from
//! `loadCodeAssist`, else from onboarding the user to the default tier. Tokens refresh in
//! the background 30 minutes before they expire, and before a project lookup when less
//! than five minutes remain.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use crate::gostr::{GoStr, values_encode};
use crate::json::{self as gj, GoValue};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ck_config::Config;
use serde_json::{Map, Value};

use crate::antigravity_version as version;
use crate::meta_wire::{self, Slot};
use crate::proxy::{self, GoClients, GoHeaders, Proxy, Upstream};

mod prepare;
use prepare::*;
pub(crate) use prepare::{must_prepare, needs_prepare, parse_retry_delay, prepare, project_id};
mod login;
#[cfg(test)]
pub(crate) use login::Callback as LoginCallback;
pub use login::{LoginOptions, build_auth, complete, login, required_project, write_login};

pub const PROVIDER: &str = "antigravity";
/// The Antigravity desktop app's OAuth client (internal/auth/antigravity/constants.go).
pub const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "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";
pub const DEFAULT_CALLBACK_PORT: u16 = 51121;
pub const SCOPES: [&str; 5] = [
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];
pub const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const USERINFO_ENDPOINT: &str = "https://www.googleapis.com/oauth2/v2/userinfo?alt=json";
pub const API_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
pub const DAILY_API_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const API_VERSION: &str = "v1internal";
/// `AntigravityAuthenticator.RefreshLead`.
pub const REFRESH_LEAD: chrono::TimeDelta = chrono::TimeDelta::minutes(30);
/// `antigravityRequestTokenSafetyWindow`.
const TOKEN_SAFETY_WINDOW: chrono::TimeDelta = chrono::TimeDelta::minutes(5);
/// `antigravityCredentialAcquisitionTimeout`.
pub(crate) const ACQUISITION_TIMEOUT: Duration = Duration::from_secs(30);
const ONBOARD_ATTEMPTS: u32 = 5;
const ONBOARD_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

/// A failed auth step: Go's error text, and the status of an `HTTPStatusError` (or a
/// `statusErr`), with its retry hint.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthError {
    pub status: Option<u16>,
    pub message: String,
    pub retry_after: Option<Duration>,
    transport: bool,
}

impl AuthError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            status: None,
            message: message.into(),
            retry_after: None,
            transport: false,
        }
    }

    fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            ..Self::plain(message)
        }
    }

    fn load_code_assist_io(step: &str, error: &ExecError) -> Self {
        Self {
            transport: error.scope == FailureScope::Transport,
            ..Self::plain(format!("{step}: {}", transport_text(error)))
        }
    }

    /// Go's `fmt.Errorf("%s: %w", prefix, err)`: the status survives wrapping.
    fn wrap(self, prefix: &str) -> Self {
        Self {
            message: format!("{prefix}: {}", self.message),
            ..self
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn transport_text(error: &ExecError) -> String {
    String::from_utf8_lossy(&error.body).into_owned()
}

/// `CredentialFileName`.
pub fn credential_file_name(email: &str) -> String {
    // No path separator: the name stays inside the credential directory.
    match crate::vertex_auth::file_part(email).as_str() {
        "" => "antigravity.json".into(),
        email => format!("antigravity-{email}.json"),
    }
}

/// `AntigravityDefaultCallbackURI` for a callback port.
pub fn redirect_uri(port: u16) -> String {
    format!("http://localhost:{port}/oauth-callback")
}

/// `BuildAuthURL`.
pub fn auth_url(state: &str, redirect_uri: &str) -> String {
    let redirect = if redirect_uri.trim().is_empty() {
        self::redirect_uri(DEFAULT_CALLBACK_PORT)
    } else {
        redirect_uri.to_owned()
    };
    let scope = SCOPES.join(" ");
    let query = values_encode(&[
        ("access_type", "offline"),
        ("client_id", CLIENT_ID),
        ("prompt", "consent"),
        ("redirect_uri", &redirect),
        ("response_type", "code"),
        ("scope", &scope),
        ("state", state),
    ]);
    format!("{AUTH_ENDPOINT}?{query}")
}

/// A token endpoint answer (`TokenResponse`, `antigravityTokenRefreshData`).
#[derive(Clone, Default, PartialEq)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
    pub token_type: String,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("access_token", &crate::redact::MASK)
            .field("refresh_token", &crate::redact::MASK)
            .field("expires_in", &self.expires_in)
            .field("token_type", &self.token_type)
            .finish()
    }
}

impl Tokens {
    /// `json.Unmarshal` (`first_value`: `json.NewDecoder(...).Decode`, which reads only
    /// the first JSON value) into the token struct.
    fn decode(data: &[u8], first_value: bool, name: &str) -> Result<Self, String> {
        let mut tokens = Self::default();
        let mut fields = [
            ("access_token", Slot::Str(&mut tokens.access_token)),
            ("refresh_token", Slot::Str(&mut tokens.refresh_token)),
            ("expires_in", Slot::Int(&mut tokens.expires_in, "int64")),
            ("token_type", Slot::Str(&mut tokens.token_type)),
        ];
        let data = if first_value { first_json_value(data)? } else { data };
        meta_wire::unmarshal(data, "antigravity", name, &mut fields)?;
        Ok(tokens)
    }
}

/// What `json.Decoder.Decode` reads: the object at the start of `data` (after white
/// space), or the whole input for anything else, whose decoding fails either way.
fn first_json_value(data: &[u8]) -> Result<&[u8], String> {
    let start = data
        .iter()
        .position(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
        .ok_or("EOF")?;
    let value = &data[start..];
    if value.starts_with(b"{") {
        return meta_wire::object_end(value)
            .map(|end| &value[..end])
            .ok_or_else(|| "unexpected EOF".to_owned());
    }
    Ok(value)
}

/// `json.Unmarshal(body, &map[string]any)`: `None` for `null`.
fn decode_map(data: &[u8]) -> Result<Option<std::collections::BTreeMap<String, GoValue>>, String> {
    meta_wire::check_valid(data)?;
    let value = GoValue::parse_f64(data).map(GoValue::into_object);
    match value {
        Some(Ok(map)) => Ok(Some(map)),
        Some(Err(GoValue::Null)) => Ok(None),
        Some(Err(GoValue::Array(_))) => {
            Err("json: cannot unmarshal array into Go value of type map[string]interface {}".into())
        }
        Some(Err(GoValue::String(_))) => {
            Err("json: cannot unmarshal string into Go value of type map[string]interface {}".into())
        }
        Some(Err(GoValue::Bool(_))) => {
            Err("json: cannot unmarshal bool into Go value of type map[string]interface {}".into())
        }
        Some(Err(_)) => Err("json: cannot unmarshal number into Go value of type map[string]interface {}".into()),
        None => Err("json: cannot unmarshal number into Go value of type float64".into()),
    }
}

type GoMap = std::collections::BTreeMap<String, GoValue>;

fn go_str<'a>(map: &'a GoMap, key: &str) -> Option<&'a str> {
    match map.get(key) {
        Some(GoValue::String(s)) => Some(s),
        _ => None,
    }
}

/// `extractCloudaicompanionProject`.
fn extract_project(data: Option<&GoMap>) -> String {
    let Some(data) = data else {
        return String::new();
    };
    for key in ["cloudaicompanionProject", "projectId", "project"] {
        let found = match data.get(key) {
            Some(GoValue::String(s)) => s.trim(),
            Some(GoValue::Object(inner)) => go_str(inner, "id").map(str::trim).unwrap_or_default(),
            _ => "",
        };
        if !found.is_empty() {
            return found.to_owned();
        }
    }
    String::new()
}

/// `defaultAntigravityTierID`: the default allowed tier, else the current tier, else
/// `free-tier`.
fn default_tier(load: Option<&GoMap>) -> String {
    let Some(load) = load else {
        return "free-tier".into();
    };
    if let Some(GoValue::Array(tiers)) = load.get("allowedTiers") {
        for tier in tiers {
            let GoValue::Object(tier) = tier else { continue };
            if !matches!(tier.get("isDefault"), Some(GoValue::Bool(true))) {
                continue;
            }
            if let Some(id) = go_str(tier, "id").map(str::trim).filter(|id| !id.is_empty()) {
                return id.to_owned();
            }
        }
    }
    if let Some(GoValue::Object(current)) = load.get("currentTier")
        && let Some(id) = go_str(current, "id").map(str::trim).filter(|id| !id.is_empty())
    {
        return id.to_owned();
    }
    "free-tier".into()
}

/// The OAuth and Cloud Code calls of `AntigravityAuth`, over one client.
pub struct OAuth {
    client: wreq::Client,
    token_endpoint: String,
    userinfo_endpoint: String,
    api_endpoint: String,
    daily_api_endpoint: String,
    /// Pause between onboarding polls (two seconds; tests shorten it).
    poll_delay: Duration,
}

impl OAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self::with_endpoints(
            client,
            TOKEN_ENDPOINT,
            USERINFO_ENDPOINT,
            API_ENDPOINT,
            DAILY_API_ENDPOINT,
        )
    }

    /// Redirects OAuth traffic to local mocks without changing the login flow.
    pub fn with_endpoints(client: wreq::Client, token: &str, userinfo: &str, api: &str, daily_api: &str) -> Self {
        Self {
            client,
            token_endpoint: token.into(),
            userinfo_endpoint: userinfo.into(),
            api_endpoint: api.into(),
            daily_api_endpoint: daily_api.into(),
            poll_delay: Duration::from_secs(2),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_poll_delay(mut self, delay: Duration) -> Self {
        self.poll_delay = delay;
        self
    }

    async fn post(
        &self,
        url: &str,
        headers: GoHeaders,
        body: Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<Upstream, ExecError> {
        proxy::request(
            &self.client,
            wreq::Method::POST,
            url,
            headers,
            Some(Bytes::from(body)),
            timeout,
        )
        .await
    }

    /// `ExchangeCodeForTokens`.
    pub async fn exchange_code(&self, code: &str, redirect_uri: &str) -> Result<Tokens, AuthError> {
        const STEP: &str = "antigravity token exchange";
        let form = values_encode(&[
            ("code", code),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ]);
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/x-www-form-urlencoded");
        let upstream = self
            .post(
                &self.token_endpoint,
                headers,
                form.into_bytes(),
                Some(ACQUISITION_TIMEOUT),
            )
            .await
            .map_err(|e| AuthError::plain(format!("{STEP}: execute request: {}", transport_text(&e))))?;
        let status = upstream.status;
        if !(200..300).contains(&status) {
            let body = proxy::read_all(upstream.body, 8 << 10, false)
                .await
                .map_err(|e| AuthError::plain(format!("{STEP}: read response: {}", transport_text(&e))))?;
            return Err(AuthError::http(
                status,
                status_message(STEP, status, &token_error_code(&body)),
            ));
        }
        let body = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|e| AuthError::plain(format!("{STEP}: decode response: {}", transport_text(&e))))?;
        Tokens::decode(&body, true, "TokenResponse")
            .map_err(|e| AuthError::plain(format!("{STEP}: decode response: {e}")))
    }

    /// `FetchUserInfo`: the account email.
    pub async fn user_info(&self, access_token: &str) -> Result<String, AuthError> {
        const STEP: &str = "antigravity userinfo";
        let access_token = access_token.trim();
        if access_token.is_empty() {
            return Err(AuthError::plain(format!("{STEP}: missing access token")));
        }
        let mut headers = GoHeaders::new();
        headers.set("Authorization", format!("Bearer {access_token}"));
        headers.set("User-Agent", version::request_user_agent(""));
        let upstream = proxy::request(
            &self.client,
            wreq::Method::GET,
            &self.userinfo_endpoint,
            headers,
            None,
            Some(ACQUISITION_TIMEOUT),
        )
        .await
        .map_err(|e| AuthError::plain(format!("{STEP}: execute request: {}", transport_text(&e))))?;
        let status = upstream.status;
        if !(200..300).contains(&status) {
            let body = proxy::read_all(upstream.body, 8 << 10, false)
                .await
                .map_err(|e| AuthError::plain(format!("{STEP}: read response: {}", transport_text(&e))))?;
            return Err(AuthError::http(status, status_message(STEP, status, &body)));
        }
        let body = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|e| AuthError::plain(format!("{STEP}: decode response: {}", transport_text(&e))))?;
        let mut email = String::new();
        let mut fields = [("email", Slot::Str(&mut email))];
        first_json_value(&body)
            .and_then(|value| meta_wire::unmarshal(value, "antigravity", "userInfo", &mut fields))
            .map_err(|e| AuthError::plain(format!("{STEP}: decode response: {e}")))?;
        let email = email.trim();
        if email.is_empty() {
            return Err(AuthError::plain(format!("{STEP}: response missing email")));
        }
        Ok(email.to_owned())
    }

    /// `FetchProjectID`: `loadCodeAssist`'s project, else onboarding to its default tier.
    pub async fn project_id(&self, access_token: &str) -> Result<String, AuthError> {
        let body = br#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#.to_vec();
        let mut headers = GoHeaders::new();
        headers.set("Authorization", format!("Bearer {access_token}"));
        headers.set("Accept", "*/*");
        headers.set("Content-Type", "application/json");
        headers.set("User-Agent", version::request_user_agent(""));
        let url = format!("{}/{API_VERSION}:loadCodeAssist", self.api_endpoint);
        let upstream = self
            .post(&url, headers, body, None)
            .await
            .map_err(|e| AuthError::load_code_assist_io("execute request", &e))?;
        let status = upstream.status;
        let data = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|e| AuthError::load_code_assist_io("read response", &e))?;
        if !(200..300).contains(&status) {
            return Err(AuthError::http(
                status,
                format!(
                    "request failed with status {status}: {}",
                    String::from_utf8_lossy(crate::gostr::trim_space(&data))
                ),
            ));
        }
        let load = decode_map(&data).map_err(|e| AuthError::plain(format!("decode response: {e}")))?;
        let project = extract_project(load.as_ref());
        if !project.is_empty() {
            return Ok(project);
        }
        let project = self.onboard(access_token, &default_tier(load.as_ref())).await?;
        if project.is_empty() {
            return Err(AuthError::plain(
                "project id not found in loadCodeAssist or onboardUser response",
            ));
        }
        Ok(project)
    }

    /// `OnboardUser`: polls `onboardUser` until the operation is done, five times at most.
    pub async fn onboard(&self, access_token: &str, tier: &str) -> Result<String, AuthError> {
        tracing::info!("Antigravity: onboarding user with tier: {tier}");
        let user_agent = version::onboard_user_user_agent("");
        let s = |v: &str| GoValue::String(v.to_owned());
        let metadata = GoMap::from([
            ("ide_type".to_owned(), s("ANTIGRAVITY")),
            (
                "ide_version".to_owned(),
                s(&version::version_from_user_agent(&user_agent)),
            ),
            ("ide_name".to_owned(), s("antigravity")),
        ]);
        let body = GoValue::Object(GoMap::from([
            ("tier_id".to_owned(), s(tier)),
            ("metadata".to_owned(), GoValue::Object(metadata)),
        ]))
        .marshal();
        let url = format!("{}/{API_VERSION}:onboardUser", self.daily_api_endpoint);
        for attempt in 1..=ONBOARD_ATTEMPTS {
            tracing::debug!("Polling attempt {attempt}/{ONBOARD_ATTEMPTS}");
            let mut headers = GoHeaders::new();
            headers.set("Authorization", format!("Bearer {access_token}"));
            headers.set("Accept", "*/*");
            headers.set("Content-Type", "application/json");
            headers.set("User-Agent", user_agent.clone());
            headers.set("X-Goog-Api-Client", version::GOOG_API_CLIENT_UA);
            let read = async {
                let upstream = self
                    .post(&url, headers, body.clone(), None)
                    .await
                    .map_err(|e| AuthError::plain(format!("execute request: {}", transport_text(&e))))?;
                let status = upstream.status;
                let data = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, false)
                    .await
                    .map_err(|e| AuthError::plain(format!("read response: {}", transport_text(&e))))?;
                Ok::<_, AuthError>((status, data))
            };
            let (status, data) = tokio::time::timeout(ONBOARD_ATTEMPT_TIMEOUT, read)
                .await
                .map_err(|_| AuthError::plain("execute request: context deadline exceeded"))??;
            if status == 200 {
                let response = decode_map(&data).map_err(|e| AuthError::plain(format!("decode response: {e}")))?;
                let response = response.unwrap_or_default();
                if matches!(response.get("done"), Some(GoValue::Bool(true))) {
                    let project = match response.get("response") {
                        Some(GoValue::Object(inner)) => extract_project(Some(inner)),
                        _ => String::new(),
                    };
                    if project.is_empty() {
                        return Err(AuthError::plain("no project_id in response"));
                    }
                    tracing::info!("Successfully fetched project_id: {}", hide(&project));
                    return Ok(project);
                }
                tokio::time::sleep(self.poll_delay).await;
                continue;
            }
            // Go cuts the body to 500 bytes for its preview, then to 200 for the error.
            let preview = crate::gostr::trim_space(&data);
            let preview = &preview[..preview.len().min(500)];
            let preview = &preview[..preview.len().min(200)];
            return Err(AuthError::http(
                status,
                format!("http {status}: {}", String::from_utf8_lossy(preview)),
            ));
        }
        Err(AuthError::plain(format!(
            "onboard user did not complete after {ONBOARD_ATTEMPTS} attempts"
        )))
    }

    /// The executor's `refreshTokenSingleFlight`: a refresh grant with Go's fixed Host
    /// and user agent. A 429 carries Google's retry hint.
    pub async fn refresh(&self, refresh_token: &str) -> Result<Tokens, ExecError> {
        let form = values_encode(&[
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ]);
        let mut headers = GoHeaders::new();
        headers.set("Host", "oauth2.googleapis.com");
        headers.set("Content-Type", "application/x-www-form-urlencoded");
        headers.set("User-Agent", "Go-http-client/2.0");
        let upstream = self
            .post(&self.token_endpoint, headers, form.into_bytes(), None)
            .await?;
        let status = upstream.status;
        let data = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, false).await?;
        if !(200..300).contains(&status) {
            let code = token_error_code(&data);
            let message = if code.is_empty() {
                format!("token refresh failed with status {status}")
            } else {
                format!(
                    "token refresh failed with status {status}: {}",
                    String::from_utf8_lossy(&code)
                )
            };
            let mut error = crate::gemini::status_err(status, message);
            // A refused refresh leaves the credential unusable whatever the status: it
            // fails over, and routes that hide local detail hide this text.
            error.scope = FailureScope::Credential;
            if status == 429 {
                error.retry_after = parse_retry_delay(&upstream.headers, &data, crate::quota::MAX_WINDOW);
            }
            return Err(error);
        }
        Tokens::decode(&data, false, "antigravityTokenRefreshData")
            .map_err(|e| ExecError::local(500, FailureScope::Credential, e))
    }
}

#[cfg(test)]
#[path = "antigravity_auth_tests.rs"]
mod tests;
