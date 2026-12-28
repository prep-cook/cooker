//! Devin login and account status (internal/auth/devin, sdk/auth/devin.go,
//! internal/cmd/devin_login.go).
//!
//! Devin uses a browser PKCE flow on app.devin.ai that yields a permanent session token
//! (`devin-session-token$<jwt>`); there is no refresh token. Account details, plan and
//! quota come from the Connect-RPC `GetUserStatus` call on the Codeium server, used at
//! login and by the executor's refresh.
//!
//! The management login (Go `RequestDevinToken`) builds on [`DevinAuth`]: it uses
//! [`DevinAuth::build_authorization_url`] with `http://127.0.0.1:<port>/callback`,
//! receives the code on the main server's `/callback` route, then calls
//! [`DevinAuth::exchange_code`], [`DevinAuth::create_auth_record`] and [`save_record`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::json::{self as gj, GoValue};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::credential::{DISABLED_REASON, TERMS_VIOLATION};
use crate::devin_wire::{device_fingerprint, pb};
use crate::meta_auth::{GoMap, go_map_from_json, merge_existing};
use crate::proxy::{GoHeaders, read_all, request};

mod status;
pub(crate) use status::user_status_request;
pub use status::{UserStatus, parse_user_status};
mod login;
#[cfg(test)]
pub(crate) use login::callback_response;
pub use login::{CallbackResult, UNRECOGNIZED_PASTE, login, parse_manual_paste};

/// `DefaultAppBaseURL`.
pub const DEFAULT_APP_BASE_URL: &str = "https://app.devin.ai";
/// `DefaultAPIBaseURL`.
pub const DEFAULT_API_BASE_URL: &str = "https://api.devin.ai";
/// `DefaultServerURL`.
pub const DEFAULT_SERVER_URL: &str = "https://server.codeium.com";
const TOKEN_PREFIX: &str = "devin-session-token$";
/// `DevinGetUserStatusPath`.
pub const USER_STATUS_PATH: &str = "/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const BODY_LIMIT: usize = 1 << 20;
const STATUS_LIMIT: usize = 4 << 20;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

/// The stage of a failed authorization-code exchange.
#[derive(Debug)]
pub enum ExchangeError {
    Send(String),
    Read(String),
    Http(u16),
    MissingToken,
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Send(detail) => write!(f, "devin token exchange failed: {detail}"),
            Self::Read(detail) => write!(f, "read token exchange response: {detail}"),
            Self::Http(status) => write!(f, "token exchange failed with status {status}"),
            Self::MissingToken => f.write_str("response did not contain a valid token"),
        }
    }
}

/// `FormatSessionToken`: a bare JWT gets the `devin-session-token$` prefix.
pub fn format_session_token(raw: &str) -> String {
    let t = raw.trim();
    if !t.starts_with(TOKEN_PREFIX) && t.starts_with("eyJ") {
        return format!("{TOKEN_PREFIX}{t}");
    }
    t.to_owned()
}

/// `PKCECodes`.
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce")
            .field("verifier", &crate::redact::MASK)
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// `GeneratePKCECodes`: a 64-byte random verifier and its S256 challenge.
pub fn generate_pkce() -> Result<Pkce, String> {
    let mut bytes = [0u8; 64];
    getrandom::fill(&mut bytes).map_err(|e| format!("failed to generate random bytes: {e}"))?;
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok(Pkce { verifier, challenge })
}

/// `misc.GenerateRandomState`: 16 random bytes, hex.
pub fn random_state() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("failed to generate random bytes: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `DevinAuthService`: PKCE URL, code exchange, profile and seat status.
#[derive(Clone)]
pub struct DevinAuth {
    client: wreq::Client,
    app_base: String,
    api_base: String,
    server_base: String,
    /// The executor's Devin transport (`NewDevinHTTPClient`): no automatic gzip.
    devin_transport: bool,
}

impl DevinAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self {
            client,
            app_base: DEFAULT_APP_BASE_URL.into(),
            api_base: DEFAULT_API_BASE_URL.into(),
            server_base: DEFAULT_SERVER_URL.into(),
            devin_transport: false,
        }
    }

    fn base(url: &str) -> Option<String> {
        let url = url.trim();
        (!url.is_empty()).then(|| url.trim_end_matches('/').to_owned())
    }

    /// `SetAppBaseURL`.
    pub fn with_app_base(mut self, url: &str) -> Self {
        if let Some(b) = Self::base(url) {
            self.app_base = b;
        }
        self
    }

    /// `SetAPIBaseURL`.
    pub fn with_api_base(mut self, url: &str) -> Self {
        if let Some(b) = Self::base(url) {
            self.api_base = b;
        }
        self
    }

    /// `SetServerBaseURL`.
    pub fn with_server_base(mut self, url: &str) -> Self {
        if let Some(b) = Self::base(url) {
            self.server_base = b;
        }
        self
    }

    /// Sends through the executor's Devin transport (no automatic gzip).
    pub(crate) fn with_devin_transport(mut self) -> Self {
        self.devin_transport = true;
        self
    }

    /// `BuildAuthorizationURL`: query parameters in the Devin CLI's order; without a
    /// redirect URI it is the headless manual-code URL (`cli_pkce_marker=1`).
    pub fn build_authorization_url(&self, redirect_uri: &str, code_challenge: &str, state: &str) -> String {
        let redirect = redirect_uri.trim();
        let mut parts = Vec::new();
        if !redirect.is_empty() {
            parts.push(format!("redirect_uri={}", query_escape(redirect)));
        }
        if !state.is_empty() {
            parts.push(format!("state={}", query_escape(state)));
        }
        parts.push("prompt=select_account".into());
        parts.push(format!("code_challenge={}", query_escape(code_challenge)));
        parts.push("code_challenge_method=S256".into());
        if redirect.is_empty() {
            parts.push("cli_pkce_marker=1".into());
        }
        format!(
            "{}/auth/cli/continue?{}",
            self.app_base.trim_end_matches('/'),
            parts.join("&")
        )
    }

    fn headers(&self) -> GoHeaders {
        let mut h = GoHeaders::new();
        if self.devin_transport {
            h.disable_compression();
        }
        h
    }

    /// `ExchangeCodeForToken`: the session token for an authorization code.
    pub async fn exchange_code(&self, code: &str, code_verifier: &str) -> Result<String, ExchangeError> {
        let mut body = br#"{"code":"#.to_vec();
        gj::marshal_str(&mut body, code.trim().as_bytes(), true);
        body.extend_from_slice(br#","code_verifier":"#);
        gj::marshal_str(&mut body, code_verifier.trim().as_bytes(), true);
        body.push(b'}');
        let mut h = self.headers();
        h.set("Content-Type", "application/json");
        h.set("Accept", "application/json");
        let url = format!("{}/auth/cli/token", self.api_base.trim_end_matches('/'));
        let upstream = request(
            &self.client,
            wreq::Method::POST,
            &url,
            h,
            Some(Bytes::from(body)),
            Some(LOGIN_TIMEOUT),
        )
        .await
        .map_err(|e| ExchangeError::Send(lossy(&e.body)))?;
        let status = upstream.status;
        let data = read_all(upstream.body, BODY_LIMIT, false)
            .await
            .map_err(|e| ExchangeError::Read(lossy(&e.body)))?;
        // Go appends the response body to both errors; it can carry the session token and
        // the message is logged, so it is withheld.
        if !(200..300).contains(&status) {
            return Err(ExchangeError::Http(status));
        }
        let token = gj::get(&data, "token").str().trim().to_owned();
        if token.is_empty() {
            return Err(ExchangeError::MissingToken);
        }
        Ok(token)
    }

    /// `FetchSelfProfile`: user name, user ID and org ID from `/v3/self` (empty unless
    /// the answer is 200).
    pub async fn fetch_self_profile(&self, session_token: &str) -> Result<(String, String, String), String> {
        let mut h = self.headers();
        h.set("Authorization", format!("Bearer {session_token}"));
        h.set("Accept", "application/json");
        let url = format!("{}/v3/self", self.api_base.trim_end_matches('/'));
        let upstream = request(&self.client, wreq::Method::GET, &url, h, None, Some(LOGIN_TIMEOUT))
            .await
            .map_err(|e| lossy(&e.body))?;
        let data = read_all(upstream.body, BODY_LIMIT, false)
            .await
            .map_err(|e| lossy(&e.body))?;
        if upstream.status != 200 {
            return Ok(Default::default());
        }
        let field = |p: &str| gj::get(&data, p).str().into_owned();
        Ok((field("user_name"), field("user_id"), field("org_id")))
    }

    /// `FetchUserStatus`: `GetUserStatus` over Connect-RPC unary protobuf.
    pub async fn fetch_user_status(&self, session_token: &str, device_seed: &str) -> Result<UserStatus, String> {
        let token = session_token.trim();
        if token.is_empty() {
            return Err("devin auth service: session token is required".into());
        }
        let body = user_status_request(token, &device_fingerprint(device_seed));
        let mut h = self.headers();
        h.set("Authorization", format!("Basic {token}-{token}"));
        h.set("Connect-Protocol-Version", "1");
        h.set("Content-Type", "application/proto");
        h.set("Accept", "*/*");
        h.set("User-Agent", "");
        let url = format!("{}{USER_STATUS_PATH}", self.server_base.trim_end_matches('/'));
        let upstream = request(
            &self.client,
            wreq::Method::POST,
            &url,
            h,
            Some(Bytes::from(body)),
            Some(LOGIN_TIMEOUT),
        )
        .await
        .map_err(|e| lossy(&e.body))?;
        let data = read_all(upstream.body, STATUS_LIMIT, false)
            .await
            .map_err(|e| lossy(&e.body))?;
        if upstream.status != 200 {
            // Go appends the response body; it is withheld from logs and clients.
            return Err(format!("devin seat management error (status {})", upstream.status));
        }
        parse_user_status(&data)
    }

    /// `CreateAuthRecord`: the credential for a session token. Profile and status are
    /// best-effort; the file name never takes path components from upstream values.
    pub async fn create_auth_record(&self, token: &str) -> Result<AuthRecord, String> {
        let session_token = format_session_token(token);
        if session_token.is_empty() {
            return Err("devin session token is required".into());
        }
        let (mut user_name, mut user_id, mut org_id) = match self.fetch_self_profile(&session_token).await {
            Ok(profile) => profile,
            Err(_) => {
                tracing::warn!("failed to fetch devin user profile");
                Default::default()
            }
        };
        let status = match self.fetch_user_status(&session_token, "").await {
            Ok(status) => Some(status),
            Err(_) => {
                tracing::warn!("failed to fetch devin user status and quota");
                None
            }
        };
        let (mut email, mut plan) = (String::new(), String::new());
        if let Some(s) = &status {
            if user_name.is_empty() {
                user_name.clone_from(&s.user_name);
            }
            if user_id.is_empty() {
                user_id.clone_from(&s.user_id);
            }
            if org_id.is_empty() {
                org_id.clone_from(&s.org_id);
            }
            email.clone_from(&s.email);
            plan.clone_from(&s.plan);
        }
        let mut identifier = if user_name.is_empty() {
            user_id.clone()
        } else {
            user_name.clone()
        };
        if identifier.is_empty() {
            identifier = format!("user-{}", hex8(session_token.as_bytes()));
        }
        let safe: String = identifier
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file_identifier = if safe != identifier || safe.len() > 160 {
            format!("user-{}", hex8(identifier.as_bytes()))
        } else {
            safe
        };
        let file_name = format!("devin-{file_identifier}.json");
        let label = if email.is_empty() {
            format!("Devin ({identifier})")
        } else {
            format!("Devin ({identifier} - {email})")
        };
        let mut attributes = BTreeMap::new();
        let mut metadata = Map::new();
        metadata.insert("type".into(), "devin".into());
        for (key, value) in [
            ("api_key", &session_token),
            ("session_token", &session_token),
            ("user_name", &user_name),
            ("user_id", &user_id),
            ("org_id", &org_id),
        ] {
            attributes.insert(key.to_owned(), value.clone());
            metadata.insert(key.into(), value.clone().into());
        }
        attributes.insert("base_url".into(), DEFAULT_SERVER_URL.into());
        attributes.insert("auth_kind".into(), "oauth".into());
        metadata.insert("auth_kind".into(), "oauth".into());
        for (key, value) in [("email", &email), ("plan", &plan)] {
            if !value.is_empty() {
                attributes.insert(key.into(), value.clone());
                metadata.insert(key.into(), value.clone().into());
            }
        }
        let quota_signals = status
            .as_ref()
            .map(|s| s.quota_signals().into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
            .unwrap_or_else(|| {
                let mut only_plan = BTreeMap::new();
                if !plan.is_empty() {
                    only_plan.insert("plan".to_owned(), plan.clone());
                }
                only_plan
            });
        Ok(AuthRecord {
            file_name,
            label,
            attributes,
            metadata,
            quota_signals,
        })
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `fmt.Sprintf("%x", sha256(b)[:8])`.
fn hex8(b: &[u8]) -> String {
    Sha256::digest(b)[..8].iter().map(|x| format!("{x:02x}")).collect()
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

/// The credential a Devin login produces (Go's `*coreauth.Auth` from `CreateAuthRecord`).
#[derive(Clone, PartialEq)]
pub struct AuthRecord {
    /// `devin-<identifier>.json`; also the credential ID.
    pub file_name: String,
    pub label: String,
    pub attributes: BTreeMap<String, String>,
    /// What the file store persists.
    pub metadata: Map<String, Value>,
    /// Initial quota observation (plan, daily and weekly remaining, resets).
    pub quota_signals: BTreeMap<String, String>,
}

impl std::fmt::Debug for AuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRecord")
            .field("file_name", &self.file_name)
            .field("label", &self.label)
            .field("attributes", &crate::redact::MASK)
            .field("metadata", &crate::redact::MASK)
            .field("quota_signals", &self.quota_signals)
            .finish()
    }
}

/// `Manager.Login` persistence for a Devin record (`FileTokenStore.Save`'s metadata
/// branch): an existing file's settings are merged in (never its token payload), keys
/// normalized, the weight validated, `disabled` stamped, then Go's compact JSON. An
/// unchanged file is left alone. Returns the path.
pub fn save_record(auth_dir: &Path, record: &AuthRecord) -> Result<PathBuf, String> {
    save_metadata_file(auth_dir, &record.file_name, &record.metadata, "devin")
}

/// `Manager.Login` + `FileTokenStore.Save` (metadata branch) for any provider's login
/// record: see [`save_record`]. Shared with the Antigravity login.
pub(crate) fn save_metadata_file(
    auth_dir: &Path,
    file_name: &str,
    metadata: &Map<String, Value>,
    provider: &str,
) -> Result<PathBuf, String> {
    let path = auth_dir.join(file_name);
    let mut metadata: GoMap = metadata
        .iter()
        .map(|(k, v)| (k.clone(), GoValue::from_json(v)))
        .collect();
    let mut disabled = false;
    let existing = std::fs::read(&path).ok();
    if let Some(raw) = existing.as_deref().filter(|r| !r.is_empty())
        && let Some((map, true)) = go_map_from_json(raw)
        && !map.is_empty()
        && let Some(flag) = merge_existing(&mut metadata, &map, provider)
    {
        disabled = flag;
    }
    crate::credentials::normalize_document(&mut metadata);
    if let Some(weight) = metadata.get("weight") {
        let json: Value = serde_json::from_slice(&weight.marshal()).unwrap_or(Value::Null);
        crate::credentials::parse_weight(&json).map_err(|e| format!("auth filestore: invalid metadata weight: {e}"))?;
    }
    // A new login ends a suspension of the previous one, and no other disabled state.
    if matches!(metadata.get(DISABLED_REASON), Some(GoValue::String(reason)) if reason == TERMS_VIOLATION) {
        metadata.remove(DISABLED_REASON);
        disabled = false;
    }
    metadata.insert("disabled".into(), GoValue::Bool(disabled));
    let raw = GoValue::Object(metadata).marshal();
    // jsonEqual: an existing file with the same content is not rewritten.
    if let Some(old) = existing
        && serde_json::from_slice::<Value>(&old).ok() == serde_json::from_slice::<Value>(&raw).ok()
        && serde_json::from_slice::<Value>(&old).is_ok()
    {
        return Ok(path);
    }
    crate::login_store::write_private(&path, &raw).map_err(|e| format!("auth filestore: write file failed: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::login::serve_callbacks;
    use super::*;

    #[test]
    fn pkce_challenge_is_s256_of_the_verifier() {
        let pkce = generate_pkce().unwrap();
        assert_eq!(pkce.verifier.len(), 86, "64 bytes, base64url without padding");
        assert_eq!(
            pkce.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
        );
    }

    #[tokio::test]
    async fn callback_listener_waits_for_the_logins_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/callback", listener.local_addr().unwrap());
        let (tx, mut results) = tokio::sync::mpsc::channel(1);
        let server = tokio::spawn(serve_callbacks(listener, "s".into(), tx));
        let client = wreq::Client::builder().no_proxy().build().unwrap();
        let get = |query: &str| client.get(format!("{base}?{query}")).send();
        assert_eq!(get("error=x").await.unwrap().status().as_u16(), 400);
        assert!(results.try_recv().is_err());
        assert_eq!(get("code=c&state=s").await.unwrap().status().as_u16(), 200);
        assert_eq!(results.recv().await.unwrap().code, "c");
        server.abort();
    }

    #[test]
    fn callback_page_escapes_the_error() {
        let (status, page, result) = callback_response("error=a%3Cb&error_description=x%26y&state=s", "s");
        assert_eq!(status, 400);
        assert_eq!(result.unwrap().error, "a<b: x&y");
        assert!(page.contains("encountered an error: a&lt;b: x&amp;y</p>"));
        let (status, _, result) = callback_response("state=s", "s");
        assert_eq!(
            (status, result.unwrap().error.as_str()),
            (400, "missing authorization code")
        );
        for query in ["error=x", "error=x&state=other", "code=c", "code=c&state=other"] {
            let (status, _, result) = callback_response(query, "s");
            assert_eq!((status, result), (400, None), "{query}");
        }
        let (status, page, result) = callback_response("code=%20c%20&state=s", "s");
        let result = result.unwrap();
        assert_eq!((status, result.code.as_str(), result.state.as_str()), (200, "c", "s"));
        assert!(page.contains("You have successfully logged in to Devin via cooker."));
    }
}
