//! GitHub Copilot sign-in: the GitHub device flow, then the exchange of the GitHub token
//! for the short-lived Copilot token and the address it may be sent to.
//!
//! A credential holds the Copilot token as its access token and the GitHub token as its
//! refresh token. Every error here is text of our own: an upstream answer can hold a token
//! or a code.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::exec::{ExecError, FailureScope};
use crate::gostr::values_encode;
use crate::kimi_http::rfc3339_utc;
use crate::login_store::LoginSave;
use crate::proxy::{GoHeaders, MAX_ERROR_BODY, Upstream, read_all, request_once};
use crate::sign_in::open_browser;

const GITHUB_HOST: &str = "https://github.com";
const GITHUB_API: &str = "https://api.github.com";
const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub(crate) const USER_AGENT: &str = "copilot/1.0.117 (linux v24.22.3) term/unknown";
/// The address of an account whose exchange names none.
const DEFAULT_API: &str = "https://api.individual.githubcopilot.com";
/// The only hosts a Copilot token may be sent to.
const API_HOSTS: [&str; 4] = [
    "api.githubcopilot.com",
    "api.individual.githubcopilot.com",
    "api.business.githubcopilot.com",
    "api.enterprise.githubcopilot.com",
];
/// Seconds between polls when the device answer names none.
const DEFAULT_POLL_INTERVAL: u32 = 5;
/// Upper bound on waiting for the user, in seconds.
const MAX_POLL_SECONDS: u32 = 60 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CODE_EXPIRED: &str = "copilot: the device code has expired";
const NO_SUBSCRIPTION: &str = "copilot: this GitHub account has no Copilot subscription";

/// A device authorization. Not `Debug`: both codes are secrets of the sign-in.
#[derive(Deserialize)]
pub struct DeviceCode {
    #[serde(default)]
    device_code: String,
    #[serde(default)]
    pub user_code: String,
    #[serde(default)]
    pub verification_uri: String,
    /// Seconds the sign-in waits for the approval: the answer's figure, at most an hour.
    #[serde(default)]
    pub expires_in: u32,
    #[serde(default)]
    interval: u32,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PollAnswer {
    access_token: String,
    error: String,
}

#[derive(Deserialize)]
struct Account {
    id: u64,
    login: String,
}

/// A Copilot token, when it expires and where it is sent. Not `Debug`.
#[derive(Clone)]
pub struct CopilotToken {
    value: String,
    expires: DateTime<Utc>,
    api: String,
}

impl CopilotToken {
    /// The credential fields a sign-in and every renewal write.
    pub(crate) fn fields(&self) -> Map<String, Value> {
        [
            ("access_token", &self.value),
            ("base_url", &self.api),
            ("expired", &rfc3339_utc(self.expires)),
            ("last_refresh", &rfc3339_utc(Utc::now())),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), json!(value)))
        .collect()
    }
}

/// A finished sign-in. Not `Debug`.
#[derive(Clone)]
pub struct Bundle {
    github_token: String,
    account_id: u64,
    login: String,
    token: CopilotToken,
}

impl Bundle {
    /// One document per GitHub account, so signing in again replaces it.
    pub fn file_name(&self) -> String {
        format!("copilot-{}.json", self.account_id)
    }
}

/// The address inference goes to: the exchange's `endpoints.api`, else the `proxy-ep`
/// field of the token, else the individual host. Anything but `https://` and one of
/// [`API_HOSTS`] is refused.
pub(crate) fn api_address(endpoint: &str, token: &str) -> Option<String> {
    let from_token = || -> Option<String> {
        let proxy = token.split(';').find_map(|field| field.strip_prefix("proxy-ep="))?;
        Some(match proxy.strip_prefix("proxy.") {
            Some(domain) => format!("https://api.{domain}"),
            None => format!("https://{proxy}"),
        })
    };
    let address = match endpoint {
        "" => from_token().unwrap_or_else(|| DEFAULT_API.to_owned()),
        named => named.to_owned(),
    };
    let host = address.strip_prefix("https://")?;
    let host = host.strip_suffix('/').unwrap_or(host);
    API_HOSTS.contains(&host).then(|| format!("https://{host}"))
}

fn failed(status: u16, message: impl Into<String>) -> ExecError {
    ExecError::local(status, FailureScope::Credential, message)
}

fn text(error: &ExecError) -> String {
    String::from_utf8_lossy(&error.body).into_owned()
}

/// One GitHub client. The hosts are fixed; only [`CopilotAuth::with_oauth_host`] moves
/// them, and no configuration of a release build reaches it.
pub struct CopilotAuth {
    client: wreq::Client,
    github: String,
    api: String,
    /// Length of one server-side second while polling; shortened only in tests.
    poll_unit: Duration,
}

impl CopilotAuth {
    pub fn new(client: wreq::Client) -> Self {
        Self {
            client,
            github: GITHUB_HOST.to_owned(),
            api: GITHUB_API.to_owned(),
            poll_unit: Duration::from_secs(1),
        }
    }

    /// Points the sign-in and the token exchange at another host (local mocks).
    pub fn with_oauth_host(mut self, host: &str) -> Self {
        self.github = host.trim_end_matches('/').to_owned();
        self.api = self.github.clone();
        self
    }

    pub(crate) fn with_poll_unit(mut self, unit: Duration) -> Self {
        self.poll_unit = unit;
        self
    }

    /// One request; a redirect is answered as it is, never followed. The body is not read yet.
    async fn call(
        &self,
        method: wreq::Method,
        url: &str,
        bearer: Option<&str>,
        body: Option<String>,
    ) -> Result<Upstream, ExecError> {
        let mut headers = GoHeaders::new();
        headers.set("Accept", "application/json");
        headers.set("User-Agent", USER_AGENT);
        if let Some(token) = bearer {
            headers.set("Authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            headers.set("Content-Type", "application/x-www-form-urlencoded");
        }
        let body = body.map(bytes::Bytes::from);
        request_once(&self.client, method, url, headers, body, Some(HTTP_TIMEOUT)).await
    }

    /// The JSON of a successful answer; any other keeps its status and nothing else.
    async fn json<T: DeserializeOwned>(
        &self,
        method: wreq::Method,
        url: &str,
        bearer: Option<&str>,
        body: Option<String>,
        what: &str,
    ) -> Result<T, ExecError> {
        let answer = self.call(method, url, bearer, body).await?;
        // The status alone decides a refusal: its body may never arrive.
        let status = answer.status;
        if !(200..300).contains(&status) {
            return Err(failed(status, format!("copilot: {what} failed (HTTP {status})")));
        }
        let answer = read_all(answer.body, MAX_ERROR_BODY, false).await?;
        serde_json::from_slice(&answer).map_err(|_| failed(502, format!("copilot: {what}: invalid answer")))
    }

    pub async fn start_device_flow(&self) -> Result<DeviceCode, ExecError> {
        let url = format!("{}/login/device/code", self.github);
        let body = values_encode(&[("client_id", CLIENT_ID), ("scope", "read:user")]);
        let mut code: DeviceCode = self
            .json(wreq::Method::POST, &url, None, Some(body), "device authorization")
            .await?;
        // The user types the code at this address, so only GitHub's device page is taken.
        let page = code.verification_uri.strip_suffix("/login/device");
        let trusted = page.is_some_and(|host| host == GITHUB_HOST || host == self.github);
        if code.device_code.is_empty() || code.user_code.is_empty() || !trusted || code.expires_in == 0 {
            return Err(failed(502, "copilot: device authorization: invalid answer"));
        }
        code.expires_in = code.expires_in.min(MAX_POLL_SECONDS);
        Ok(code)
    }

    /// Waits for the user's approval, then reads the account and its first Copilot token.
    pub async fn wait_for_authorization(&self, code: &DeviceCode) -> Result<Bundle, ExecError> {
        let github_token = self.poll(code).await?;
        let url = format!("{}/user", self.api);
        let account: Account = self
            .json(wreq::Method::GET, &url, Some(&github_token), None, "account lookup")
            .await?;
        if account.id == 0 || account.login.is_empty() {
            return Err(failed(502, "copilot: account lookup: invalid answer"));
        }
        let token = self.exchange(&github_token).await.map_err(|e| match e.status {
            403 | 404 => failed(403, NO_SUBSCRIPTION),
            _ => e,
        })?;
        Ok(Bundle {
            github_token,
            account_id: account.id,
            login: account.login,
            token,
        })
    }

    async fn poll(&self, code: &DeviceCode) -> Result<String, ExecError> {
        let mut interval = match code.interval {
            0 => DEFAULT_POLL_INTERVAL,
            seconds => seconds.min(MAX_POLL_SECONDS),
        };
        let url = format!("{}/login/oauth/access_token", self.github);
        let body = values_encode(&[
            ("client_id", CLIENT_ID),
            ("device_code", &code.device_code),
            ("grant_type", DEVICE_GRANT),
        ]);
        let polling = async {
            loop {
                tokio::time::sleep(self.poll_unit * interval).await;
                let sent = async {
                    let answer = self.call(wreq::Method::POST, &url, None, Some(body.clone())).await?;
                    Ok::<_, ExecError>((answer.status, read_all(answer.body, MAX_ERROR_BODY, false).await?))
                };
                let Ok((status, answer)) = sent.await else {
                    tracing::warn!("copilot: poll request failed (retrying)");
                    continue;
                };
                if (500..600).contains(&status) {
                    tracing::warn!(status, "copilot: poll endpoint unavailable (retrying)");
                    continue;
                }
                let answer: PollAnswer = serde_json::from_slice(&answer).unwrap_or_default();
                if status == 200 && !answer.access_token.is_empty() {
                    return Ok(answer.access_token);
                }
                match answer.error.as_str() {
                    "authorization_pending" => {}
                    "slow_down" => interval += 5,
                    "access_denied" => return Err(failed(403, "copilot: access was denied by user")),
                    "expired_token" => return Err(failed(400, CODE_EXPIRED)),
                    _ if status == 429 => tracing::warn!(status, "copilot: poll rate limited (retrying)"),
                    "" => return Err(failed(502, format!("copilot: unexpected poll answer (HTTP {status})"))),
                    _ => return Err(failed(400, "copilot: GitHub refused the device authorization")),
                }
            }
        };
        tokio::time::timeout(self.poll_unit * code.expires_in, polling)
            .await
            .unwrap_or_else(|_| Err(failed(400, CODE_EXPIRED)))
    }

    /// A new Copilot token for `github_token`.
    pub(crate) async fn exchange(&self, github_token: &str) -> Result<CopilotToken, ExecError> {
        #[derive(Deserialize)]
        struct Answer {
            token: String,
            expires_at: i64,
            endpoints: Option<Endpoints>,
        }
        #[derive(Deserialize)]
        struct Endpoints {
            api: Option<String>,
        }
        let url = format!("{}/copilot_internal/v2/token", self.api);
        let answer: Answer = self
            .json(wreq::Method::GET, &url, Some(github_token), None, "token exchange")
            .await?;
        let expires = DateTime::from_timestamp(answer.expires_at, 0).filter(|at| *at > Utc::now());
        let Some(expires) = expires.filter(|_| !answer.token.is_empty()) else {
            return Err(failed(502, "copilot: token exchange: invalid answer"));
        };
        let named = answer.endpoints.and_then(|endpoints| endpoints.api).unwrap_or_default();
        let Some(api) = api_address(&named, &answer.token) else {
            return Err(failed(502, "copilot: the Copilot API address is not trusted"));
        };
        Ok(CopilotToken {
            value: answer.token,
            expires,
            api,
        })
    }
}

/// Writes the credential of `bundle`, keeping the settings an existing document of the
/// account has and none of its tokens.
pub fn save_login(auth_dir: &Path, bundle: &Bundle, save: Option<&LoginSave>) -> Result<PathBuf, String> {
    let mut metadata = bundle.token.fields();
    for (key, value) in [
        ("type", crate::copilot::PROVIDER),
        ("auth_kind", "oauth"),
        ("refresh_token", bundle.github_token.as_str()),
        ("account_id", bundle.account_id.to_string().as_str()),
        ("login", bundle.login.as_str()),
    ] {
        metadata.insert(key.to_owned(), json!(value));
    }
    let file_name = bundle.file_name();
    let path = auth_dir.join(&file_name);
    crate::login_store::save_login(save, std::slice::from_ref(&path), || {
        crate::devin_auth::save_metadata_file(auth_dir, &file_name, &metadata, crate::copilot::PROVIDER)
    })
}

/// `--copilot-login`: device flow through `requests.proxy-url`, then the credential file
/// in `auth-dir`.
pub async fn login(cfg: &ck_config::Config, no_browser: bool, save: Option<LoginSave>) -> Result<PathBuf, String> {
    let proxy = cfg.proxy_url();
    let client = crate::proxy::GoClients::new(crate::proxy::Hooks::default()).get(&crate::proxy::Proxy::parse(proxy));
    let mut auth = CopilotAuth::new(client);
    if let Some(base) = crate::sign_in::test_provider() {
        auth = auth.with_oauth_host(&base).with_poll_unit(crate::sign_in::TEST_POLL);
    }
    println!("Starting GitHub Copilot authentication...");
    let code = auth.start_device_flow().await.map_err(|e| text(&e))?;
    let url = &code.verification_uri;
    print!("\nTo authenticate, please visit:\n{url}\n\n");
    print!("Then enter this code: {}\n\n", code.user_code);
    if !no_browser && !open_browser(url) {
        tracing::warn!("No browser available; please open the URL manually");
    }
    println!("Waiting for authorization...");
    let bundle = auth.wait_for_authorization(&code).await.map_err(|e| text(&e))?;
    let auth_dir = cfg.auth_dir.clone();
    tokio::task::spawn_blocking(move || save_login(&auth_dir, &bundle, save.as_ref()))
        .await
        .map_err(|_| "copilot: credential publication failed".to_owned())?
}

#[cfg(test)]
#[path = "copilot_auth_tests.rs"]
mod tests;
