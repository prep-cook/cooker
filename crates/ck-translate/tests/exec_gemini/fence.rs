//! Requests the Gemini fence refuses before any upstream request.

use super::*;

#[tokio::test]
async fn compact_is_refused_at_the_fence() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let mut ingress = responses::request::Ingress::new(
        &mut writer,
        &streams.store,
        identity(Direction::Request),
        Operation::Compact,
        LIMIT,
    )
    .unwrap();
    ingress
        .advance(&mut writer, br#"{"model":"gpt-x","input":"hi"}"#)
        .unwrap();
    let exchange = Exchange::new(credential("gemini", "http://127.0.0.1:1", KEY), MODEL, "/client");
    let attempt = exchange.attempt();
    assert!(
        ingress
            .finish(&mut writer, &ck_provider::codec::ClientCapability)
            .and_then(|fenced| executors().refence(&attempt, fenced.view()))
            .is_err()
    );
}

/// Closes the client fence for the Gemini destination, without an upstream.
fn fenced<I: RequestIngress>(mut writer: Writer, mut ingress: I, body: &str) -> Result<(), codec::Error> {
    let exchange = Exchange::new(credential("gemini", "http://127.0.0.1:1", KEY), MODEL, "/client");
    ingress.advance(&mut writer, body.as_bytes())?;
    ingress
        .finish(&mut writer, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| executors().refence(&exchange.attempt(), fenced.view()))
        .map(drop)
}

fn chat_fence(body: &str) -> Result<(), codec::Error> {
    let streams = Streams::new();
    let mut writer = streams.request();
    let id = identity(Direction::Request);
    let ingress =
        ck_translate::chat::request::Ingress::new(&mut writer, &streams.store, id, Operation::Generate, LIMIT).unwrap();
    fenced(writer, ingress, body)
}

/// Gemini's log probabilities have no Chat mapping yet, so a request for them is refused.
#[test]
fn chat_log_probabilities_are_refused() {
    let messages = r#""messages":[{"role":"user","content":"hi"}]"#;
    for controls in [
        r#""logprobs":true"#,
        r#""logprobs":true,"top_logprobs":3"#,
        r#""top_logprobs":0"#,
    ] {
        let refused = chat_fence(&format!(r#"{{"model":"m",{controls},{messages}}}"#));
        assert!(matches!(refused, Err(codec::Error::Unsupported)), "{controls}");
    }
    for controls in [r#""logprobs":false"#, r#""logprobs":null"#, r#""top_logprobs":null"#] {
        chat_fence(&format!(r#"{{"model":"m",{controls},{messages}}}"#)).expect(controls);
    }
}

/// A Responses client's `include` is a hint Gemini has no form for, so it is left out.
#[test]
fn responses_include_is_left_out() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let id = identity(Direction::Request);
    let mut ingress =
        responses::request::Ingress::new(&mut writer, &streams.store, id, Operation::Generate, LIMIT).unwrap();
    ingress
        .advance(
            &mut writer,
            br#"{"model":"m","input":"hi","include":["message.output_text.logprobs"]}"#,
        )
        .unwrap();
    let ready = ingress
        .finish(&mut writer, &ck_provider::codec::gemini::request::GeminiCapability)
        .unwrap();
    let egress = ck_provider::codec::gemini::request::Egress {
        destination: "gemini",
        upstream_stream: true,
    };
    let output = codec::RequestEgress::encode(&egress, &ready, &mut writer).unwrap();
    let mut body = Vec::new();
    while body.len() < output.len() {
        body.extend_from_slice(output.chunk(body.len()).unwrap());
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body, json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}));
}
