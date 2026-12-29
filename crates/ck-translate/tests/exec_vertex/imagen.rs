//! Imagen models: a service account's buffered generation sends Imagen's own `predict`
//! body. A native Gemini client gets Go's reply envelope. Other Imagen generation sends a
//! Gemini upload to `predict`. The upstream bytes are Go's (`vertex_go.json`
//! `sa_imagen_*`, `key_imagen_*`).

use super::*;

#[path = "../../../ck-provider/tests/support/vertex_imagen.rs"]
mod google_fixture;
use google_fixture::{GoogleProxy, PREDICTIONS, TOKEN, recorded_output, recorded_predict_text, scenario};

const IMAGEN: &str = "imagen-3.0-generate-002";

fn executors_at(google: &GoogleProxy) -> Executors {
    let mut executors = executors();
    executors.google.vertex = google.executor();
    executors
}

fn account(google: &GoogleProxy, model: &str) -> Exchange {
    let mut credential = credential("vertex", "", "");
    credential.attributes.remove("api_key");
    credential.attributes.remove("base_url");
    credential.metadata = google.metadata();
    Exchange::new(credential, model, "/client")
}

const PREDICT: &str =
    "/v1/projects/proj/locations/us-central1/publishers/google/models/imagen-3.0-generate-002:predict";

#[tokio::test]
async fn imagen_models_send_what_go_sent() {
    for model in ["imagen-4.0-generate-001", "Imagen-3.0(high)"] {
        let exchange = Exchange::new(credential("vertex", "http://127.0.0.1:1", KEY), model, "/client");
        assert_eq!(executors().destination(&exchange.attempt()), Some("gemini"));
    }
}

/// Imagen's own body, read from the Gemini upload, at `predict`; the answer reaches the
/// client as Go's Gemini response (`sa_imagen_predict`'s output: two images, `STOP`,
/// zero usage). The Chat client fixture only supplies the prompt; the actual native Gemini
/// HTTP test supplies the additional Imagen options and checks the exact response envelope.
#[tokio::test]
async fn a_service_account_sends_imagen_format_to_predict() {
    let streams = Streams::new();
    let google = GoogleProxy::start(vec![TOKEN, PREDICTIONS]).await;
    let exchange = account(&google, IMAGEN);
    let body = r#"{"model":"m","stream":false,"messages":[{"role":"user","content":"a red fox"}]}"#;
    let run = run_on_with(
        &executors_at(&google),
        &streams,
        &exchange,
        Client::Chat,
        Operation::Generate,
        body,
        7,
    )
    .await;
    let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    let requests = google.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "/token");
    assert_eq!(requests[1].0, PREDICT);
    assert_eq!(
        String::from_utf8_lossy(&requests[1].1),
        r#"{"instances":[{"prompt":"a red fox"}],"parameters":{"sampleCount":1}}"#
    );
    let id = identity(Direction::Response);
    let mut native =
        gemini::egress::Egress::new(&mut owner, id, Operation::Generate, BodyMode::Buffered, |_| {}).unwrap();
    let mut native: Value = serde_json::from_str(&deliver(&streams, &mut owner, &mut native)).unwrap();
    // The Gemini egress numbers every candidate; Go's converted answer did not.
    assert_eq!(native["candidates"][0]["index"].take(), json!(0));
    native["candidates"][0].as_object_mut().unwrap().remove("index");
    let golden = recorded_output("sa_imagen_predict");
    assert_eq!(native["candidates"], golden["candidates"]);
    assert_eq!(
        native["usageMetadata"]["totalTokenCount"],
        golden["usageMetadata"]["totalTokenCount"]
    );
    assert_eq!(native["modelVersion"], golden["modelVersion"]);
}

/// A Chat client's prompt is its last user message (`sa_imagen_messages_prompt`), and a
/// request without one is refused before anything is sent (`sa_imagen_no_prompt`).
#[tokio::test]
async fn a_chat_prompt_reaches_imagen_and_a_missing_one_is_refused() {
    let streams = Streams::new();
    let google = GoogleProxy::start(vec![TOKEN, PREDICTIONS]).await;
    let exchange = account(&google, "imagen-4.0-ultra");
    let body = r#"{"model":"m","messages":[{"role":"system","content":""},{"role":"user","content":"a cat"}]}"#;
    let run = run_on_with(
        &executors_at(&google),
        &streams,
        &exchange,
        Client::Chat,
        Operation::Generate,
        body,
        64,
    )
    .await;
    produce(&streams, run.started.unwrap()).await.0.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&google.requests()[1].1),
        recorded_predict_text("sa_imagen_messages_prompt")
    );

    let google = GoogleProxy::start(vec![TOKEN]).await;
    let exchange = account(&google, "imagen-4.0-ultra");
    let body = r#"{"model":"m","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]}]}"#;
    let error = run_on_with(
        &executors_at(&google),
        &streams,
        &exchange,
        Client::Chat,
        Operation::Generate,
        body,
        64,
    )
    .await
    .started
    .err()
    .unwrap();
    assert_eq!(&*error.body, b"imagen: no prompt found in request");
    assert!(google.requests().is_empty());
}

/// An API key's Imagen generation, buffered or streamed, is the Gemini upload at
/// `predict` without `alt=sse`. Neither one synthesizes candidates around predictions.
#[tokio::test]
async fn an_api_key_sends_the_gemini_upload_to_predict() {
    for (body, mode) in [
        (
            r#"{"stream":false,"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            BodyMode::Buffered,
        ),
        (
            r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            BodyMode::Streaming,
        ),
    ] {
        let streams = Streams::new();
        let raw = if mode == BodyMode::Buffered {
            PREDICTIONS
        } else {
            r#"{"predictions":[]}"#
        };
        let upstream = StreamUpstream::start([Reply::json(raw)]).await;
        let exchange = Exchange::new(credential("vertex", &upstream.url(), KEY), IMAGEN, "/client");
        let run = run_on(&streams, &exchange, Client::Gemini, Operation::Generate, body, 64).await;
        let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
        outcome.unwrap();
        assert_eq!(published.terminal, Some(Terminal::Done));
        let captured = &upstream.captured()[0];
        assert_api_key_request(captured, "/v1/publishers/google/models/imagen-3.0-generate-002:predict");
        let upload = json_body(captured);
        assert_eq!(upload["contents"], json!([{"role": "user", "parts": [{"text": "hi"}]}]));
        assert!(upload.get("instances").is_none());
        let id = identity(Direction::Response);
        let mut native = gemini::egress::Egress::new(&mut owner, id, Operation::Generate, mode, |_| {}).unwrap();
        let native = deliver(&streams, &mut owner, &mut native);
        if mode == BodyMode::Buffered {
            assert_eq!(
                serde_json::from_str::<Value>(&native).unwrap(),
                recorded_output("key_imagen_untranslated_response")
            );
        } else {
            let golden = scenario("key_imagen_stream");
            assert_eq!(native, format!("data: {}\n\n", golden["chunks"][0].as_str().unwrap()));
        }
    }
}

/// A service account's streamed Imagen generation is the Gemini upload at `predict` too
/// (`sa_imagen_stream`), without `alt=sse`.
#[tokio::test]
async fn a_streamed_service_account_generation_sends_the_gemini_upload() {
    let streams = Streams::new();
    let google = GoogleProxy::start(vec![TOKEN, "{}"]).await;
    let exchange = account(&google, IMAGEN);
    let body = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let run = run_on_with(
        &executors_at(&google),
        &streams,
        &exchange,
        Client::Chat,
        Operation::Generate,
        body,
        64,
    )
    .await;
    let _ = produce(&streams, run.started.unwrap()).await;
    let requests = google.requests();
    assert_eq!(requests[1].0, PREDICT);
    let upload: Value = serde_json::from_slice(&requests[1].1).unwrap();
    assert!(upload.get("instances").is_none());
    assert_eq!(upload["contents"][0]["parts"][0]["text"], "hi");
}

const WRAPPED: &str = "EiIKIAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const BARE: &str = "AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const BYPASS: &str = "skip_thought_signature_validator";
const COUNT: &str = r#"{"totalTokens":9}"#;

fn signed_history() -> String {
    json!({"contents":[
        {"role":"user","parts":[{"text":"hi"}]},
        {"role":"model","parts":[
            {"text":"wrapped thought","thought":true,"thoughtSignature":WRAPPED},
            {"text":"Vertex thought","thought":true,"thoughtSignature":BARE},
            {"functionCall":{"name":"weather","args":{}},"thoughtSignature":WRAPPED},
            {"functionCall":{"name":"time","args":{}},"thoughtSignature":WRAPPED},
            {"functionCall":{"name":"date","args":{}},"thoughtSignature":BARE},
            {"text":"wrapped text","thoughtSignature":WRAPPED}
        ]},
        {"role":"user","parts":[
            {"functionResponse":{"name":"weather","response":{}}},
            {"functionResponse":{"name":"time","response":{}}},
            {"functionResponse":{"name":"date","response":{}}}
        ]}
    ]})
    .to_string()
}

fn assert_thought_signatures(body: Value, wrapped: bool) {
    let parts = body["contents"][1]["parts"].as_array().unwrap();
    let got: Vec<_> = parts.iter().map(|part| part["thoughtSignature"].as_str()).collect();
    let expected = if wrapped {
        [
            Some(WRAPPED),
            Some(BARE),
            Some(WRAPPED),
            Some(WRAPPED),
            Some(BARE),
            Some(WRAPPED),
        ]
    } else {
        [None, Some(BARE), Some(BYPASS), None, Some(BARE), None]
    };
    assert_eq!(got, expected, "{body}");
    assert_eq!(parts[0]["text"], "wrapped thought");
    assert_eq!(parts[5]["text"], "wrapped text");
}

#[tokio::test]
async fn google_vertex_replaces_or_drops_wrapped_thought_signatures() {
    let streams = Streams::new();
    let body = signed_history();
    for (key, op, reply, method) in [
        (true, Operation::Generate, JSON, ":generateContent"),
        (true, Operation::Generate, SSE, ":streamGenerateContent?alt=sse"),
        (false, Operation::Generate, JSON, ":generateContent"),
        (false, Operation::Generate, SSE, ":streamGenerateContent?alt=sse"),
        (false, Operation::CountTokens, COUNT, ":countTokens"),
    ] {
        let google = GoogleProxy::start(if key { vec![reply] } else { vec![TOKEN, reply] }).await;
        let exchange = if key {
            let mut cred = credential("vertex", "https://aiplatform.googleapis.com", KEY);
            cred.attributes
                .insert("proxy_url".into(), format!("http://{}", google.addr));
            Exchange::new(cred, MODEL, "/client")
        } else {
            account(&google, MODEL)
        };
        let mut wire: Value = serde_json::from_str(&body).unwrap();
        if reply == JSON {
            wire["generationConfig"] = json!({"candidateCount":2});
        }
        let run = run_on_with(
            &executors_at(&google),
            &streams,
            &exchange,
            Client::Gemini,
            op,
            &wire.to_string(),
            64,
        )
        .await;
        produce(&streams, run.started.unwrap()).await.0.unwrap();
        let requests = google.requests();
        let (target, sent) = requests.last().unwrap();
        assert!(target.ends_with(method), "{target}");
        assert_thought_signatures(serde_json::from_slice(sent).unwrap(), false);
    }
}

#[tokio::test]
async fn third_party_vertex_keeps_wrapped_and_bare_thought_signatures() {
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(SSE)]).await;
    let run = run(
        &streams,
        &upstream,
        Client::Gemini,
        Operation::Generate,
        &signed_history(),
        64,
    )
    .await;
    produce(&streams, run.started.unwrap()).await.0.unwrap();
    assert_thought_signatures(json_body(&upstream.captured()[0]), true);
}
