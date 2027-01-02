use crate::responses::history::{Stored, expand, project};
use ck_provider::codec::{
    BodyMode, Capability, Operation, OwnedRequest, RequestEgress, RequestFence, RequestIngress, RequestView,
    ResponseIngress,
    document::Document,
    event::{Direction, Identity, LocalId},
    media::Registry,
    provenance::{Admission, Producer, admit, drop_foreign},
};
use ck_stream::{Config, ManualClock, Store, Writer};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct Rig {
    pub(super) store: Store,
    directory: std::path::PathBuf,
}

impl Rig {
    pub(super) fn new() -> Self {
        Self::sized(4 << 20)
    }

    /// `bytes` for the shared frames, and as much for one exchange's metadata.
    pub(super) fn sized(bytes: usize) -> Self {
        Self::limits(bytes, bytes)
    }

    pub(super) fn limits(bytes: usize, metadata: usize) -> Self {
        let directory = std::env::temp_dir().join(format!("ck-history-{}", uuid::Uuid::new_v4()));
        let mut config = Config::new(directory.clone());
        config.pool_bytes = Some(bytes);
        config.max_event_bytes = 16 * ck_stream::FRAME_BYTES;
        config.max_metadata_bytes = metadata;
        config.header_slots = 16;
        config.workers = 1;
        let store = Store::with_clock(config, Arc::new(ManualClock::default())).unwrap();
        Self { store, directory }
    }

    /// The canonical response a source's body decodes to, fed in `width`-byte chunks.
    pub(super) fn stored(&self, source: Source, width: usize) -> Writer {
        let mut w = self.store.create().unwrap();
        let (id, op, mode, limit) = (
            identity(Direction::Response),
            source.operation(),
            if matches!(source, Source::LateCall) {
                BodyMode::Streaming
            } else {
                BodyMode::Buffered
            },
            1 << 20,
        );
        let body = source.body();
        let feed = |ingress: &mut dyn ResponseIngress, w: &mut Writer| {
            for chunk in body.chunks(width) {
                ingress.advance(w, chunk).unwrap();
            }
            ingress.finish(w).unwrap();
        };
        match source {
            Source::Anthropic | Source::AnthropicText => {
                let mut i = ck_provider::codec::anthropic::response::Ingress::new(&mut w, id, op, mode, limit).unwrap();
                feed(&mut i, &mut w);
            }
            Source::Responses
            | Source::LateCall
            | Source::Namespaced
            | Source::Compaction
            | Source::SignedCompaction
            | Source::AntigravityClaude
            | Source::AntigravityTwoCalls
            | Source::AntigravitySharedCallId => {
                let mut i = ck_provider::codec::responses::response::Ingress::new(&mut w, id, op, mode, limit).unwrap();
                feed(&mut i, &mut w);
            }
            Source::Gemini | Source::GeminiText | Source::GeminiTrailing => {
                let mut i = ck_provider::codec::gemini::response::Ingress::new(&mut w, id, op, mode, limit).unwrap();
                feed(&mut i, &mut w);
            }
            Source::Chat => {
                let mut i =
                    ck_provider::codec::chat::response::Ingress::new(&mut w, &self.store, id, op, mode, limit).unwrap();
                feed(&mut i, &mut w);
            }
        }
        w
    }

    /// A request stream holding a Responses client's `body` as request records.
    pub(super) fn request(&self, body: Value) -> Writer {
        let mut owner = self.store.create().unwrap();
        let mut ingress = crate::responses::request::Ingress::new(
            &mut owner,
            &self.store,
            identity(Direction::Request),
            Operation::Generate,
            self.store.capacity_frames() as u64 * ck_stream::FRAME_BYTES as u64,
        )
        .unwrap();
        ingress
            .advance(&mut owner, &serde_json::to_vec(&body).unwrap())
            .unwrap();
        ingress
            .finish(&mut owner, &ck_provider::codec::ClientCapability)
            .unwrap();
        drop(ingress);
        owner
    }

    /// The request stream `request` holds, rebuilt as the server does.
    fn read(&self, request: &mut Writer) -> (Document, Registry) {
        let mut records = self.store.reader(request.id(), 0).unwrap();
        ck_provider::codec::chat::request::read_request(request, &mut records).unwrap()
    }

    /// Expands the client request `body` over the stored turn `(request, response)` that
    /// `producer` answered: the new request stream and its document.
    pub(super) fn expand(
        &self,
        body: Value,
        request: &Writer,
        response: &Writer,
        producer: Producer<'_>,
    ) -> (Writer, Document, Registry) {
        self.try_expand(body, request, response, producer).unwrap()
    }

    pub(super) fn try_expand(
        &self,
        body: Value,
        request: &Writer,
        response: &Writer,
        producer: Producer<'_>,
    ) -> ck_provider::codec::Result<(Writer, Document, Registry)> {
        let mut client = self.request(body);
        let (document, media) = self.read(&mut client);
        let new = OwnedRequest {
            document,
            media,
            operation: Operation::Generate,
        };
        let mut target = self.store.create()?;
        let result = target.expand_from(&client, request, response, |target, requests, responses| {
            let stored = Stored {
                request: (request, requests),
                response: (response, responses),
                answer: LocalId::new("resp_test").unwrap(),
                producer,
            };
            expand(target, identity(Direction::Request), new, stored)
        });
        client.finish(ck_stream::Terminal::Gone);
        if let Err(error) = result {
            target.finish(ck_stream::Terminal::Gone);
            return Err(error);
        }
        let (doc, media) = self.read(&mut target);
        Ok((target, doc, media))
    }

    /// A Responses client's canonical request, rebuilt from its request records as the server
    /// does, with each of `turns` projected after it.
    pub(super) fn history(
        &self,
        input: Value,
        turns: &[(Source, Producer<'_>)],
        width: usize,
    ) -> (Writer, Document, Registry) {
        let mut owner = self.store.create().unwrap();
        // Every client forges the member the server sets to prove an item; no row may see it.
        let body = serde_json::to_vec(&json!({"model": "m", "input": input, "_ck_proven": 0})).unwrap();
        let mut ingress = crate::responses::request::Ingress::new(
            &mut owner,
            &self.store,
            identity(Direction::Request),
            Operation::Generate,
            1 << 20,
        )
        .unwrap();
        ingress.advance(&mut owner, &body).unwrap();
        ingress
            .finish(&mut owner, &ck_provider::codec::ClientCapability)
            .unwrap();
        drop(ingress);
        let mut records = self.store.reader(owner.id(), 0).unwrap();
        let (mut doc, media) = ck_provider::codec::chat::request::read_request(&mut owner, &mut records).unwrap();
        for &(source, producer) in turns {
            let stored = self.stored(source, width);
            let mut allocator = stored.allocator();
            let mut reader = self.store.reader(stored.id(), 0).unwrap();
            let answer = LocalId::new("resp_test").unwrap();
            project(&mut owner, &mut doc, &mut allocator, &mut reader, producer, answer, &[]).unwrap();
        }
        (owner, doc, media)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.store.shutdown().unwrap();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

pub(super) fn identity(direction: Direction) -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction,
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Source {
    Anthropic,
    Responses,
    LateCall,
    /// A Responses call of a tool in a namespace.
    Namespaced,
    Gemini,
    Chat,
    /// A Gemini answer whose signature rides on its text part.
    GeminiText,
    /// A Gemini answer whose signature comes behind its text, in a part of its own.
    GeminiTrailing,
    Compaction,
    /// Anthropic signed thinking and text, without a call.
    AnthropicText,
    /// A compaction whose item is Anthropic's signed block.
    SignedCompaction,
    /// An Antigravity Claude answer as a Responses client receives it: signed thinking, text,
    /// and a call whose signature rides on the reasoning item before it.
    AntigravityClaude,
    /// Two Antigravity Claude calls whose signatures differ only in surrounding whitespace.
    AntigravityTwoCalls,
    /// [`Source::AntigravityTwoCalls`] with both calls under one call ID.
    AntigravitySharedCallId,
}

const LATE_CALL: &str = concat!(
    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_native\",\"name\":\"f\",\"arguments\":\"\"}}\n\n",
    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_native\",\"call_id\":\"call_native\",\"name\":\"f\",\"arguments\":\"{}\"}}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_up\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"id\":\"fc_native\",\"call_id\":\"call_native\",\"name\":\"f\",\"arguments\":\"{}\"}]}}\n\n",
);

impl Source {
    fn operation(self) -> Operation {
        match self {
            Self::Compaction | Self::SignedCompaction => Operation::Compact,
            _ => Operation::Generate,
        }
    }

    fn body(self) -> Vec<u8> {
        let body = match self {
            Self::Anthropic => json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude",
                "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "SIG/abc+=="},
                    {"type": "redacted_thinking", "data": "REDACTED=="},
                    {"type": "text", "text": "hi"},
                    {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
                ],
                "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 2}
            }),
            Self::AnthropicText => json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude",
                "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "SIG/abc+=="},
                    {"type": "text", "text": "hi"}
                ],
                "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 2}
            }),
            Self::Responses => json!({
                "id": "resp_1", "object": "response", "model": "gpt", "status": "completed",
                "output": [
                    {"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "sum"}], "encrypted_content": "ENC=="},
                    {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hi", "annotations": []}]},
                    {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{\"a\":1}", "status": "completed"}
                ],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }),
            Self::LateCall => return LATE_CALL.as_bytes().to_vec(),
            Self::Namespaced => json!({
                "id": "resp_1", "object": "response", "model": "gpt", "status": "completed",
                "output": [
                    {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "f", "namespace": "ns", "arguments": "{}", "status": "completed"}
                ],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }),
            Self::Gemini => json!({
                "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "think", "thought": true, "thoughtSignature": "GSIG=="},
                    {"text": "hi"},
                    {"functionCall": {"name": "f", "args": {"a": 1}}, "thoughtSignature": "G2=="}
                ]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 2, "totalTokenCount": 3},
                "modelVersion": "gemini"
            }),
            Self::Chat => json!({
                "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "gpt",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}
                ]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
            }),
            Self::GeminiText => json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "hi", "thoughtSignature": "TSIG=="}]},
                    "finishReason": "STOP"}],
                "modelVersion": "gemini"
            }),
            Self::GeminiTrailing => json!({
                "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "hi"}, {"thoughtSignature": "TSIG=="}
                ]}, "finishReason": "STOP"}],
                "modelVersion": "gemini"
            }),
            Self::Compaction => json!({
                "id": "resp_c", "object": "response.compaction",
                "output": [{"id": "cmp_1", "type": "compaction", "encrypted_content": "CMP=="}],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }),
            Self::AntigravityClaude => antigravity_answer(antigravity_items()),
            Self::AntigravityTwoCalls => antigravity_two_calls("call_b"),
            Self::AntigravitySharedCallId => antigravity_two_calls("call_a"),
            Self::SignedCompaction => json!({
                "id": "resp_c", "object": "response.compaction",
                "output": [{"id": "cmp_1", "type": "compaction", "content": "sum", "signature": "SIG=="}],
                "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            }),
        };
        serde_json::to_vec(&body).unwrap()
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum To {
    Anthropic,
    Responses,
    Gemini,
    Interactions,
    Chat,
    /// The Antigravity steps for a Claude model: their Responses egress, then the translator.
    Antigravity,
}

pub(super) const CLAUDE_A: Producer<'static> = Producer {
    provider: "claude",
    credential: "aaaa",
};
pub(super) const CLAUDE_B: Producer<'static> = Producer {
    provider: "claude",
    credential: "bbbb",
};
pub(super) const CODEX_A: Producer<'static> = Producer {
    provider: "codex",
    credential: "cccc",
};
pub(super) const CODEX_B: Producer<'static> = Producer {
    provider: "codex",
    credential: "dddd",
};
pub(super) const GEMINI_A: Producer<'static> = Producer {
    provider: "gemini",
    credential: "eeee",
};
pub(super) const GEMINI_B: Producer<'static> = Producer {
    provider: "gemini",
    credential: "ffff",
};
pub(super) const ANTIGRAVITY_A: Producer<'static> = Producer {
    provider: "antigravity",
    credential: "gggg",
};
pub(super) const ANTIGRAVITY_B: Producer<'static> = Producer {
    provider: "antigravity",
    credential: "hhhh",
};

/// Claude signatures in Antigravity's double-layer and single-layer forms, the second padded as
/// an upstream may send it.
pub(super) const THINKING_SIG: &str = "RWhrS0Z3Z01FQUl5RVdOc1lYVmtaUzF6YjI1dVpYUXROQzAyR0FFPQ==";
const CALL_SIG: &str = " EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=\n";
/// The calls of [`Source::AntigravityTwoCalls`] upstream, in order, each with its own bytes.
pub(super) const TWO_CALLS: &str = r#"{"functionCall":{"args":{},"id":"call_a","name":"f"},"thoughtSignature":" EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=\n"},{"functionCall":{"args":{},"id":"call_b","name":"g"},"thoughtSignature":"\tEhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE= "}"#;
/// The calls of [`Source::AntigravitySharedCallId`] upstream, in order, each with its own bytes.
pub(super) const SHARED_CALL_ID: &str = r#"{"functionCall":{"args":{},"id":"call_a","name":"f"},"thoughtSignature":" EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=\n"},{"functionCall":{"args":{},"id":"call_a","name":"g"},"thoughtSignature":"\tEhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE= "}"#;
/// [`CALL_SIG`] with other padding: a second item holding the same signature differently.
const CALL_SIG_TAB: &str = "\tEhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE= ";

/// The client's first message, then the items of [`Source::AntigravityClaude`] replayed by the
/// client itself, the call's result and an opaque item, each claiming proof.
pub(super) fn client_replay() -> Value {
    let mut items = vec![json!({"role": "user", "content": [
        {"type": "input_text", "text": "q"},
        // A part kind kept whole.
        {"type": "input_video", "video_url": "https://invalid.example/video", "_ck_proven": 7}
    ]})];
    items.extend(antigravity_items().as_array().unwrap().iter().cloned());
    items.push(json!({"type": "function_call_output", "call_id": "call_1", "output": "done"}));
    // An item kind kept whole.
    items.push(json!({"type": "item_reference", "id": "ref_1"}));
    // A client cannot vouch for its own items, or anything in them, with the member the server
    // sets.
    for (i, item) in items.iter_mut().enumerate() {
        item["_ck_proven"] = json!(i);
    }
    items[2]["content"][0]["_ck_proven"] = json!(0);
    Value::Array(items)
}

/// The output items of [`Source::AntigravityClaude`].
fn antigravity_items() -> Value {
    json!([
        {"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "sum"}], "encrypted_content": THINKING_SIG},
        {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hi", "annotations": []}]},
        {"id": "rs_2", "type": "reasoning", "summary": [], "encrypted_content": CALL_SIG},
        {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{\"a\":1}", "status": "completed"}
    ])
}

/// Two signed calls, the second under call ID `second`.
fn antigravity_two_calls(second: &str) -> Value {
    antigravity_answer(json!([
        {"id": "rs_a", "type": "reasoning", "summary": [], "encrypted_content": CALL_SIG},
        {"id": "fc_a", "type": "function_call", "call_id": "call_a", "name": "f", "arguments": "{}", "status": "completed"},
        {"id": "rs_b", "type": "reasoning", "summary": [], "encrypted_content": CALL_SIG_TAB},
        {"id": "fc_b", "type": "function_call", "call_id": second, "name": "g", "arguments": "{}", "status": "completed"}
    ]))
}

fn antigravity_answer(output: Value) -> Value {
    json!({
        "id": "resp_a", "object": "response", "model": "claude-sonnet-4-6", "status": "completed",
        "output": output,
        "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
    })
}

/// The upstream body for the candidate `attempt` after admission, or the admission refusal.
pub(super) fn attempt(
    owner: &mut Writer,
    doc: &mut Document,
    media: &Registry,
    attempt: Producer<'_>,
    to: To,
) -> Result<Value, Admission> {
    match admit(doc, attempt).unwrap() {
        Admission::Refuse => return Err(Admission::Refuse),
        Admission::Drop => drop_foreign(owner, doc, attempt).unwrap(),
        Admission::Keep => {}
    }
    let view = RequestView {
        document: doc,
        media,
        operation: Operation::Generate,
    };
    let lease = match to {
        To::Anthropic => {
            let capability = ck_provider::codec::anthropic::request::AnthropicCapability {
                default_max_tokens: Some(4096),
                ..Default::default()
            };
            ck_provider::codec::anthropic::request::Egress {
                destination: capability.destination(),
                upstream_stream: false,
                default_max_tokens: Some(4096),
            }
            .encode(&fence(view, &capability), owner)
        }
        To::Responses => ck_provider::codec::responses::request::Egress {
            destination: "responses",
            upstream_stream: false,
        }
        .encode(
            &fence(view, &ck_provider::codec::responses::request::ResponsesCapability),
            owner,
        ),
        To::Gemini => ck_provider::codec::gemini::request::Egress {
            destination: "gemini",
            upstream_stream: false,
        }
        .encode(
            &fence(view, &ck_provider::codec::gemini::request::GeminiCapability),
            owner,
        ),
        To::Interactions => ck_provider::codec::interactions::request::Egress {
            model: "m",
            upstream_stream: false,
        }
        .encode(
            &fence(view, &ck_provider::codec::interactions::request::InteractionsCapability),
            owner,
        ),
        To::Chat => ck_provider::codec::chat::request::Egress {
            destination: "chat",
            upstream_stream: false,
        }
        .encode(&fence(view, &ck_provider::codec::chat::request::ChatCapability), owner),
        To::Antigravity => ck_provider::codec::responses::request::Egress {
            destination: "antigravity",
            upstream_stream: false,
        }
        .encode(
            &fence(view, &ck_provider::codec::responses::request::AntigravityCapability),
            owner,
        ),
    }
    .unwrap();
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    if let To::Antigravity = to {
        out = antigravity_request(&out);
    }
    Ok(serde_json::from_slice(&out).unwrap())
}

fn antigravity_request(out: &[u8]) -> Vec<u8> {
    let ctx = ck_provider::xlate::RequestCtx {
        model: "claude-sonnet-4-6",
    };
    ck_provider::xlate::translate_request_envelope(
        ck_provider::format::Format::OpenAIResponse,
        ck_provider::format::Format::Antigravity,
        &ctx,
        out,
        None,
    )
    .unwrap()
}

fn fence<'a>(view: RequestView<'a>, capability: &impl Capability) -> ck_provider::codec::ValidatedRequest<'a> {
    RequestFence::default()
        .end(view, capability)
        .unwrap_or_else(|error| panic!("{} refused the history: {error:?}", capability.destination()))
}

/// The projected history in a destination body: what follows the client's first message.
pub(super) fn history(out: &Value, to: To) -> Value {
    let list = match to {
        To::Anthropic | To::Chat => &out["messages"],
        To::Responses | To::Interactions => &out["input"],
        To::Gemini => &out["contents"],
        To::Antigravity => &out["request"]["contents"],
    };
    Value::Array(list.as_array().unwrap()[1..].to_vec())
}

#[test]
fn continuation_keeps_binary_payloads_in_both_turns() {
    let rig = Rig::new();
    let picture = json!({"type":"input_image","image_url":"data:image/png;base64,AAEC"});
    let file = json!({"type":"input_file","filename":"f.pdf","file_data":"data:application/pdf;base64,BAU="});
    let plain = json!({"type":"input_file","filename":"a.txt","file_data":"YQ=="});
    let audio = json!({"type":"input_audio","input_audio":{"data":"AQIDBA==","format":"wav"}});
    let old = json!({"role":"user","content":[picture,file]});
    let new = json!({"role":"user","content":[plain,audio]});
    let request = rig.request(json!({"model":"m","input":[old]}));
    let response = rig.stored(Source::Chat, 1024);
    let (mut owner, mut doc, media) = rig.expand(json!({"model":"m","input":[new]}), &request, &response, CODEX_A);
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    assert_eq!(out["input"][0]["content"], old["content"]);
    assert_eq!(out["input"][3]["content"], new["content"]);
}

#[test]
fn continuation_does_not_charge_another_readers_exchange() {
    let rig = Rig::new();
    let input = vec![json!({"role":"user","content":"hello"}); 180];
    let mut first = rig.request(json!({"model":"m","input":input}));
    let answer = rig.stored(Source::Chat, 4096);
    // Hold the same quota a concurrent reader of this turn would use.
    let _held = first.reserve_metadata((4 << 20) - (128 << 10)).unwrap();
    let (_owner, doc, _media) = rig.expand(json!({"model":"m","input":"again"}), &first, &answer, CODEX_A);
    assert!(
        doc.children(doc.required(doc.root(), "messages").unwrap())
            .unwrap()
            .count()
            > 180
    );
}

#[test]
fn retained_native_call_keeps_the_id_from_its_final_snapshot() {
    let rig = Rig::new();
    let request = rig.request(json!({"model":"m","input":"look up"}));
    let response = rig.stored(Source::LateCall, 13);
    let result = json!({"model":"m","previous_response_id":"resp_test","input":[{"type":"function_call_output","call_id":"call_native","output":"done"}]});
    let (mut owner, mut doc, media) = rig.expand(result, &request, &response, CODEX_A);
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    assert_eq!(out["input"][1]["call_id"], "call_native");
    assert_eq!(out["input"][2]["call_id"], "call_native");
}
