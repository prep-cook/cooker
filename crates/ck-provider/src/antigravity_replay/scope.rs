//! The replay scope of a request and its tool schemas.

use super::*;

// ---------------------------------------------------------------------------------------
// Scope

/// The ledger entry one request reads and its turn commits to, and the cache state it
/// read (`antigravityReasoningReplayScope`).
#[derive(Clone, Default)]
pub(crate) struct Scope {
    pub(super) model: String,
    pub(super) session: String,
    pub(super) snapshot: ReplaySnapshot,
}

impl Scope {
    pub(crate) fn valid(&self) -> bool {
        !self.model.trim().is_empty() && !self.session.trim().is_empty()
    }

    pub(super) fn clear(&self) {
        cache::replay_delete_if_unchanged(&self.model, &self.session, &self.snapshot);
    }
}

/// The first non-empty trimmed value of a header (`antigravitySessionHeaderValue`).
fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(trim_space(v.as_bytes())).into_owned())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// `antigravityClaudeReplaySystemLane`: a hash of the Claude system prompt without its
/// `cache_control` markers, so a changed system prompt starts a new chain.
pub(super) fn system_lane(payload: &[u8]) -> String {
    let system = gj::get(payload, "system");
    if !system.exists() {
        return String::new();
    }
    let Some(mut value) = GoValue::parse_f64(system.raw()) else {
        return String::new();
    };
    value.visit_mut(|v| {
        if let GoValue::Object(map) = v {
            map.retain(|key, _| !key.trim().go_eq_fold("cache_control"));
        }
    });
    hex(&Sha256::digest(value.marshal())[..16])
}

/// `antigravityReasoningReplayClientSessionKey`: an explicit downstream session, which
/// keeps identical prompts of separate client sessions on separate chains.
fn client_session_key(req: &ExecRequest) -> String {
    let raws: [&[u8]; 2] = [&req.original_body, &req.body];
    for raw in raws {
        if let Some(scope) = crate::replay::claude_code_session(raw, &req.headers) {
            let lane = system_lane(raw);
            return if lane.is_empty() {
                scope
            } else {
                format!("{scope}:context:{lane}")
            };
        }
    }
    for name in ["Session-Id", "Session_id"] {
        let value = header(&req.headers, name);
        if !value.is_empty() {
            return format!("responses:{value}");
        }
    }
    for raw in raws.into_iter().filter(|raw| !raw.is_empty()) {
        for path in ["session_id", "metadata.session_id"] {
            let value = text(&gj::get(raw, path));
            if !value.is_empty() {
                return format!("responses:{value}");
            }
        }
    }
    let execution = req.execution_session.as_deref().map(str::trim).unwrap_or_default();
    if !execution.is_empty() {
        return format!("execution:{execution}");
    }
    for raw in raws {
        let value = text(&gj::get(raw, "prompt_cache_key"));
        if !value.is_empty() {
            return format!("prompt-cache:{value}");
        }
    }
    let derived = req.derived_session.as_deref().map(str::trim).unwrap_or_default();
    if !derived.is_empty() {
        return format!("derived:{derived}");
    }
    String::new()
}

/// `antigravityReasoningReplayScopeFromPayload`: the payload's session ID, else the
/// stable (or random) session ID Go derives from it.
fn scope_from_payload(model: &str, payload: &[u8]) -> Scope {
    let mut session = String::new();
    if !payload.is_empty() {
        for path in ["sessionId", "session_id", "request.sessionId", "request.session_id"] {
            session = text(&gj::get(payload, path));
            if !session.is_empty() {
                break;
            }
        }
    }
    if session.is_empty() {
        let stable = ag::stable_session_id(payload);
        let stable = stable.trim();
        if !stable.is_empty() {
            session = stable.strip_prefix('-').unwrap_or(stable).to_owned();
            if session.is_empty() {
                session = stable.to_owned();
            }
        }
    }
    if session.is_empty() {
        return Scope::default();
    }
    Scope {
        model: model.trim().to_owned(),
        session: format!("session:{session}"),
        snapshot: ReplaySnapshot::default(),
    }
}

/// `antigravityReasoningReplayScopeFromRequest`.
pub(super) fn scope_from_request(req: &ExecRequest, model: &str, payload: &[u8]) -> Scope {
    let session = client_session_key(req);
    if !session.is_empty() {
        return Scope {
            model: model.to_owned(),
            session,
            snapshot: ReplaySnapshot::default(),
        };
    }
    for raw in [payload, &req.body[..]] {
        let scope = scope_from_payload(model, raw);
        if scope.valid() {
            return scope;
        }
    }
    Scope::default()
}

// ---------------------------------------------------------------------------------------
// Tool schemas

pub(super) type Schemas = HashMap<Vec<u8>, GoValue>;

/// `antigravityReplayToolSchemasFromRequests`: Claude tool schemas by declared and
/// sanitized name (the first declaration wins).
pub(super) fn tool_schemas(raws: &[&[u8]]) -> Schemas {
    let mut out = Schemas::new();
    for raw in raws.iter().filter(|raw| !raw.is_empty()) {
        let names = crate::xlate::sanitized_function_name_map(raw);
        let tools = gj::get(raw, "tools");
        if !tools.is_array() {
            continue;
        }
        for tool in tools.array() {
            let mut candidates = vec![tool.clone()];
            let function = tool.get("function");
            if function.exists() {
                candidates.push(function);
            }
            for candidate in candidates {
                let name = field(&candidate, "name");
                if name.is_empty() {
                    continue;
                }
                let Some(schema) = ["input_schema", "parameters", "parametersJsonSchema"]
                    .iter()
                    .map(|path| candidate.get(path))
                    .find(|value| value.exists() && value.is_object())
                else {
                    continue;
                };
                let Some(value) = GoValue::parse_f64(schema.raw()) else {
                    continue;
                };
                let sanitized = crate::xlate::map_sanitized_function_name(&names, &name);
                for schema_name in [name, sanitized] {
                    if !schema_name.is_empty() {
                        out.entry(schema_name).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
    out
}

/// `antigravityReplayJSONValue`: a JSON value, or a string holding one, decoded.
fn json_value(r: &Res<'_>) -> Option<GoValue> {
    let raw = if r.kind == Kind::String {
        r.bytes()
    } else {
        Cow::Borrowed(r.raw())
    };
    if trim_space(&raw).is_empty() {
        return None;
    }
    GoValue::parse_f64(&raw)
}

/// `antigravityNormalizeReplayToolValue`: object members equal to their schema default
/// are dropped, recursively.
fn normalize_value(value: &GoValue, schema: Option<&GoValue>) -> GoValue {
    let schema = match schema {
        Some(GoValue::Object(map)) => Some(map),
        _ => None,
    };
    match value {
        GoValue::Object(map) => {
            let properties = match schema.and_then(|s| s.get("properties")) {
                Some(GoValue::Object(properties)) => Some(properties),
                _ => None,
            };
            let mut out = BTreeMap::new();
            for (key, child) in map {
                let child_schema = properties.and_then(|p| p.get(key));
                let normalized = normalize_value(child, child_schema);
                if let Some(GoValue::Object(property)) = child_schema
                    && let Some(default) = property.get("default")
                    && normalized == normalize_value(default, child_schema)
                {
                    continue;
                }
                out.insert(key.clone(), normalized);
            }
            GoValue::Object(out)
        }
        GoValue::Array(items) => {
            let item_schema = schema.and_then(|s| s.get("items"));
            GoValue::Array(items.iter().map(|item| normalize_value(item, item_schema)).collect())
        }
        other => other.clone(),
    }
}

/// `antigravityFunctionCallMatchesReplayItem`: same name and arguments, or arguments
/// equal once schema defaults are dropped.
pub(super) fn call_matches(call: &Res<'_>, item: &Res<'_>, schemas: &Schemas) -> bool {
    let name = field(item, "name");
    if name.is_empty() || field(call, "name") != name {
        return false;
    }
    let (current, native) = (call.get("args"), item.get("args"));
    if !current.exists() || !native.exists() {
        return false;
    }
    if canonical(current.raw()) == canonical(native.raw()) {
        return true;
    }
    let Some(schema) = schemas.get(&name) else {
        return false;
    };
    match (json_value(&current), json_value(&native)) {
        (Some(current), Some(native)) => {
            normalize_value(&current, Some(schema)) == normalize_value(&native, Some(schema))
        }
        _ => false,
    }
}
