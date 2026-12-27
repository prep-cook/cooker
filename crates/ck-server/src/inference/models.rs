//! Model listing routes: unified `GET /v1/models` and the Gemini catalog
//! (internal/api/server_routes.go, internal/registry/model_registry.go).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{OriginalUri, Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use ck_config::gostr::GoStr;
use serde_json::{Map, Value, json};

use crate::{
    Runtime,
    http::{gojson, respond},
    inference::errors,
    runtime::config_publication::RoutingSnapshot,
};
use ck_config::Config;
use ck_model_catalog::listing::openai_list;
use ck_provider::credential::Credential;
use ck_provider::exec::Caller;
use ck_provider::registry::dynamic::{self, Registry, Spec};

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
        let aliases = dynamic::global_aliases(&self.config);
        let credentials: std::collections::HashMap<_, _> =
            self.credentials.iter().map(|c| (c.id.as_str(), c)).collect();
        let available = self.registry.available_with(move |id, model| {
            let Some(credential) = credentials.get(id) else {
                return dynamic::Suspension::None;
            };
            rt.model_suspension(id, &dynamic::selection_model(&aliases, credential, model))
        });
        available.filter(|model| self.lists(model))
    }
}

const CLAUDE_MAX_INPUT: i64 = 200_000;
const CLAUDE_MAX_OUTPUT: i64 = 64_000;

/// `GET /v1/models`: Grok Shell (a `grok-shell` User-Agent) gets its own catalog, Codex
/// clients (any `client_version` query key) the Codex client catalog, Anthropic clients
/// (an `Anthropic-Version` header or a `claude-cli` User-Agent) the Anthropic catalog, and
/// everyone else the OpenAI one.
pub(crate) async fn unified(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    list(rt, snapshot, &caller, uri, headers, None).await
}

async fn list(
    rt: Arc<Runtime>,
    snapshot: RoutingSnapshot,
    caller: &Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    detail: Option<&str>,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    };
    let anthropic = header("anthropic-version").is_some_and(|v| !v.is_empty())
        || header("user-agent").is_some_and(|ua| ua.starts_with("claude-cli"));
    let catalog = Catalog::from_snapshot(&rt, snapshot, caller);
    let disable_cloaking = || {
        catalog
            .config
            .document
            .get("upstream")
            .and_then(|u| u.get("claude"))
            .and_then(|c| c.get("disable-cloaking-model-list"))
            .and_then(serde_yaml_ng::Value::as_bool)
            .unwrap_or(false)
    };
    if header("user-agent").is_some_and(|ua| ua.go_lower().contains("grok-shell")) {
        let list = grok_list(catalog.available(&rt));
        return answer(respond::gin_json(200, list), detail).await;
    }
    if let Some(version) = query_value(&uri, "client_version") {
        rt.wake_codex_catalog();
        return answer(
            crate::inference::codex_models::response(&rt, &catalog, &version),
            detail,
        )
        .await;
    }
    let routers = super::model_router::settings(&catalog.config);
    let listed = routers.listed.iter().filter(|model| catalog.lists(model));
    let models = catalog.available(&rt).chain(listed);
    if anthropic {
        // Detail lookups see the full catalog; a cursor would hide the requested model.
        let page = match detail.is_none().then(|| ClaudePage::parse(&uri)).transpose() {
            Ok(page) => page,
            Err(message) => return respond::gin_json(400, errors::claude_body(400, &message)),
        };
        match claude_list(models, disable_cloaking(), page.as_ref()) {
            Ok(body) => answer(respond::gin_json(200, body), detail).await,
            Err(message) => respond::gin_json(400, errors::claude_body(400, &message)),
        }
    } else {
        answer(
            respond::gin_json(200, gojson::sorted(&openai_list(models, Some(&catalog.config)))),
            detail,
        )
        .await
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

/// Go `WriteModelListResponse`: with `detail`, the answer is that model's entry from the
/// final list.
async fn answer(response: Response, detail: Option<&str>) -> Response {
    let Some(id) = detail else {
        return response;
    };
    if response.status() != axum::http::StatusCode::OK {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let (status, body) = model_detail(body, id);
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    parts.status = axum::http::StatusCode::from_u16(status).unwrap_or_default();
    Response::from_parts(parts, axum::body::Body::from(body))
}

/// The status and body Go writes for a model detail lookup in a final model list.
fn model_detail(body: bytes::Bytes, id: &str) -> (u16, bytes::Bytes) {
    match select_detail(&body, id) {
        Ok(Some(entry)) => (200, body.slice_ref(entry)),
        Ok(None) => (
            404,
            bytes::Bytes::from_static(
                br#"{"error":{"code":"model_not_found","message":"Model not found","type":"invalid_request_error"}}"#,
            ),
        ),
        Err(()) => (
            502,
            bytes::Bytes::from_static(br#"{"error":{"message":"Invalid model catalog","type":"api_error"}}"#),
        ),
    }
}

/// `GET /v1/models/*model`: the entry for `model` from the catalog `GET /v1/models` would
/// answer this client (Go `ModelDetailIDContextKey`).
pub(crate) async fn detail(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
    model: Option<Path<String>>,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let id = model.map(|Path(model)| model).unwrap_or_default();
    list(rt, snapshot, &caller, uri, headers, Some(&id)).await
}

/// Go `WriteModelListResponse` with a detail ID: the first entry of `data`, then
/// `models`, whose `id` (or `slug` when the ID is empty) equals `id`, as its raw bytes.
/// `Err` when the catalog does not decode as Go's `{data, models []json.RawMessage}`.
pub(crate) fn select_detail<'a>(body: &'a [u8], id: &str) -> Result<Option<&'a [u8]>, ()> {
    use ck_provider::json::{self, Kind};
    // encoding/json: a key matches a field case-insensitively, each match is decoded in
    // document order (so the last one wins), and one mismatched type fails the decode.
    fn fields<'a>(object: &'a [u8], names: [&str; 2], mut f: impl FnMut(usize, &'a [u8])) {
        json::object_members(object, |key, _, value| {
            if let Some(key) = json::go_unquote(&[b"\"", key, b"\""].concat()) {
                (0..2).filter(|&i| key.go_eq_fold(names[i])).for_each(|i| f(i, value));
            }
            true
        });
    }
    if !json::std_valid(body) {
        return Err(());
    }
    let top = json::parse(body);
    if top.kind == Kind::Null {
        return Ok(None);
    }
    if !top.is_object() {
        return Err(());
    }
    let (mut lists, mut mismatched) = ([None, None], false);
    fields(body, ["data", "models"], |i, value| match json::parse(value) {
        items if items.is_array() => lists[i] = Some(items),
        items if items.kind == Kind::Null => lists[i] = None,
        _ => mismatched = true,
    });
    if mismatched {
        return Err(());
    }
    for item in lists.iter().flatten().flat_map(|list| list.array()) {
        let std::borrow::Cow::Borrowed(raw) = item.raw else {
            continue;
        };
        if !item.is_object() {
            continue;
        }
        // A string sets the field and null leaves it alone; anything else fails the entry.
        let (mut found, mut mismatched) = ([String::new(), String::new()], false);
        fields(raw, ["id", "slug"], |i, value| match json::go_unquote(value) {
            Some(text) => found[i] = text,
            None => mismatched |= value != b"null",
        });
        let [entry_id, slug] = found;
        let entry_id = if entry_id.is_empty() { slug } else { entry_id };
        if !mismatched && !entry_id.is_empty() && entry_id == id {
            return Ok(Some(raw));
        }
    }
    Ok(None)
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

/// Go `grokbuild.BuildResponse` over `GetAvailableModelInfos` (sorted by trimmed ID),
/// marshalled in struct field order.
pub fn grok_list<'a>(models: impl Iterator<Item = &'a Spec>) -> String {
    let mut models: Vec<&Spec> = models.collect();
    models.sort_by(|a, b| a.id.trim().cmp(b.id.trim()));
    let data: Vec<String> = models
        .into_iter()
        .map(|m| {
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
        })
        .collect();
    gojson::Obj::new()
        .str("object", "list")
        .raw("data", &format!("[{}]", data.join(",")))
        .finish()
}

/// Go `convertModelToMap(model, "claude")` plus `claudemodels.BuildResponse`. With
/// `page`, the answer is that slice of the ordered catalog: `after_id` returns the page
/// after that entry, `before_id` the page ending just before it, and `has_more`
/// reports whether results remain in the requested direction. Every entry carries
/// `created_at` (epoch when unknown) as the documented field set requires.
fn claude_list<'a>(
    models: impl Iterator<Item = &'a Spec>,
    disable_cloaking: bool,
    page: Option<&ClaudePage>,
) -> Result<String, String> {
    let mut data: Vec<(String, String, Value)> = models
        .map(|m| {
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
            let input = if m.context_length > 0 {
                m.context_length
            } else {
                CLAUDE_MAX_INPUT
            };
            let output = if m.max_completion_tokens > 0 {
                m.max_completion_tokens
            } else {
                CLAUDE_MAX_OUTPUT
            };
            entry.insert("max_input_tokens".into(), input.into());
            entry.insert("max_tokens".into(), output.into());
            (display, id, Value::Object(entry))
        })
        .collect();
    data.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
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
    Ok(gojson::sorted(&json!({
        "data": data,
        "has_more": has_more,
        "first_id": first,
        "last_id": last
    })))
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

/// Go `convertModelToMap(model, "gemini")`.
fn gemini_entry(m: &Spec) -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert(
        "name".into(),
        if m.name.is_empty() {
            m.id.clone()
        } else {
            m.name.clone()
        }
        .into(),
    );
    let mut put = |k: &str, v: Value, keep: bool| {
        if keep {
            entry.insert(k.into(), v);
        }
    };
    put("version", m.version.clone().into(), !m.version.is_empty());
    put("displayName", m.display_name.clone().into(), !m.display_name.is_empty());
    put("description", m.description.clone().into(), !m.description.is_empty());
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
    put(
        "supportedGenerationMethods",
        methods.into(),
        !m.supported_generation_methods.is_empty(),
    );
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

/// `GET /v1beta/models` (Go `GeminiModels`).
pub(crate) async fn gemini_list(
    State(rt): State<Arc<Runtime>>,
    Extension(snapshot): Extension<RoutingSnapshot>,
    Extension(caller): Extension<Caller>,
) -> Response {
    let catalog = Catalog::from_snapshot(&rt, snapshot, &caller);
    let models: Vec<Value> = catalog
        .available(&rt)
        .map(|m| {
            let mut entry = gemini_entry(m);
            if let Some(name) = entry.get("name").and_then(Value::as_str).map(str::to_owned)
                && !name.is_empty()
            {
                if !name.starts_with("models/") {
                    entry.insert("name".into(), format!("models/{name}").into());
                }
                for key in ["displayName", "description"] {
                    if entry.get(key).and_then(Value::as_str).is_none_or(str::is_empty) {
                        entry.insert(key.into(), name.clone().into());
                    }
                }
            }
            entry
                .entry("supportedGenerationMethods")
                .or_insert_with(|| json!(["generateContent"]));
            Value::Object(entry)
        })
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
    let found = catalog.available(&rt).map(gemini_entry).find(|entry| {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or_default();
        name == action || name == format!("models/{action}")
    });
    match found {
        Some(mut entry) => {
            if let Some(name) = entry.get("name").and_then(Value::as_str).map(str::to_owned)
                && !name.is_empty()
                && !name.starts_with("models/")
            {
                entry.insert("name".into(), format!("models/{name}").into());
            }
            respond::gin_json(200, gojson::sorted(&Value::Object(entry)))
        }
        None => respond::error_detail(404, "Not Found", "not_found"),
    }
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod tests;
