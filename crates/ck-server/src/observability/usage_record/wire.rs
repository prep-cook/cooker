use ck_provider::usage_snapshot::Dimension;

use super::detail::{Breakdown, Detail, Quality};

#[derive(Clone, Default)]
pub(super) struct Client {
    pub client_ip: String,
    pub resolved_client_ip: String,
    pub x_forwarded_for: String,
    pub user_agent: String,
    /// The bound canonical session (Go `syncMetadataSessionToContext`).
    pub session_id: String,
    pub parent_session_id: String,
    pub is_fork: bool,
    /// Go `NodeKind` and `IsCompaction`: set only by an LCP pick (`fork`, `compaction`).
    pub node_kind: String,
    pub is_compaction: bool,
    /// Where `session_id` came from (`crate::scheduling::session::Session::source`), or `lcp` for an
    /// LCP pick's session. Not in Go.
    pub session_source: &'static str,
    pub request_id: String,
    /// `METHOD /route/template`.
    pub endpoint: String,
    /// The matched client key (Go gin `userApiKey`).
    pub api_key: String,
    /// The access provider that accepted it (Go gin `accessProvider`, 37fe2608).
    pub access_provider: String,
}

/// One attempt's record before Go's queue normalization (Go `usage.Record` as the
/// executor's reporter builds it).
#[derive(Clone, Default)]
pub(super) struct Record {
    /// RFC 3339 with nanoseconds, Go `time.Time` JSON.
    pub timestamp: String,
    pub latency_ms: i64,
    pub ttft_ms: i64,
    pub execution_id: String,
    pub provider: String,
    pub executor_type: String,
    pub model: String,
    pub alias: String,
    pub source: String,
    pub auth_index: String,
    pub access_token_sha256: String,
    pub auth_type: String,
    pub reasoning_effort: String,
    pub service_tier: String,
    pub generate: bool,
    pub stream: bool,
    pub failed: bool,
    pub fail_status: i64,
    pub fail_body: String,
    pub detail: Detail,
    pub response_model: String,
    /// Upstream response headers, names as received.
    pub response_headers: Vec<(String, Vec<String>)>,
    /// [`prompt_prefix`] of the client request; empty when it has none. Not in Go.
    pub prompt_prefix_hash: String,
    pub claude_cache: Option<ck_provider::exec::ClaudeCacheTelemetry>,
    /// The usage scope of a record that is not the attempt's own (`tool:<model>`, `job:<id>`,
    /// an upstream response); empty for the attempt's. Not in Go.
    pub usage_scope: String,
    /// Present only for additional telemetry-only records that Go omits.
    pub usage_observed: Option<bool>,
    pub timings: Timings,
    pub attempt: u32,
    pub target: String,
    pub selection: &'static str,
    pub control_ref: Option<String>,
}

/// Where an attempt's time went, in milliseconds from when the server accepted the
/// client request, and the bytes it moved. Not in Go's record: cooker adds these
/// fields, and leaves out each one it did not see. The
/// upstream stages come from the shared HTTP client ([`ck_provider::exec::UpstreamStage`]),
/// which the Claude executor times; other executors leave them out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Timings {
    /// The client request body was read to its end.
    pub client_body_received_ms: Option<i64>,
    /// The upstream request was about to be sent.
    pub upstream_started_ms: Option<i64>,
    /// The upstream client had a connection and started writing the request.
    pub upstream_connected_ms: Option<i64>,
    /// `true`: the upstream request went out on a pooled connection. Left out when a
    /// connection was dialled while it waited: the client may still have used a pooled
    /// one that came free first, and does not say which.
    pub upstream_connection_reused: Option<bool>,
    /// The upstream client took the last of the request body into its write buffer.
    /// Handed over, not acknowledged: the client's buffer (it takes another piece below
    /// 408 KiB, so under 472 KiB) and the kernel's socket buffer may still hold the end
    /// of the body.
    pub upstream_body_sent_ms: Option<i64>,
    /// The upstream response head arrived.
    pub upstream_headers_ms: Option<i64>,
    /// The first upstream response body bytes arrived.
    pub upstream_first_byte_ms: Option<i64>,
    /// The request's first response bytes, a keep-alive included, were handed to the
    /// client's connection before the record was published: a stream's first event, or
    /// a keep-alive sent while a buffered response waited.
    pub client_first_byte_ms: Option<i64>,
    /// The client request body, as received.
    pub client_request_bytes: Option<i64>,
    /// The upstream request body of the last hop: its size once handed over, 0 for a
    /// hop without one (a redirect followed as a GET).
    pub upstream_request_bytes: Option<i64>,
    /// The upstream response body, as received (before any content decoding).
    pub upstream_response_bytes: Option<i64>,
}

impl Timings {
    /// The fields after Go's: a `timings` object and the byte counts.
    fn write(&self, w: &mut Writer) {
        let stages = [
            ("client_body_received_ms", self.client_body_received_ms),
            ("upstream_started_ms", self.upstream_started_ms),
            ("upstream_connected_ms", self.upstream_connected_ms),
            ("upstream_body_sent_ms", self.upstream_body_sent_ms),
            ("upstream_headers_ms", self.upstream_headers_ms),
            ("upstream_first_byte_ms", self.upstream_first_byte_ms),
            ("client_first_byte_ms", self.client_first_byte_ms),
        ];
        if stages.iter().any(|(_, v)| v.is_some()) || self.upstream_connection_reused.is_some() {
            w.object("timings", |t| {
                for (key, value) in stages {
                    if let Some(value) = value {
                        t.int(key, value);
                    }
                }
                if let Some(reused) = self.upstream_connection_reused {
                    t.bool("upstream_connection_reused", reused);
                }
            });
        }
        for (key, value) in [
            ("client_request_bytes", self.client_request_bytes),
            ("upstream_request_bytes", self.upstream_request_bytes),
            ("upstream_response_bytes", self.upstream_response_bytes),
        ] {
            if let Some(value) = value {
                w.int(key, value);
            }
        }
    }
}

struct Writer(Vec<u8>, bool);

impl Writer {
    fn key(&mut self, k: &str) {
        if self.1 {
            self.0.push(b',');
        }
        self.1 = true;
        ck_provider::json::marshal_str(&mut self.0, k.as_bytes(), true);
        self.0.push(b':');
    }
    fn str(&mut self, k: &str, v: &str) {
        self.key(k);
        ck_provider::json::marshal_str(&mut self.0, v.as_bytes(), true);
    }
    fn opt_str(&mut self, k: &str, v: &str) {
        if !v.is_empty() {
            self.str(k, v);
        }
    }
    fn int(&mut self, k: &str, v: i64) {
        use std::io::Write;
        self.key(k);
        // Straight into the record: no string per number.
        let _ = write!(self.0, "{v}");
    }
    /// `v` is a JSON number literal both usage readers validated.
    fn number(&mut self, k: &str, v: &str) {
        self.key(k);
        self.0.extend_from_slice(v.as_bytes());
    }
    fn uint(&mut self, k: &str, v: u64) {
        use std::io::Write;
        self.key(k);
        let _ = write!(self.0, "{v}");
    }
    fn bool(&mut self, k: &str, v: bool) {
        self.key(k);
        self.0.extend_from_slice(if v { b"true" } else { b"false" });
    }
    fn object(&mut self, k: &str, f: impl FnOnce(&mut Writer)) {
        self.key(k);
        let mut inner = Writer(std::mem::take(&mut self.0), false);
        inner.0.push(b'{');
        f(&mut inner);
        inner.0.push(b'}');
        self.0 = inner.0;
    }
}

/// Go `isHierarchyParent` is irrelevant here: `HandleUsage` restores the client
/// metadata's parent whenever the reporter dropped it.
fn sessions(client: &Client) -> (String, String) {
    let session = ck_provider::session::normalize_to_canonical_uuid(&client.session_id);
    let mut parent = ck_provider::session::normalize_to_canonical_uuid(&client.parent_session_id);
    if session.is_empty() || session == parent {
        parent.clear();
    }
    (session, parent)
}

/// Go `usage.IsNativeAccessProvider`: CPA's own client-key providers.
fn is_native_access_provider(provider: &str) -> bool {
    use ck_config::gostr::GoStr;
    let provider = provider.trim();
    provider.go_eq_fold("config-inline") || provider.go_eq_fold("config-api-key")
}

/// The record's `dimensions` object, left out when the usage reported none.
fn write_dimensions(w: &mut Writer, dimensions: &[(&'static str, Dimension)]) {
    if dimensions.is_empty() {
        return;
    }
    w.object("dimensions", |d| {
        for (name, value) in dimensions {
            match value {
                Dimension::Count(n) => d.uint(name, *n),
                Dimension::Decimal(number) => d.number(name, number),
                Dimension::Text(text) => d.str(name, text),
            }
        }
    });
}

pub(super) fn queued(record: &Record, client: &Client) -> Vec<u8> {
    let mut w = Writer(Vec::with_capacity(1024), false);
    w.0.push(b'{');
    write_origin(&mut w, record, client);
    write_outcome(&mut w, record);
    write_identity(&mut w, record, client);
    write_routing(&mut w, record, client);
    record.timings.write(&mut w);
    w.0.push(b'}');
    w.0
}

/// The trimmed `v`, or `d` when that is empty.
fn or_default(v: &str, d: &str) -> String {
    let v = v.trim();
    if v.is_empty() { d.to_owned() } else { v.to_owned() }
}

/// When the attempt ran, on which credential, and for which client connection.
fn write_origin(w: &mut Writer, record: &Record, client: &Client) {
    w.str("timestamp", &record.timestamp);
    w.int("latency_ms", record.latency_ms);
    w.int("ttft_ms", record.ttft_ms);
    w.str("source", &record.source);
    w.str("auth_index", &record.auth_index);
    w.opt_str("access_token_sha256", &record.access_token_sha256);
    w.str("client_ip", &client.client_ip);
    w.str("resolved_client_ip", &client.resolved_client_ip);
    w.str("x_forwarded_for", &client.x_forwarded_for);
    w.str("user_agent", &client.user_agent);
}

/// What the attempt used and how it ended.
fn write_outcome(w: &mut Writer, record: &Record) {
    let detail = &record.detail;
    let (fail_status, fail_body) = if record.failed {
        let status = if record.fail_status > 0 {
            record.fail_status
        } else {
            500
        };
        (status, record.fail_body.trim().to_owned())
    } else {
        (200, String::new())
    };
    w.object("tokens", |t| write_tokens(t, detail));
    write_dimensions(w, &detail.dimensions);
    w.bool("failed", record.failed);
    if let Some(observed) = record.usage_observed {
        w.bool("usage_observed", observed);
    }
    w.bool("generate", record.generate);
    w.bool("stream", record.stream);
    w.object("fail", |f| {
        f.int("status_code", fail_status);
        f.str("body", &fail_body);
    });
    write_response_headers(w, &record.response_headers);
    w.int("accounting_version", 2);
    w.object("token_breakdown", |t| write_breakdown(t, detail.breakdown));
}

/// The `response_headers` object, names sorted, left out when there are none.
fn write_response_headers(w: &mut Writer, received: &[(String, Vec<String>)]) {
    if received.is_empty() {
        return;
    }
    let mut headers = received.to_vec();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    w.object("response_headers", |h| {
        for (name, values) in &headers {
            h.key(name);
            h.0.push(b'[');
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    h.0.push(b',');
                }
                ck_provider::json::marshal_str(&mut h.0, v.as_bytes(), true);
            }
            h.0.push(b']');
        }
    });
}

/// The model, the caller, and the request and session the record belongs to.
fn write_identity(w: &mut Writer, record: &Record, client: &Client) {
    let model = or_default(&record.model, "unknown");
    let alias = or_default(&record.alias, &model);
    let provider = or_default(&record.provider, "unknown");
    let executor_type = or_default(&record.executor_type, "unknown");
    let auth_type = or_default(&record.auth_type, "unknown");
    let request_id = client.request_id.trim();
    let execution_id = or_default(&record.execution_id, "");
    let execution_id = if execution_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        execution_id
    };
    let (session, parent) = sessions(client);
    w.str("provider", &provider);
    w.str("executor_type", &executor_type);
    w.str("model", &model);
    w.str("alias", &alias);
    w.str("endpoint", client.endpoint.trim());
    w.str("auth_type", &auth_type);
    w.str("api_key", client.api_key.trim());
    w.bool("is_native_key", is_native_access_provider(&client.access_provider));
    w.opt_str("access_provider", client.access_provider.trim());
    w.str("request_id", request_id);
    w.opt_str("execution_id", &execution_id);
    w.opt_str("trace_id", request_id);
    w.opt_str("session_id", &session);
    w.opt_str("parent_session_id", &parent);
    w.opt_str("node_kind", client.node_kind.trim());
    if client.is_fork {
        w.bool("is_fork", true);
    }
    if client.is_compaction {
        w.bool("is_compaction", true);
    }
}

/// How the request was served, then the members Go's record does not have.
fn write_routing(w: &mut Writer, record: &Record, client: &Client) {
    let service_tier = or_default(&record.service_tier, "default");
    w.str("reasoning_effort", record.reasoning_effort.trim());
    w.str("service_tier", &service_tier);
    w.opt_str("response_service_tier", record.detail.response_service_tier.trim());
    w.opt_str("response_model", record.response_model.trim());
    // Not in Go's record.
    w.opt_str("session_source", client.session_source);
    w.opt_str("prompt_prefix_hash", &record.prompt_prefix_hash);
    w.opt_str("usage_scope", &record.usage_scope);
    w.uint("attempt", u64::from(record.attempt));
    w.str("public_route", &record.alias);
    w.str("target", &record.target);
    w.str("selection", record.selection);
    if let Some(reference) = &record.control_ref {
        w.str("control_ref", reference);
    }
    if let Some(cache) = &record.claude_cache {
        w.key("claude_cache");
        serde_json::to_writer(&mut w.0, cache).expect("cache telemetry contains only JSON primitives");
    }
}

fn write_tokens(t: &mut Writer, detail: &Detail) {
    let unreported = detail.unreported;
    for (name, value, absent) in [
        ("input_tokens", detail.input, unreported.input),
        ("output_tokens", detail.output, unreported.output),
        ("reasoning_tokens", detail.reasoning, unreported.reasoning),
        ("cached_tokens", detail.cached, unreported.cache_read),
        ("cache_read_tokens", detail.cache_read, unreported.cache_read),
    ] {
        if !absent {
            t.uint(name, value);
        }
    }
    t.bool("cache_read_tokens_present", !unreported.cache_read);
    if !unreported.cache_creation {
        t.uint("cache_creation_tokens", detail.cache_creation);
    }
    for (name, value) in [
        ("cache_creation_5m_tokens", detail.cache_creation_5m),
        ("cache_creation_1h_tokens", detail.cache_creation_1h),
        ("cache_creation_30m_tokens", detail.cache_creation_30m),
        ("cache_creation_12h_tokens", detail.cache_creation_12h),
    ] {
        if let Some(n) = value {
            t.uint(name, n);
        }
    }
    if !unreported.total {
        t.uint("total_tokens", detail.total);
    }
}

fn write_breakdown(t: &mut Writer, b: Breakdown) {
    t.uint("schema_version", 2);
    t.str(
        "quality",
        match b.quality {
            Quality::Complete => "complete",
            Quality::Inconsistent => "inconsistent",
            Quality::Unclassified => "unclassified",
        },
    );
    t.uint("total_tokens", b.total);
    t.object("input", |i| {
        i.uint("total_tokens", b.input[0]);
        i.uint("uncached_tokens", b.input[1]);
        i.uint("cache_read_tokens", b.input[2]);
        i.uint("cache_write_tokens", b.input[3]);
    });
    t.object("output", |o| {
        o.uint("total_tokens", b.output[0]);
        o.uint("non_reasoning_tokens", b.output[1]);
        o.uint("reasoning_tokens", b.output[2]);
    });
    t.uint("unclassified_tokens", b.unclassified);
}

/// Go's `http.Header` view of upstream headers: canonical names, values in order.
pub(super) fn go_headers(headers: &axum::http::HeaderMap) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for name in headers.keys() {
        let values = headers
            .get_all(name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        out.push((canonical_header(name.as_str()), values));
    }
    out
}

/// Go `textproto.CanonicalMIMEHeaderKey` for a valid token: upper-case the first
/// letter and each letter after `-`, lower-case the rest.
fn canonical_header(name: &str) -> String {
    let mut upper = true;
    name.chars()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == '-';
            out
        })
        .collect()
}

#[cfg(test)]
mod tests;
