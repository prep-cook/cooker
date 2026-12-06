//! Force-mapped alias shown in place of the upstream model (new behaviour of lane L4,
//! verification.md "通道 L4" M4). The old execution arm rewrote the response the client
//! received (546ca49d crates/ck-server/src/inference/dispatch.rs:1773-1846, Go
//! `rewriteModelInResponse`): every model path a response document has — `model`,
//! `modelVersion`, `response.model`, `response.modelVersion`, `message.model` — gets the
//! alias and every other member is kept. The oracle here is that rule applied to the output
//! the same egress writes without an alias.
#[allow(dead_code, reason = "these tests use only the mapped store and writer")]
#[path = "semantic/mod.rs"]
mod semantic;

use ck_provider::codec::{
    BodyMode, Operation, ResponseEgress, ResponseIngress,
    event::{Direction, Identity, LocalId},
};
use ck_stream::ScratchLease;
use ck_translate::{anthropic, chat, gemini};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

const ALIAS: &str = "public-alias";
const PATHS: [&[&str]; 5] = [
    &["model"],
    &["modelVersion"],
    &["response", "model"],
    &["response", "modelVersion"],
    &["message", "model"],
];

#[derive(Clone, Copy, Debug)]
enum Client {
    Chat,
    Anthropic,
    Gemini,
}

/// One client egress behind the trait, with the alias shown when given.
enum Egress {
    Chat(chat::egress::Egress),
    Anthropic(Box<anthropic::egress::Egress>),
    Gemini(gemini::egress::Egress),
}

impl Egress {
    fn new(client: Client, mapped: &mut Mapped, mode: BodyMode, alias: Option<&str>) -> Self {
        let id = identity();
        let generate = Operation::Generate;
        let w = &mut mapped.writer;
        let mut egress = match client {
            Client::Chat => Self::Chat(chat::egress::Egress::new(w, id, generate, mode, true, |_| {}).unwrap()),
            Client::Anthropic => Self::Anthropic(Box::new(
                anthropic::egress::Egress::new(w, id, generate, mode, |_| {}).unwrap(),
            )),
            Client::Gemini => Self::Gemini(gemini::egress::Egress::new(w, id, generate, mode, |_| {}).unwrap()),
        };
        if let Some(alias) = alias {
            match &mut egress {
                Self::Chat(e) => e.show_model(alias),
                Self::Anthropic(e) => e.show_model(alias),
                Self::Gemini(e) => e.show_model(alias),
            }
        }
        egress
    }
    fn advance(&mut self, mapped: &mut Mapped, lease: ck_stream::Lease, out: &mut Vec<u8>) {
        let sink = |part: ScratchLease| {
            out.extend_from_slice(&bytes(&part));
            Ok(())
        };
        match self {
            Self::Chat(e) => e.advance(&mut mapped.writer, lease, sink),
            Self::Anthropic(e) => e.advance(&mut mapped.writer, lease, sink),
            Self::Gemini(e) => e.advance(&mut mapped.writer, lease, sink),
        }
        .unwrap();
    }
    fn finish(&mut self) {
        match self {
            Self::Chat(e) => e.finish(),
            Self::Anthropic(e) => e.finish(),
            Self::Gemini(e) => e.finish(),
        }
        .unwrap();
    }
}

fn identity() -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction: Direction::Response,
    }
}

fn bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

/// A Chat Completions upstream (an OpenAI-compatible target, where `force-mapping` applies)
/// relayed to `client`'s egress; returns the client body.
fn relay(client: Client, upstream: BodyMode, downstream: BodyMode, input: &[u8], alias: Option<&str>) -> Vec<u8> {
    let mut mapped = Mapped::new();
    let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
    let mut ingress = ck_provider::codec::chat::response::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(),
        Operation::Generate,
        upstream,
        1 << 20,
    )
    .unwrap();
    let mut egress = Egress::new(client, &mut mapped, downstream, alias);
    let mut output = Vec::new();
    ingress.advance(&mut mapped.writer, input).unwrap();
    ingress.finish(&mut mapped.writer).unwrap();
    while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        egress.advance(&mut mapped, lease, &mut output);
    }
    egress.finish();
    output
}

/// The JSON documents of a client body: each SSE `data:` line, or the whole body.
fn documents(body: &[u8]) -> Vec<Value> {
    let text = std::str::from_utf8(body).unwrap();
    if text.trim_start().starts_with(['{', '[']) {
        return match serde_json::from_str(text).unwrap() {
            Value::Array(items) => items,
            one => vec![one],
        };
    }
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Go `rewriteModelInResponse`: sets each model path that exists; returns how many it set.
fn rewrite(doc: &mut Value) -> usize {
    let mut set = 0;
    for path in PATHS {
        let (last, parents) = path.split_last().unwrap();
        let mut node = Some(&mut *doc);
        for key in parents {
            node = node.and_then(|n| n.get_mut(*key));
        }
        if let Some(Value::Object(map)) = node
            && let Some(value) = map.get_mut(*last)
        {
            *value = Value::String(ALIAS.to_owned());
            set += 1;
        }
    }
    set
}

fn chat_stream() -> Vec<u8> {
    let chunks = [
        json!({"id":"chatcmpl-up","object":"chat.completion.chunk","created":7,"model":"upstream-model","choices":[{"index":0,"delta":{"role":"assistant","content":"hel"},"finish_reason":null}]}),
        json!({"id":"chatcmpl-up","object":"chat.completion.chunk","created":7,"model":"upstream-model","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}),
        json!({"id":"chatcmpl-up","object":"chat.completion.chunk","created":7,"model":"upstream-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"id":"chatcmpl-up","object":"chat.completion.chunk","created":7,"model":"upstream-model","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}),
    ];
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn chat_body() -> Vec<u8> {
    json!({"id":"chatcmpl-up","object":"chat.completion","created":7,"model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
        .to_string()
        .into_bytes()
}

#[test]
fn a_forced_alias_replaces_every_model_path_the_client_body_has() {
    let cases = [
        (BodyMode::Streaming, chat_stream(), BodyMode::Streaming),
        (BodyMode::Streaming, chat_stream(), BodyMode::Buffered),
        (BodyMode::Buffered, chat_body(), BodyMode::Buffered),
        (BodyMode::Buffered, chat_body(), BodyMode::Streaming),
    ];
    for client in [Client::Chat, Client::Anthropic, Client::Gemini] {
        for (upstream, input, downstream) in &cases {
            let label = format!("{client:?} {upstream:?}->{downstream:?}");
            let plain = documents(&relay(client, *upstream, *downstream, input, None));
            let shown = documents(&relay(client, *upstream, *downstream, input, Some(ALIAS)));
            let mut expected = plain.clone();
            let set: usize = expected.iter_mut().map(rewrite).sum();
            assert!(set > 0, "{label}: the client body names the upstream model: {plain:?}");
            assert_eq!(shown, expected, "{label}");
            assert!(
                !serde_json::to_string(&shown).unwrap().contains("upstream-model"),
                "{label}: {shown:?}"
            );
        }
    }
}

#[test]
fn without_an_alias_the_upstream_model_reaches_the_client() {
    for client in [Client::Chat, Client::Anthropic, Client::Gemini] {
        let body = relay(client, BodyMode::Streaming, BodyMode::Streaming, &chat_stream(), None);
        assert!(
            String::from_utf8(body).unwrap().contains("upstream-model"),
            "{client:?}"
        );
    }
}

#[test]
fn nested_response_and_message_models_carry_the_alias_too() {
    let chunk = json!({"id":"chatcmpl-up","object":"chat.completion.chunk","created":7,"model":"upstream-model","modelVersion":"upstream-model","response":{"model":"upstream-model","modelVersion":"upstream-model","other":"upstream-model"},"message":{"model":"upstream-model","modelVersion":"upstream-model"},"choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]});
    let input = format!("data: {chunk}\n\ndata: [DONE]\n\n").into_bytes();
    let plain = documents(&relay(
        Client::Chat,
        BodyMode::Streaming,
        BodyMode::Streaming,
        &input,
        None,
    ));
    let shown = documents(&relay(
        Client::Chat,
        BodyMode::Streaming,
        BodyMode::Streaming,
        &input,
        Some(ALIAS),
    ));
    let mut expected = plain.clone();
    let set: usize = expected.iter_mut().map(rewrite).sum();
    assert!(set >= 5, "every model path reaches the client: {plain:?}");
    assert_eq!(shown, expected);
    // The chunk with the unknown members: all five paths carry the alias, other members keep
    // the upstream value.
    let doc = shown.iter().find(|d| d.get("response").is_some()).unwrap();
    for path in PATHS {
        let value = path.iter().fold(doc, |node, key| &node[*key]);
        assert_eq!(value, ALIAS, "{path:?}");
    }
    assert_eq!(doc["response"]["other"], "upstream-model");
    assert_eq!(doc["message"]["modelVersion"], "upstream-model");
}
