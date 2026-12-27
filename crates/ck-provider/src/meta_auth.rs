//! Meta Muse RFC 8628 device login, API-key minting and credential files
//! (internal/auth/meta/meta.go, sdk/auth/meta.go, internal/cmd/meta_login.go).
//!
//! Meta has no refresh-token grant. The device flow yields a DCA token (`dca:...`), which
//! is exchanged for an LLM API key at the mint endpoint; refresh re-mints from the saved
//! DCA token. The SDK refresh lead is nil: refresh happens on demand only.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use crate::exec::{ExecError, FailureScope};
use crate::json::{self as gj, GoValue};
use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::kimi_auth::{form, open_browser};
use crate::kimi_http::rfc3339_utc;
use crate::login_store::write_private;
use crate::meta_wire::{Slot, check_valid, unmarshal};
use crate::proxy::{GoHeaders, MAX_ERROR_BODY, read_all, send};

mod token_file;
#[cfg(test)]
pub(crate) use token_file::encode_token_file;
pub(crate) use token_file::{GoMap, go_map_from_json, merge_existing, save_token_file};
pub use token_file::{TokenStorage, create_token_storage, credential_file_name};
mod login;
#[cfg(test)]
pub(crate) use login::login_with;
pub use login::{LoginOutcome, login, save_login};

pub const DEFAULT_API_BASE_URL: &str = "https://api.meta.ai/v1";
pub const AUTH_HOST: &str = "https://auth.meta.com";
pub const CLIENT_ID: &str = "1031625952748946";
pub const DEFAULT_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const AUTH_USER_AGENT: &str = "muse-code/1.0.2";
/// Poll interval in server units when the device response has none.
const DEFAULT_POLL_INTERVAL: u64 = 5;
/// Upper bound on waiting for the user (MaxPollDuration), in seconds.
const MAX_POLL_SECONDS: u64 = 15 * 60;
/// `httpClientTimeout` for every credential-acquisition call.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Device authorization response.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: i64,
    pub interval: i64,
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
            .finish()
    }
}

impl DeviceCode {
    #[cfg(test)]
    pub(crate) fn decode_for_test(raw: &[u8]) -> Result<Self, String> {
        Self::decode(raw)
    }

    /// `json.Unmarshal` into DeviceCodeResponse (`TokenEndpoint` is `json:"-"`).
    fn decode(raw: &[u8]) -> Result<Self, String> {
        let mut c = Self::default();
        unmarshal(
            raw,
            "meta",
            "DeviceCodeResponse",
            &mut [
                ("device_code", Slot::Str(&mut c.device_code)),
                ("user_code", Slot::Str(&mut c.user_code)),
                ("verification_uri", Slot::Str(&mut c.verification_uri)),
                ("verification_uri_complete", Slot::Str(&mut c.verification_uri_complete)),
                ("expires_in", Slot::Int(&mut c.expires_in, "int")),
                ("interval", Slot::Int(&mut c.interval, "int")),
            ],
        )?;
        Ok(c)
    }
}

/// The DCA token from the token endpoint. `expires_at` is Unix seconds, 0 when unknown.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TokenData {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub expires_at: i64,
    pub error: String,
    pub error_description: String,
}

impl std::fmt::Debug for TokenData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenData")
            .field("access_token", &crate::redact::MASK)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("expires_at", &self.expires_at)
            .field("error", &self.error)
            .field("error_description", &self.error_description)
            .finish()
    }
}

impl TokenData {
    #[cfg(test)]
    pub(crate) fn decode_for_test(raw: &[u8]) -> (Self, Result<(), String>) {
        Self::decode(raw)
    }

    /// `json.Unmarshal` into TokenData. Fields decoded before a type error are kept, as
    /// Go does; the poll loop relies on that for error answers.
    fn decode(raw: &[u8]) -> (Self, Result<(), String>) {
        let mut t = Self::default();
        let result = unmarshal(
            raw,
            "meta",
            "TokenData",
            &mut [
                ("access_token", Slot::Str(&mut t.access_token)),
                ("token_type", Slot::Str(&mut t.token_type)),
                ("expires_in", Slot::Int(&mut t.expires_in, "int")),
                ("expires_at", Slot::Int(&mut t.expires_at, "int64")),
                ("error", Slot::Str(&mut t.error)),
                ("error_description", Slot::Str(&mut t.error_description)),
            ],
        );
        (t, result)
    }
}

/// The mint endpoint's answer (MintedKeyResponse).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct MintedKey {
    pub api_key: String,
    pub base_url: String,
    pub user_email: String,
    pub user_full_name: String,
    pub subs_tier_name: String,
    pub subs_tier_id: String,
    pub is_subs_active: bool,
    pub has_payment_method: bool,
    pub require_payment: bool,
    pub can_subscribe: bool,
}

impl std::fmt::Debug for MintedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedKey")
            .field("api_key", &crate::redact::MASK)
            .field("base_url", &crate::redact::url(&self.base_url))
            .field("user_email", &self.user_email)
            .field("user_full_name", &self.user_full_name)
            .field("subs_tier_name", &self.subs_tier_name)
            .field("subs_tier_id", &self.subs_tier_id)
            .field("is_subs_active", &self.is_subs_active)
            .field("has_payment_method", &self.has_payment_method)
            .field("require_payment", &self.require_payment)
            .field("can_subscribe", &self.can_subscribe)
            .finish()
    }
}

impl MintedKey {
    /// `json.Unmarshal` into MintedKeyResponse.
    pub fn decode(raw: &[u8]) -> Result<Self, String> {
        let mut m = Self::default();
        unmarshal(
            raw,
            "meta",
            "MintedKeyResponse",
            &mut [
                ("api_key", Slot::Str(&mut m.api_key)),
                ("base_url", Slot::Str(&mut m.base_url)),
                ("user_email", Slot::Str(&mut m.user_email)),
                ("user_full_name", Slot::Str(&mut m.user_full_name)),
                ("subs_tier_name", Slot::Str(&mut m.subs_tier_name)),
                ("subs_tier_id", Slot::Str(&mut m.subs_tier_id)),
                ("is_subs_active", Slot::Bool(&mut m.is_subs_active)),
                ("has_payment_method", Slot::Bool(&mut m.has_payment_method)),
                ("require_payment", Slot::Bool(&mut m.require_payment)),
                ("can_subscribe", Slot::Bool(&mut m.can_subscribe)),
            ],
        )?;
        Ok(m)
    }
}

/// Token data, minted key and user identity from one login (MetaAuthBundle).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bundle {
    pub token: TokenData,
    pub minted: Option<MintedKey>,
    pub email: String,
    pub name: String,
}

/// Why minting failed: Go's message without the mint endpoint's response body. Go appends
/// the body, which can carry key material, and the message reaches logs and API clients;
/// it is never kept here, so no formatting of this error can leak it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintError {
    /// A non-2xx answer (its HTTP status).
    Status(u16),
    Other(String),
}

impl MintError {
    /// The message, safe for logs and API clients.
    pub fn redacted(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for MintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "meta auth: mint key failed (HTTP {status})"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

/// The mint endpoint: `META_MINT_URL` when set, otherwise Meta's production URL.
pub fn mint_url() -> String {
    std::env::var("META_MINT_URL")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MINT_URL.to_owned())
}

/// One Meta OAuth client (MetaAuth). Endpoints are fixed in production; tests point them
/// at local mocks.
#[derive(Clone)]
pub struct MetaAuth {
    client: wreq::Client,
    device_url: String,
    token_url: String,
    mint_url: String,
    /// Length of one server-side second while polling; shortened only in tests.
    poll_unit: Duration,
    /// Fixed clock for tests; `None` is the wall clock.
    fixed_now: Option<DateTime<Utc>>,
}

impl MetaAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self {
            client,
            device_url: format!("{AUTH_HOST}/oidc/device/authorization/"),
            token_url: format!("{AUTH_HOST}/oidc/device/token/"),
            mint_url: mint_url(),
            poll_unit: Duration::from_secs(1),
            fixed_now: None,
        }
    }

    fn now(&self) -> DateTime<Utc> {
        self.fixed_now.unwrap_or_else(Utc::now)
    }

    /// Points device authorization and token polling at another host (local mocks).
    pub fn with_auth_host(mut self, host: &str) -> Self {
        let host = host.trim_end_matches('/');
        self.device_url = format!("{host}/oidc/device/authorization/");
        self.token_url = format!("{host}/oidc/device/token/");
        self
    }

    /// Overrides the mint endpoint (SetMintURL).
    pub fn with_mint_url(mut self, url: &str) -> Self {
        let url = url.trim();
        if !url.is_empty() {
            self.mint_url = url.to_owned();
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn with_poll_unit(mut self, unit: Duration) -> Self {
        self.poll_unit = unit;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_fixed_now(mut self, now: DateTime<Utc>) -> Self {
        self.fixed_now = Some(now);
        self
    }

    async fn post(
        &self,
        url: &str,
        headers: GoHeaders,
        body: impl Into<bytes::Bytes>,
    ) -> Result<(u16, bytes::Bytes), String> {
        let upstream = send(&self.client, url, headers, body, Some(HTTP_TIMEOUT))
            .await
            .map_err(|e| String::from_utf8_lossy(&e.body).into_owned())?;
        let status = upstream.status;
        let body = read_all(upstream.body, MAX_ERROR_BODY, false)
            .await
            .map_err(|e| String::from_utf8_lossy(&e.body).into_owned())?;
        Ok((status, body))
    }

    fn form_headers() -> GoHeaders {
        let mut h = GoHeaders::new();
        h.set("Content-Type", "application/x-www-form-urlencoded");
        h.set("Accept", "application/json");
        h.set("User-Agent", AUTH_USER_AGENT);
        h
    }

    /// StartDeviceFlow.
    pub async fn start_device_flow(&self) -> Result<DeviceCode, String> {
        let (status, body) = self
            .post(
                &self.device_url,
                Self::form_headers(),
                form(&[("client_id", CLIENT_ID)]),
            )
            .await
            .map_err(|e| format!("meta device flow: request failed: {e}"))?;
        if !(200..300).contains(&status) {
            // Go appends the response body; it is withheld from logs and clients.
            return Err(format!("meta device flow failed (HTTP {status})"));
        }
        let code = DeviceCode::decode(&body).map_err(|e| format!("meta device flow: parse response: {e}"))?;
        if code.device_code.trim().is_empty() || code.user_code.trim().is_empty() {
            return Err("meta device flow: response missing required device_code or user_code".into());
        }
        if !crate::sign_in::safe_to_show(
            [&code.verification_uri, &code.verification_uri_complete],
            &code.user_code,
        ) {
            return Err(format!("meta device flow: {}", crate::sign_in::UNSAFE_ANSWER));
        }
        Ok(code)
    }

    /// WaitForAuthorization: polls on a ticker until approved, denied or expired, then
    /// mints the API key. A mint failure is logged and the bundle carries only the DCA token.
    pub async fn wait_for_authorization(&self, code: &DeviceCode) -> Result<Bundle, String> {
        if code.device_code.is_empty() {
            return Err("meta auth: missing device code response".into());
        }
        let mut interval = if code.interval > 0 {
            code.interval as u64
        } else {
            DEFAULT_POLL_INTERVAL
        };
        let mut max_seconds = MAX_POLL_SECONDS;
        if code.expires_in > 0 {
            max_seconds = max_seconds.min(code.expires_in as u64);
        }
        let deadline = tokio::time::Instant::now() + self.poll_unit * max_seconds as u32;
        let ticker = |seconds: u64| {
            let period = self.poll_unit * seconds as u32;
            let mut t = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            // Go's ticker channel holds one pending tick; a slow poll is followed by one
            // immediate poll, not a burst.
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            t
        };
        let mut tick = ticker(interval);
        let timed_out = || "meta auth: authorization timed out or canceled: context deadline exceeded".to_owned();
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
                _ = tick.tick() => {}
            }
            let body = form(&[
                ("grant_type", DEVICE_GRANT),
                ("device_code", &code.device_code),
                ("client_id", CLIENT_ID),
            ]);
            let polled =
                match tokio::time::timeout_at(deadline, self.post(&self.token_url, Self::form_headers(), body)).await {
                    Err(_) => return Err(timed_out()),
                    Ok(polled) => polled,
                };
            let (status, body) = match polled {
                Ok(answer) => answer,
                Err(_) => {
                    tracing::warn!("meta auth: poll request error (retrying)");
                    continue;
                }
            };
            if status == 200 {
                let (mut token, decoded) = TokenData::decode(&body);
                decoded.map_err(|e| format!("meta auth: parse token response: {e}"))?;
                if token.access_token.is_empty() {
                    return Err("meta auth: response missing access_token".into());
                }
                if token.expires_in > 0 {
                    token.expires_at = self.now().timestamp() + token.expires_in;
                }
                let mut bundle = Bundle {
                    token,
                    ..Bundle::default()
                };
                let minted = tokio::time::timeout_at(deadline, self.mint_api_key(&bundle.token.access_token))
                    .await
                    .unwrap_or_else(|_| {
                        Err(MintError::Other(
                            "meta auth: mint request failed: context deadline exceeded".into(),
                        ))
                    });
                match minted {
                    Err(e) => tracing::warn!("meta auth: could not mint api_key from dca_token: {}", e.redacted()),
                    Ok(minted) => {
                        if !minted.user_email.is_empty() {
                            bundle.email = minted.user_email.clone();
                        }
                        if !minted.user_full_name.is_empty() {
                            bundle.name = minted.user_full_name.clone();
                        }
                        bundle.minted = Some(minted);
                    }
                }
                return Ok(bundle);
            }
            // Go ignores decode errors here and keeps whatever fields matched.
            let (answer, _) = TokenData::decode(&body);
            match answer.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => {
                    interval += 5;
                    tick = ticker(interval);
                }
                "access_denied" => return Err("meta auth: access was denied by user".into()),
                "expired_token" => return Err("meta auth: device code has expired".into()),
                "" => tracing::warn!("meta auth: unexpected response {status}"),
                other => {
                    return Err(format!(
                        "meta auth: error from authorization server: {other}: {}",
                        answer.error_description
                    ));
                }
            }
        }
    }

    /// MintAPIKey, single-flighted per mint endpoint and DCA token across the process
    /// (metaRefreshGroup). Callers that go away do not cancel it.
    pub async fn mint_api_key(&self, dca_token: &str) -> Result<MintedKey, MintError> {
        let dca_token = dca_token.trim().to_owned();
        if dca_token.is_empty() {
            return Err(MintError::Other("meta auth: missing dca token".into()));
        }
        type Flight = Shared<BoxFuture<'static, Result<MintedKey, MintError>>>;
        static FLIGHTS: LazyLock<Mutex<HashMap<String, Flight>>> = LazyLock::new(Mutex::default);
        let key = format!("{}\n{dca_token}", self.mint_url);
        let flight = {
            let mut flights = FLIGHTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(flight) = flights.get(&key) {
                flight.clone()
            } else {
                let auth = self.clone();
                let task_key = key.clone();
                let task = tokio::spawn(async move {
                    let result = auth.mint_once(&dca_token).await;
                    FLIGHTS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&task_key);
                    result
                });
                let flight = async move {
                    task.await
                        .map_err(|_| MintError::Other("meta auth: mint request failed".into()))?
                }
                .boxed()
                .shared();
                flights.insert(key, flight.clone());
                flight
            }
        };
        flight.await
    }

    async fn mint_once(&self, dca_token: &str) -> Result<MintedKey, MintError> {
        let mut headers = GoHeaders::new();
        headers.set("Authorization", format!("Bearer {dca_token}"));
        headers.set("User-Agent", AUTH_USER_AGENT);
        headers.set("Content-Type", "application/json");
        headers.set("Accept", "application/json");
        let mut body = br#"{"dca_token":"#.to_vec();
        body.extend_from_slice(&gj::quote(dca_token));
        body.push(b'}');
        let (status, body) = self
            .post(&self.mint_url, headers, body)
            .await
            .map_err(|e| MintError::Other(format!("meta auth: mint request failed: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(MintError::Status(status));
        }
        let minted =
            MintedKey::decode(&body).map_err(|e| MintError::Other(format!("meta auth: parse mint response: {e}")))?;
        if minted.api_key.trim().is_empty() {
            return Err(MintError::Other("meta auth: mint response missing api_key".into()));
        }
        Ok(minted)
    }
}
