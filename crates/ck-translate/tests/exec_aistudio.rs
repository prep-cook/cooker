//! The AI Studio contract arm against the historical Go relay recordings
//! (`ck-provider/tests/fixtures/aistudio_go.json`, `aistudio_go_v8.0.35.json`), replayed by a
//! scripted browser session: every client protocol's request reaches the browser as the old
//! route relayed it (transport fields exact, the body JSON-equal), and the client sees what
//! the old route answered, compared by meaning (text, stop reason, usage) since its bytes now
//! come from the client egress. Failures keep their status and message.

#[path = "support/attempt_quota.rs"]
mod attempt_quota;
mod support;

use std::sync::Arc;
use std::time::Duration;

use ck_config::Config;
use ck_provider::aistudio::AiStudioExecutor;
use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, RequestIngress, ResponseEgress};
use ck_provider::credential::Credential;
use ck_provider::exec::ExecError;
use ck_provider::wsrelay::Relay;
use ck_provider::{Executors, GoogleExecutors};
use ck_stream::{Read, ScratchLease, Writer};
use serde_json::{Value, json};
use support::{Exchange, Streams, identity};

#[path = "exec_aistudio/client_tools.rs"]
mod client_tools;
#[path = "exec_aistudio/relay_parity.rs"]
mod relay_parity;
use relay_parity::{assert_outcome, check_frame};
#[path = "exec_aistudio/relay_usage.rs"]
mod relay_usage;

const FIXTURE: &str = include_str!("../../ck-provider/tests/fixtures/aistudio_go.json");
const FIXTURE_V8_0_35: &str = include_str!("../../ck-provider/tests/fixtures/aistudio_go_v8.0.35.json");
const CHANNEL: &str = "aistudio-test";
const LIMIT: u64 = 1 << 20;

const MULTI_EVENT_CHAT: &str = "stream_openai_two_events_one_chunk";

/// The recorded scenarios, the v8.0.35 recordings replacing their base ones, plus the
/// baseline test's generated Gemini variants (native request fields follow the client).
fn scenarios() -> Vec<Value> {
    let mut base: Value = serde_json::from_str(FIXTURE).unwrap();
    let newer: Value = serde_json::from_str(FIXTURE_V8_0_35).unwrap();
    let cases = base["scenarios"].as_array_mut().unwrap();
    for case in newer["scenarios"].as_array().unwrap() {
        match cases.iter_mut().find(|c| c["name"] == case["name"]) {
            Some(slot) => *slot = case.clone(),
            None => cases.push(case.clone()),
        }
    }
    let mut scenarios = cases.clone();
    for mode in ["execute_gemini", "stream_gemini_sse", "stream_gemini_bare"] {
        let template = scenarios.iter().find(|s| s["name"] == mode).unwrap().clone();
        for (name, fields) in [
            ("omitted_defaults", json!({})),
            ("empty_safety", json!({"safetySettings": []})),
            (
                "explicit_safety",
                json!({"safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_ONLY_HIGH"}]}),
            ),
            (
                "schema_dialect",
                json!({
                    "generationConfig": {
                        "responseMimeType": "application/json",
                        "responseSchema": {"type": "OBJECT", "properties": {"tags": {"type": "ARRAY", "items": {"type": "STRING"}}}, "required": ["tags"]}
                    },
                    "tools": [{"functionDeclarations": [{"name": "tag", "parameters": {"type": "OBJECT", "properties": {"tag": {"type": "STRING"}}}}]}]
                }),
            ),
            (
                "json_schema_and_output_limit",
                json!({
                    "generationConfig": {
                        "maxOutputTokens": 73,
                        "responseMimeType": "application/json",
                        "responseJsonSchema": {"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"]}
                    },
                    "tools": [{"functionDeclarations": [{"name": "tag", "parametersJsonSchema": {"type": "object", "properties": {"tag": {"type": "string"}}}}]}]
                }),
            ),
        ] {
            let mut scenario = template.clone();
            scenario["name"] = json!(format!("{mode}_{name}"));
            let mut input: Value = serde_json::from_str(template["payload"].as_str().unwrap()).unwrap();
            input
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            scenario["payload"] = json!(input.to_string());
            let mut frame: Value = serde_json::from_str(template["frames"][0].as_str().unwrap()).unwrap();
            frame["payload"]["body"] = json!(input.to_string());
            scenario["frames"][0] = json!(frame.to_string());
            scenarios.push(scenario);
        }
    }
    scenarios
}

/// The production selector with its AI Studio executor on `relay`.
fn executors(relay: &Arc<Relay>) -> Executors {
    Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: GoogleExecutors {
            aistudio: AiStudioExecutor { relay: relay.clone() },
            ..Default::default()
        },
    }
}

/// What one attempt ended with: the failure before or after the answer started, and the
/// client bytes every published record renders to.
struct Outcome {
    error: Option<(u16, String)>,
    client: Vec<u8>,
    total_tokens: Option<u64>,
}

fn exchange(s: &Value) -> Exchange {
    let mut credential = Credential::relay_session(if s["disconnected"] == true {
        "aistudio-missing"
    } else {
        CHANNEL
    });
    for (k, v) in s["attributes"].as_object().into_iter().flatten() {
        credential.attributes.insert(k.clone(), v.as_str().unwrap().to_owned());
    }
    let mut exchange = Exchange::new(credential, s["model"].as_str().unwrap(), "");
    exchange.cfg = Config::parse(s["config"].as_str().unwrap_or_default()).unwrap();
    exchange.caller.principal = "fake-client-key".into();
    exchange.caller.provider = String::new();
    for (k, v) in s["headers"].as_object().into_iter().flatten() {
        exchange.headers.insert(
            http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.as_str().unwrap().parse().unwrap(),
        );
    }
    exchange.alt = s["alt"].as_str().filter(|a| !a.is_empty()).map(str::to_owned);
    if s["source"] == "gemini" {
        exchange.streaming = Some(s["op"] == "stream");
    }
    exchange
}

fn operation(s: &Value) -> Operation {
    match (s["op"].as_str().unwrap(), s["alt"].as_str()) {
        ("count", _) => Operation::CountTokens,
        (_, Some("responses/compact")) => Operation::Compact,
        _ => Operation::Generate,
    }
}

fn mode(s: &Value) -> BodyMode {
    if s["op"] == "stream" {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    }
}

/// Fences the client body through the selector and runs the attempt to its end.
async fn attempt(executors: &Executors, streams: &Streams, s: &Value, exchange: &Exchange) -> Outcome {
    let (store, id) = (&streams.store, identity(Direction::Request));
    let mut writer = streams.request();
    let body = s["payload"].as_str().unwrap().as_bytes();
    let op = operation(s);
    let model = s["model"].as_str().unwrap();
    match s["source"].as_str().unwrap() {
        "openai" => {
            let ingress = ck_translate::chat::request::Ingress::new(&mut writer, store, id, op, LIMIT).unwrap();
            run(executors, streams, s, exchange, writer, ingress, body).await
        }
        "claude" => {
            let ingress = ck_translate::anthropic::request::Ingress::new(&mut writer, store, id, op, LIMIT).unwrap();
            run(executors, streams, s, exchange, writer, ingress, body).await
        }
        "openai-response" => {
            let ingress = ck_translate::responses::request::Ingress::new(&mut writer, store, id, op, LIMIT).unwrap();
            run(executors, streams, s, exchange, writer, ingress, body).await
        }
        "gemini" => {
            let ingress =
                ck_translate::gemini::request::Ingress::new(&mut writer, store, id, op, model, LIMIT).unwrap();
            run(executors, streams, s, exchange, writer, ingress, body).await
        }
        other => panic!("{}: no client protocol {other}", s["name"]),
    }
}

async fn run<I: RequestIngress>(
    executors: &Executors,
    streams: &Streams,
    s: &Value,
    exchange: &Exchange,
    mut writer: Writer,
    mut ingress: I,
    body: &[u8],
) -> Outcome {
    let response = streams.response(&writer);
    let readers = streams.readers(response.id());
    let settled = (response.allocator(), streams.reader(response.id()));
    let attempt = exchange.attempt();
    if operation(s) == Operation::Compact {
        // The old executor fixture supplies the model outside the payload. The HTTP
        // Responses ingress needs both fields to test the same refusal at the executor.
        let mut compact: Value = serde_json::from_slice(body).unwrap();
        compact["model"] = s["model"].clone();
        ingress.advance(&mut writer, compact.to_string().as_bytes()).unwrap();
    } else {
        ingress.advance(&mut writer, body).unwrap();
    }
    assert_eq!(executors.destination(&attempt), Some("aistudio"), "{}", s["name"]);
    let validated = match ingress
        .finish(&mut writer, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| executors.refence(&attempt, fenced.view()))
    {
        Ok(validated) => validated,
        Err(error) => panic!("{}: request fence: {error:?}", s["name"]),
    };
    // The server hands every executor the client body as received.
    let reply_limit = s["reply_limit"].as_u64().map(|limit| limit as usize);
    let mut request = exchange.request_with(validated, body).with_reply_limit(reply_limit);
    let started = match executors
        .start(&attempt, &mut request, &mut writer, response, readers)
        .await
    {
        Ok(started) => started,
        Err(error) => {
            let (usage, _) = ck_provider::usage_snapshot::read(settled.0, settled.1).await;
            return Outcome {
                error: Some(failure(&error)),
                client: Vec::new(),
                total_tokens: usage.attempt().and_then(|u| u.total_tokens),
            };
        }
    };
    let id = started.stream.id();
    let mut owner = started.stream;
    let outcome = if s["cancel_when_idle"] == true {
        match tokio::time::timeout(Duration::from_millis(300), started.producer).await {
            Ok(outcome) => outcome.expect("the producer does not panic"),
            Err(_) => Ok(()),
        }
    } else {
        started.producer.await.expect("the producer does not panic")
    };
    let total_tokens = if s["cancel_when_idle"] == true {
        None
    } else {
        let (usage, _) = ck_provider::usage_snapshot::read(settled.0, settled.1).await;
        usage.attempt().and_then(|u| u.total_tokens)
    };
    let client = render(streams, &mut owner, id, s);
    Outcome {
        total_tokens,
        error: outcome.err().map(|e| failure(&e)),
        client,
    }
}

fn failure(error: &ExecError) -> (u16, String) {
    (error.status, String::from_utf8_lossy(&error.body).into_owned())
}

fn lease_bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(lease.len());
    while bytes.len() < lease.len() {
        bytes.extend_from_slice(lease.chunk(bytes.len()).unwrap());
    }
    bytes
}

/// The client bytes the scenario's client egress writes for the published records.
fn render(streams: &Streams, owner: &mut Writer, id: u64, s: &Value) -> Vec<u8> {
    let (op, mode, rid) = (operation(s), mode(s), identity(Direction::Response));
    match s["source"].as_str().unwrap() {
        "openai" => {
            let mut egress = ck_translate::chat::egress::Egress::new(owner, rid, op, mode, true, |_| {}).unwrap();
            deliver(streams, owner, id, &mut egress)
        }
        "claude" => {
            let mut egress = ck_translate::anthropic::egress::Egress::new(owner, rid, op, mode, |_| {}).unwrap();
            deliver(streams, owner, id, &mut egress)
        }
        "openai-response" => {
            let mut egress = support::responses_egress(owner, op, mode).unwrap();
            deliver(streams, owner, id, &mut egress)
        }
        _ => {
            use ck_provider::codec::gemini::response::Framing;
            let framing = match (op, s["alt"].as_str(), mode) {
                (Operation::Generate, Some("json"), _) => Framing::JsonArray,
                (_, _, BodyMode::Streaming) => Framing::Sse,
                _ => Framing::Json,
            };
            let mut egress = ck_translate::gemini::egress::Egress::with_framing(owner, op, framing, |_| {}).unwrap();
            deliver(streams, owner, id, &mut egress)
        }
    }
}

fn deliver(streams: &Streams, owner: &mut Writer, id: u64, egress: &mut impl ResponseEgress) -> Vec<u8> {
    let mut reader = streams.reader(id);
    let mut out = Vec::new();
    while let std::task::Poll::Ready(Some(read)) = reader.try_next() {
        if let Read::Record(lease) = read {
            // A record the egress refuses (an error after the answer started) ends the output.
            if egress
                .advance(owner, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                })
                .is_err()
            {
                return out;
            }
        }
    }
    let _ = egress.finish();
    out
}

#[tokio::test]
async fn relay_scenarios_run_on_the_contract_arm() {
    assert!(run_relay_scenarios(|name| name != MULTI_EVENT_CHAT).await >= 40);
}

#[tokio::test]
async fn multiple_chat_events_in_one_relay_chunk() {
    assert_eq!(run_relay_scenarios(|name| name == MULTI_EVENT_CHAT).await, 1);
}

async fn run_relay_scenarios(accept: impl Fn(&str) -> bool) -> usize {
    let relay = Arc::new(Relay::default());
    let (session, mut frames) = relay.connect_as(CHANNEL.into());
    let executors = executors(&relay);
    let mut ran = 0;
    for s in &scenarios() {
        let name = s["name"].as_str().unwrap();
        // The old route's Codex-format callers have no client protocol on the contract arm.
        if s["source"] == "codex" || !accept(name) {
            continue;
        }
        let streams = Streams::new();
        let exchange = exchange(s);
        let replies = s["replies"].as_array().cloned().unwrap_or_default();
        let browser = async {
            let Ok(Some(frame)) = tokio::time::timeout(Duration::from_millis(200), frames.recv()).await else {
                return None;
            };
            let id = serde_json::from_str::<Value>(&frame).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            for reply in &replies {
                let mut message = json!({"id": id, "type": reply["type"]});
                if let Some(payload) = reply.get("payload") {
                    message["payload"] = payload.clone();
                }
                session.receive(message.to_string().as_bytes()).await.unwrap();
            }
            Some(frame)
        };
        let (frame, outcome) = tokio::join!(browser, attempt(&executors, &streams, s, &exchange));
        let actual: Vec<_> = frame.into_iter().collect();
        let frames_recorded = s["frames"].as_array().cloned().unwrap_or_default();
        assert_eq!(actual.len(), frames_recorded.len(), "{name}: frame count");
        if !actual.is_empty() {
            assert_eq!(exchange.usage.sent(), s["op"] != "count", "{name}: the send is marked");
        }
        for (actual, recorded) in actual.iter().zip(&frames_recorded) {
            check_frame(s, actual, recorded.as_str().unwrap());
        }
        assert_outcome(s, name, outcome).await;
        ran += 1;
    }
    assert!(!session.is_closed());
    ran
}
