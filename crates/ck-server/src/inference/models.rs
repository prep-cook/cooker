//! Model listing routes: unified `GET /v1/models` and the Gemini catalog
//! (internal/api/server_routes.go, internal/registry/model_registry.go).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{OriginalUri, Path, State, rejection::PathRejection};
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use ck_config::gostr::GoStr;
use serde_json::{Map, Value, json};

use super::model_router::Settings;
use crate::{
    Runtime,
    http::{errors, gojson, respond},
    observability::api::AnthropicAnswer,
    runtime::config_publication::RoutingSnapshot,
};
use ck_config::Config;
use ck_model_catalog::listing::{Listed, listed, openai_list};
use ck_provider::credential::Credential;
use ck_provider::exec::Caller;
use ck_provider::registry::dynamic::{Registry, Spec};

/// A listing's config and credential membership come from one request view.
pub(super) struct Catalog {
    pub config: Arc<Config>,
    pub registry: Arc<Registry>,
    pub credentials: Arc<Vec<Arc<Credential>>>,
    /// The patterns of the models the client's key may ask for.
    allowed: Option<Vec<String>>,
}

impl Catalog {
    fn from_snapshot(rt: &Runtime, snapshot: RoutingSnapshot, caller: &Caller) -> Self {
        let config = snapshot.view.config().clone();
        let registry = rt.registry_for(&config, snapshot.epoch, &snapshot.credentials);
        Self {
            config,
            registry,
            credentials: snapshot.credentials,
            allowed: (snapshot.view.models(caller.principal.as_bytes())).map(<[String]>::to_vec),
        }
    }

    /// Whether the client's key may ask for `model`.
    fn lists(&self, model: &Spec) -> bool {
        ck_data_control::allowed(self.allowed.as_deref(), &model.id)
    }

    pub fn available<'a>(&'a self, rt: &'a Runtime) -> impl Iterator<Item = &'a Spec> {
        self.registry
            .available_with(rt.suspensions(&self.config, &self.credentials))
            .filter(|model| self.lists(model))
    }

    /// A router shadows a registered model of the same name, just as in inference.
    fn listed<'a>(&'a self, rt: &'a Runtime, routers: &'a Settings) -> impl Iterator<Item = &'a Spec> {
        let listed = &routers.listed;
        self.available(rt)
            .filter(|model| !listed.iter().any(|router| router.id == model.id))
            .chain(listed.iter().filter(|model| self.lists(model)))
    }
}

const CLAUDE_MAX_INPUT: i64 = 200_000;
const CLAUDE_MAX_OUTPUT: i64 = 64_000;

pub(crate) enum Api {
    Grok,
    Codex(String),
    Anthropic,
    OpenAi,
}

/// Early refusals must use the same precedence as the catalog they would have served.
pub(crate) fn negotiate(uri: &Uri, headers: &HeaderMap) -> Api {
    let agent = headers
        .get("user-agent")
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .unwrap_or_default();
    if agent.go_lower().contains("grok-shell") {
        Api::Grok
    } else if let Some(version) = query_value(uri, "client_version") {
        Api::Codex(version)
    } else if headers.get("anthropic-version").is_some_and(|v| !v.is_empty()) || agent.starts_with("claude-cli") {
        Api::Anthropic
    } else {
        Api::OpenAi
    }
}

pub(crate) async fn unified(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    list(rt, snapshot, &caller, uri, headers, None)
}

/// The catalog this client asks for: all of it, or with `detail` that model's entry of it.
fn list(
    rt: Arc<Runtime>,
    snapshot: RoutingSnapshot,
    caller: &Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    detail: Option<&str>,
) -> Response {
    let api = negotiate(&uri, &headers);
    let catalog = Catalog::from_snapshot(&rt, snapshot, caller);
    if matches!(api, Api::Grok) {
        let mut models = catalog.available(&rt);
        return found(match detail {
            None => Some(grok_list(models)),
            Some(id) => models.find(|m| m.id == id).map(grok_entry),
        });
    }
    if let Api::Codex(version) = api {
        rt.wake_codex_catalog();
        return found(crate::inference::codex_models::body(&rt, &catalog, &version, detail));
    }
    let routers = super::model_router::settings(&catalog.config);
    let models = catalog.listed(&rt, &routers);
    if matches!(api, Api::Anthropic) {
        // Detail lookups see the full catalog; a cursor would hide the requested model.
        let page = match detail.is_none().then(|| ClaudePage::parse(&uri)).transpose() {
            Ok(page) => page,
            Err(message) => return errors::anthropic(400, &message),
        };
        let shown = ClaudeShown {
            config: &catalog.config,
            disable_cloaking: catalog.config.claude_disable_cloaking_model_list(),
            detail,
        };
        match claude_list(models, &shown, page.as_ref()) {
            Ok(Some(body)) => {
                let mut response = respond::gin_json(200, body);
                response.extensions_mut().insert(AnthropicAnswer);
                response
            }
            Ok(None) => errors::anthropic(404, "Model not found"),
            Err(message) => errors::anthropic(400, &message),
        }
    } else {
        let list = openai_list(models, Some(&catalog.config));
        let shown = match detail {
            None => Some(&list),
            Some(id) => list["data"]
                .as_array()
                .and_then(|data| data.iter().find(|model| model["id"] == id)),
        };
        found(shown.map(gojson::sorted))
    }
}

/// The answer of a catalog lookup in OpenAI's form; `None` is a model the list does not have.
fn found(body: Option<String>) -> Response {
    match body {
        Some(body) => respond::gin_json(200, body),
        None => errors::openai_members(
            404,
            &[
                ("code", Some("model_not_found")),
                ("message", Some("Model not found")),
                ("type", Some("invalid_request_error")),
            ],
        ),
    }
}

/// The Anthropic list's cursor/limit query parameters, parsed and validated at the
/// route boundary.
#[derive(Debug)]
struct ClaudePage {
    before_id: Option<String>,
    after_id: Option<String>,
    limit: usize,
}

impl ClaudePage {
    /// Parses `before_id`, `after_id` and `limit` (default 20, 1..=1000); `Err` is the
    /// message of the `invalid_request_error` to answer, as the official API does for an
    /// out-of-range limit or a cursor the catalog does not contain.
    fn parse(uri: &axum::http::Uri) -> Result<Self, String> {
        let before = query_value(uri, "before_id");
        let after = query_value(uri, "after_id");
        let limit = match query_value(uri, "limit") {
            None => 20,
            Some(raw) => match raw.parse::<usize>() {
                Ok(limit) => limit,
                Err(_) => {
                    return Err(format!(
                        "limit: Input should be a valid integer, e.g. `20`. Input was '{raw}'."
                    ));
                }
            },
        };
        if !(1..=1000).contains(&limit) {
            return Err(format!(
                "limit: Input should be between 1 and 1000, e.g. `20`. Input was '{limit}'."
            ));
        }
        Ok(Self {
            before_id: before,
            after_id: after,
            limit,
        })
    }
}

/// `GET /v1/models/*model`: the entry for `model` from the catalog `GET /v1/models` would
/// answer this client (Go `ModelDetailIDContextKey`).
pub(crate) async fn detail(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
    model: Result<Option<Path<String>>, PathRejection>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let id = match model {
        Ok(Some(Path(id))) => id,
        Ok(None) => String::new(),
        Err(error) => return errors::renderer(&uri.0, &headers)(error.status().as_u16(), &error.body_text()),
    };
    list(rt, snapshot, &caller, uri, headers, Some(&id))
}

/// Go `c.Request.URL.Query()[key]` present, with `c.Query(key)`'s first value.
fn query_value(uri: &axum::http::Uri, key: &str) -> Option<String> {
    let axum::extract::Query(pairs) = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri).ok()?;
    pairs.into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// The positions of the cursor ids in the served catalog. `Err` names the first cursor
/// the catalog does not contain, as an unknown cursor is an `invalid_request_error`.
fn cursor_positions(
    data: &[(String, String, Value)],
    before_id: &Option<String>,
    after_id: &Option<String>,
) -> Result<(Option<usize>, Option<usize>), String> {
    let pos = |id: Option<&String>| id.map(|id| data.iter().position(|(_, cid, _)| cid == id));
    let (before, after) = (pos(before_id.as_ref()), pos(after_id.as_ref()));
    let missing = |name: &str, id: &str| format!("{name}: Value not found for `{name}`: {id}. Input was '{id}'.");
    match (before, after) {
        (_, Some(None)) => Err(missing("after_id", after_id.as_deref().unwrap_or_default())),
        (Some(None), _) => Err(missing("before_id", before_id.as_deref().unwrap_or_default())),
        (before, after) => Ok((before.flatten(), after.flatten())),
    }
}

fn grok_entry(m: &Spec) -> String {
    let name = if m.display_name.is_empty() {
        &m.id
    } else {
        &m.display_name
    };
    let mut entry = gojson::Obj::new()
        .str("id", &m.id)
        .str("model", &m.id)
        .str("name", name);
    if m.context_length > 0 {
        entry = entry.raw("context_window", &m.context_length.to_string());
    }
    entry = entry.str("api_backend", "responses").raw("supported_in_api", "true");
    let efforts: Vec<String> = m
        .thinking
        .iter()
        .flat_map(|t| &t.levels)
        .map(|level| level.trim())
        .filter(|level| !level.is_empty())
        .map(|level| gojson::Obj::new().str("value", level).finish())
        .collect();
    if !efforts.is_empty() {
        entry = entry.raw("reasoning_efforts", &format!("[{}]", efforts.join(",")));
    }
    entry.finish()
}

/// Go `grokbuild.BuildResponse` over `GetAvailableModelInfos` (sorted by trimmed ID),
/// marshalled in struct field order.
pub fn grok_list<'a>(models: impl Iterator<Item = &'a Spec>) -> String {
    let mut models: Vec<&Spec> = models.collect();
    models.sort_by(|a, b| a.id.trim().cmp(b.id.trim()));
    let data: Vec<String> = models.into_iter().map(grok_entry).collect();
    gojson::Obj::new()
        .str("object", "list")
        .raw("data", &format!("[{}]", data.join(",")))
        .finish()
}

/// What shapes the Anthropic catalog besides its page.
struct ClaudeShown<'a> {
    config: &'a Config,
    disable_cloaking: bool,
    /// Answer this id's entry alone.
    detail: Option<&'a str>,
}

/// One entry with its sort keys: the display name, then the listed id. `facts` holds
/// what the metadata says of the model.
fn claude_entry(m: &Spec, facts: Listed, disable_cloaking: bool) -> (String, String, Value) {
    let id = if disable_cloaking {
        m.id.clone()
    } else {
        crate::inference::claude::ensure_dd(&m.id)
    };
    let display = if m.display_name.is_empty() {
        m.id.clone()
    } else {
        m.display_name.clone()
    };
    let mut entry = Map::new();
    entry.insert("id".into(), id.clone().into());
    entry.insert("object".into(), "model".into());
    entry.insert("owned_by".into(), m.owned_by.clone().into());
    entry.insert("created_at".into(), rfc3339(m.created.max(0)).into());
    entry.insert("type".into(), "model".into());
    entry.insert("display_name".into(), display.clone().into());
    let or = |known: i64, default: i64| if known > 0 { known } else { default };
    entry.insert("max_input_tokens".into(), or(facts.context, CLAUDE_MAX_INPUT).into());
    entry.insert("max_tokens".into(), or(facts.output, CLAUDE_MAX_OUTPUT).into());
    if let Some(thinking) = facts.thinking {
        entry.insert("thinking".into(), thinking);
    }
    (display, id, Value::Object(entry))
}

/// Go `convertModelToMap(model, "claude")` plus `claudemodels.BuildResponse`. With
/// `page`, the answer is that slice of the ordered catalog: `after_id` returns the page
/// after that entry, `before_id` the page ending just before it, and `has_more`
/// reports whether results remain in the requested direction. Every entry carries
/// `created_at` (epoch when unknown) as the documented field set requires. `Ok(None)` is a
/// detail lookup of a model the catalog does not have.
fn claude_list<'a>(
    models: impl Iterator<Item = &'a Spec>,
    shown: &ClaudeShown<'_>,
    page: Option<&ClaudePage>,
) -> Result<Option<String>, String> {
    let models: Vec<&Spec> = models.collect();
    let facts = listed(shown.config, &models);
    let mut data: Vec<(String, String, Value)> = models
        .into_iter()
        .zip(facts)
        .map(|(m, facts)| claude_entry(m, facts, shown.disable_cloaking))
        .collect();
    data.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if let Some(id) = shown.detail {
        return Ok(data.iter().find(|d| d.1 == id).map(|d| gojson::sorted(&d.2)));
    }
    let (data, has_more) = match page {
        None => (data, false),
        Some(page) => {
            let (before, after) = cursor_positions(&data, &page.before_id, &page.after_id)?;
            let (start, end, more) = match (before, after) {
                // A page ending just before `before_id`, taken from its end backwards and, with
                // `after_id` too, starting no earlier than just after it.
                (Some(before), after) => {
                    let floor = after.map_or(0, |after| after + 1).min(before);
                    let start = before.saturating_sub(page.limit).max(floor);
                    (start, before, start > floor)
                }
                // A page starting just after `after_id`.
                (None, Some(after)) => {
                    let start = (after + 1).min(data.len());
                    let end = (start + page.limit).min(data.len());
                    (start, end, end < data.len())
                }
                // No cursor: the first page.
                (None, None) => {
                    let end = page.limit.min(data.len());
                    (0, end, end < data.len())
                }
            };
            (data[start..end].to_vec(), more)
        }
    };
    let first = data.first().map(|d| d.1.clone()).map_or(Value::Null, Value::String);
    let last = data.last().map(|d| d.1.clone()).map_or(Value::Null, Value::String);
    let data: Vec<Value> = data.into_iter().map(|d| d.2).collect();
    Ok(Some(gojson::sorted(&json!({
        "data": data,
        "has_more": has_more,
        "first_id": first,
        "last_id": last
    }))))
}

/// `time.Unix(s, 0).UTC().Format(time.RFC3339)`.
pub fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// A Gemini resource name must contain the registered ID, not the upstream name.
fn gemini_entry(m: &Spec, count_tokens: bool) -> Map<String, Value> {
    let name: &str = if m.name.is_empty() { &m.id } else { &m.name };
    let mut entry = Map::new();
    entry.insert("name".into(), format!("models/{}", m.id).into());
    let mut put = |k: &str, v: Value, keep: bool| {
        if keep {
            entry.insert(k.into(), v);
        }
    };
    put("version", m.version.clone().into(), !m.version.is_empty());
    // A client's model picker shows these two, so a model without them shows its name.
    for (key, text) in [("displayName", &m.display_name), ("description", &m.description)] {
        let text = if text.is_empty() { name } else { text };
        put(key, text.into(), !text.is_empty());
    }
    put("inputTokenLimit", m.input_token_limit.into(), m.input_token_limit > 0);
    put(
        "outputTokenLimit",
        m.output_token_limit.into(),
        m.output_token_limit > 0,
    );
    // Catalogs name Imagen by Vertex's own verb; the action served for it is generateContent.
    // A configured alias keeps the upstream name in `metadata_model_id`.
    let upstream = if m.metadata_model_id.is_empty() {
        &m.id
    } else {
        &m.metadata_model_id
    };
    let imagen = upstream.go_lower().contains("imagen");
    let mut methods = m.supported_generation_methods.clone();
    for method in &mut methods {
        if imagen && method == "predict" {
            *method = "generateContent".into();
        }
    }
    if !count_tokens {
        methods.retain(|method| method != "countTokens");
    }
    if methods.is_empty() {
        methods.push("generateContent".into());
    }
    if count_tokens && !methods.iter().any(|method| method == "countTokens") {
        methods.push("countTokens".into());
    }
    put("supportedGenerationMethods", methods.into(), true);
    put(
        "supportedInputModalities",
        m.supported_input_modalities.clone().into(),
        !m.supported_input_modalities.is_empty(),
    );
    put(
        "supportedOutputModalities",
        m.supported_output_modalities.clone().into(),
        !m.supported_output_modalities.is_empty(),
    );
    entry
}

fn gemini_entries<'a>(catalog: &'a Catalog, rt: &'a Runtime, routers: &'a Settings) -> impl Fn(&Spec) -> Value + 'a {
    let state = rt.suspensions(&catalog.config, &catalog.credentials);
    move |m| {
        Value::Object(gemini_entry(
            m,
            routers.router(&m.id).is_none() && catalog.registry.lists_generation_method(&m.id, "countTokens", &state),
        ))
    }
}

/// `GET /v1beta/models` (Go `GeminiModels`).
pub(crate) async fn gemini_list(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
) -> Response {
    let catalog = Catalog::from_snapshot(&rt, snapshot, &caller);
    let routers = super::model_router::settings(&catalog.config);
    let models: Vec<Value> = catalog
        .listed(&rt, &routers)
        .map(gemini_entries(&catalog, &rt, &routers))
        .collect();
    respond::gin_json(200, gojson::sorted(&json!({ "models": models })))
}

/// `GET /v1beta/models/*action` (Go `GeminiGetHandler`).
pub(crate) async fn gemini_get(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
    Path(action): Path<String>,
) -> Response {
    let action = action.trim_start_matches('/');
    let catalog = Catalog::from_snapshot(&rt, snapshot, &caller);
    let routers = super::model_router::settings(&catalog.config);
    let found = catalog.listed(&rt, &routers).find(|m| m.id == action);
    match found {
        Some(model) => respond::gin_json(200, gojson::sorted(&gemini_entries(&catalog, &rt, &routers)(model))),
        None => crate::http::errors::gemini(404, "Not Found"),
    }
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod tests;
