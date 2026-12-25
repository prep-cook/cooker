use super::*;

/// Runs the scenario's upstream reply through the executor's response half (decoding,
/// error-body reading and classification) exactly as `send` does after the exchange.
async fn finish_reply(scenario: &Value, ctx: &Ctx<'_>, prepared: &Prepared) -> Result<RawResponse, ExecError> {
    use base64::Engine;
    let reply = &scenario["reply"];
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        reply["content_type"].as_str().unwrap().parse().unwrap(),
    );
    for kv in reply["headers"].as_array().into_iter().flatten() {
        headers.append(
            http::HeaderName::from_bytes(kv[0].as_str().unwrap().as_bytes()).unwrap(),
            kv[1].as_str().unwrap().parse().unwrap(),
        );
    }
    let body = match reply["body_b64"].as_str() {
        Some(b64) => base64::engine::general_purpose::STANDARD.decode(b64).unwrap(),
        None => scenario["upstream"][0]["reply"].as_str().unwrap().as_bytes().to_vec(),
    };
    let upstream = crate::proxy::Upstream {
        status: reply["status"].as_u64().unwrap() as u16,
        headers,
        body: futures_util::stream::iter([Ok(Bytes::from(body))]).boxed(),
    };
    let fast = ctx.first_party && prepared.fast;
    finish(
        decode_upstream(upstream).await,
        fast,
        ctx.settings.model_level_cooling,
        &Default::default(),
    )
    .await
}

/// The error Rust builds from the scenario's upstream reply matches what Go's conductor
/// and handlers read from its error: scope, retry hint, and the direct response.
fn assert_go_error(name: &str, scenario: &Value, info: &serde_json::Map<String, Value>, error: ExecError) {
    let status = scenario["error_status"]
        .as_u64()
        .or(info.get("direct_status").and_then(Value::as_u64))
        .map(|s| s as u16);
    let flag = |k: &str| info[k].as_bool().unwrap();
    let scope = if flag("request_scoped") {
        FailureScope::Request
    } else if flag("credential_scoped") {
        FailureScope::Credential
    } else if error.status == 429 {
        FailureScope::Model
    } else if status.is_none() {
        // A plain Go error: no status, scope or retry semantics.
        FailureScope::Transport
    } else {
        crate::upstream::scope_for(error.status)
    };
    assert_eq!(error.scope, scope, "{name}: scope");
    assert_eq!(error.retry_after.is_some(), flag("retry_after"), "{name}: retry hint");
    assert_eq!(error.direct, flag("direct"), "{name}: direct response");
    if let Some(status) = status {
        assert_eq!(error.status, status, "{name}: status");
    }
    if error.direct {
        assert_eq!(error.body, info["direct_body"].as_str().unwrap(), "{name}: direct body");
        let mut ours: Vec<(String, String)> = error
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    crate::proxy::canonical_header(k.as_str()),
                    v.to_str().unwrap().to_owned(),
                )
            })
            .collect();
        ours.sort();
        let theirs: Vec<(String, String)> = info["direct_headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kv| (kv[0].as_str().unwrap().to_owned(), kv[1].as_str().unwrap().to_owned()))
            .collect();
        assert_eq!(ours, theirs, "{name}: direct headers");
    } else {
        assert_eq!(error.body, scenario["error"].as_str().unwrap(), "{name}: error message");
    }
}

const GO_EXECUTOR: &str = include_str!("../testdata/go_executor.json");

#[tokio::test]
async fn executor_scenarios_match_go() {
    // Sequenced through execute(): compat_replay_sequence_matches_go; config keys:
    // m1_0041_to_m1_0056_config_keys_match_go.
    scenarios_match_go(GO_EXECUTOR, "all", |name| {
        !name.starts_with("replay-")
            && !is_config_scenario(name)
            && !FOLLOWS_V8_0_27.contains(&name)
            && !FOLLOWS_V8_0_35.contains(&name)
    })
    .await;
}

/// 6fecc6e scenarios with payload rules: the rules now run once, last (868e137), and
/// the v8.0.35 fixture holds Go's answer.
const FOLLOWS_V8_0_35: &[&str] = &[
    "payload-model-to-fable",
    "payload-model-to-legacy",
    "payload-declassify-probe",
    "payload-make-probe-fable",
    "payload-default-reads-original",
    "payload-filter-fable",
];

/// Requests without payload rules that cloaking turns into a probe or a helper, or out
/// of one, and image-tool stripping and `prompt_cache_options` handling, which now run
/// after cloaking. cooker before 868e137 sent each of these differently.
const NO_RULES_V8_0_35: &[&str] = &[
    "noroles-quota-probe-with-system",
    "noroles-legacy-title-helper",
    "noroles-hi-becomes-probe",
    "noroles-image-tool-last",
    "noroles-image-tool-only-probe",
    "noroles-duplicate-prompt-cache-options",
    "noroles-duplicate-prompt-cache-options-explicit",
    "noroles-duplicate-thinking",
    "noroles-duplicate-tool-choice",
    "noroles-duplicate-cache-control",
    "noroles-duplicate-metadata",
    // Go's IsArray guards and ForEach walks on non-array messages, content and tools.
    "noroles-object-messages-system",
    "noroles-object-messages-user",
    "noroles-object-messages-foreach",
    "noroles-object-messages-timing",
    "noroles-object-messages-title-schema",
    "noroles-object-messages-advisor",
    "noroles-object-content-inline-tools",
    "noroles-object-tools-advisor",
    // strings.EqualFold(strings.TrimSpace(role), "system"), len(props.Map()), EqualFold.
    "noroles-mid-system-spaced-role",
    "noroles-title-duplicate-props",
    "noroles-fold-speed-display",
];

/// 868e137 through Go v8.0.35's executor (scenarios-v8.0.35.json): payload rules see
/// the fully prepared body and nothing repairs their result.
#[tokio::test]
async fn v8_0_35_payload_barrier_scenarios_match_go() {
    let fixture = include_str!("../testdata/go_executor_v8.0.35.json");
    assert!(fixture.contains(r#""source": "CLIProxyAPI v8.0.35 "#));
    for name in FOLLOWS_V8_0_35.iter().chain(NO_RULES_V8_0_35) {
        assert!(fixture.contains(&format!(r#""name": "{name}""#)), "{name}");
    }
    scenarios_match_go(fixture, "v8.0.35", |_| true).await;
}

/// 6fecc6e scenarios whose outcome now follows Go v8.0.27: the v8.0.27 fixture runs
/// each of them again and holds the answer the executor gives now.
const FOLLOWS_V8_0_27: &[&str] = &[
    // 8080967: a reset past the seven-day window is a billing boundary, not a retry hint.
    "oauth-unified-429",
    "oauth-fast-unified-429",
];

/// v8.0.27 scenarios where Go keeps an API key's caller system text top-level and
/// cooker moves it after the leading user run, as it does for every request. Rust's body is
/// compared with Go's after [`with_relocated_system`].
const RELOCATES_API_KEY_SYSTEM: &[&str] = &[
    "apikey-cloak-system-single-user",
    "apikey-cloak-system-leading-run",
    "apikey-cloak-count-system-single-user",
    "apikey-cloak-effort-directive",
];

/// The prompt-cache and prompt-shaping fixes this executor follows from v8.0.27, run
/// through Go v8.0.27's executor by the same generator (scenarios-v8.0.27.json): the
/// session-pinned currentDate reminder (6d57ac9), thread breakpoint reservation and
/// continuation aliases (26e5efb, 678a925, e7b2226), explicit prompt cache options
/// (eb6a768), OAuth system placement and effort directives (14dc4e0, 2d8ec73),
/// invalid markers (be8c35f) and overage billing resets (8080967). API-key system
/// placement keeps 6fecc6e's ([`RELOCATES_API_KEY_SYSTEM`]). The scenarios run in
/// order on one executor: a date pin and a thread's aliases carry from one scenario to
/// the next, as in Go's run.
#[tokio::test]
async fn v8_0_27_cache_and_prompt_shaping_scenarios_match_go() {
    let fixture = include_str!("../testdata/go_executor_v8.0.27.json");
    assert!(fixture.contains(r#""source": "CLIProxyAPI v8.0.27 "#));
    for name in FOLLOWS_V8_0_27 {
        assert!(fixture.contains(&format!(r#""name": "{name}""#)), "{name}");
    }
    scenarios_match_go(fixture, "v8.0.27", |_| true).await;
}

/// Scenarios whose only purpose is a `config.yaml` key (Go generator, same pipeline).
fn is_config_scenario(name: &str) -> bool {
    name.starts_with("config-") || name == "apikey-cloak-config-strict-sensitive"
}

/// rebuild-mid-system-message, cloak.strict-mode, cloak.sensitive-words, every
/// header-defaults key (stabilized and not) and disable-claude-cloak-mode, each set in
/// config.yaml and run through Go's executor by the scenario generator.
#[tokio::test]
async fn m1_0041_to_m1_0056_config_keys_match_go() {
    let fixture: Value = serde_json::from_str(include_str!("../testdata/go_executor.json")).unwrap();
    let count = fixture["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| is_config_scenario(s["name"].as_str().unwrap()))
        .count();
    assert_eq!(count, 5);
    scenarios_match_go(GO_EXECUTOR, "config", is_config_scenario).await;
}

pub(super) async fn scenarios_match_go(fixture: &str, run: &str, selected: fn(&str) -> bool) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let root = std::env::temp_dir().join(format!("cooker-claude-go-{run}-{}", std::process::id()));
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let prompt_id = regex::Regex::new(r"cc_prompt_id=[0-9a-f-]{36};").unwrap();
    for scenario in fixture["scenarios"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        if !selected(name) {
            continue;
        }
        check_scenario(&executor, &root.join(name), run, name, scenario, &prompt_id).await;
    }
    let _ = std::fs::remove_dir_all(root);
}

async fn check_scenario(
    executor: &ClaudeExecutor,
    dir: &Path,
    run: &str,
    name: &str,
    scenario: &Value,
    prompt_id: &regex::Regex,
) {
    let (cfg, credential) = scenario_credential(dir, run, name, scenario);
    let mut req = scenario_request(scenario);
    let count = matches!(req.operation, Operation::CountTokens);
    let source = req.source_format;
    let stream = req.stream;
    let mut ctx = Ctx::new(
        executor,
        &credential,
        (
            req.model.as_str(),
            req.resolved_model.as_ref(),
            req.execution_session.as_deref(),
        ),
        &cfg,
        Default::default(),
    );
    ctx.today = scenario["date"].as_str().unwrap().into();
    if let (true, true, Some(output)) = (count, scenario["upstream"].is_null(), scenario["output"].as_array()) {
        // Counted locally by Go without an upstream request: no local tokenizer, so the
        // destination without a token-counting endpoint refuses (Go's count in `output`).
        let _ = output;
        let error = executor.count_tokens(ctx, req, false).await.err().expect("a refusal");
        assert!(crate::pipeline::refused_local_count(&error), "{name}: count");
        return;
    }
    let prepared = prepare_scenario(&mut ctx, &mut req, count, source, stream).await;
    if scenario["upstream"].as_array().is_none_or(Vec::is_empty) {
        // Go failed before sending (thinking validation and the like).
        let error = prepared
            .err()
            .unwrap_or_else(|| panic!("{name}: Go sent nothing, Rust prepared a request"));
        assert_eq!(error.body, scenario["error"].as_str().unwrap(), "{name}: error");
        assert_eq!(
            Some(u64::from(error.status)),
            scenario["error_status"].as_u64(),
            "{name}: status"
        );
        return;
    }
    let prepared = prepared.unwrap_or_else(|e| panic!("{name}: {e}"));
    let upstream = &scenario["upstream"][0];
    assert_scenario_body(name, scenario, upstream, &prepared, source, prompt_id);
    assert_scenario_headers(name, upstream, &prepared, &ctx, &req, count);
    assert_scenario_reply(name, scenario, upstream, &ctx, prepared, Mode { count, stream, source }).await;
}

fn scenario_credential(dir: &Path, run: &str, name: &str, scenario: &Value) -> (Config, Credential) {
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    let text = scenario["config"]
        .as_str()
        .unwrap()
        .replace("AUTH_DIR", dir.join("auth").to_str().unwrap());
    if let Some(auth) = scenario["auth_file"].as_str().filter(|s| !s.is_empty()) {
        // The file name is the credential ID that keys the process-wide continuity
        // store. One name per run keeps a run's date pins and prompt IDs to itself:
        // the 6fecc6e and v8.0.27 fixtures send the same requests on different
        // dates, and whichever ran first used to pin its date for the other.
        std::fs::write(dir.join("auth").join(format!("fixture-{run}.json")), auth).unwrap();
    }
    let mut cfg = Config::parse(&text).unwrap();
    cfg.auth_dir = dir.join("auth");
    let credential = crate::credentials::load(&cfg)
        .into_iter()
        .find(|c| c.provider == "claude")
        .unwrap_or_else(|| panic!("{name}: no claude credential"));
    (cfg, credential)
}

fn scenario_request(scenario: &Value) -> ExecRequest {
    let body = Bytes::from(scenario["body"].as_str().unwrap().to_owned());
    let source = match scenario["source"].as_str() {
        Some("openai") => Format::OpenAI,
        Some("openai-response") => Format::OpenAIResponse,
        _ => Format::Claude,
    };
    let headers: http::HeaderMap = scenario["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h[0].as_str().unwrap().parse().unwrap(),
                h[1].as_str().unwrap().parse().unwrap(),
            )
        })
        .collect();
    let count = scenario["count"].as_bool().unwrap();
    let stream = scenario["stream"].as_bool().unwrap();
    let req = ExecRequest {
        operation: if count {
            Operation::CountTokens
        } else {
            Operation::Generate
        },
        source_format: source,
        response_format: source,
        requested_model: scenario["requested_model"]
            .as_str()
            .or(scenario["model"].as_str())
            .unwrap()
            .into(),
        model: scenario["model"].as_str().unwrap().into(),
        original_body: body.clone(),
        body,
        stream,
        alt: None,
        session: None,
        execution_session: scenario["execution_session"].as_str().map(str::to_owned),
        derived_session: None,
        resolved_model: resolved(scenario),
        usage: Default::default(),
        request_path: String::new(),
        headers,
        caller: Caller {
            principal: scenario["client_key"].as_str().unwrap().into(),
            source: "authorization",
            provider: String::new(),
        },
    };
    enrich(req)
}

async fn prepare_scenario(
    ctx: &mut Ctx<'_>,
    req: &mut ExecRequest,
    count: bool,
    source: Format,
    stream: bool,
) -> Result<Prepared, ExecError> {
    // The stages below run inside generate() and count_tokens(), which drop
    // tool_search first; count_tokens() itself is driven above and in go_unit.
    ctx.tool_search_fallback(req);
    let translated = translate::request(req, ctx.codex, &ctx.base_model, ctx.is_compat, ctx.tool_search()).unwrap();
    if count {
        let baseline = translate::count_original(
            req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
        )
        .unwrap();
        ctx.prepare_count(&Input::of(req), &translated, &baseline).await
    } else {
        // generate(): translated clients always stream upstream.
        let original = translate::original(
            req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
        )
        .unwrap();
        ctx.prepare_messages(
            &Input::of(req),
            &translated,
            &original,
            stream || source != Format::Claude,
        )
        .await
    }
}

fn assert_scenario_body(
    name: &str,
    scenario: &Value,
    upstream: &Value,
    prepared: &Prepared,
    source: Format,
    prompt_id: &regex::Regex,
) {
    // With execution metadata a new turn takes the continuity store's fresh random
    // prompt ID (uuid.NewString in Go) instead of the deterministic fingerprint one.
    let random_prompt = |text: &str| {
        if scenario["execution_session"].is_string() {
            prompt_id.replace_all(text, "cc_prompt_id=<random>;").into_owned()
        } else {
            text.to_owned()
        }
    };
    let mut go_body = super::go_exec::without_guessed_max_tokens(
        source,
        scenario["body"].as_str().unwrap().as_bytes(),
        upstream["body"].as_str().unwrap(),
    );
    if RELOCATES_API_KEY_SYSTEM.contains(&name) {
        let relocated = with_relocated_system(&go_body);
        assert_ne!(relocated, go_body, "{name}: Go kept no caller system text top-level");
        go_body = relocated;
    }
    // This recording has an implicit five-minute tool breakpoint before both hours.
    if name == "explicit-oauth-cloaked" {
        go_body = rawjson::delete(&go_body, "messages.1.content.0.cache_control.ttl");
        go_body = rawjson::delete(&go_body, "messages.4.content.1.cache_control.ttl");
    }
    assert_eq!(
        random_prompt(&normalize_random(&prepared.body)),
        random_prompt(&normalize_random(&go_body)),
        "{name}: upstream body"
    );
    // The masked CCH must still sign the body as sent (signing runs last).
    assert_eq!(
        super::signing::sign(prepared.body.clone()).unwrap(),
        prepared.body,
        "{name}: CCH"
    );
}

fn assert_scenario_headers(
    name: &str,
    upstream: &Value,
    prepared: &Prepared,
    ctx: &Ctx<'_>,
    req: &ExecRequest,
    count: bool,
) {
    let mut ours: Vec<(String, String)> = prepared.headers.clone();
    ours.sort_by(|a, b| a.0.cmp(&b.0));
    let theirs: Vec<(String, String)> = upstream["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
        .collect();
    let names = |h: &[(String, String)]| h.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
    assert_eq!(names(&ours), names(&theirs), "{name}: header names and casing");
    for ((k, a), (_, b)) in ours.iter().zip(&theirs) {
        if k.eq_ignore_ascii_case("user-agent") && api_key_identity(ctx, req, count) {
            assert_eq!(a, "cooker", "{name}: API-key identity");
            continue;
        }
        if k.eq_ignore_ascii_case("x-client-request-id") && b != "9b6a3f8e-1c2d-4e5f-8a9b-0c1d2e3f4a5b" {
            continue;
        }
        if k == "X-Claude-Code-Session-Id" && name.starts_with("apikey-cloak") {
            continue;
        }
        // The default User-Agent names the build: CLIProxyAPI/dev in Go's generator.
        if let Some(go_version) = b.strip_prefix("CLIProxyAPI/") {
            assert_eq!(go_version, "dev", "{name}: header {k}");
            assert_eq!(
                a,
                &format!("CLIProxyAPI/{}", env!("CARGO_PKG_VERSION")),
                "{name}: header {k}"
            );
            continue;
        }
        assert_eq!(a, b, "{name}: header {k}");
    }
}

/// The request shape a scenario was recorded with.
struct Mode {
    count: bool,
    stream: bool,
    source: Format,
}

async fn assert_scenario_reply(
    name: &str,
    scenario: &Value,
    upstream: &Value,
    ctx: &Ctx<'_>,
    prepared: Prepared,
    mode: Mode,
) {
    let reply = upstream["reply"].as_str().unwrap();
    let output: Vec<String> = scenario["output"]
        .as_array()
        .map(|o| o.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default();
    if mode.source != Format::Claude {
        // Translated clients: only the upstream request is compared here.
        return;
    }
    let finished = finish_reply(scenario, ctx, &prepared).await;
    if let Some(info) = scenario["error_info"].as_object() {
        let error = finished
            .err()
            .unwrap_or_else(|| panic!("{name}: Go failed, Rust succeeded"));
        assert_go_error(name, scenario, info, error);
        return;
    }
    if scenario["reply"]["body_b64"].is_string() {
        let Ok(RawResponse {
            body: ResponseBody::Stream(raw),
            ..
        }) = finished
        else {
            panic!("{name}: Rust failed where Go succeeded");
        };
        let decoded = collect(raw).await.unwrap();
        assert_eq!(decoded, output[0].as_bytes(), "{name}: decoded body");
        return;
    }
    let request_id = scenario["reply"]["headers"]
        .as_array()
        .and_then(|h| h.iter().find(|kv| kv[0] == "Request-Id"))
        .map(|kv| kv[1].as_str().unwrap().to_owned())
        .unwrap_or_default();
    if mode.count {
        assert_eq!(output, [reply], "{name}: count passthrough");
    } else if mode.stream {
        let raw = futures_util::stream::iter([Ok(Bytes::from(reply.to_owned()))]).boxed();
        let mut prepared = prepared;
        let completion = ctx.completion(&mut prepared);
        let events: Vec<String> = stream::relay(
            raw,
            prepared.reverse.clone(),
            Box::new(move |id| completion.complete(&id, &request_id)),
            Default::default(),
            Default::default(),
        )
        .map(|e| String::from_utf8(e.unwrap().to_vec()).unwrap())
        .collect()
        .await;
        assert_eq!(events, output, "{name}: SSE events");
    } else {
        let restored = alias::restore_response(reply, &prepared.reverse).unwrap();
        assert_eq!([restored], output.as_slice(), "{name}: restored response");
        let mut prepared = prepared;
        ctx.completion(&mut prepared)
            .complete(&rawjson::string(reply, "id"), &request_id);
    }
}
