//! Upstream executors. One module per provider; each owns its wire format, auth headers
//! and HTTP client profile. [`Executors`] dispatches on `Credential::provider`.
//!
//! Each call gets the config snapshot current when the request started, so a hot reload
//! never changes behaviour halfway through one execution.
//!
//! Credential preparation (token refresh, device identity creation) is a two-step
//! contract so the runtime can single-flight it: [`Executors::readiness`] is a cheap
//! check, and [`Executors::prepare`] does the work and returns a [`MetadataPatch`] that
//! the runtime commits. Executors never write credential files themselves.
//!
//! [`Readiness`] separates the two reasons Go prepares a credential. Requests block only
//! on [`Readiness::PrepareNow`] (Go `RequestAuthPreparer`: Claude identity, Meta API-key
//! mint, Antigravity project ID; also an Antigravity token inside five minutes of
//! expiry, which Go's executor refreshes inline). Token refresh is
//! [`Readiness::RefreshSoon`]: the
//! background loop refreshes inside the provider's refresh lead while requests keep
//! using the current token, and an upstream 401 triggers one refresh-and-retry (Go
//! `tryRefreshAfterUnauthorized`). An already expired token is still `RefreshSoon`:
//! Go sends it and recovers on 401.
use crate::{
    aistudio, antigravity, claude, codex, codex_siwc, copilot, devin, exec_session, gemini, gemini_exec,
    gemini_interactions_exec, kimi, meta, oauth, openai_compat, pipeline, quota_signals, types, vertex, xai, xai_media,
    xai_ws,
};

use crate::credential::{AccountId, Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use ck_config::Config;
use ck_quota::upstream::Windows;

pub use xai_media::JobBinding;
use xai_media::JobKind;

/// The `alt` marker the deferred Chat route puts on a poll (X11).
pub(crate) const DEFERRED_CHAT_POLL: &str = "chat/deferred-completion";

/// The upstream-socket half of one Responses WebSocket turn ([`Executors::start_turn`]).
pub enum TurnCancel {
    Codex(codex::TurnControl),
    Xai(xai_ws::Cancel),
}

impl TurnCancel {
    /// The client went away with the turn in flight ([`exec_session::CancelTurn::cancel`]).
    pub async fn cancel(&self) {
        use exec_session::CancelTurn;
        match self {
            Self::Codex(control) => control.cancel().await,
            Self::Xai(cancel) => cancel.cancel().await,
        }
    }

    /// The turn ends without its terminal event ([`exec_session::CancelTurn::close`]).
    pub fn close(self) {
        use exec_session::CancelTurn;
        match self {
            Self::Codex(control) => control.close(),
            Self::Xai(cancel) => cancel.close(),
        }
    }
}

/// What a credential needs before or around use. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Usable as is; nothing to refresh.
    Ready,
    /// Usable now; the background refresh loop should prepare it.
    RefreshSoon,
    /// Unusable until prepared; requests wait on the single-flighted preparation.
    PrepareNow,
}

pub struct Executors {
    pub claude: claude::ClaudeExecutor,
    pub codex: codex::CodexExecutor,
    /// Device-login providers (Kimi, Meta, Devin, Copilot). `Default` builds production clients.
    pub devices: DeviceExecutors,
    /// API-key upstreams speaking OpenAI wire formats (OpenAI-compatible providers, xAI).
    pub openai: OpenAIExecutors,
    /// Google-family providers (Gemini API keys, native Interactions keys).
    pub google: GoogleExecutors,
}

/// Google-family executors, grouped like [`DeviceExecutors`].
#[derive(Default)]
pub struct GoogleExecutors {
    /// `gemini` and `gemini-interactions` API keys.
    pub gemini: gemini::GeminiExecutor,
    /// `vertex` service accounts and API keys.
    pub vertex: vertex::VertexExecutor,
    /// `aistudio` sessions on the `/v1/ws` relay, which the server route shares.
    pub aistudio: aistudio::AiStudioExecutor,
    /// `antigravity` OAuth credentials.
    pub antigravity: antigravity::AntigravityExecutor,
}

/// OpenAI-wire executors, grouped like [`DeviceExecutors`].
#[derive(Default)]
pub struct OpenAIExecutors {
    pub compat: openai_compat::OpenAICompatExecutor,
    pub xai: xai::XaiExecutor,
}

/// Executors for the device-login providers, grouped so adding one does not touch every
/// [`Executors`] construction site.
#[derive(Default)]
pub struct DeviceExecutors {
    pub kimi: kimi::KimiExecutor,
    pub meta: meta::MetaExecutor,
    pub devin: devin::DevinExecutor,
    pub copilot: copilot::CopilotExecutor,
}

/// The execution contract's selector. Each provider has an arm in `destination`, `refence` and
/// `start`, calling `pipeline` with its `Execute` implementation; `destination` answers `None`
/// for a provider that has none.
impl Executors {
    pub fn destination(&self, attempt: &types::Attempt<'_>) -> Option<&'static str> {
        match attempt.credential.provider.as_str() {
            "codex" => Some(pipeline::destination(&self.codex, attempt)),
            "claude" => Some(pipeline::destination(&self.claude, attempt)),
            p if openai_compat::handles(p) => Some(pipeline::destination(&self.openai.compat, attempt)),
            gemini_exec::PROVIDER => Some(pipeline::destination(&self.google.gemini, attempt)),
            gemini_interactions_exec::PROVIDER => Some(pipeline::destination(
                &gemini_interactions_exec::GeminiInteractions(&self.google.gemini),
                attempt,
            )),
            xai::PROVIDER => Some(pipeline::destination(&self.openai.xai, attempt)),
            meta::PROVIDER => Some(pipeline::destination(&self.devices.meta, attempt)),
            devin::PROVIDER => Some(pipeline::destination(&self.devices.devin, attempt)),
            copilot::PROVIDER => Some(pipeline::destination(&self.devices.copilot, attempt)),
            p if vertex::handles(p) => Some(pipeline::destination(&self.google.vertex, attempt)),
            p if kimi::PROVIDERS.contains(&p) => Some(pipeline::destination(
                &crate::kimi_exec::Contract(&self.devices.kimi, &self.claude),
                attempt,
            )),
            antigravity::PROVIDER => Some(pipeline::destination(&self.google.antigravity, attempt)),
            p if aistudio::handles(p) => Some(pipeline::destination(&self.google.aistudio, attempt)),
            _ => None,
        }
    }

    /// Prepares Responses compaction before the attempt is fenced for its upstream protocol.
    pub fn prepare_compaction(
        &self,
        owner: &mut ck_stream::Writer,
        request: &mut crate::codec::OwnedRequest,
        credential: &crate::credential::Credential,
        model: &str,
    ) -> crate::codec::Result<bool> {
        use crate::responses_compaction::request::{self as compaction, Route};

        let route = match credential.provider.as_str() {
            gemini_exec::PROVIDER => Route::Gemini,
            meta::PROVIDER => Route::Summary { native_items: false },
            "claude"
                if credential
                    .attributes
                    .get("auth_kind")
                    .is_some_and(|kind| kind == "apikey")
                    && credential
                        .attributes
                        .get("api_key")
                        .is_some_and(|key| !key.trim().is_empty() && !key.contains("sk-ant-oat"))
                    && !crate::tokens::first_party(self.claude.base_url_for(credential)) =>
            {
                Route::Summary {
                    native_items: !openai_compat::deepseek_host(self.claude.base_url_for(credential)),
                }
            }
            "claude" if claude::ClaudeExecutor::supports_compaction(model) => Route::Claude,
            "claude" => Route::Summary { native_items: true },
            // There is no preflight signal for relay compaction. Only a known unsupported host
            // bypasses the native request.
            provider
                if openai_compat::handles(provider)
                    && credential
                        .attributes
                        .get("base_url")
                        .is_some_and(|base| openai_compat::deepseek_host(base.trim())) =>
            {
                Route::Summary { native_items: false }
            }
            _ => Route::Native,
        };
        compaction::prepare(owner, request, route)
    }

    /// Re-fences the client view for this attempt's destination (the
    /// server closes the client fence against `ClientCapability` first).
    pub fn refence<'a>(
        &self,
        attempt: &types::Attempt<'_>,
        view: crate::codec::RequestView<'a>,
    ) -> crate::codec::Result<crate::codec::ValidatedRequest<'a>> {
        self.refence_client(attempt, view, &[])
    }

    /// Re-fences a request with its original body available for native passthrough detection.
    pub fn refence_client<'a>(
        &self,
        attempt: &types::Attempt<'_>,
        view: crate::codec::RequestView<'a>,
        original: &[u8],
    ) -> crate::codec::Result<crate::codec::ValidatedRequest<'a>> {
        if attempt.credential.provider != "claude"
            && crate::codec::anthropic::request_schema::has_native_json_object(view.document)?
        {
            return Err(crate::codec::Error::UnsupportedClientFormat);
        }
        match attempt.credential.provider.as_str() {
            "codex" => pipeline::refence(&self.codex, attempt, view),
            "claude" => self.claude.refence(attempt, view, original),
            p if openai_compat::handles(p) => pipeline::refence(&self.openai.compat, attempt, view),
            gemini_exec::PROVIDER => pipeline::refence(&self.google.gemini, attempt, view),
            gemini_interactions_exec::PROVIDER => pipeline::refence(
                &gemini_interactions_exec::GeminiInteractions(&self.google.gemini),
                attempt,
                view,
            ),
            xai::PROVIDER => pipeline::refence(&self.openai.xai, attempt, view),
            meta::PROVIDER => pipeline::refence(&self.devices.meta, attempt, view),
            devin::PROVIDER => pipeline::refence(&self.devices.devin, attempt, view),
            copilot::PROVIDER => pipeline::refence(&self.devices.copilot, attempt, view),
            p if vertex::handles(p) => pipeline::refence(&self.google.vertex, attempt, view),
            p if kimi::PROVIDERS.contains(&p) => pipeline::refence(
                &crate::kimi_exec::Contract(&self.devices.kimi, &self.claude),
                attempt,
                view,
            ),
            antigravity::PROVIDER => pipeline::refence(&self.google.antigravity, attempt, view),
            p if aistudio::handles(p) => pipeline::refence(&self.google.aistudio, attempt, view),
            _ => Err(crate::codec::Error::Destination),
        }
    }

    /// Runs the operation in the request view and starts the producer on `response`, a
    /// stream created with `Store::create_dependent(upload)`; `readers` read `response` from
    /// its start.
    pub async fn start(
        &self,
        attempt: &types::Attempt<'_>,
        request: &mut types::Request<'_>,
        upload: &mut ck_stream::Writer,
        mut response: ck_stream::Writer,
        readers: types::ResponseReaders,
    ) -> Result<pipeline::Started, ExecError> {
        match attempt.credential.provider.as_str() {
            "codex" => pipeline::start(&self.codex, attempt, request, upload, response, readers).await,
            "claude" => pipeline::start(&self.claude, attempt, request, upload, response, readers).await,
            p if openai_compat::handles(p) => {
                pipeline::start(&self.openai.compat, attempt, request, upload, response, readers).await
            }
            gemini_exec::PROVIDER => {
                pipeline::start(&self.google.gemini, attempt, request, upload, response, readers).await
            }
            gemini_interactions_exec::PROVIDER => {
                let executor = gemini_interactions_exec::GeminiInteractions(&self.google.gemini);
                pipeline::start(&executor, attempt, request, upload, response, readers).await
            }
            xai::PROVIDER => pipeline::start(&self.openai.xai, attempt, request, upload, response, readers).await,
            meta::PROVIDER => pipeline::start(&self.devices.meta, attempt, request, upload, response, readers).await,
            devin::PROVIDER => pipeline::start(&self.devices.devin, attempt, request, upload, response, readers).await,
            copilot::PROVIDER => {
                pipeline::start(&self.devices.copilot, attempt, request, upload, response, readers).await
            }
            p if vertex::handles(p) => {
                pipeline::start(&self.google.vertex, attempt, request, upload, response, readers).await
            }
            p if kimi::PROVIDERS.contains(&p) => {
                pipeline::start(
                    &crate::kimi_exec::Contract(&self.devices.kimi, &self.claude),
                    attempt,
                    request,
                    upload,
                    response,
                    readers,
                )
                .await
            }
            antigravity::PROVIDER => {
                pipeline::start(&self.google.antigravity, attempt, request, upload, response, readers).await
            }
            p if aistudio::handles(p) => {
                pipeline::start(&self.google.aistudio, attempt, request, upload, response, readers).await
            }
            provider => {
                response.finish(ck_stream::Terminal::Gone);
                Err(no_executor(provider))
            }
        }
    }
}

impl Executors {
    /// Whether [`Executors::start_turn`] runs a turn of `credential` on an upstream socket, which
    /// also takes a warm-up.
    pub fn upstream_socket(credential: &Credential) -> bool {
        match credential.provider.as_str() {
            "codex" => codex::CodexExecutor::upstream_websocket(credential),
            xai::PROVIDER => xai_ws::websockets_enabled(credential),
            _ => false,
        }
    }

    /// [`Executors::start`] for one Responses WebSocket turn whose execution session is its
    /// connection. A Codex or xAI credential with `websockets` runs it on its upstream socket
    /// ([`exec_session::Turns`]) and returns that transport's cancel; any other, or a Codex turn whose
    /// upgrade the upstream refused with 426, runs it as an ordinary attempt, which its response
    /// stream's cancel stops. A warm-up fails with that 426 instead.
    pub async fn start_turn(
        &self,
        attempt: &types::Attempt<'_>,
        request: &mut types::Request<'_>,
        upload: &mut ck_stream::Writer,
        response: ck_stream::Writer,
        readers: types::ResponseReaders,
    ) -> Result<(pipeline::Started, Option<TurnCancel>), ExecError> {
        let credential = attempt.credential;
        match credential.provider.as_str() {
            "codex" if codex::CodexExecutor::upstream_websocket(credential) => {
                let (started, cancel) =
                    pipeline::start_turn(&self.codex, attempt, request, upload, response, readers).await?;
                Ok((started, cancel.map(TurnCancel::Codex)))
            }
            xai::PROVIDER if xai_ws::websockets_enabled(credential) => {
                let (started, cancel) =
                    pipeline::start_turn(&self.openai.xai, attempt, request, upload, response, readers).await?;
                Ok((started, cancel.map(TurnCancel::Xai)))
            }
            _ => Ok((self.start(attempt, request, upload, response, readers).await?, None)),
        }
    }

    /// Where `caller`'s video job `job` is polled: the credential and model it was created on
    /// `None` when the job is another caller's, expired or unknown.
    pub fn video_binding(&self, caller: &crate::exec::Caller, job: &str) -> Option<JobBinding> {
        self.openai.xai.jobs.binding(caller, JobKind::Video, job)
    }

    /// The video job refusal used when the listener cannot pin a poll before dispatch.
    pub fn video_not_found(&self, job: &str) -> ExecError {
        crate::xai_media::unknown_job(JobKind::Video, job)
    }

    /// Where `caller`'s deferred image job `job` is polled, as [`Executors::video_binding`] finds
    /// a video job's.
    pub fn image_binding(&self, caller: &crate::exec::Caller, job: &str) -> Option<JobBinding> {
        self.openai.xai.jobs.binding(caller, JobKind::Image, job)
    }

    /// The image job refusal used when the listener cannot pin a poll before dispatch.
    pub fn image_not_found(&self, job: &str) -> ExecError {
        crate::xai_media::unknown_job(JobKind::Image, job)
    }

    /// Where `caller`'s deferred Chat job `job` is polled, as [`Executors::video_binding`]
    /// finds a video job's.
    pub fn chat_binding(&self, caller: &crate::exec::Caller, job: &str) -> Option<JobBinding> {
        self.openai.xai.jobs.binding(caller, JobKind::Chat, job)
    }

    /// Releases everything executors hold for session `id`.
    pub fn close_session(&self, id: &str) {
        self.codex.close_session(id);
        self.openai.xai.close_session(id);
    }

    /// Go `CloseCodexWebsocketSessionsForAuthID` and `CloseXAIWebsocketSessionsForAuthID`
    /// for the credential store: given a removed credential's id, ends only the upstream
    /// WebSocket sessions that credential serves.
    pub fn credential_session_closer(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let codex = self.codex.ws.clone();
        let xai = self.openai.xai.ws.clone();
        move |id| {
            codex.close_credential(id);
            xai.close_credential(id);
        }
    }

    /// Whether an executor serves this provider. Credentials of other providers never
    /// enter selection (Go skips auths whose executor is not registered).
    pub fn supports(&self, provider: &str) -> bool {
        matches!(
            provider,
            "claude" | "codex" | meta::PROVIDER | xai::PROVIDER | devin::PROVIDER | copilot::PROVIDER
        ) || kimi::PROVIDERS.contains(&provider)
            || openai_compat::handles(provider)
            || gemini::handles(provider)
            || vertex::handles(provider)
            || aistudio::handles(provider)
            || antigravity::handles(provider)
    }

    /// Whether this sign-in has an input for renewal, independent of whether it is due.
    /// Request preparation can also fetch identity or account details without renewing a token.
    pub fn can_renew(credential: &Credential) -> bool {
        let filled = |token: &str| !token.trim().is_empty();
        let has_token = || credential.str("refresh_token").is_some_and(filled);
        match credential.provider.as_str() {
            "claude" => filled(oauth::refresh_token(credential)),
            "codex" => has_token() || codex_siwc::refresh_due(credential, chrono::Utc::now()).is_some(),
            meta::PROVIDER => meta::dca_token(credential).is_some(),
            xai::PROVIDER => !crate::xai_auth::metadata_string(credential, "refresh_token").is_empty(),
            copilot::PROVIDER | antigravity::PROVIDER => has_token(),
            p if kimi::PROVIDERS.contains(&p) => has_token(),
            _ => false,
        }
    }

    /// Go `authHasRefreshCredential`: whether an upstream 401 on `credential` should be
    /// followed by one forced [`Self::prepare`] and a retry (Go
    /// `tryRefreshAfterUnauthorized`). A refresh token qualifies for every provider;
    /// Meta re-mints its API key from its device token. Providers that recover from a
    /// 401 another way add an arm here.
    pub fn has_refresh_credential(&self, credential: &Credential) -> bool {
        let filled = |v: Option<&str>| v.is_some_and(|v| !v.trim().is_empty());
        if filled(credential.str("refresh_token")) || filled(credential.str("refreshToken")) {
            return true;
        }
        // Go `CodexSIWCNeedsRefresh`'s hasRefresh: a `siwc` refresh token and client ID.
        // ponytail: Go asks it of every provider; Codex only until the Claude replay.
        if credential.provider == "codex" && codex_siwc::refresh_due(credential, chrono::Utc::now()).is_some() {
            return true;
        }
        credential.provider.trim().eq_ignore_ascii_case("meta")
            && (filled(credential.str("dca_token"))
                || filled(credential.attributes.get("dca_token").map(String::as_str)))
    }

    /// The usage windows last observed for `credential`, which `soonest-reset` ranks by.
    pub fn windows(&self, credential: &Credential) -> Windows {
        let provider = credential.provider.trim().to_ascii_lowercase();
        let account = AccountId::of(credential);
        let snapshot = match provider.as_str() {
            "claude" => self.claude.quota().snapshot(&account),
            "codex" => self.codex.quota().snapshot(&account),
            _ => None,
        };
        snapshot.map_or_else(Windows::default, |s| {
            quota_signals::observed(&provider, &s.signals, s.observed_at, std::time::SystemTime::now())
        })
    }

    /// What the last quota report of `credential`'s account says is left at `now`, with the time
    /// of the report; `None` when it says nothing any more, or none came.
    pub fn quota_left(
        &self,
        credential: &Credential,
        now: std::time::SystemTime,
    ) -> Option<(std::time::SystemTime, Vec<quota_signals::Left>)> {
        let provider = credential.provider.trim().to_ascii_lowercase();
        let account = AccountId::of(credential);
        let report = match provider.as_str() {
            "claude" => self.claude.quota().snapshot(&account),
            "codex" => self.codex.quota().snapshot(&account),
            devin::PROVIDER => self.devices.devin.quota(&account),
            _ => None,
        }?;
        let left = quota_signals::left(&provider, &report.signals, report.observed_at, now);
        (!left.is_empty()).then_some((report.observed_at, left))
    }

    /// Whether `credential` needs preparation, and whether requests must wait for it.
    /// Must be cheap and side-effect free. Providers without request-time preparation
    /// report `RefreshSoon` whenever `needs_prepare` holds.
    pub fn readiness(&self, credential: &Credential, cfg: &Config) -> Readiness {
        if !self.needs_prepare(credential, cfg) {
            return Readiness::Ready;
        }
        match credential.provider.as_str() {
            "claude" if oauth::needs_identity(credential) => Readiness::PrepareNow,
            meta::PROVIDER if self.devices.meta.must_mint(credential) => Readiness::PrepareNow,
            antigravity::PROVIDER if self.google.antigravity.must_prepare(credential) => Readiness::PrepareNow,
            _ => Readiness::RefreshSoon,
        }
    }

    /// Whether `credential` needs any preparation (`readiness` is not `Ready`). Must be
    /// cheap and side-effect free. Providers implement this; the runtime reads
    /// [`Self::readiness`].
    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    /// [`Self::needs_prepare`] as of `now`. Once true it stays true as time passes until
    /// the credential is prepared: every provider compares an expiry or a last refresh
    /// with the clock.
    pub fn needs_prepare_at(&self, credential: &Credential, cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        match credential.provider.as_str() {
            "claude" => self.claude.needs_prepare_at(credential, cfg, now),
            "codex" => self.codex.needs_prepare_at(credential, cfg, now),
            p if kimi::PROVIDERS.contains(&p) => self.devices.kimi.needs_prepare_at(credential, cfg, now),
            meta::PROVIDER => self.devices.meta.needs_prepare_at(credential, cfg, now),
            xai::PROVIDER => self.openai.xai.needs_prepare_at(credential, cfg, now),
            devin::PROVIDER => self.devices.devin.needs_prepare_at(credential, cfg, now),
            copilot::PROVIDER => self.devices.copilot.needs_prepare_at(credential, cfg, now),
            antigravity::PROVIDER => self.google.antigravity.needs_prepare_at(credential, cfg, now),
            _ => false,
        }
    }

    /// The earliest time within `horizon` of `now` at which `credential` needs
    /// preparation (`now` if it already does), to one second. Bisects
    /// [`Self::needs_prepare_at`], so every provider's own rule decides; about a dozen
    /// cheap evaluations for a credential that comes due inside the horizon, one for
    /// the rest.
    pub fn prepare_due(
        &self,
        credential: &Credential,
        cfg: &Config,
        now: chrono::DateTime<chrono::Utc>,
        horizon: chrono::Duration,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        if self.needs_prepare_at(credential, cfg, now) {
            return Some(now);
        }
        let (mut lo, mut hi) = (now, now + horizon);
        if !self.needs_prepare_at(credential, cfg, hi) {
            return None;
        }
        while hi - lo > chrono::Duration::seconds(1) {
            let mid = lo + (hi - lo) / 2;
            if self.needs_prepare_at(credential, cfg, mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some(hi)
    }

    /// [`Self::prepare`] for a credential whose access token an upstream rejected, or a
    /// management refresh: Codex refreshes even when not due (Go marks the token rejected
    /// or forces the refresh). Other providers prepare as usual; most of them (Claude
    /// once its identity is known, Kimi, Meta, Devin) refresh whenever asked.
    pub async fn prepare_forced(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.refresh_now(credential, cfg).await,
            _ => self.prepare(credential, cfg).await,
        }
    }

    /// [`Self::prepare_forced`] for a management refresh (Go `IsForceRefreshContext`):
    /// Codex refreshes every token partition that can refresh.
    pub async fn prepare_management(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "codex" => self.codex.refresh_all(credential, cfg).await,
            _ => self.prepare_forced(credential, cfg).await,
        }
    }

    /// Prepares `credential` and returns the metadata change to commit.
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        match credential.provider.as_str() {
            "claude" => self.claude.prepare(credential, cfg).await,
            "codex" => self.codex.prepare(credential, cfg).await,
            p if kimi::PROVIDERS.contains(&p) => self.devices.kimi.prepare(credential, cfg).await,
            meta::PROVIDER => self.devices.meta.prepare(credential, cfg).await,
            xai::PROVIDER => self.openai.xai.prepare(credential, cfg).await,
            devin::PROVIDER => self.devices.devin.prepare(credential, cfg).await,
            copilot::PROVIDER => self.devices.copilot.prepare(credential, cfg).await,
            antigravity::PROVIDER => self.google.antigravity.prepare(credential, cfg).await,
            other => Err(no_executor(other)),
        }
    }
}

/// The failure of a call no executor of `provider` serves; it fails over to another credential.
fn no_executor(provider: &str) -> ExecError {
    ExecError::local(
        500,
        FailureScope::Credential,
        format!("no executor for provider {provider:?}"),
    )
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
mod readiness_tests;
