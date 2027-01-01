//! History projection and per-attempt admission.
mod compaction;
mod fixture;
mod steps;

use self::fixture::{
    ANTIGRAVITY_A, ANTIGRAVITY_B, CLAUDE_A, CLAUDE_B, CODEX_A, CODEX_B, GEMINI_A, GEMINI_B, Rig, SHARED_CALL_ID,
    Source, THINKING_SIG, TWO_CALLS, To, attempt, client_replay, history, identity,
};
use ck_provider::codec::{
    Operation, RequestIngress,
    document::Document,
    event::Direction,
    provenance::{Admission, Producer, admit},
};
use serde_json::{Value, json};

/// A stored response projected for its own producer reaches that producer's protocol with
/// every member it sent, signatures byte for byte, whatever the chunking of the upstream body.
#[test]
fn history_returns_to_its_producer_unchanged() {
    let rows = [
        (
            Source::Anthropic,
            CLAUDE_A,
            To::Anthropic,
            json!([{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "SIG/abc+=="},
                {"type": "redacted_thinking", "data": "REDACTED=="},
                {"type": "text", "text": "hi"},
                {"type": "tool_use", "id": "toolu_1", "name": "f", "input": {"a": 1}}
            ]}]),
        ),
        (
            Source::Responses,
            CODEX_A,
            To::Responses,
            json!([
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "sum"}], "encrypted_content": "ENC=="},
                {"role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "call_1", "name": "f", "arguments": "{\"a\":1}"}
            ]),
        ),
        (
            Source::Namespaced,
            CODEX_A,
            To::Responses,
            json!([{"type": "function_call", "call_id": "call_1", "name": "f", "namespace": "ns", "arguments": "{}"}]),
        ),
        (
            Source::Gemini,
            GEMINI_A,
            To::Gemini,
            // The call id must match what the Responses client saw.
            json!([{"role": "model", "parts": [
                {"text": "think", "thought": true, "thoughtSignature": "GSIG=="},
                {"text": "hi"},
                {"functionCall": {"name": "f", "id": "call_test_t2", "args": {"a": 1}}, "thoughtSignature": "G2=="}
            ]}]),
        ),
        (
            Source::Gemini,
            GEMINI_A,
            To::Interactions,
            json!([
                {"type": "thought", "signature": "GSIG==", "content": [{"type": "text", "text": "think"}]},
                {"type": "model_output", "content": [{"type": "text", "text": "hi"}]},
                {"type": "thought", "signature": "G2=="},
                {"type": "function_call", "name": "f", "arguments": {"a": 1}, "call_id": "call_test_t2"}
            ]),
        ),
        (
            Source::Chat,
            CODEX_A,
            To::Chat,
            json!([{"role": "assistant", "content": [{"type": "text", "text": "hi"}], "tool_calls": [
                {"type": "function", "id": "call_1", "function": {"name": "f", "arguments": "{\"a\":1}"}}
            ]}]),
        ),
    ];
    let rig = Rig::new();
    for (source, producer, to, expected) in rows {
        let mut outputs = Vec::new();
        for width in [usize::MAX, 1] {
            let (mut owner, mut doc, media) = rig.history(json!("q"), &[(source, producer)], width);
            outputs.push(attempt(&mut owner, &mut doc, &media, producer, to).unwrap());
        }
        assert_eq!(history(&outputs[0], to), expected, "{source:?} -> {to:?}");
        assert_eq!(outputs[0], outputs[1], "{source:?}: 1-byte feed");
    }
}

/// A signature behind the text returns to its account, and leaves no empty text for another.
#[test]
fn a_trailing_gemini_signature_stays_a_part_of_its_own() {
    let rig = Rig::new();
    let signed = json!([{"role": "model", "parts": [{"text": "hi"}, {"text": "", "thoughtSignature": "TSIG=="}]}]);
    let plain = json!([{"role": "assistant", "content": [{"type": "text", "text": "hi"}]}]);
    for (producer, to, sent) in [(GEMINI_A, To::Gemini, signed), (CLAUDE_A, To::Anthropic, plain)] {
        let turns = [(Source::GeminiTrailing, GEMINI_A)];
        let (mut owner, mut doc, media) = rig.history(json!("q"), &turns, usize::MAX);
        let out = attempt(&mut owner, &mut doc, &media, producer, to).unwrap();
        assert_eq!(history(&out, to), sent);
    }
}

/// Each provider member reaches only the account that produced it: reasoning and
/// signatures from another account are dropped and the conversation goes on; a compaction item
/// from another account refuses the candidate. Turns keep their own producer across X, Y, Z.
#[test]
fn provider_members_reach_only_their_producer() {
    struct Row {
        case: &'static str,
        /// What the client replays itself, untagged, before the projected turns.
        input: Value,
        turns: &'static [(Source, Producer<'static>)],
        attempt: Producer<'static>,
        to: To,
        admission: Admission,
        present: &'static [&'static str],
        absent: &'static [&'static str],
    }
    const ALL: &[&str] = &["SIG/abc+==", "REDACTED==", "GSIG==", "G2==", "TSIG==", "ENC==", "CMP=="];
    let rows = [
        Row {
            case: "another Claude account",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A)],
            attempt: CLAUDE_B,
            to: To::Anthropic,
            admission: Admission::Drop,
            present: &["\"hi\"", "toolu_1"],
            absent: &["SIG/abc+==", "REDACTED==", "hmm"],
        },
        Row {
            case: "Claude history at Gemini",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A)],
            attempt: GEMINI_A,
            to: To::Gemini,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: ALL,
        },
        Row {
            case: "Claude history at Responses",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A)],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Drop,
            present: &["\"hi\"", "toolu_1"],
            absent: ALL,
        },
        Row {
            case: "Gemini history at Claude",
            input: json!("q"),
            turns: &[(Source::Gemini, GEMINI_A)],
            attempt: CLAUDE_A,
            to: To::Anthropic,
            admission: Admission::Drop,
            // The call its signature rode on stays.
            present: &["\"hi\"", "\"name\":\"f\""],
            absent: &["GSIG==", "G2==", "think"],
        },
        Row {
            case: "another Gemini account: thought and call signatures",
            input: json!("q"),
            turns: &[(Source::Gemini, GEMINI_A)],
            attempt: GEMINI_B,
            to: To::Gemini,
            admission: Admission::Drop,
            present: &["\"hi\"", "\"name\":\"f\""],
            absent: &["GSIG==", "G2==", "think"],
        },
        Row {
            case: "another Gemini account: a signature on a text part",
            input: json!("q"),
            turns: &[(Source::GeminiText, GEMINI_A)],
            attempt: GEMINI_B,
            to: To::Gemini,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: &["TSIG=="],
        },
        Row {
            case: "another Codex account",
            input: json!("q"),
            turns: &[(Source::Responses, CODEX_A)],
            attempt: CODEX_B,
            to: To::Responses,
            admission: Admission::Drop,
            present: &["\"hi\"", "call_1"],
            absent: &["ENC==", "sum", "reasoning"],
        },
        Row {
            case: "Codex history at Claude: no message is left empty",
            input: json!("q"),
            turns: &[(Source::Responses, CODEX_A)],
            attempt: CLAUDE_A,
            to: To::Anthropic,
            admission: Admission::Drop,
            present: &["\"hi\"", "call_1"],
            absent: &["ENC==", "sum", "\"content\":[]"],
        },
        Row {
            case: "Codex history at Chat",
            input: json!("q"),
            turns: &[(Source::Responses, CODEX_A)],
            attempt: CLAUDE_A,
            to: To::Chat,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: ALL,
        },
        Row {
            case: "X -> Y -> Z: the third account gets neither",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A), (Source::Gemini, GEMINI_A)],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: ALL,
        },
        Row {
            case: "X -> Y -> Z: back at X",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A), (Source::Gemini, GEMINI_A)],
            attempt: CLAUDE_A,
            to: To::Anthropic,
            admission: Admission::Drop,
            present: &["SIG/abc+==", "REDACTED=="],
            absent: &["GSIG==", "G2=="],
        },
        Row {
            case: "X -> Y -> Z: back at Y",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A), (Source::Gemini, GEMINI_A)],
            attempt: GEMINI_A,
            to: To::Gemini,
            admission: Admission::Drop,
            present: &["GSIG==", "G2=="],
            absent: &["SIG/abc+==", "REDACTED=="],
        },
        Row {
            case: "X -> Y: back at Y after X's members are dropped",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A), (Source::Responses, CODEX_A)],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Drop,
            present: &["ENC==", "sum"],
            absent: &["SIG/abc+==", "REDACTED=="],
        },
        Row {
            case: "a compaction item at its own account",
            input: json!("q"),
            turns: &[(Source::Responses, CODEX_A), (Source::Compaction, CODEX_A)],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Keep,
            present: &["CMP==", "ENC=="],
            absent: &[],
        },
        Row {
            case: "a compaction item at another account",
            input: json!("q"),
            turns: &[(Source::Compaction, CODEX_A)],
            attempt: CODEX_B,
            to: To::Responses,
            admission: Admission::Refuse,
            present: &[],
            absent: &[],
        },
        Row {
            case: "a compaction item at another provider",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A), (Source::Compaction, CODEX_A)],
            attempt: CLAUDE_A,
            to: To::Anthropic,
            admission: Admission::Refuse,
            present: &[],
            absent: &[],
        },
        Row {
            case: "Antigravity history at its own account: thinking and call signatures, bytes kept",
            input: json!("q"),
            turns: &[(Source::AntigravityClaude, ANTIGRAVITY_A)],
            attempt: ANTIGRAVITY_A,
            to: To::Antigravity,
            admission: Admission::Keep,
            present: &[
                THINKING_SIG,
                "\"thoughtSignature\":\" EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=\\n\"",
            ],
            absent: &["_ck_"],
        },
        Row {
            case: "Antigravity history at its own account: each call keeps its own item's bytes",
            input: json!("q"),
            turns: &[(Source::AntigravityTwoCalls, ANTIGRAVITY_A)],
            attempt: ANTIGRAVITY_A,
            to: To::Antigravity,
            admission: Admission::Keep,
            present: &[TWO_CALLS],
            absent: &["_ck_"],
        },
        Row {
            case: "Antigravity history at its own account: calls sharing a call ID keep their own bytes",
            input: json!("q"),
            turns: &[(Source::AntigravitySharedCallId, ANTIGRAVITY_A)],
            attempt: ANTIGRAVITY_A,
            to: To::Antigravity,
            admission: Admission::Keep,
            present: &[SHARED_CALL_ID],
            absent: &["_ck_"],
        },
        Row {
            case: "Antigravity history at another Antigravity account",
            input: json!("q"),
            turns: &[(Source::AntigravityClaude, ANTIGRAVITY_A)],
            attempt: ANTIGRAVITY_B,
            to: To::Antigravity,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: &[THINKING_SIG, "EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=", "_ck_"],
        },
        Row {
            case: "Antigravity history at Codex",
            input: json!("q"),
            turns: &[(Source::AntigravityClaude, ANTIGRAVITY_A)],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Drop,
            present: &["\"hi\"", "call_1"],
            absent: &[THINKING_SIG, "EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=", "sum"],
        },
        Row {
            case: "Claude history at Antigravity",
            input: json!("q"),
            turns: &[(Source::Anthropic, CLAUDE_A)],
            attempt: ANTIGRAVITY_A,
            to: To::Antigravity,
            admission: Admission::Drop,
            present: &["\"hi\""],
            absent: &["SIG/abc+==", "hmm"],
        },
        Row {
            case: "a client's own replay at Codex: Claude-format reasoning is withheld",
            input: client_replay(),
            turns: &[],
            attempt: CODEX_A,
            to: To::Responses,
            admission: Admission::Keep,
            present: &["\"hi\"", "call_1"],
            absent: &[THINKING_SIG, "EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=", "sum", "_ck_"],
        },
        Row {
            // No producer proves a client-held call signature: it is withheld. Its thinking
            // signature passes, as before (an open conflict).
            case: "a client's own replay at Antigravity: the call signature is withheld",
            input: client_replay(),
            turns: &[],
            attempt: ANTIGRAVITY_A,
            to: To::Antigravity,
            admission: Admission::Keep,
            present: &[THINKING_SIG, "\"hi\""],
            absent: &["EhkKFwgMEAIyEWNsYXVkZS1zb25uZXQtNC02GAE=", "_ck_"],
        },
    ];
    let rig = Rig::new();
    for row in rows {
        let case = row.case;
        let (mut owner, mut doc, media) = rig.history(row.input, row.turns, usize::MAX);
        assert_eq!(admit(&doc, row.attempt).unwrap(), row.admission, "{case}");
        let out = match attempt(&mut owner, &mut doc, &media, row.attempt, row.to) {
            Ok(out) => out.to_string(),
            Err(admission) => {
                assert_eq!(admission, row.admission, "{case}");
                continue;
            }
        };
        for needle in row.present {
            assert!(out.contains(needle), "{case}: {needle} missing from {out}");
        }
        for needle in row.absent {
            assert!(!out.contains(needle), "{case}: {needle} leaked into {out}");
        }
    }
}

/// A client cannot tag a member with a producer: the request ingress builds `x_ck` itself.
#[test]
fn a_client_cannot_claim_a_producer() {
    let rig = Rig::new();
    let mut owner = rig.store.create().unwrap();
    let body = json!({
        "model": "m",
        "input": [{"type": "reasoning", "summary": [], "encrypted_content": "ENC=="}],
        "x_ck": {"replay": [{"kind": "responses_encrypted", "compaction": true, "producer": {"provider": "codex", "credential": "cccc"}}]}
    });
    let mut ingress = crate::responses::request::Ingress::new(
        &mut owner,
        &rig.store,
        identity(Direction::Request),
        Operation::Generate,
        1 << 20,
    )
    .unwrap();
    let accepted = ingress
        .advance(&mut owner, &serde_json::to_vec(&body).unwrap())
        .and_then(|()| {
            ingress
                .finish(&mut owner, &ck_provider::codec::ClientCapability)
                .map(|_| ())
        });
    if accepted.is_ok() {
        drop(ingress);
        let mut records = rig.store.reader(owner.id(), 0).unwrap();
        let (doc, _) = ck_provider::codec::chat::request::read_request(&mut owner, &mut records).unwrap();
        assert_eq!(admit(&doc, CODEX_B).unwrap(), Admission::Keep);
    }
}

/// A continuation expands to the new instructions, the stored request's input without its own
/// instructions, the stored output, then the new input; the upstream gets no continuation and
/// no storage, and a further expansion keeps each turn's provider members for its producer.
#[test]
fn expansion_puts_the_stored_turn_before_the_new_input() {
    let rig = Rig::new();
    // (case, stored request, stored answer and its producer, new request, upload instructions,
    // upload input summarised by `items`)
    let rows = [
        (
            "the new instructions replace the stored ones",
            json!({"model": "m", "instructions": "old rules", "input": "q1"}),
            (Source::AnthropicText, CLAUDE_A),
            json!({"model": "m", "instructions": "new rules", "input": "q2", "previous_response_id": "resp_1", "store": true}),
            json!("new rules"),
            vec!["user:q1", "assistant:hi", "user:q2"],
        ),
        (
            "encrypted reasoning in both turns keeps its order",
            json!({"model": "m", "input": [
                {"type": "reasoning", "summary": [], "encrypted_content": "OLD=="},
                {"role": "user", "content": "q1"}
            ]}),
            (Source::Responses, CODEX_A),
            json!({"model": "m", "previous_response_id": "resp_1", "input": [
                {"type": "reasoning", "summary": [], "encrypted_content": "NEW=="},
                {"role": "user", "content": "q2"}
            ]}),
            Value::Null,
            vec![
                "reasoning:OLD==",
                "user:q1",
                "reasoning:ENC==",
                "assistant:hi",
                "function_call:f",
                "reasoning:NEW==",
                "user:q2",
            ],
        ),
    ];
    for (case, stored, (source, producer), continued, instructions, items) in rows {
        let first = rig.request(stored);
        let answer = rig.stored(source, usize::MAX);
        let (mut second, mut doc, media) = rig.expand(continued, &first, &answer, producer);
        let out = attempt(&mut second, &mut doc, &media, CODEX_A, To::Responses).unwrap();
        assert_eq!(out["instructions"], instructions, "{case}: {out}");
        assert_eq!(out["store"], json!(false), "{case}: {out}");
        assert!(out.get("previous_response_id").is_none(), "{case}: {out}");
        assert_eq!(summary(&out["input"]), items, "{case}: {out}");
    }

    let first = rig.request(json!({"model": "m", "instructions": "old rules", "input": "q1"}));
    let answer = rig.stored(Source::AnthropicText, usize::MAX);
    // A third turn continues the second, which another account answered: the first account
    // still gets its signature back, and nobody else does.
    let (second, _, _) = rig.expand(
        json!({"model": "m", "input": "q2", "previous_response_id": "resp_1"}),
        &first,
        &answer,
        CLAUDE_A,
    );
    let answer = rig.stored(Source::Chat, usize::MAX);
    let third = json!({"model": "m", "input": "q3", "previous_response_id": "resp_2"});
    for (producer, signed) in [(CLAUDE_A, true), (CLAUDE_B, false)] {
        let (mut owner, mut doc, media) = rig.expand(third.clone(), &second, &answer, CODEX_A);
        let out = attempt(&mut owner, &mut doc, &media, producer, To::Anthropic).unwrap();
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5, "{out}");
        assert_eq!(out.to_string().contains("SIG/abc+=="), signed, "{producer:?}: {out}");
    }

    // A Gemini answer's signatures, on text, thought or call parts, survive the stored round
    // trip and go back only to the account that produced them.
    let first = rig.request(json!({"model": "m", "input": "q1"}));
    let next = json!({"model": "m", "previous_response_id": "resp_1", "input": "q2"});
    for (source, signatures) in [
        (Source::GeminiText, &["TSIG=="][..]),
        (Source::Gemini, &["GSIG==", "G2=="][..]),
    ] {
        let answer = rig.stored(source, usize::MAX);
        for (producer, signed) in [(GEMINI_A, true), (GEMINI_B, false)] {
            let (mut owner, mut doc, media) = rig.expand(next.clone(), &first, &answer, GEMINI_A);
            let out = attempt(&mut owner, &mut doc, &media, producer, To::Gemini).unwrap();
            assert!(out.to_string().contains("\"hi\""), "{source:?} at {producer:?}: {out}");
            for signature in signatures {
                assert_eq!(
                    out.to_string().contains(signature),
                    signed,
                    "{source:?} at {producer:?}: {out}"
                );
            }
        }
    }

    // A compaction answer replaces the history before it.
    let compacted = rig.stored(Source::Compaction, usize::MAX);
    let next = json!({"model": "m", "input": "q2", "previous_response_id": "resp_c"});
    let (mut owner, mut doc, media) = rig.expand(next, &first, &compacted, CODEX_A);
    let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
    let input = out["input"].as_array().unwrap();
    assert_eq!(input.len(), 2, "{out}");
    assert_eq!(input[0]["encrypted_content"], json!("CMP=="), "{out}");
    drop(second);
}

/// A stored binding may name the `signature` carrier only as a producer-tagged Gemini replay
/// entry, the one admission returns to its producer alone; any other such binding is refused.
#[test]
fn only_a_tagged_gemini_replay_entry_carries_a_signature() {
    let rig = Rig::new();
    let tagged =
        json!({"kind": "gemini", "signature": "S==", "producer": {"provider": "gemini", "credential": "eeee"}});
    let rows = [
        ("a tagged Gemini replay entry", "replay", tagged.clone(), true),
        (
            "an untagged Gemini replay entry",
            "replay",
            json!({"kind": "gemini", "signature": "S=="}),
            false,
        ),
        (
            "a tagged entry of another provider",
            "replay",
            json!({"kind": "anthropic", "signature": "S==", "producer": {"provider": "claude", "credential": "aaaa"}}),
            false,
        ),
        (
            "a tagged Gemini entry without its signature",
            "replay",
            json!({"kind": "gemini", "producer": {"provider": "gemini", "credential": "eeee"}}),
            false,
        ),
        ("a tagged Gemini entry outside replay", "original", tagged, false),
    ];
    for (case, list, mut entry, restored) in rows {
        entry["binding"] = json!("/messages/0/content/0");
        entry["carrier"] = json!("signature");
        let body = json!({
            "messages": [{"role": "assistant", "content": [{"type": "text", "text": "hi"}]}],
            "x_ck": {list: [entry]}
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        let mut owner = rig.store.create().unwrap();
        let lease = ck_provider::codec::encode::scratch(&mut owner, |e| e.bytes(&bytes)).unwrap();
        let mut source = ck_provider::codec::source::Source::new(&mut owner).unwrap();
        source.push_scratch(lease).unwrap();
        let len = source.len();
        let mut doc = Document::parse(&mut owner, source, len).unwrap();
        let result = ck_provider::codec::provenance::restore_bindings(&mut doc);
        assert_eq!(result.is_ok(), restored, "{case}: {result:?}");
    }
}

/// One line per Responses input item: its kind and its text, encrypted content or call name.
fn summary(input: &Value) -> Vec<String> {
    input
        .as_array()
        .unwrap()
        .iter()
        .map(|item| match item["type"].as_str() {
            Some("reasoning") => format!("reasoning:{}", item["encrypted_content"].as_str().unwrap()),
            Some("function_call") => format!("function_call:{}", item["name"].as_str().unwrap()),
            _ => {
                let text = match &item["content"] {
                    Value::String(text) => text.clone(),
                    Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
                    other => other.to_string(),
                };
                format!("{}:{text}", item["role"].as_str().unwrap())
            }
        })
        .collect()
}
