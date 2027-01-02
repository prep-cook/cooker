//! Annotations of other protocols at a Chat client: a web citation arrives as a `url_citation`
//! with character offsets, any other annotation is left out, and the answer is whole.

#[path = "semantic/mod.rs"]
mod semantic;

use ck_provider::codec::{
    BodyMode, Operation, ResponseEgress, ResponseIngress, anthropic,
    event::{Direction, Identity, LocalId},
    gemini, responses,
};
use ck_stream::{Read, ScratchLease};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

const LIMIT: u64 = 1 << 20;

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

/// Event stream of `records`, each under its `type` as the event name when it has one.
fn sse(records: &[Value]) -> String {
    records
        .iter()
        .map(|record| match record["type"].as_str() {
            Some(name) => format!("event: {name}\ndata: {record}\n\n"),
            None => format!("data: {record}\n\n"),
        })
        .collect()
}

/// Runs `input` through `ingress` and a Chat egress in `mode`. Returns the text and the
/// annotations the client ends up with, once the answer has ended normally.
fn chat(m: &mut Mapped, mut ingress: impl ResponseIngress, input: &str, mode: BodyMode) -> (String, Vec<Value>) {
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut egress =
        ck_translate::chat::egress::Egress::new(&mut m.writer, identity(), Operation::Generate, mode, true, |_| {})
            .unwrap();
    for chunk in input.as_bytes().chunks(13) {
        ingress.advance(&mut m.writer, chunk).unwrap();
    }
    ingress.finish(&mut m.writer).unwrap();
    let mut output = Vec::new();
    while let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        egress
            .advance(&mut m.writer, lease, |part| {
                output.extend_from_slice(&bytes(&part));
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    // The premise: the ingress did publish annotations for the egress to translate.
    let canonical = String::from_utf8(m.output(&m.writer)).unwrap();
    assert!(canonical.contains("event: x_ck.annotation\n"), "{canonical}");
    let output = String::from_utf8(output).unwrap();
    let (records, member): (Vec<Value>, _) = if mode == BodyMode::Buffered {
        (vec![serde_json::from_str(&output).unwrap()], "message")
    } else {
        let data = output.strip_suffix("data: [DONE]\n\n").unwrap().lines();
        let chunks = data.filter_map(|line| line.strip_prefix("data: "));
        (
            chunks.map(|chunk| serde_json::from_str(chunk).unwrap()).collect(),
            "delta",
        )
    };
    let (mut text, mut annotations, mut finished) = (String::new(), Vec::new(), false);
    for choice in records.iter().flat_map(|record| record["choices"].as_array().unwrap()) {
        let message = &choice[member];
        text.push_str(message["content"].as_str().unwrap_or_default());
        annotations.extend(message["annotations"].as_array().into_iter().flatten().cloned());
        finished |= choice["finish_reason"] == "stop";
    }
    assert!(finished, "{output}");
    (text, annotations)
}

/// Two messages of one answer have their text parts under the same part index, so each citation
/// is moved by the text before its own message.
#[test]
fn responses_citations_of_a_second_message_follow_the_first() {
    let citation = |url: &str| json!({"type":"url_citation","start_index":0,"end_index":1,"url":url,"title":"t"});
    let message = |id: &str, text: &str, url: &str| {
        json!({"id":id,"type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":text,"annotations":[citation(url)]}]})
    };
    let body = json!({"id":"resp_a","model":"m","created_at":1,"status":"completed",
        "output":[message("a", "né ", "https://e.example/a"), message("b", "ok", "https://e.example/b")]});
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        let mut m = Mapped::new();
        let ingress = responses::response::Ingress::new(
            &mut m.writer,
            identity(),
            Operation::Generate,
            BodyMode::Buffered,
            LIMIT,
        )
        .unwrap();
        let (text, annotations) = chat(&mut m, ingress, &body.to_string(), mode);
        assert_eq!(text, "né ok");
        assert_eq!(
            json!(annotations),
            json!([
                {"type":"url_citation","url_citation":{"start_index":0,"end_index":1,"url":"https://e.example/a","title":"t"}},
                {"type":"url_citation","url_citation":{"start_index":3,"end_index":4,"url":"https://e.example/b","title":"t"}}
            ])
        );
    }
}

/// A citation can precede the text of the block that it covers.
#[test]
fn claude_web_citations_arrive_and_document_citations_are_left_out() {
    let web = json!({"type":"web_search_result_location","url":"https://e.example/a","title":"A","cited_text":"q","encrypted_index":"x"});
    let untitled = json!({"type":"web_search_result_location","url":"https://e.example/b","title":null,"cited_text":"q","encrypted_index":"y"});
    let document = json!({"type":"char_location","document_index":0,"document_title":"D","cited_text":"q","start_char_index":0,"end_char_index":1});
    let body = json!({"id":"msg_a","type":"message","role":"assistant","model":"claude","content":[
        {"type":"text","text":"plain ","citations":null},
        {"type":"text","text":"cited","citations":[web, document, untitled]}
    ],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":2}});
    let cite = |citation: &Value| json!({"type":"content_block_delta","index":1,"delta":{"type":"citations_delta","citation":citation}});
    let stream = [
        json!({"type":"message_start","message":{"id":"msg_a","type":"message","role":"assistant","model":"claude","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"plain "}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"","citations":[]}}),
        cite(&web),
        cite(&document),
        cite(&untitled),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"cited"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    for (upstream, input) in [
        (BodyMode::Buffered, body.to_string()),
        (BodyMode::Streaming, sse(&stream)),
    ] {
        for mode in [BodyMode::Buffered, BodyMode::Streaming] {
            let mut m = Mapped::new();
            let ingress =
                anthropic::response::Ingress::new(&mut m.writer, identity(), Operation::Generate, upstream, LIMIT)
                    .unwrap();
            let (text, annotations) = chat(&mut m, ingress, &input, mode);
            assert_eq!(text, "plain cited");
            assert_eq!(
                json!(annotations),
                json!([
                    {"type":"url_citation","url_citation":{"start_index":6,"end_index":11,"url":"https://e.example/a","title":"A"}},
                    {"type":"url_citation","url_citation":{"start_index":6,"end_index":11,"url":"https://e.example/b"}}
                ])
            );
        }
    }
}

/// A citation without a block reference covers the text so far. Grounding supports
/// specify their own spans, and a page without support adds no citation.
#[test]
fn gemini_cited_pages_arrive_and_other_metadata_is_left_out() {
    let ratings = json!([{"category":"HARM_CATEGORY_HARASSMENT","probability":"NEGLIGIBLE"}]);
    for list in ["citationSources", "citations"] {
        let body = json!({"responseId":"r","modelVersion":"gemini","promptFeedback":{"safetyRatings":ratings},"candidates":[{
            "index":0,
            "content":{"role":"model","parts":[{"text":"cité"}]},
            "citationMetadata":{list:[
                {"startIndex":0,"endIndex":5,"uri":"https://e.example/a","title":"A"},
                {"startIndex":0,"endIndex":5,"license":"mit"}
            ]},
            "groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://e.example/g","title":"g"}}, {"web":{"uri":"https://e.example/unused"}}],
                "groundingSupports":[{"segment":{"startIndex":3,"endIndex":5,"text":"é"},"groundingChunkIndices":[0]}]},
            "safetyRatings":ratings,
            "finishReason":"STOP"
        },{
            "index":1,
            "content":{"role":"model","parts":[{"text":"ok"}]},
            "citationMetadata":{list:[{"uri":"https://e.example/b","title":"B"}]},
            "finishReason":"STOP"
        }]});
        for (upstream, input) in [
            (BodyMode::Buffered, body.to_string()),
            (BodyMode::Streaming, sse(std::slice::from_ref(&body))),
        ] {
            for mode in [BodyMode::Buffered, BodyMode::Streaming] {
                let mut m = Mapped::new();
                let ingress =
                    gemini::response::Ingress::new(&mut m.writer, identity(), Operation::Generate, upstream, LIMIT)
                        .unwrap();
                let (text, annotations) = chat(&mut m, ingress, &input, mode);
                assert_eq!(text, "citéok");
                assert_eq!(
                    json!(annotations),
                    json!([
                        {"type":"url_citation","url_citation":{"start_index":3,"end_index":4,"url":"https://e.example/g","title":"g"}},
                        {"type":"url_citation","url_citation":{"start_index":0,"end_index":4,"url":"https://e.example/a","title":"A"}},
                        {"type":"url_citation","url_citation":{"start_index":0,"end_index":2,"url":"https://e.example/b","title":"B"}}
                    ])
                );
            }
        }
    }
}
