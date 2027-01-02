//! The Codex body rules of the executor (`codex_exec`), over an [`Inbound`] view of the
//! request, and the session identities they key on: the prompt cache key and the reasoning
//! replay's session and owner.

use crate::format::Format;
use crate::json as gj;
use crate::rawjson::{self, Kind};
use http::HeaderMap;
use sha2::{Digest, Sha256};
use std::borrow::Cow;

use crate::codex_json::{delete, set_bool_if_different, set_raw, set_str, set_str_if_different};
use crate::codex_replay;
use crate::codex_request::{
    Call, Finalizer, Settings, Shaped, View, base_model, declares_web_search, ensure_image_tool,
    ensure_web_search_for_history, explicit_instructions, is_lite, normalize_parallel_tool_calls,
    normalize_tool_schemas, provider_session_uuid, sanitize_reasoning, siwc_body,
};
use crate::codex_upload::{Upload, configuration_update, text};
use crate::signature::{Provider, provider_from_model_name};

/// What the Codex body rules read besides the body they shape. The executor (`codex_exec`)
/// takes it from its attempt and request handle, with the facts of its own encoded upload,
/// since no executor reads client body bytes.
pub(crate) struct Inbound<'a> {
    /// Upstream model, thinking suffix included.
    pub model: &'a str,
    /// The model the client asked for (payload rules' `requested_model`).
    pub requested_model: &'a str,
    pub source: Format,
    pub client_body: ClientBody<'a>,
    pub headers: &'a HeaderMap,
    pub request_path: &'a str,
    pub resolved: Option<&'a crate::exec::ResolvedModel>,
    pub execution_session: Option<&'a str>,
    pub derived_session: Option<&'a str>,
    pub principal: &'a str,
}

impl<'a> Inbound<'a> {
    /// `helps.IsNativeCodexRequest`: a Codex or Responses client plus the lite marker.
    pub(crate) fn native(&self) -> bool {
        matches!(self.source, Format::Codex | Format::OpenAIResponse) && self.lite()
    }

    /// The Responses Lite marker, in the request headers or the client-side body.
    fn lite(&self) -> bool {
        match self.client_body {
            ClientBody::Whole(body) => is_lite(&String::from_utf8_lossy(body), self.headers),
            ClientBody::Read(facts) => facts.lite,
        }
    }

    /// [`explicit_instructions`] of the client-side body.
    pub(crate) fn explicit_instructions(&self) -> bool {
        match self.client_body {
            ClientBody::Whole(body) => explicit_instructions(body),
            ClientBody::Read(facts) => facts.explicit_instructions,
        }
    }

    fn prompt_cache_key(&self) -> Option<String> {
        match self.client_body {
            ClientBody::Whole(body) => {
                let body = String::from_utf8_lossy(body);
                let key = rawjson::get(&body, "prompt_cache_key");
                key.exists().then(|| key.str().to_owned())
            }
            ClientBody::Read(facts) => facts.prompt_cache_key.clone(),
        }
    }

    /// The Claude Code agent a Claude client's request belongs to.
    fn claude_session(&self) -> Option<String> {
        if self.source != Format::Claude {
            return None;
        }
        match self.client_body {
            ClientBody::Whole(body) => crate::replay::claude_code_session(body, self.headers),
            ClientBody::Read(facts) => facts.claude_session.clone(),
        }
    }
}

/// The client-side body the checks read: the encoded upload itself, or the facts taken from
/// it, once the shaping has taken its buffer.
#[derive(Clone, Copy)]
pub(crate) enum ClientBody<'a> {
    Whole(&'a [u8]),
    Read(&'a ClientFacts),
}

/// What the checks ask of the client-side body.
#[derive(Default)]
pub(crate) struct ClientFacts {
    lite: bool,
    explicit_instructions: bool,
    prompt_cache_key: Option<String>,
    claude_session: Option<String>,
}

impl ClientFacts {
    /// Every fact of `inbound`'s body, read while it is still whole.
    pub(crate) fn read(inbound: &Inbound<'_>) -> Self {
        Self {
            lite: inbound.lite(),
            explicit_instructions: inbound.explicit_instructions(),
            prompt_cache_key: inbound.prompt_cache_key(),
            claude_session: inbound.claude_session(),
        }
    }
}

/// The Codex body rules for `call` on a body already in the call's protocol; `original` is
/// the payload rules' baseline, the original request or its `Rules::baseline`.
pub(crate) fn shape_body(
    inbound: &Inbound<'_>,
    view: &View<'_>,
    settings: &Settings,
    call: Call,
    mut body: Upload,
    original: Vec<u8>,
) -> Shaped {
    let model = base_model(inbound.model);
    let model = model.as_str();
    let is_compat = settings.is_compat(inbound);
    let headers = inbound.headers;
    let openai = openai_itself(view.siwc, view.api_key, view.base_url);
    // Sign in with ChatGPT deletes the cap, except on WebSocket turns ([`siwc_body`]).
    let drops_cap = view.siwc && call != Call::Websocket;
    body.top(text(|body| call_rules(body, call, model, drops_cap)));
    // Go runs this before the instructions default, except on compact: an appended
    // `tools` key lands before or after an appended `instructions` key accordingly.
    if call != Call::Compact {
        web_search_history(&mut body, headers);
    }
    if view.siwc {
        // WebSocket turns get theirs after the prompt cache key ([`siwc_request_body`]).
        if call != Call::Websocket {
            let explicit = inbound.explicit_instructions();
            let keep_effort = crate::thinking::has_thinking_suffix(inbound.model);
            siwc_rules(&mut body, call, explicit, keep_effort);
        }
    } else if openai && !inbound.native() {
        // The ChatGPT backend needs the field. A relay turns an empty one into an empty system
        // message, which some models refuse.
        body.top(|mut body| {
            crate::wire_codex_client::normalize_codex_instructions(&mut body);
            body
        });
    }
    if call == Call::Compact {
        web_search_history(&mut body, headers);
    }
    if call != Call::Compact && settings.image_generation && !view.siwc && !view.api_key {
        body.top(text(|body| ensure_image_tool(body, model, view, headers)));
    }
    let stored = crate::json::get(body.others(), "store").bool();
    body.items(text(|body| sanitize_reasoning(body, is_compat, !stored)));
    body.top(text(|body| {
        let body = if call != Call::Websocket {
            normalize_parallel_tool_calls(body, headers)
        } else if is_lite(&body, headers) {
            set_bool_if_different(body, "parallel_tool_calls", false)
        } else {
            body
        };
        normalize_tool_schemas(body)
    }));
    if openai {
        crate::codex_upload::audio_as_data_url(&mut body);
    } else if provider_from_model_name(model) != Provider::Gpt {
        // Behind a relay, only OpenAI's own models know the developer role.
        crate::codex_upload::developer_as_system(&mut body);
    }
    let optimized = optimize_client(&mut body, inbound, settings, is_compat);
    Shaped {
        body,
        optimized,
        finalize: Finalizer { call, original },
    }
}

/// [`ensure_web_search_for_history`], which only a replayed search call in `input` moves, and
/// only while the tool is missing.
fn web_search_history(body: &mut Upload, headers: &HeaderMap) {
    let missing = !declares_web_search(body.others()) && body.parks_item(|kind| kind.str().trim() == "web_search_call");
    body.whole_if(missing, text(|body| ensure_web_search_for_history(body, headers)));
}

/// [`siwc_body`], which reads `input` for its `configuration_update` items.
pub(crate) fn siwc_rules(body: &mut Upload, call: Call, explicit_instructions: bool, keep_effort: bool) {
    let updates = body.parks_item(configuration_update);
    body.whole_if(
        updates,
        text(|body| siwc_body(body, call, explicit_instructions, keep_effort)),
    );
}

/// [`crate::codex_client::optimize_for_auth`]; `true` when it renamed the namespace. Only an
/// official multi-agent client, a compat model or a delegated subagent has it read `input`.
fn optimize_client(body: &mut Upload, inbound: &Inbound<'_>, settings: &Settings, is_compat: bool) -> bool {
    let (headers, client) = (inbound.headers, &settings.client);
    let reads_input = is_compat
        || (client.orphan_delegation && headers.contains_key("x-openai-subagent"))
        || crate::wire_codex_client::multi_agent_client(headers, client.optimize_multi_agent_v2);
    let prepared = crate::codex_client::tools_prepared(inbound.request_path);
    let mut optimized = false;
    body.whole_if(reads_input, |body| {
        let (body, renamed) = crate::codex_client::optimize_for_auth(headers, body, client, is_compat, prepared);
        optimized = renamed;
        body
    });
    optimized
}

fn openai_itself(siwc: bool, api_key: bool, base_url: &str) -> bool {
    !(siwc || api_key)
        || base_url.trim().parse::<http::Uri>().is_ok_and(|url| {
            let Some(host) = url.host() else { return false };
            let path = url.path().trim_end_matches('/');
            (host.trim_end_matches('.').eq_ignore_ascii_case("chatgpt.com")
                && (path == "/backend-api/codex" || path.starts_with("/backend-api/codex/")))
                || (matches!(url.scheme_str(), Some("http" | "https" | "ws" | "wss")) && is_openai_api_host(host))
        })
}

fn is_openai_api_host(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.eq_ignore_ascii_case("api.openai.com")
        || host.split_once('.').is_some_and(|(region, suffix)| {
            suffix.eq_ignore_ascii_case("api.openai.com")
                && !region.is_empty()
                && !region.starts_with('-')
                && !region.ends_with('-')
                && region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// The smallest `max_output_tokens` the Codex backend accepts.
const MIN_OUTPUT_TOKENS: i64 = 16;

/// The model and the per-call members: what each upstream call accepts.
fn call_rules(mut body: String, call: Call, model: &str, drops_cap: bool) -> String {
    let dropped: &[&str] = match call {
        Call::NonStream | Call::Stream => &[
            "previous_response_id",
            "generate",
            "prompt_cache_retention",
            "safety_identifier",
            "stream_options",
        ],
        Call::Websocket => &["prompt_cache_retention", "safety_identifier"],
        Call::Compact => &["stream"],
    };
    if matches!(call, Call::NonStream | Call::Websocket) {
        body = set_bool_if_different(body, "stream", true);
    }
    let present = members_present(&body, dropped);
    // The one member of `stream_options` that stays.
    let delivery = present.contains(&"stream_options").then(|| {
        let delivery = rawjson::get(&body, "stream_options.reasoning_summary_delivery");
        delivery
            .exists()
            .then(|| (delivery.kind(), delivery.str().to_owned(), delivery.json().to_owned()))
    });
    for name in present {
        body = delete(body, name);
    }
    if let Some((kind, text, raw)) = delivery.flatten() {
        // sjson.SetBytes with the decoded value: strings re-quote, scalars stay raw.
        body = if kind == Kind::String {
            set_str(body, "stream_options.reasoning_summary_delivery", &text)
        } else {
            set_raw(body, "stream_options.reasoning_summary_delivery", &raw)
        };
    }
    let cap = rawjson::get(&body, "max_output_tokens");
    // A fractional cap does not parse and stays as sent, for the upstream to refuse.
    let small = |cap: i64| (1..MIN_OUTPUT_TOKENS).contains(&cap);
    if !drops_cap && cap.kind() == Kind::Number && cap.json().parse().is_ok_and(small) {
        body = set_raw(body, "max_output_tokens", &MIN_OUTPUT_TOKENS.to_string());
    }
    // A stored prompt supplies its own model when the client omitted an override.
    if !model.is_empty() {
        body = set_str_if_different(body, "model", model);
    }
    body
}

/// The `names` that are members of the valid object `body`, in their order, from one walk
/// of its keys, so that an absent one costs no lookup of its own.
fn members_present<'n>(body: &str, names: &[&'n str]) -> Vec<&'n str> {
    let mut found = vec![false; names.len()];
    gj::object_members(body.as_bytes(), |key, escaped, _| {
        let key: Cow<'_, [u8]> = if escaped { gj::unescape(key).into() } else { key.into() };
        for (name, found) in names.iter().zip(&mut found) {
            *found |= name.as_bytes() == &*key;
        }
        true
    });
    names
        .iter()
        .zip(found)
        .filter_map(|(name, found)| found.then_some(*name))
        .collect()
}

/// [`session_uuid`] over the execution and derived sessions.
pub(crate) fn sessions_uuid(execution: Option<&str>, derived: Option<&str>) -> Option<String> {
    match execution.filter(|id| !id.trim().is_empty()) {
        Some(id) => provider_session_uuid("execution-session", id),
        None => derived.and_then(|id| provider_session_uuid("derived-session", id)),
    }
}

/// `helps.ClaudeCodePromptCache`: one deterministic key per Claude Code agent and model.
fn claude_code_prompt_cache(model: &str, scope: &str) -> Option<String> {
    let model = model.trim();
    (!model.is_empty()).then(|| {
        let identity = format!("cli-proxy-api:codex:claude-code\0{model}\0{scope}");
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string()
    })
}

/// `cacheHelper` / `applyCodexPromptCacheHeadersWithContext`: the prompt cache key from
/// the client body (Claude Code agent, Responses or Chat) or the session identity,
/// written into the body.
pub(crate) fn prompt_cache_for(inbound: &Inbound<'_>, body: String) -> (String, Option<String>) {
    let client_key = inbound.prompt_cache_key();
    let mut id = match inbound.source {
        Format::Claude => {
            let mut model = rawjson::get(&body, "model").str().trim().to_owned();
            if model.is_empty() {
                model = base_model(inbound.model);
            }
            inbound
                .claude_session()
                .and_then(|scope| claude_code_prompt_cache(&model, &scope))
                .unwrap_or_default()
        }
        Format::OpenAIResponse => client_key.unwrap_or_default(),
        Format::OpenAI => client_key.unwrap_or_default().trim().to_owned(),
        _ => String::new(),
    };
    if id.is_empty() {
        id = sessions_uuid(inbound.execution_session, inbound.derived_session).unwrap_or_default();
    }
    let principal = inbound.principal.trim();
    if id.is_empty() && inbound.source == Format::OpenAI && !principal.is_empty() {
        id = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("cli-proxy-api:codex:prompt-cache:{principal}").as_bytes(),
        )
        .to_string();
    }
    if id.is_empty() {
        return (body, None);
    }
    (set_str_if_different(body, "prompt_cache_key", &id), Some(id))
}

/// The reasoning replay session of a request the executor shapes, in Go's order without the
/// client body: the Claude Code session (headers, or the client's `metadata` the upload
/// carries), the execution session, then the upload's and the headers' session ids.
pub(crate) fn replay_session(upload: &[u8], headers: &HeaderMap, execution_session: Option<&str>) -> String {
    crate::replay::claude_code_session(upload, headers)
        .or_else(|| {
            let execution = execution_session.map(str::trim).unwrap_or_default();
            (!execution.is_empty()).then(|| format!("execution:{execution}"))
        })
        .or_else(|| crate::replay::payload_session(upload))
        .or_else(|| crate::replay::header_session(headers))
        .unwrap_or_default()
}

/// Who a replayed turn belongs to: the calling client and the upstream credential, hashed so
/// the cache holds no client key. Turns of one session id never cross either boundary.
/// Each identity is hashed exactly, behind its length, so no two pairs share an encoding.
pub(crate) fn replay_owner(principal: &str, credential: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [principal, credential] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    codex_replay::hex(&hasher.finalize())
}

/// The replay turn of a completed response's output `items`: its reasoning and tool calls
/// behind a fingerprinted marker; `None` when there is nothing to replay.
pub(crate) fn replay_turn(scope: &codex_replay::Scope, items: impl Iterator<Item = Vec<u8>>) -> Option<Vec<Vec<u8>>> {
    if !scope.valid() {
        return None;
    }
    let (mut replay, mut call_ids, mut assistant) = (Vec::new(), Vec::new(), String::new());
    for raw in items {
        let item = gj::parse(&raw);
        match codex_replay::field(&item, "type").as_str() {
            "reasoning" => replay.push(raw.clone()),
            "function_call" | "custom_tool_call" => {
                let id = codex_replay::field(&item, "call_id");
                if !id.is_empty() {
                    call_ids.push(id);
                }
                replay.push(raw.clone());
            }
            "message" => {
                let fingerprint = codex_replay::assistant_fingerprint(&item);
                if !fingerprint.is_empty() {
                    assistant = fingerprint;
                }
            }
            _ => {}
        }
    }
    if replay.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(scope.request_fingerprint.as_bytes());
    hasher.update(format!("\0assistant\0{assistant}").as_bytes());
    for id in &call_ids {
        hasher.update(format!("\0call\0{id}").as_bytes());
    }
    for item in &replay {
        hasher.update(b"\0item\0");
        hasher.update(item);
    }
    let mut marker = format!(r#"{{"type":"{}"}}"#, codex_replay::TURN_TYPE).into_bytes();
    gj::set_str(&mut marker, "id", codex_replay::hex(&hasher.finalize()));
    if !assistant.is_empty() {
        gj::set_str(&mut marker, "assistant_fingerprint", &assistant);
    }
    if !scope.request_fingerprint.is_empty() {
        gj::set_str(&mut marker, "request_fingerprint", &scope.request_fingerprint);
    }
    for id in &call_ids {
        gj::set_str(&mut marker, "call_ids.-1", id);
    }
    Some(std::iter::once(marker).chain(replay).collect())
}

#[cfg(test)]
mod tests {
    use super::{Call, ClientBody, Format, Inbound, Settings, View, call_rules, openai_itself, shape_body};
    use crate::credential::Credential;
    use serde_json::{Value, json};
    use std::path::Path;

    /// A ChatGPT sign-in and an API key.
    fn credentials() -> [Credential; 2] {
        let account = crate::credentials::from_document(
            Path::new("/auth"),
            Path::new("/auth/codex.json"),
            json!({"type":"codex","access_token":"fixture","plan_type":"plus"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .unwrap();
        let mut key = account.clone();
        key.attributes.insert("api_key".into(), "test".into());
        key.attributes.insert("auth_kind".into(), "api_key".into());
        [account, key]
    }

    fn send(view: &View<'_>, settings: &Settings, call: Call, body: &Value) -> Value {
        let model = body["model"].as_str().unwrap_or("gpt-5");
        let body = body.to_string();
        let inbound = Inbound {
            model,
            requested_model: "gpt-alias",
            source: Format::OpenAIResponse,
            client_body: ClientBody::Whole(body.as_bytes()),
            headers: &http::HeaderMap::new(),
            request_path: if call == Call::Compact {
                "/v1/responses/compact"
            } else {
                "/v1/responses"
            },
            resolved: None,
            execution_session: None,
            derived_session: None,
            principal: "test",
        };
        let mut upload = super::Upload::park(body.clone().into_bytes());
        crate::codex_upload::require(&mut upload);
        let shaped = shape_body(&inbound, view, settings, call, upload, body.as_bytes().to_vec());
        let sent = crate::codex_upload::utf8(shaped.body.join());
        let sent = shaped.finalize.finish(&inbound, settings, sent).unwrap();
        serde_json::from_str(&sent).unwrap()
    }

    #[test]
    fn a_relay_gets_no_empty_instructions_and_other_makers_models_no_developer_role() {
        let config = ck_config::Config::parse("{}").unwrap();
        let [account, key] = credentials();
        let at = |base: &str| {
            let mut key = key.clone();
            key.attributes.insert("base_url".into(), base.into());
            key
        };
        let relay = at("https://relay.invalid/v1");
        let backend = at("https://chatgpt.com/backend-api/codex");
        let official = at("https://api.openai.com/v1");
        for (credential, filled) in [(&account, true), (&backend, true), (&official, true), (&relay, false)] {
            let view = View::new(credential);
            let settings = Settings::scoped(&config, &view);
            for call in [Call::Stream, Call::NonStream, Call::Websocket, Call::Compact] {
                let sent = send(&view, &settings, call, &json!({"input": "hi"}));
                let want = filled.then(|| json!(""));
                assert_eq!(
                    sent.get("instructions"),
                    want.as_ref(),
                    "{call:?}, {}: {sent}",
                    view.base_url
                );
                let sent = send(
                    &view,
                    &settings,
                    call,
                    &json!({"input": "hi", "instructions": "Be brief."}),
                );
                assert_eq!(sent["instructions"], "Be brief.", "{call:?}: {sent}");
                for (model, other) in [("gpt-5", false), ("k3(high)", true), ("kimi/k3", true), ("glm-5", true)] {
                    let input = ["system", "developer", "user"].map(|role| json!({"role": role, "content": "a"}));
                    let sent = send(&view, &settings, call, &json!({"model": model, "input": input}));
                    let role = if other && !filled { "system" } else { "developer" };
                    let roles = [0, 1, 2].map(|i| sent["input"][i]["role"].as_str().unwrap());
                    assert_eq!(roles, [role, role, "user"], "{call:?}, {model}, {}", view.base_url);
                }
            }
        }
    }

    #[test]
    fn image_tool_policy_by_credential_setting_and_call() {
        let [account, key] = credentials();
        let client_tool = json!([{"type":"image_generation","output_format":"webp"}]);
        let default_tool = json!([{"type":"image_generation","output_format":"png"}]);
        for (credential, signed_in) in [(&account, true), (&key, false)] {
            let view = View::new(credential);
            for mode in ["false", "passthrough", "chat", "true"] {
                let config =
                    ck_config::Config::parse(&format!("multimedia: {{disable-image-generation: {mode}}}")).unwrap();
                let settings = Settings::scoped(&config, &view);
                for call in [Call::Stream, Call::NonStream, Call::Websocket, Call::Compact] {
                    for with_tool in [false, true] {
                        let mut body = json!({"input": "hi"});
                        if with_tool {
                            body["tools"] = client_tool.clone();
                        }
                        let sent = send(&view, &settings, call, &body);
                        let want = if with_tool && matches!(mode, "false" | "passthrough") {
                            &client_tool
                        } else if !with_tool && signed_in && mode == "false" && call != Call::Compact {
                            &default_tool
                        } else {
                            &Value::Null
                        };
                        let tools = sent["tools"].as_array().filter(|tools| !tools.is_empty());
                        assert_eq!(
                            tools,
                            want.as_array(),
                            "{call:?}, {mode}, api_key={}, with_tool={with_tool}: {sent}",
                            view.api_key
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_dropped_member_goes_once_under_any_spelling() {
        let body = r#"{"gener\u0061te":1,"a":2,"generate":3,"safety_identifier":"s"}"#;
        let out = call_rules(body.to_owned(), Call::Stream, "", false);
        assert_eq!(out, r#"{"a":2,"generate":3}"#);
    }

    #[test]
    fn the_chatgpt_backend_takes_audio_urls_under_any_credential() {
        let backend = "https://chatgpt.com/backend-api/codex";
        assert!(openai_itself(false, true, backend));
        assert!(openai_itself(true, false, backend));
        assert!(!openai_itself(false, true, "https://chatgpt.com/other"));
        assert!(!openai_itself(true, false, "https://gateway.invalid/v1"));
        assert!(openai_itself(false, false, "https://gateway.invalid/v1"));
    }
}
