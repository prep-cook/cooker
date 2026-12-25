//! Masking and normalizing what Go and Rust sent and returned.

use super::*;

/// Wall-clock values and the body-dependent CCH, which differ in both implementations
/// whenever the body carries a random identifier. The currentDate reminder is compared
/// as sent: the replay pins the executor's clock to the date Go's executor read.
fn normalize(text: &str) -> String {
    use std::sync::OnceLock;
    static RULES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (r"cch=[0-9a-f]{5};", "cch=<cch>;"),
            // Translators stamp responses with the wall clock.
            (r#""(created|created_at)":\d+"#, r#""$1":<unix>"#),
            (r#""createTime":"[0-9T:.Z-]+""#, r#""createTime":"<time>""#),
        ]
        .into_iter()
        .map(|(re, to)| (regex::Regex::new(re).unwrap(), to))
        .collect()
    });
    let mut out = text.to_owned();
    for (re, to) in rules {
        out = re.replace_all(&out, *to).into_owned();
    }
    out
}

/// UUID- and 64-hex-shaped identifiers.
fn id_pattern() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{64}").unwrap()
    })
}

pub(super) fn ids<'a>(texts: impl IntoIterator<Item = &'a str>) -> std::collections::HashSet<String> {
    texts
        .into_iter()
        .flat_map(|t| id_pattern().find_iter(t).map(|m| m.as_str().to_owned()))
        .collect()
}

/// Masks the identifiers only one implementation produced (random session, device and
/// prompt IDs), numbered by first appearance so that reuse still has to line up. An
/// identifier from the recorded inputs, or one both implementations produced, stays
/// verbatim: a wrong account UUID or device ID shows.
// ponytail: a derived identifier that both implementations compute but get different
// is masked like a random one; the derivations have their own unit tests.
pub(super) struct Masker<'a> {
    pub(super) keep: &'a std::collections::HashSet<String>,
    numbered: std::collections::HashMap<String, usize>,
}

impl<'a> Masker<'a> {
    pub(super) fn new(keep: &'a std::collections::HashSet<String>) -> Self {
        Self {
            keep,
            numbered: Default::default(),
        }
    }

    pub(super) fn apply(&mut self, text: &str) -> String {
        let text = normalize(text);
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for m in id_pattern().find_iter(&text) {
            out.push_str(&text[last..m.start()]);
            if self.keep.contains(m.as_str()) {
                out.push_str(m.as_str());
            } else {
                let next = self.numbered.len() + 1;
                let n = *self.numbered.entry(m.as_str().to_owned()).or_insert(next);
                out.push_str(&format!("<id{n}>"));
            }
            last = m.end();
        }
        out.push_str(&text[last..]);
        out
    }
}

pub(super) fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Rewrites Go's local test-server origins to the Rust upstream.
pub(super) fn relocate(value: &str, go_origins: &regex::Regex, plain: SocketAddr) -> String {
    go_origins.replace_all(value, format!("http://{plain}")).into_owned()
}

pub(super) fn relocate_json(value: &Value, go_origins: &regex::Regex, plain: SocketAddr) -> Value {
    match value {
        Value::String(s) => Value::String(relocate(s, go_origins, plain)),
        Value::Array(a) => Value::Array(a.iter().map(|v| relocate_json(v, go_origins, plain)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), relocate_json(v, go_origins, plain)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Go's format strings; an empty source is Go's zero `Format`, which no pair matches.
pub(super) fn format(name: &str) -> Format {
    Format::parse(name).unwrap_or(Format::Claude)
}

pub(super) fn resolved(metadata: &Value) -> Option<ResolvedModel> {
    let pick = |key: &str, source| {
        let info = metadata.get(key)?.as_object()?.clone();
        Some(ResolvedModel {
            info: crate::registry::ModelInfo::from_raw(info).ok()?,
            source,
        })
    };
    pick("cliproxy.resolved_api_key_model_info", ResolvedSource::ApiKey)
        .or_else(|| pick("cliproxy.resolved_codex_oauth_model_info", ResolvedSource::CodexOAuth))
}

/// The outcome both implementations report.
#[derive(Debug, PartialEq)]
pub(super) struct Outcome {
    pub(super) payload: String,
    pub(super) error: Option<Failure>,
}

/// What a client and the scheduler see of an executor error.
#[derive(Debug, PartialEq)]
pub(super) struct Failure {
    /// Go's `StatusCode()`; a missing or zero status answers 500.
    pub(super) status: u16,
    /// How the conductor treats the failure: `request` (answer the caller),
    /// `credential` (`IsCredentialScoped`) or `not-request` (fail over). A Go error
    /// without `IsRequestScoped` is classified by its status, as the Rust scheduler's
    /// status rule does.
    scope: &'static str,
    /// The client-visible text: a direct answer's body, else the error message.
    pub(super) message: String,
}

impl Outcome {
    pub(super) fn masked(&self, masker: &mut Masker<'_>) -> Self {
        Self {
            payload: masker.apply(&self.payload),
            error: self.error.as_ref().map(|e| Failure {
                status: e.status,
                scope: e.scope,
                message: masker.apply(&e.message),
            }),
        }
    }
}

pub(super) fn go_error(info: &Value) -> Option<Failure> {
    let message = info.get("message")?.as_str()?.to_owned();
    let status = info["status"].as_u64().filter(|s| *s != 0).unwrap_or(500) as u16;
    let scope = if info["request_scoped"].as_bool() == Some(true) {
        "request"
    } else if info["credential_scoped"].as_bool() == Some(true) {
        "credential"
    } else if info["request_scoped"].is_null()
        && crate::upstream::scope_for(status) == crate::exec::FailureScope::Request
    {
        "request"
    } else {
        "not-request"
    };
    // claudeFastDirectResponseError: the client receives the upstream status and body.
    let (status, message) = match info.get("direct_status").and_then(Value::as_u64) {
        Some(direct) => (direct as u16, text(&bytes(&info["direct_body"]))),
        None => (status, message),
    };
    Some(Failure { status, scope, message })
}

pub(super) fn rust_error(error: &ExecError, go: Option<&Failure>) -> Failure {
    use crate::exec::FailureScope;
    let scope = match error.scope {
        FailureScope::Request => "request",
        FailureScope::Credential if go.is_some_and(|g| g.scope == "credential") => "credential",
        _ => "not-request",
    };
    Failure {
        status: error.status,
        scope,
        message: text(&error.body),
    }
}

/// Go's OpenAI Chat stream chunks are bare JSON objects (the handler frames them); the
/// Rust executor yields the framed events.
pub(super) fn unframe_chat(stream: &str) -> String {
    stream
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .collect()
}
