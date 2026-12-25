//! Codex (ChatGPT) OAuth: browser PKCE and device login, token refresh, and the auth
//! file Go writes (internal/auth/codex, sdk/auth/codex.go, sdk/auth/codex_device.go,
//! internal/runtime/executor/codex_executor_auth.go).
//!
//! Executors never persist: refresh returns a [`MetadataPatch`] that the runtime commits.
//! Only the explicit login commands write a credential file.

use ck_config::gostr::GoStr;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use futures_util::future::{BoxFuture, Shared};
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

mod claims;
pub(crate) use claims::jwt_exp;
use claims::rfc3339;
pub use claims::{Claims, parse_jwt};
mod device;
pub use device::DeviceCode;
mod record;
pub(crate) use record::publish;
pub use record::{credential_file_name, encode_go_json, login_record, write_login};
mod login;
pub(crate) use login::{Callback, callback};
pub use login::{LoginOptions, authorize_url, device_login, device_login_with, login};
#[cfg(test)]
use login::{parse_manual_callback, prompt_line, random_state, route_callback};

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const DEFAULT_CALLBACK_PORT: u16 = 1455;
pub const DEVICE_USERCODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
pub const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
pub const DEVICE_VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const DEFAULT_PLAN: &str = "free";
/// Go `CodexOuterRefreshLead` (`CodexAuthenticator.RefreshLead`): well ahead of the
/// nominal 10-day token expiry, since upstream can invalidate tokens early.
pub const REFRESH_LEAD: chrono::TimeDelta = chrono::TimeDelta::hours(96);

pub fn redirect_uri(port: u16) -> String {
    format!("http://localhost:{port}/auth/callback")
}

/// Token fields from one successful exchange or refresh (`CodexTokenData`).
#[derive(Clone, PartialEq, Eq)]
pub struct Tokens {
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    pub account_id: String,
    pub email: String,
    pub plan_type: String,
    pub expired: String,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("id_token", &crate::redact::MASK)
            .field("access_token", &crate::redact::MASK)
            .field("refresh_token", &crate::redact::MASK)
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("plan_type", &self.plan_type)
            .field("expired", &self.expired)
            .finish()
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

type RefreshResult<T> = Shared<BoxFuture<'static, Result<T, ExecError>>>;
/// Completed refresh results kept for deduplication and failure backoff.
const MAX_RETAINED_REFRESHES: usize = 64;
type Table<T> = Arc<Mutex<HashMap<[u8; 32], (Instant, RefreshResult<T>)>>>;

/// The outer and Sign in with ChatGPT refresh tables, shared by clones.
#[derive(Clone, Default)]
struct Refreshes {
    outer: Table<Tokens>,
    siwc: Table<crate::codex_siwc::Tokens>,
    /// Keys of refresh tokens whose grant failed after it was sent ([`CodexOAuth::in_doubt`]).
    // ponytail: in memory and never pruned (32 bytes per failed token); a restart forgets
    // it, and the token is then sent once more.
    doubtful: Arc<Mutex<HashSet<[u8; 32]>>>,
}

/// The error text of a request that never reached its endpoint.
const NOT_SENT: &str = "codex oauth connection failed";

pub(crate) fn outer_key(refresh_token: &str) -> [u8; 32] {
    Sha256::digest(refresh_token.as_bytes()).into()
}

pub(crate) fn siwc_key(refresh_token: &str, client_id: &str) -> [u8; 32] {
    Sha256::digest(format!("{}:{}", client_id.trim(), refresh_token.trim()).as_bytes()).into()
}

/// Single-flights `run` per `key` on `table`, detached from the caller so a cancelled
/// request cannot strand a rotated token. A success is retained for 5 minutes, so a stale
/// snapshot cannot send the rotated refresh token again; a failure only when
/// `retain_failures` (the outer tokens' backoff).
fn single_flight<T: Clone + Send + Sync + 'static>(
    table: &Table<T>,
    key: [u8; 32],
    run: BoxFuture<'static, Result<T, ExecError>>,
    retain_failures: bool,
) -> RefreshResult<T> {
    let mut locked = table.lock().expect("refresh table");
    locked.retain(|_, (until, _)| *until > Instant::now());
    if let Some((_, result)) = locked.get(&key) {
        return result.clone();
    }
    // Retained results are a cache, not an admission limit: evict the oldest completed
    // ones. In-flight entries are bounded by the credential count.
    while locked.len() >= MAX_RETAINED_REFRESHES {
        let oldest = locked
            .iter()
            .filter(|(_, (_, result))| result.peek().is_some())
            .min_by_key(|(_, (until, _))| *until)
            .map(|(k, _)| *k);
        match oldest {
            Some(k) => locked.remove(&k),
            None => break,
        };
    }
    let retained = table.clone();
    let task = tokio::spawn(async move {
        let result = run.await;
        let mut table = retained.lock().expect("refresh table");
        if result.is_err() && !retain_failures {
            table.remove(&key);
        } else if let Some((until, _)) = table.get_mut(&key) {
            *until = Instant::now() + Duration::from_secs(300);
        }
        drop(table);
        result
    });
    let shared = async move { task.await.map_err(|_| oauth_error(500, "codex refresh task failed"))? }
        .boxed()
        .shared();
    locked.insert(key, (Instant::now() + Duration::from_secs(300), shared.clone()));
    shared
}

/// Codex OAuth endpoints and refresh coordination. Clones share the singleflight table.
#[derive(Clone)]
pub struct CodexOAuth {
    client: wreq::Client,
    token_url: String,
    device_usercode_url: String,
    device_token_url: String,
    siwc_token_url: String,
    refreshes: Refreshes,
    retry_delay: Duration,
}

impl CodexOAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self::with_endpoints(client, TOKEN_URL, DEVICE_USERCODE_URL, DEVICE_TOKEN_URL)
    }

    /// Explicit endpoints for local mocks. Never derived from credential metadata.
    pub fn with_endpoints(client: wreq::Client, token: &str, usercode: &str, device_token: &str) -> Self {
        Self {
            client,
            token_url: token.into(),
            device_usercode_url: usercode.into(),
            device_token_url: device_token.into(),
            siwc_token_url: crate::codex_siwc::TOKEN_URL.into(),
            refreshes: Refreshes::default(),
            retry_delay: Duration::from_secs(1),
        }
    }

    /// The Sign in with ChatGPT token endpoint, for local mocks.
    pub fn with_siwc_token_url(mut self, url: &str) -> Self {
        self.siwc_token_url = url.into();
        self
    }

    pub(crate) fn siwc_token_url(&self) -> &str {
        &self.siwc_token_url
    }

    /// Tests shorten Go's 1s-per-attempt pause between connection attempts.
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// The same endpoints and refresh table over another client: Go builds the refresh
    /// client per credential from its effective proxy (`NewCodexAuthWithProxyURL`).
    pub fn with_client(&self, client: wreq::Client) -> Self {
        Self { client, ..self.clone() }
    }

    /// Posts a form or JSON body as Go's `http.Client.Do` does (Go net/http headers,
    /// redirects followed, transparent gzip). Returns the status and a bounded body;
    /// transport faults never echo URLs or payloads.
    pub(crate) async fn post(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<(u16, bytes::Bytes), ExecError> {
        let failed = || ExecError::local(502, FailureScope::Transport, "codex oauth request failed");
        let mut headers = crate::proxy::GoHeaders::new();
        headers.set("Content-Type", content_type);
        headers.set("Accept", "application/json");
        let route = |_: &Url| {
            Ok(crate::proxy::Route {
                client: self.client.clone(),
                order: None,
            })
        };
        let upstream =
            crate::proxy::send_request_raw(&route, wreq::Method::POST, url, headers, Some(body.into()), None)
                .await
                .map_err(|e| match e {
                    // A later hop fails after the first one was sent.
                    crate::proxy::SendError::Transport { error, url: hop } if hop == url && error.is_connect() => {
                        ExecError::local(502, FailureScope::Transport, NOT_SENT)
                    }
                    _ => failed(),
                })?;
        let body = upstream.body.map_err(move |_| failed()).boxed();
        let body = crate::proxy::read_all(body, crate::proxy::MAX_ERROR_BODY, false)
            .await
            .map_err(|_| failed())?;
        Ok((upstream.status, body))
    }

    /// `exchange` keeps Go's `ExchangeCodeForTokens` error texts (status and body);
    /// refreshes keep the sanitized refresh error.
    async fn token_request(&self, form: &[(&str, &str)], exchange: bool) -> Result<Tokens, ExecError> {
        // url.Values.Encode sorts keys; callers pass them sorted.
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let (status, body) = self
            .post(&self.token_url, "application/x-www-form-urlencoded", body.into_bytes())
            .await?;
        if status != 200 && exchange {
            let message = format!(
                "token exchange failed with status {status}: {}",
                String::from_utf8_lossy(&body)
            );
            return Err(oauth_error(status, &message));
        }
        if status != 200 {
            return Err(token_error(status, &body));
        }
        // Go appends the decoder error (`failed to parse token response: %w`); serde's
        // diagnostics can quote response values such as tokens, so only the prefix is kept.
        let parsed: TokenResponse = serde_json::from_slice(&body).map_err(|_| {
            if exchange {
                oauth_error(502, "failed to parse token response")
            } else {
                oauth_error(502, "failed to parse codex token response")
            }
        })?;
        let id_token = parsed.id_token.unwrap_or_default();
        let claims = parse_jwt(&id_token).unwrap_or_default();
        let expires = chrono::TimeDelta::try_seconds(parsed.expires_in.unwrap_or(0)).unwrap_or_default();
        Ok(Tokens {
            plan_type: claims.plan_type(),
            account_id: claims.account_id,
            email: claims.email,
            id_token,
            access_token: parsed.access_token.unwrap_or_default(),
            refresh_token: parsed.refresh_token.unwrap_or_default(),
            expired: rfc3339(Local::now() + expires),
        })
    }

    /// `ExchangeCodeForTokensWithRedirect`.
    pub async fn exchange(&self, code: &str, redirect: &str, verifier: &str) -> Result<Tokens, ExecError> {
        if redirect.trim().is_empty() {
            return Err(oauth_error(400, "redirect URI is required for token exchange"));
        }
        self.token_request(
            &[
                ("client_id", CLIENT_ID),
                ("code", code),
                ("code_verifier", verifier),
                ("grant_type", "authorization_code"),
                ("redirect_uri", redirect.trim()),
            ],
            true,
        )
        .await
    }

    /// The outer refresh grant ([`Self::grant`]), single-flighted per refresh token and
    /// detached from the caller so a cancelled request cannot strand a rotated token.
    pub async fn refresh(&self, refresh_token: &str) -> Result<Tokens, ExecError> {
        if refresh_token.is_empty() {
            return Err(oauth_error(400, "refresh token is required"));
        }
        let key = outer_key(refresh_token);
        let oauth = self.clone();
        let token = refresh_token.to_owned();
        let run = async move {
            let once = || async {
                let form = [
                    ("client_id", CLIENT_ID),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &*token),
                    ("scope", "openid profile email"),
                ];
                oauth.token_request(&form, false).await
            };
            oauth
                .grant(key, "codex token refresh timed out", "token refresh failed", once)
                .await
        }
        .boxed();
        single_flight(&self.refreshes.outer, key, run, true).await
    }

    /// The `siwc` partition's refresh grant ([`Self::grant`]), single-flighted per client
    /// ID and refresh token.
    pub async fn refresh_siwc(
        &self,
        refresh_token: &str,
        client_id: &str,
        device_id: &str,
    ) -> Result<crate::codex_siwc::Tokens, ExecError> {
        let (refresh_token, client_id) = (refresh_token.trim(), client_id.trim());
        if refresh_token.is_empty() {
            return Err(oauth_error(400, "SIWC refresh token is required"));
        }
        if client_id.is_empty() {
            return Err(oauth_error(
                400,
                "Stored OpenAI OAuth credential does not contain an issued client ID; reconnect ChatGPT",
            ));
        }
        let key = siwc_key(refresh_token, client_id);
        let oauth = self.clone();
        let (token, client, device) = (refresh_token.to_owned(), client_id.to_owned(), device_id.to_owned());
        let run = async move {
            let once = || async {
                let form = [
                    ("client_id", &*client),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &*token),
                    ("resource", crate::codex_siwc::RESOURCE),
                ];
                oauth.siwc_token_request(&form, &client, &device, false).await
            };
            oauth
                .grant(key, "SIWC token refresh timed out", "SIWC token refresh failed", once)
                .await
        }
        .boxed();
        single_flight(&self.refreshes.siwc, key, run, false).await
    }

    /// Sends the refresh grant `once` of the token behind `key`, again (three attempts)
    /// only while the token endpoint was never reached: the provider rotates the token on
    /// first use, and a spent one sent again can end the login. Any other failure but a
    /// rate limit leaves the token in doubt ([`Self::in_doubt`]).
    async fn grant<T, F>(
        &self,
        key: [u8; 32],
        timed_out: &str,
        failed: &str,
        once: impl Fn() -> F,
    ) -> Result<T, ExecError>
    where
        F: Future<Output = Result<T, ExecError>>,
    {
        let mut attempt = 1;
        loop {
            let result = tokio::time::timeout(Duration::from_secs(30), once())
                .await
                .unwrap_or_else(|_| Err(oauth_error(504, timed_out)));
            let mut error = match result {
                Ok(tokens) => return Ok(tokens),
                Err(error) => error,
            };
            if error.body != NOT_SENT {
                if !String::from_utf8_lossy(&error.body).contains(" with status 429: ") {
                    self.refreshes.doubtful.lock().expect("doubtful tokens").insert(key);
                }
                return Err(error);
            }
            if attempt == 3 {
                error.body = format!("{failed} after 3 attempts: {NOT_SENT}").into();
                return Err(error);
            }
            tokio::time::sleep(self.retry_delay * attempt).await;
            attempt += 1;
        }
    }

    /// Whether an earlier grant spent, or may have spent, the refresh token behind `key`
    /// ([`outer_key`], [`siwc_key`]).
    pub(crate) fn in_doubt(&self, key: &[u8; 32]) -> bool {
        self.refreshes.doubtful.lock().expect("doubtful tokens").contains(key)
    }

    /// The patch Go's `CodexExecutor.Refresh` applies to credential metadata.
    pub async fn refresh_patch(&self, refresh_token: &str) -> Result<MetadataPatch, ExecError> {
        let tokens = self.refresh(refresh_token).await?;
        Ok(refresh_patch(&tokens, Local::now()))
    }
}

fn refresh_patch(tokens: &Tokens, now: DateTime<Local>) -> MetadataPatch {
    let mut patch = MetadataPatch::default();
    let mut set = |k: &str, v: &str| {
        patch.set.insert(k.into(), Value::String(v.into()));
    };
    set("id_token", &tokens.id_token);
    set("access_token", &tokens.access_token);
    if !tokens.refresh_token.is_empty() {
        set("refresh_token", &tokens.refresh_token);
    }
    if !tokens.account_id.is_empty() {
        set("account_id", &tokens.account_id);
    }
    set("email", &tokens.email);
    set("expired", &tokens.expired);
    set("type", "codex");
    set("last_refresh", &rfc3339(now));
    let plan = match tokens.plan_type.trim() {
        "" => parse_jwt(&tokens.id_token).unwrap_or_default().plan_type(),
        plan => plan.to_owned(),
    };
    set("plan_type", &plan);
    patch
}

fn oauth_error(status: u16, message: &str) -> ExecError {
    ExecError::local(status, FailureScope::Credential, message)
}

/// Go reports `token refresh failed with status N: <body>`. Only the OAuth error code is
/// kept: token endpoints may echo request material, and refresh backoff keys on it
/// ([`crate::classify::is_refused_grant`]).
fn token_error(status: u16, body: &[u8]) -> ExecError {
    refresh_error(
        status,
        &format!("token refresh failed with status {status}: {}", oauth_code(body)),
    )
}

/// A rejected grant makes the credential unusable (401, cooled and failed over); server
/// and rate-limit faults are transport-like and must not poison the credential.
pub(crate) fn refresh_error(status: u16, message: &str) -> ExecError {
    let (status_out, scope) = match status {
        400..=403 => (401, FailureScope::Credential),
        _ => (502, FailureScope::Transport),
    };
    ExecError::local(status_out, scope, message)
}

/// The OAuth error code of a token endpoint's error body, or "".
pub(crate) fn oauth_code(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| match &v["error"] {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => o.get("code").and_then(Value::as_str).map(str::to_owned),
            _ => None,
        })
        .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.'))
        .unwrap_or_default()
}

/// Refresh token from metadata (`Refresh` reads only `refresh_token`).
pub(crate) fn refresh_token(credential: &Credential) -> &str {
    credential.str("refresh_token").unwrap_or_default()
}

/// Expiry Go's refresh scheduler uses: the access token's JWT `exp`, else metadata.
pub(crate) fn expiry(credential: &Credential) -> Option<DateTime<Utc>> {
    if let Some(exp) = credential.str("access_token").and_then(jwt_exp) {
        return Some(exp);
    }
    ["expired", "expire", "expires_at", "expiresAt", "expiry", "expires"]
        .iter()
        .find_map(|k| credential.metadata.get(*k).and_then(parse_time))
}

pub(crate) fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::String(s) if s.trim().parse::<i64>().is_ok() => {
            parse_time(&Value::Number(s.trim().parse::<i64>().ok()?.into()))
        }
        Value::String(s) => {
            let s = s.trim();
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|t| t.with_timezone(&Utc))
                .or_else(|| {
                    ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"]
                        .iter()
                        .find_map(|f| chrono::NaiveDateTime::parse_from_str(s, f).ok().map(|t| t.and_utc()))
                })
        }
        Value::Number(n) => {
            let n = n.as_f64()? as i64;
            let secs = if n > 1_000_000_000_000 { n / 1000 } else { n };
            (secs > 0).then(|| DateTime::from_timestamp(secs, 0)).flatten()
        }
        _ => None,
    }
}

/// `Manager.shouldRefresh` with the Codex lead (96h). Without an expiry, `last_refresh`
/// older than the lead (or missing) is due.
// ponytail: refresh_interval_seconds overrides and unauthorized/invalid-grant lifecycle
// gating live in the runtime scheduler.
pub(crate) fn refresh_due(credential: &Credential, now: DateTime<Utc>) -> bool {
    if refresh_token(credential).is_empty() {
        return false;
    }
    if let Some(expiry) = expiry(credential) {
        return expiry - now <= REFRESH_LEAD;
    }
    ["last_refresh", "lastRefresh", "last_refreshed_at", "lastRefreshedAt"]
        .iter()
        .find_map(|k| credential.metadata.get(*k).and_then(parse_time))
        .is_none_or(|last| now - last >= REFRESH_LEAD)
}

/// The access token is present and not expired.
pub(crate) fn access_usable(credential: &Credential, now: DateTime<Utc>) -> bool {
    !credential.str("access_token").unwrap_or_default().is_empty() && expiry(credential).is_none_or(|exp| exp > now)
}

#[cfg(test)]
#[path = "codex_oauth_tests.rs"]
mod tests;
