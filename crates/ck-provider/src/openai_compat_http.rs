//! The HTTP side the OpenAI-compatible and xAI executors share: clients per effective proxy,
//! the send, error bodies and the attempt's capture.

use crate::credential::Credential;
use crate::exec::{CaptureEvent, CaptureSink, ExecError, UpstreamRequest};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::proxy::{GoClients, Hooks, Proxy};

pub(crate) use crate::proxy::{GoHeaders, Upstream};

/// Go standard-transport clients keyed by effective proxy (crate::proxy).
pub(crate) struct Clients(GoClients);

impl Clients {
    pub(crate) fn new(default: wreq::Client) -> Self {
        Self(GoClients::with_default(default))
    }

    pub(crate) fn timed(self) -> Self {
        Self(self.0.timed())
    }

    pub(crate) fn for_credential(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.0.get(&Proxy::effective(credential, cfg))
    }

    /// [`GoClients::download`] through the credential's proxy.
    pub(crate) async fn download(
        &self,
        credential: &Credential,
        cfg: &Config,
        base: &str,
        url: &str,
        refusal: &'static str,
    ) -> Result<Upstream, ExecError> {
        self.0
            .download(&Proxy::effective(credential, cfg), base, url, refusal)
            .await
    }

    /// [`GoClients::taking_for_public`].
    pub(crate) fn taking_for_public(self, address: std::net::IpAddr) -> Self {
        Self(self.0.taking_for_public(address))
    }
}

impl Default for Clients {
    fn default() -> Self {
        Self(GoClients::new(Hooks::default()))
    }
}

/// Go `http.Client.Do` for one POST, redirects included.
pub(crate) async fn send(
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
    body: Bytes,
) -> Result<Upstream, ExecError> {
    crate::proxy::send(client, url, headers, body, None).await
}

/// Go `io.ReadAll` of an error body, bounded, read errors ignored.
pub(crate) async fn read_error_body(upstream: Upstream) -> (u16, HeaderMap, Bytes) {
    let status = upstream.status;
    let headers = upstream.headers.clone();
    let body = crate::proxy::read_all(upstream.body, crate::proxy::MAX_ERROR_BODY, true)
        .await
        .unwrap_or_default();
    (status, headers, body)
}

// --- upstream request capture (helps/logging_helpers.go) --------------------------------

/// Response headers as Go's `http.Header`: canonical names, every value in order.
pub(crate) fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                crate::proxy::canonical_header(name.as_str()),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// One physical upstream HTTP attempt's capture: `RecordAPIRequest` just before the
/// send, then `RecordAPIResponseMetadata`, `AppendAPIResponseChunk` and
/// `RecordAPIResponseError` at Go's sites. A no-op without an observer.
#[derive(Clone, Default)]
pub(crate) struct Capture(CaptureSink);

impl Capture {
    /// `RecordAPIRequest` into `sink` with the selected account's identity, as Go's call
    /// sites fill it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on(
        sink: CaptureSink,
        credential: &Credential,
        provider: &str,
        url: &str,
        method: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Self {
        if sink.enabled() {
            let (auth_type, auth_value) = crate::registry::dynamic::account_info(credential);
            sink.record(CaptureEvent::Request(UpstreamRequest {
                url,
                method,
                headers,
                body,
                provider,
                auth_id: &credential.id,
                auth_label: &credential.label,
                auth_type,
                auth_value: &auth_value,
            }));
        }
        Self(sink)
    }

    /// `RecordAPIResponseMetadata`.
    pub(crate) fn metadata(&self, status: u16, headers: &HeaderMap) {
        if self.0.enabled() {
            self.0
                .record(CaptureEvent::ResponseMetadata(status, &header_pairs(headers)));
        }
    }

    /// `AppendAPIResponseChunk`.
    pub(crate) fn chunk(&self, bytes: &[u8]) {
        self.0.record(CaptureEvent::ResponseChunk(bytes));
    }

    /// `RecordAPIResponseError`.
    pub(crate) fn error(&self, error: &ExecError) {
        if self.0.enabled() {
            self.0
                .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
        }
    }

    /// The outcome of the send: response metadata, or the transport error.
    pub(crate) fn sent(&self, result: &Result<Upstream, ExecError>) {
        match result {
            Ok(upstream) => self.metadata(upstream.status, &upstream.headers),
            Err(error) => self.error(error),
        }
    }

    /// Raw reads: each chunk, and a read error.
    pub(crate) fn stream(
        &self,
        stream: futures_util::stream::BoxStream<'static, Result<Bytes, ExecError>>,
    ) -> futures_util::stream::BoxStream<'static, Result<Bytes, ExecError>> {
        if !self.0.enabled() {
            return stream;
        }
        let capture = self.clone();
        stream
            .inspect(move |item| match item {
                Ok(chunk) => capture.chunk(chunk),
                Err(error) => capture.error(error),
            })
            .boxed()
    }
}
