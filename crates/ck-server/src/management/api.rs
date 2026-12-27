//! Management API: `/admin/v0` ([`v0`]) with the error format of `/admin` ([`admin`]), and the
//! dashboard's files.
//!
//! An unknown path or an unregistered method on a known path is a 404 that never reaches
//! authentication. Access rules live in [`access`].
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, any, get};
use axum::{Router, middleware};
use ck_config::Config;
use ck_provider::credential::Source;
use ck_provider::credentials;
use serde_json::{Value, json};

use crate::Runtime;
use crate::net::listener::CLOSE_WITHIN;
use crate::routes::public;
use crate::store::config_store::ConfigStore;

mod access;
pub(crate) mod admin;
mod api_call;
mod auth_files;
mod auth_index;
mod configuration;
mod iso_currency;
mod logs;
pub(crate) mod multipart;
mod oauth;
pub mod observability;
mod origin;
mod passkeys;
mod quota_probe;
mod reconcile;
mod session;
mod siwc;
mod streams_stats;
pub(crate) mod v0;
pub use access::cors;
pub use origin::keyless_guard;
#[cfg(test)]
pub(crate) use reconcile::BEFORE_RECONCILE;
pub use v0::{API_VERSION, API_VERSION_HEADER};

pub struct Management {
    pub(crate) rt: Arc<Runtime>,
    /// Where the config lives; every write goes through [`Management::commit_with`].
    pub(crate) config: Arc<ConfigStore>,
    /// The revision and digest of the stored config the runtime last published.
    published: Mutex<(u64, String)>,
    /// Another database connection committed; the watcher must rescan canonical credentials.
    pub(crate) credential_changes: Arc<tokio::sync::Notify>,
    /// Settings actually used to construct the listener and runtime.
    startup: Arc<Config>,
    // ponytail: one lock for config and auth disk operations; split only if management
    // throughput matters. The watcher shares it, preventing stale disk publication.
    pub(crate) disk: Mutex<()>,
    /// Uploaded files no synthesizer claims, kept listed until restart like Go's
    /// fallback auths (see `credentials::upload_fallback`).
    pub(crate) fallbacks: Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Credentials disabled through the status or fields endpoints: Go's in-memory
    /// auth then reports `disabled via management API` until re-enabled.
    pub(crate) disabled_via_api: Mutex<std::collections::BTreeSet<String>>,
    /// When runtime-only credentials were first seen and last changed (Go's
    /// `CreatedAt`/`UpdatedAt` for them; the store keeps no timestamps).
    pub(crate) runtime_seen: Mutex<std::collections::HashMap<String, auth_files::RuntimeSeen>>,
    /// Go net/http clients by proxy for probes.
    pub(crate) clients: ck_provider::proxy::GoClients,
    pub(crate) latest_release_url: std::borrow::Cow<'static, str>,
    pub(crate) update_check_disabled: bool,
    // No task or expiry timer: allocated only after a successful, explicit check.
    // Wall-clock time, so a cached result also expires across sleep or hibernation.
    pub(crate) latest_release: tokio::sync::Mutex<Option<(std::time::SystemTime, String)>>,
    /// Pending and recent management logins (Go `oauthSessionStore`).
    pub(crate) oauth: oauth::Sessions,
    /// Sign-in callbacks without a key, by client address.
    callback_limit: v0::sign_in_callback::CallbackLimit,
    passkeys: passkeys::Passkeys,
    /// Callback forwarders by port (Go `callbackForwarders`).
    pub(crate) forwarders: Mutex<std::collections::HashMap<u16, oauth::Forwarder>>,
    pub(crate) login_base: Option<String>,
    /// Told the state of every management login that has finished.
    #[cfg(test)]
    login_settled: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Every login worker panics on its blocking save task.
    #[cfg(test)]
    pub(crate) login_panic: bool,
    /// Go `Handler.logDir`: resolved once at startup.
    pub(crate) log_dir: PathBuf,
    /// Parses log line timestamps in this zone instead of the local one.
    #[cfg(test)]
    pub(crate) log_zone: logs::Zone,
    access: access::Access,
    configuration_subscription: Mutex<Vec<crate::store::config_store::ConfigurationSubscription>>,
    admission_closed: Mutex<bool>,
    pub(crate) work: tokio_util::task::TaskTracker,
    pub(crate) stopping: tokio_util::sync::CancellationToken,
    pub(crate) transport_stop: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
pub struct Options {
    /// `--password`: accepted from loopback clients only, like Go's local password.
    pub local_password: String,
    /// `-tui -standalone`: the local password alone keeps management on, across
    /// reloads, for loopback clients. Go refuses every request without a configured
    /// secret, so its standalone TUI cannot sign in with a keyless config.
    pub standalone: bool,
    /// Overrides the `CK_MANAGEMENT_PASSWORD` environment variable when set.
    pub management_password: Option<String>,
    /// Overrides [`observability::LATEST_RELEASE_URL`] (tests point it at a local server).
    pub latest_release_url: Option<String>,
    /// Overrides CK_NO_UPDATE_CHECK (tests only).
    pub update_check_disabled: Option<bool>,
    /// One local base URL for every provider's login endpoints (tests only).
    pub login_base: Option<String>,
    /// Receives the state of every management login once its worker has finished,
    /// saved, failed or cancelled.
    #[cfg(test)]
    pub login_settled: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Every management login worker panics on its blocking save task.
    #[cfg(test)]
    pub login_panic: bool,
    /// Overrides the log directory Go resolves at startup (tests only).
    pub log_dir: Option<PathBuf>,
    /// Parses log line timestamps in this zone instead of the local one.
    #[cfg(test)]
    pub log_zone: Option<chrono::FixedOffset>,
}

impl Management {
    pub(crate) fn enter(&self) -> Option<tokio_util::task::task_tracker::TaskTrackerToken> {
        let closed = self.admission_closed.lock().unwrap_or_else(PoisonError::into_inner);
        if *closed { None } else { Some(self.work.token()) }
    }

    pub fn begin_shutdown(&self) {
        let mut closed = self.admission_closed.lock().unwrap_or_else(PoisonError::into_inner);
        *closed = true;
        self.stopping.cancel();
    }

    /// Join accepted requests, login workers, callback connections, blocking saves and
    /// the hourly attempt purge. Once the runtime cuts responses, work still running
    /// `CLOSE_WITHIN` later is left behind: a login's token endpoint may never answer. Such
    /// a login saves nothing afterwards; a save that has started is waited for.
    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.transport_stop.cancel();
        self.work.close();
        let cut = &self.rt.response_cut;
        if cut.run_until_cancelled(self.work.wait()).await.is_none()
            && tokio::time::timeout(CLOSE_WITHIN, self.work.wait()).await.is_err()
        {
            tracing::warn!("shutdown: leaving the management work that did not finish");
            self.oauth.end_pending().await;
        }
    }

    /// Tells a test that the worker of login `sid` has finished.
    pub(crate) fn login_finished(&self, sid: &str) {
        #[cfg(test)]
        if let Some(settled) = &self.login_settled {
            let _ = settled.send(sid.to_owned());
        }
        #[cfg(not(test))]
        let _ = sid;
    }

    pub(crate) fn routes_enabled(&self) -> bool {
        self.access.available()
    }

    /// Checks the key of a connection that stays signed in; the token it gets is cancelled
    /// when the key or its access rules change.
    pub(crate) async fn authenticate_key(
        &self,
        ip: &str,
        local: bool,
        provided: &[u8],
    ) -> Result<tokio_util::sync::CancellationToken, (StatusCode, String)> {
        let _operation = self.enter().ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "configuration service is shutting down".into(),
        ))?;
        let cfg = self.rt.config();
        self.access.authenticate(&cfg, ip, local, provided, &self.work).await?;
        Ok(self.access.connection(&cfg))
    }

    pub fn new(rt: Arc<Runtime>, config: Arc<ConfigStore>) -> Arc<Self> {
        Self::with_options(rt, config, Options::default())
    }

    /// Captures startup-only settings (trusted proxies, environment secret) and
    /// installs the published configuration.
    pub fn with_options(rt: Arc<Runtime>, config: Arc<ConfigStore>, options: Options) -> Arc<Self> {
        let cfg = rt.config();
        let latest_release_url = options
            .latest_release_url
            .clone()
            .map(std::borrow::Cow::Owned)
            .unwrap_or(std::borrow::Cow::Borrowed(observability::LATEST_RELEASE_URL));
        let update_check_disabled = options
            .update_check_disabled
            .unwrap_or_else(|| std::env::var("CK_NO_UPDATE_CHECK").is_ok_and(|v| v == "1"));
        let login_base = options.login_base.clone();
        let log_dir = options
            .log_dir
            .clone()
            .unwrap_or_else(|| crate::observability::logging::resolve_log_dir(&cfg));
        rt.observation
            .get_or_init(|| crate::observability::capture::dispatcher::Dispatcher::new(&cfg));
        #[cfg(test)]
        let (login_settled, login_panic, log_zone) =
            (options.login_settled.clone(), options.login_panic, options.log_zone);
        let access = access::Access::new(&cfg, options);
        rt.usage_queue().configure(access.available(), &cfg);
        let published = config
            .load()
            .ok()
            .filter(|l| l.config.document == cfg.document)
            .map(|l| (l.rev, l.digest))
            .unwrap_or_default();
        let state = Arc::new(Self {
            access,
            configuration_subscription: Mutex::new(Vec::new()),
            admission_closed: Mutex::new(false),
            work: tokio_util::task::TaskTracker::new(),
            stopping: tokio_util::sync::CancellationToken::new(),
            transport_stop: tokio_util::sync::CancellationToken::new(),
            rt,
            config,
            published: Mutex::new(published),
            credential_changes: Arc::default(),
            startup: cfg,
            disk: Mutex::new(()),
            fallbacks: Mutex::default(),
            disabled_via_api: Mutex::default(),
            runtime_seen: Mutex::default(),
            clients: ck_provider::proxy::GoClients::new(ck_provider::proxy::Hooks::default()),
            latest_release_url,
            update_check_disabled,
            latest_release: tokio::sync::Mutex::new(None),
            oauth: oauth::Sessions::default(),
            callback_limit: Default::default(),
            passkeys: Default::default(),
            forwarders: Mutex::default(),
            login_base,
            #[cfg(test)]
            login_settled,
            #[cfg(test)]
            login_panic,
            log_dir,
            #[cfg(test)]
            log_zone,
        });
        state.subscribe_configuration();
        oauth::install_callback_sink(&state);
        access::start_purge(&state);
        state
    }

    /// Credentials always load from SQLite's materialized working folder.
    pub(crate) fn lock_auth_dir(&self, cfg: &mut Config) {
        cfg.auth_dir = self.rt.store().credential_backend().auth_dir();
    }

    /// The config database this server reads and writes.
    pub fn config_store(&self) -> &Arc<ConfigStore> {
        &self.config
    }
}

/// gin `c.JSON` of a `gin.H` map: Go's `json.Marshal` (sorted keys; `<`, `>`, `&`,
/// U+2028 and U+2029 escaped) with the charset parameter.
pub(crate) fn json(status: StatusCode, value: &Value) -> Response {
    json_body(status, crate::http::gojson::sorted(value))
}

/// gin `c.JSON` of a value that holds Go structs: objects keep their insertion order
/// (struct fields as Go declares them; callers insert map levels sorted), strings escaped like `json.Marshal`.
pub(crate) fn json_ordered(status: StatusCode, value: &Value) -> Response {
    let mut out = Vec::new();
    write_ordered(value, &mut out);
    json_body(status, String::from_utf8(out).expect("JSON text is UTF-8"))
}

fn write_ordered(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::String(s) => out.extend(ck_provider::json::quote(s)),
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_ordered(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend(ck_provider::json::quote(key));
                out.push(b':');
                write_ordered(item, out);
            }
            out.push(b'}');
        }
    }
}

fn json_body(status: StatusCode, body: String) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

pub(crate) fn json_error(status: StatusCode, message: &str) -> Response {
    json(status, &json!({"error": message}))
}

/// Go `HTTPStatusFromErrorOr(err, 400)` for a failed body read in the handlers
/// dd7b4334 changed: 413 at `server.max-request-body-bytes` (and at a route's own
/// `DefaultBodyLimit`), else 400.
pub(crate) fn read_status(rejection: &BytesRejection) -> StatusCode {
    if crate::http::body_limit::is_too_large(rejection) || rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn error(code: u16, message: &str) -> Response {
    json_error(StatusCode::from_u16(code).unwrap(), message)
}

/// HEAD and unregistered methods on a known path are answered as an unknown path, without an
/// `Allow` header; starting from `any` keeps axum from adding one.
fn methods() -> MethodRouter<Arc<Management>> {
    // An explicit HEAD keeps axum from answering HEAD with the GET handler.
    any(no_route).head(no_route)
}

/// The 404 of a path or method without a route: `/admin` in its own error format, a path of a
/// client API in that API's, any other with an empty body.
async fn no_route(uri: Uri, headers: HeaderMap) -> Response {
    // The path as sent, as the router matched it.
    if crate::observability::api::is_admin_path(uri.path()) {
        admin::unknown_route()
    } else if crate::observability::api::is_ai_path(uri.path()) {
        crate::http::errors::renderer(&uri, &headers)(404, "This server has no endpoint at this URL.")
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

const DASHBOARD: &str = "the dashboard's own files hold no data, and its sign-in page needs them before a key";

pub fn router(state: Arc<Management>) -> Router {
    let s = &state;
    Router::new()
        .merge(v0::router(s))
        .fallback(no_route)
        .route("/management.html", get(panel).route_layer(public(DASHBOARD)))
        .route("/assets/{*path}", get(panel).route_layer(public(DASHBOARD)))
        .route("/fonts/{*path}", get(panel).route_layer(public(DASHBOARD)))
        .route("/favicon.svg", get(panel).route_layer(public(DASHBOARD)))
        // gin reads management bodies without a size limit (uploads, config writes);
        // they are only read after authentication.
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state.clone(), access::owned))
        .layer(middleware::from_fn(cors))
        .with_state(state)
}

/// Go `liveAuthIndexFromManager`: the index each config-backed credential carries.
pub(super) fn live_auth_indexes(state: &Management) -> std::collections::HashMap<String, String> {
    state
        .rt
        .store()
        .snapshot()
        .iter()
        .filter(|c| matches!(c.source, Source::Config { .. }))
        .map(|c| (c.id.clone(), credentials::auth_index(c)))
        .collect()
}

include!(concat!(env!("OUT_DIR"), "/dashboard.rs"));

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut gzip = None;
    let mut wildcard = false;
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else { continue };
        for coding in value.split(',') {
            let mut parts = coding.split(';');
            let name = parts.next().unwrap_or_default().trim();
            if !name.eq_ignore_ascii_case("gzip") && name != "*" {
                continue;
            }
            let quality = parts
                .filter_map(|part| part.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                .map_or(1.0, |(_, value)| value.trim().parse::<f32>().unwrap_or(0.0));
            let accepted = quality > 0.0 && quality <= 1.0;
            if name == "*" {
                wildcard = accepted;
            } else {
                gzip = Some(accepted);
            }
        }
    }
    gzip.unwrap_or(wildcard)
}

async fn panel(State(state): State<Arc<Management>>, OriginalUri(uri): OriginalUri, headers: HeaderMap) -> Response {
    if state.rt.config().management.disable_control_panel {
        return error(404, "not_found");
    }
    let Some((bytes, mime, gzip)) = dashboard_asset(uri.path()) else {
        return error(404, "not_found");
    };
    let encoded = gzip && accepts_gzip(&headers);
    let body = if gzip && !encoded {
        use tokio::io::AsyncReadExt;
        let mut decoded = Vec::new();
        if async_compression::tokio::bufread::GzipDecoder::new(bytes)
            .read_to_end(&mut decoded)
            .await
            .is_err()
        {
            return error(500, "dashboard_decode_failed");
        }
        Bytes::from(decoded)
    } else {
        Bytes::from_static(bytes)
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-cache"),
            // Another site must not frame the page and have the operator click in it.
            (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response();
    if gzip {
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if encoded {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}
