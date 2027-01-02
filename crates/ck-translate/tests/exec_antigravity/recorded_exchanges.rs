use super::*;

#[path = "../../../ck-provider/tests/fixtures/antigravity_limits.rs"]
mod limits;

/// Every recorded CLIProxyAPI exchange, in recording order: the base set, minus the
/// scenarios v8.0.35 re-recorded under the same name, then the v8.0.27 and v8.0.35 sets
/// (`antigravity::tests` replays the same composition).
fn recorded() -> Vec<Value> {
    let set = |raw: &str| -> Vec<Value> {
        let fixture: Value = serde_json::from_str(raw).unwrap();
        fixture["executor"].as_array().unwrap().clone()
    };
    let newer = set(include_str!(
        "../../../ck-provider/tests/fixtures/antigravity_v8_0_35_go.json"
    ));
    let mut all: Vec<Value> = set(include_str!("../../../ck-provider/tests/fixtures/antigravity_go.json"))
        .into_iter()
        .filter(|s| !newer.iter().any(|n| n["name"] == s["name"]))
        .collect();
    all.extend(set(include_str!(
        "../../../ck-provider/tests/fixtures/antigravity_v8_0_27_go.json"
    )));
    all.extend(newer);
    all
}

pub(super) fn scenario(name: &str) -> Value {
    recorded()
        .into_iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no recorded scenario {name}"))
}

#[tokio::test]
async fn a_blocked_buffered_antigravity_chat_answer_has_a_filtered_choice() {
    let s = scenario("openai_pro_execute_merges_stream");
    for candidates in ["", r#", "candidates": []"#] {
        let answer = format!(
            "data: {{\"response\":{{\"promptFeedback\":{{\"blockReason\":\"SAFETY\"}}}}}}\n\n\
             data: {{\"response\":{{\"usageMetadata\":{{\"promptTokenCount\":8,\"totalTokenCount\":8}}{candidates}}}}}\n\n"
        );
        let upstream = StreamUpstream::start([Reply::sse(answer)]).await;
        let streams = Streams::new();
        let run = run_on(&streams, &s, &upstream, UsageSink::default()).await;
        let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done));
        let records = String::from_utf8(published.bytes()).unwrap();
        assert!(
            records
                .lines()
                .any(|line| line.contains(r#""native_finish_reason":"SAFETY""#)),
            "{records}"
        );
        let answer = delivered(&streams, &mut owner, run.client, run.operation, run.streaming);
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let choices = answer["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0]["message"]["role"], "assistant");
        assert_eq!(choices[0]["message"]["content"], "");
        assert_eq!(choices[0]["finish_reason"], "content_filter");
        assert_eq!(answer["usage"]["prompt_tokens"], 8);
    }
}

#[tokio::test]
async fn a_split_antigravity_answer_publishes_its_served_model() {
    let s = scenario("gemini_stream");
    let served = "gemini-served";
    assert_ne!(s["model"], served);
    let body = concat!(
        r#"data: {"response":{"modelVersion":"gemini-served","candidates":[{"content":{"role":"model","parts":[{"text":"hel"}]}}]}}"#,
        "\n\n",
        r#"data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"lo"}]},"finishReason":"STOP"}]}}"#,
        "\n\n",
    );
    let upstream = StreamUpstream::start([Reply::sse(body).byte_at_a_time()]).await;
    let streams = Streams::new();
    let run = run_on(&streams, &s, &upstream, UsageSink::default()).await;
    let (outcome, published, _) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    let bytes = published.bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    let start = text
        .split("\n\n")
        .find(|record| record.starts_with("event: x_ck.response.start\n"))
        .unwrap();
    let data = start.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
    let data: Value = serde_json::from_str(data).unwrap();
    assert_eq!(data["model"], served);
}

#[tokio::test]
async fn between_tools_uses_antigravitys_off_setting_unless_effort_is_explicit() {
    for (kind, effort, expected) in [
        ("disabled", None, "minimal"),
        ("between_tools", None, "minimal"),
        ("between_tools", Some("high"), "high"),
    ] {
        let mut s = scenario("claude_stream_gemini_model");
        s["resolve_model"] = true.into();
        let mut payload: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
        payload["thinking"] = serde_json::json!({"type": kind});
        if let Some(effort) = effort {
            payload["output_config"] = serde_json::json!({"effort": effort});
        }
        s["payload"] = payload.to_string().into();
        let streams = Streams::new();
        let run = run(&streams, &s).await;
        let _started = run.started.expect("the upstream answers");
        let sent: Value = serde_json::from_slice(&run.captured[0].body).unwrap();
        assert_eq!(
            sent.pointer("/request/generationConfig/thinkingConfig/thinkingLevel")
                .and_then(Value::as_str),
            Some(expected),
            "{kind} with effort {effort:?}"
        );
    }
}

/// CLIProxyAPI's random and versioned values, as its own replay tests normalize them.
fn normalize(text: &str) -> String {
    let rules = [
        (r#""requestId":"agent-[0-9a-f-]{36}""#, r#""requestId":"agent-<uuid>""#),
        (
            r#""requestId":"image_gen/[0-9]{13}/[0-9a-f-]{36}/12""#,
            r#""requestId":"image_gen/<ms>/<uuid>/12""#,
        ),
        (
            r"antigravity/hub/[0-9.]+ darwin/arm64",
            "antigravity/hub/<v> darwin/arm64",
        ),
        (r"(resp|cmp)_ag_compact_[0-9]+", "${1}_ag_compact_<nano>"),
        (r"cpa-ag-compact-v1:[A-Za-z0-9_-]+", "cpa-ag-compact-v1:<capsule>"),
        (r#""(created_at|completed_at|created)":1[0-9]{9}"#, r#""$1":<unix>"#),
    ];
    rules.iter().fold(text.to_owned(), |text, (pattern, with)| {
        regex::Regex::new(pattern)
            .unwrap()
            .replace_all(&text, *with)
            .into_owned()
    })
}

/// The recorded upstream request: request line target, headers and JSON body.
fn recorded_request(s: &Value) -> (String, Vec<(String, String)>, Value) {
    let wire = s["request"].as_str().unwrap();
    let (head, body) = wire.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let target = lines.next().unwrap().split(' ').nth(1).unwrap().to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .filter(|(n, _)| !["Host", "Content-Length", "Accept-Encoding"].contains(n))
        .map(|(n, v)| (n.to_owned(), normalize(v)))
        .collect();
    (target, headers, serde_json::from_str(&normalize(body)).unwrap())
}

fn assert_request(name: &str, captured: &Captured, s: &Value) {
    let (target, headers, mut body) = recorded_request(s);
    if let Some(limit) = limits::recorded_limit(name) {
        body["request"]["generationConfig"]["maxOutputTokens"] = limit.into();
    }
    assert_eq!(captured.method, "POST", "{name}");
    assert_eq!(captured.path, target, "{name}: request target");
    for (header, value) in headers {
        assert_eq!(captured.header(&header).map(normalize), Some(value), "{name}: {header}");
    }
    let sent: Value = serde_json::from_str(&normalize(&String::from_utf8_lossy(&captured.body))).unwrap();
    assert_eq!(sent, body, "{name}: request body");
}

fn assert_usage(name: &str, published: &Published, s: &Value) {
    let want = |key: &str| s["usage"][key].as_u64().unwrap();
    let Some(got) = usage(published) else {
        assert_eq!(want("total_tokens"), 0, "{name}: the upstream reported usage");
        return;
    };
    let count = |key: &str| got[key].as_u64().unwrap_or(0);
    assert_eq!(count("input_tokens"), want("input_tokens"), "{name}: input in {got}");
    assert_eq!(
        count("output_tokens"),
        want("output_tokens") + want("reasoning_tokens"),
        "{name}: output in {got}"
    );
    // A protocol without a total (Anthropic) leaves the canonical total derived.
    let derived = |key: &str| got["derived"].as_array().is_some_and(|d| d.iter().any(|k| k == key));
    if !derived("total_tokens") {
        assert_eq!(count("total_tokens"), want("total_tokens"), "{name}: total in {got}");
    }
    assert_eq!(
        count("cache_read_tokens"),
        want("cached_tokens"),
        "{name}: cache read in {got}"
    );
    if got.get("reasoning_tokens").is_some() {
        assert_eq!(
            count("reasoning_tokens"),
            want("reasoning_tokens"),
            "{name}: reasoning in {got}"
        );
    }
}

/// Every JSON string under one of `keys` in `text`, which holds JSON documents and SSE `data:`
/// lines.
pub(super) fn strings(text: &str, keys: &[&str]) -> Vec<String> {
    fn walk(value: &Value, keys: &[&str], out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    match v {
                        Value::String(s) if keys.contains(&k.as_str()) && !s.is_empty() => out.push(s.clone()),
                        _ => walk(v, keys, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, keys, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let documents = std::iter::once(text).chain(text.lines().filter_map(|l| l.strip_prefix("data:")));
    for document in documents {
        if let Ok(value) = serde_json::from_str::<Value>(document.trim()) {
            walk(&value, keys, &mut out);
        }
    }
    out
}

/// The client receives every signature CLIProxyAPI gave it and every text the upstream sent.
fn assert_client_output(name: &str, delivered: &str, s: &Value) {
    let mut recorded = s["output"].as_str().unwrap_or_default().to_owned();
    for chunk in s["chunks"].as_array().into_iter().flatten() {
        recorded.push('\n');
        recorded.push_str(chunk.as_str().unwrap());
    }
    let delivered = &normalize(delivered);
    // Ruling 68: a Claude model's signature reaches the client as the upstream sent it, where
    // CLIProxyAPI decodes it; Gemini models keep CLIProxyAPI's carriers.
    let signatures = if s["model"].as_str().unwrap().contains("claude") {
        strings(s["upstream"]["body"].as_str().unwrap(), &["thoughtSignature"])
    } else {
        strings(&recorded, &["signature", "encrypted_content", "thoughtSignature"])
    };
    for signature in signatures {
        let signature = normalize(&signature);
        assert!(
            delivered.contains(&signature),
            "{name}: signature {signature} missing from {delivered}"
        );
    }
    for text in strings(s["upstream"]["body"].as_str().unwrap(), &["text"]) {
        if !recorded.contains(&text) {
            continue;
        }
        assert!(
            delivered.contains(&text) || delivered.contains(&serde_json::to_string(&text).unwrap()[1..]),
            "{name}: text {text:?} missing from {delivered}"
        );
    }
}

/// Runs one recorded scenario and compares every observable with the recording.
async fn replay(s: &Value) {
    let name = s["name"].as_str().unwrap();
    let streams = Streams::new();
    let run = run(&streams, s).await;
    match s["request"].is_null() {
        true => assert!(run.captured.is_empty(), "{name}: CLIProxyAPI sent nothing upstream"),
        false => assert_request(name, run.captured.first().expect("one upstream request"), s),
    }
    if let Some(want) = s["error"].as_object() {
        // A refusal before the answer fails the attempt; one after it ends the producer.
        let error = match run.started {
            Err(error) => error,
            Ok(started) => produce(&streams, started)
                .await
                .0
                .expect_err("the upstream failure ends the answer"),
        };
        // Go's status 0 is an error without a status code (a scanner error); a Rust error
        // always carries one, so only the message is compared.
        let status = want["status"].as_u64().unwrap();
        if status != 0 {
            assert_eq!(error.status as u64, status, "{name}: status");
        }
        assert_eq!(
            normalize(&String::from_utf8_lossy(&error.body)),
            normalize(want["message"].as_str().unwrap()),
            "{name}: body"
        );
        let retry = want.get("retry_after_ms").and_then(Value::as_u64);
        assert_eq!(
            error.retry_after.map(|d| d.as_millis() as u64),
            retry,
            "{name}: retry after"
        );
        return;
    }
    let Run {
        started,
        client,
        operation,
        streaming,
        ..
    } = run;
    let started = started.unwrap_or_else(|e| panic!("{name}: {} {}", e.status, String::from_utf8_lossy(&e.body)));
    let (outcome, published, mut owner) = produce(&streams, started).await;
    outcome.unwrap_or_else(|e| panic!("{name}: {}", String::from_utf8_lossy(&e.body)));
    assert_eq!(published.terminal, Some(Terminal::Done), "{name}");
    if operation == Operation::Generate {
        assert_usage(name, &published, s);
    }
    let delivered = if client == Client::Gemini && streaming && s["alt"] == "json" {
        let mut egress = gemini::egress::Egress::for_response(
            &mut owner,
            identity(Direction::Response),
            operation,
            ck_provider::codec::gemini::response::Framing::JsonArray,
            |_| {},
        )
        .unwrap();
        let delivered = deliver(&streams, &mut owner, &mut egress);
        assert!(serde_json::from_str::<Value>(&delivered).unwrap().is_array(), "{name}");
        delivered
    } else {
        delivered(&streams, &mut owner, client, operation, streaming)
    };
    assert_client_output(name, &delivered, s);
}

/// Recorded exchanges answered differently here, with the reason. Each must
/// still differ from its recording, so an entry cannot outlive its difference.
const DEVIATIONS: &[(&str, &str)] = &[
    (
        "gemini_function_response_roles",
        "the Gemini request codec refuses the request at the fence (Schema)",
    ),
    (
        "gemini_function_response_name_match",
        "the Gemini request codec refuses the request at the fence (Schema)",
    ),
    (
        "trailing_thought_plain_summary",
        "the Gemini request codec refuses the request at the fence (Schema)",
    ),
    (
        "trailing_thought_with_call",
        "the Gemini request codec drops `thought: true` from a function-call part",
    ),
    (
        "image_model_execute",
        "the canonical stream decodes inline media, and the recorded image data `iVBOR` is not base64",
    ),
    (
        "go_stream_empty_gemini",
        "an empty answer ends the attempt at the response ingress",
    ),
    (
        "go_stream_empty_openai",
        "an empty answer ends the attempt at the response ingress",
    ),
    (
        "stream_split_payload_gemini",
        "the Antigravity steps forward the joined payload with its line breaks, which is not one \
         SSE event for the Gemini response ingress",
    ),
    (
        "replay_after_completed_gemini",
        "the Gemini response ingress refuses a chunk after the finish reason, which CLIProxyAPI forwards",
    ),
    (
        "replay_apply_patch_failure_at_terminal",
        "the attempt fails with the same 502, but the Responses ingress reports its own message",
    ),
    (
        "stream_split_payload_claude",
        "the canonical stream accounts the usage the upstream reported (contract §8); CLIProxyAPI \
         recorded none",
    ),
    (
        "go_stream_no_finish_reason_gemini",
        "the canonical stream accounts the usage the upstream reported (contract §8); CLIProxyAPI \
         recorded none",
    ),
    (
        "stream_client_drop_mid_read",
        "a client disconnect does not stop the producer (Settled), so the short upstream body \
         fails the attempt where CLIProxyAPI stopped at the drop",
    ),
    (
        "stream_client_drop_after_terminal",
        "a client disconnect does not stop the producer (Settled), so the short upstream body \
         fails the attempt where CLIProxyAPI stopped at the drop",
    ),
    (
        "stream_client_drop_after_terminal_claude",
        "a client disconnect does not stop the producer (Settled), so the short upstream body \
         fails the attempt where CLIProxyAPI stopped at the drop",
    ),
    (
        "replay_drop_before_terminal",
        "a client disconnect does not stop the producer (Settled), so the short upstream body \
         fails the attempt where CLIProxyAPI stopped at the drop",
    ),
    (
        "replay_drop_after_terminal",
        "a client disconnect does not stop the producer (Settled), so the short upstream body \
         fails the attempt where CLIProxyAPI stopped at the drop",
    ),
];

/// Recorded exchanges this harness cannot drive, with the provider test that replays them.
const NOT_REPLAYED: &[(&str, &str)] = &[
    (
        "execute_in_short_cooldown",
        "needs the cooldown an earlier scenario opened on one executor under a pinned clock \
         (test-only `cooldown_now`); antigravity::tests::replay::go_reference_scenarios",
    ),
    (
        "credits_flag_without_config",
        "needs the cooldown an earlier scenario opened on one executor under a pinned clock \
         (test-only `cooldown_now`); antigravity::tests::replay::go_reference_scenarios",
    ),
    (
        "claude_web_search_grounding",
        "a scripted multi-request upstream with grounding redirects; \
         antigravity::tests::web_search_grounding_matches_go",
    ),
    (
        "compaction_alt_stream_rejected",
        "no contract request expresses a streamed compact: the Responses codec refuses `stream` \
         on compact at the fence; antigravity::tests::replay::go_reference_scenarios",
    ),
    (
        "count_429",
        "no contract request expresses a Chat token count: the Chat codec refuses it \
         (Unsupported); antigravity::tests::replay::go_reference_scenarios",
    ),
];

/// The text a panic carried.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

/// Every recorded CLIProxyAPI exchange, run through the selector's Antigravity arm in
/// recording order: the upstream request, the refusal or the canonical usage, and what the
/// client receives. This covers every client protocol, credits, refusals, token counts,
/// compaction (ruling 70) and the replay ledger's turns (ruling 69).
#[tokio::test]
async fn every_recorded_exchange_matches_cliproxyapi() {
    let (mut failures, mut deviated) = (Vec::new(), 0);
    for s in recorded() {
        let name = s["name"].as_str().unwrap().to_owned();
        if NOT_REPLAYED.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(replay(&s)))
            .await
            .map_err(panic_text);
        match (DEVIATIONS.iter().any(|(n, _)| *n == name), outcome) {
            (false, Ok(())) => {}
            (false, Err(e)) => failures.push(format!("{name}: {e}")),
            (true, Ok(())) => failures.push(format!("{name}: matches its recording; remove it from DEVIATIONS")),
            (true, Err(_)) => deviated += 1,
        }
    }
    assert!(
        failures.is_empty(),
        "{} exchanges differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(
        deviated,
        DEVIATIONS.len(),
        "every DEVIATIONS entry names a recorded exchange"
    );
    let names: Vec<Value> = recorded().into_iter().map(|s| s["name"].clone()).collect();
    for (name, _) in NOT_REPLAYED {
        assert!(
            names.contains(&Value::from(*name)),
            "NOT_REPLAYED names no recorded exchange: {name}"
        );
    }
}
