// Source: prep-cook/cooker 546ca49d crates/ck-translate/tests/video_codec.rs
#[allow(dead_code, reason = "these tests use only the mapped store and writer")]
mod semantic;

#[path = "video_codec/content.rs"]
mod content;

use base64::Engine;
use ck_provider::codec::video::{Action, Decoded, Decoder, Dialect, Phase, Usage, encode as encode_video};
use ck_provider::codec::{
    Error, ResponseIngress,
    document::Document,
    encode,
    event::{Direction, Identity, LocalId},
    provenance,
    source::Source,
};
use semantic::Mapped;
use serde_json::{Value, json};

fn bytes(lease: &ck_stream::ScratchLease) -> Vec<u8> {
    let mut bytes = Vec::new();
    while bytes.len() < lease.len() {
        bytes.extend_from_slice(lease.chunk(bytes.len()).unwrap());
    }
    bytes
}

fn dialect(name: &str) -> Dialect {
    match name {
        "openai" => Dialect::OpenAi,
        "xai" => Dialect::Xai,
        other => panic!("unknown dialect {other}"),
    }
}

fn phase(name: &str) -> Phase {
    match name {
        "create" => Phase::Request(Action::Create),
        "edit" => Phase::Request(Action::Edit),
        "extend" => Phase::Request(Action::Extend),
        "retrieve" => Phase::Request(Action::Retrieve),
        "content" => Phase::Request(Action::Content),
        "job" => Phase::Job,
        "accepted" => Phase::Accepted,
        other => panic!("unknown phase {other}"),
    }
}

fn decode(
    mapped: &mut Mapped,
    dialect: Dialect,
    phase: Phase,
    job_id: Option<&str>,
    input: &[u8],
    chunk: usize,
) -> Result<Decoded, Error> {
    let mut decoder = Decoder::new(&mut mapped.writer, dialect, phase, job_id, input.len() as u64 + 1)?;
    for bytes in input.chunks(chunk) {
        decoder.advance(&mut mapped.writer, bytes)?;
    }
    decoder.finish(&mut mapped.writer)
}

fn wire_bytes(wire: &Value) -> Vec<u8> {
    if wire.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec_pretty(wire).unwrap()
    }
}

#[test]
fn video_json_round_trips_through_canonical_storage() {
    let rows: Vec<Value> = serde_json::from_str(include_str!("fixtures/video.json")).unwrap();
    for row in rows {
        let name = row["name"].as_str().unwrap();
        let (dialect, phase) = (
            dialect(row["dialect"].as_str().unwrap()),
            phase(row["phase"].as_str().unwrap()),
        );
        let wire = wire_bytes(&row["wire"]);
        for chunk in [1, 7, wire.len().max(1)] {
            let mut mapped = Mapped::new();
            let decoded = decode(&mut mapped, dialect, phase, row["job_id"].as_str(), &wire, chunk).expect(name);
            let operation = decoded.operation;
            let stored = encode::scratch(&mut mapped.writer, |e| operation.write(operation.root(), e)).unwrap();
            let canonical: Value = serde_json::from_slice(&bytes(&stored)).unwrap();
            assert_eq!(canonical["kind"], row["kind"], "{name}");
            assert_eq!(canonical["value"], row["value"], "{name}");
            assert_eq!(canonical["x_ck"]["v"], 1, "{name}");
            assert_eq!(canonical["x_ck"]["original_protocol"], row["dialect"], "{name}");
            drop(operation);
            let mut source = Source::new(&mut mapped.writer).unwrap();
            source.push_scratch(stored).unwrap();
            let len = source.len();
            let mut restored = Document::parse(&mut mapped.writer, source, len).unwrap();
            provenance::restore_bindings(&mut restored).unwrap();
            let output = encode_video(&mut mapped.writer, &restored, dialect).expect(name);
            match output {
                None => assert!(row["wire"].is_null(), "{name}"),
                Some(lease) => {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&bytes(&lease)).unwrap(),
                        row["wire"],
                        "{name}"
                    )
                }
            }
        }
    }
}

#[test]
fn video_rejects_invalid_or_incomplete_documents() {
    use Action::{Create, Edit, Retrieve};
    let cases: &[(Phase, Dialect, Option<&str>, &[u8])] = &[
        (Phase::Request(Create), Dialect::OpenAi, None, b""),
        (Phase::Request(Create), Dialect::OpenAi, None, br#"{"prompt":false}"#),
        (Phase::Request(Create), Dialect::OpenAi, None, br#"{"seconds":[]}"#),
        (Phase::Request(Create), Dialect::Xai, None, br#"{"image":"https://x"}"#),
        (
            Phase::Request(Create),
            Dialect::Xai,
            None,
            br#"{"prompt":"a","prompt":"b"}"#,
        ),
        (Phase::Request(Create), Dialect::Xai, None, br#"{"prompt":"a"}{}"#),
        (Phase::Request(Create), Dialect::Xai, None, br#"{"prompt":"unfinished"#),
        (Phase::Request(Create), Dialect::Xai, None, b"{\"prompt\":\"\xff\"}"),
        (Phase::Request(Create), Dialect::Xai, None, b"[]"),
        (Phase::Request(Edit), Dialect::Xai, Some("r"), br#"{"video":"x"}"#),
        (Phase::Request(Retrieve), Dialect::Xai, Some("r"), br#"{"x":"#),
        (Phase::Job, Dialect::Xai, Some("r"), br#"{}"#),
        (Phase::Job, Dialect::Xai, Some("r"), br#"{"status":"mystery"}"#),
        (Phase::Job, Dialect::Xai, Some("r"), br#"{"status":7}"#),
        (
            Phase::Job,
            Dialect::Xai,
            Some("r"),
            br#"{"status":"done","progress":101}"#,
        ),
        (
            Phase::Job,
            Dialect::Xai,
            Some("r"),
            br#"{"status":"done","progress":1.5}"#,
        ),
        (Phase::Job, Dialect::OpenAi, None, br#"{"status":"queued"}"#),
        (Phase::Job, Dialect::OpenAi, None, br#"{"id":1,"status":"queued"}"#),
        (
            Phase::Job,
            Dialect::Xai,
            None,
            br#"{"id":"a","request_id":"b","status":"done"}"#,
        ),
        (
            Phase::Job,
            Dialect::OpenAi,
            None,
            br#"{"id":"a","status":"queued","created_at":-1}"#,
        ),
        (
            Phase::Job,
            Dialect::OpenAi,
            None,
            br#"{"id":"a","status":"failed","error":{"code":1,"message":"m"}}"#,
        ),
        (Phase::Job, Dialect::Xai, Some("r"), br#"{"status":"done","usage":[]}"#),
        (Phase::Accepted, Dialect::Xai, None, br#"{}"#),
    ];
    for &(phase, dialect, job_id, input) in cases {
        for chunk in [1, input.len().max(1)] {
            let mut mapped = Mapped::new();
            assert!(
                decode(&mut mapped, dialect, phase, job_id, input, chunk).is_err(),
                "accepted {input:?}"
            );
        }
    }
    let mut mapped = Mapped::new();
    for (phase, job_id) in [
        (Phase::Request(Create), Some("v")),
        (Phase::Request(Retrieve), None),
        (Phase::Request(Retrieve), Some("")),
    ] {
        assert!(Decoder::new(&mut mapped.writer, Dialect::Xai, phase, job_id, 8).is_err());
    }
    // xAI names an edit's source video by URL, so an edit needs no job id.
    assert!(Decoder::new(&mut mapped.writer, Dialect::Xai, Phase::Request(Edit), None, 8).is_ok());
}

#[test]
fn video_body_limit_refuses_extra_bytes_without_recovery() {
    let mut mapped = Mapped::new();
    let mut decoder = Decoder::new(
        &mut mapped.writer,
        Dialect::Xai,
        Phase::Request(Action::Create),
        None,
        1,
    )
    .unwrap();
    decoder.advance(&mut mapped.writer, b"{").unwrap();
    assert!(matches!(
        decoder.advance(&mut mapped.writer, b"}"),
        Err(Error::EventTooLarge)
    ));
    assert!(matches!(decoder.advance(&mut mapped.writer, b""), Err(Error::Closed)));
    assert!(decoder.finish(&mut mapped.writer).is_err());
}

fn encode_job(source: Dialect, phase: Phase, wire: &Value, destination: Dialect) -> Result<Value, Error> {
    let mut mapped = Mapped::new();
    let operation = decode(
        &mut mapped,
        source,
        phase,
        Some("video_1"),
        &serde_json::to_vec(wire).unwrap(),
        3,
    )?
    .operation;
    let stored = encode::scratch(&mut mapped.writer, |e| operation.write(operation.root(), e))?;
    let mut input = Source::new(&mut mapped.writer)?;
    input.push_scratch(stored)?;
    let len = input.len();
    let mut restored = Document::parse(&mut mapped.writer, input, len)?;
    provenance::restore_bindings(&mut restored)?;
    let lease = encode_video(&mut mapped.writer, &restored, destination)?.unwrap();
    Ok(serde_json::from_slice(&bytes(&lease)).unwrap())
}

#[test]
fn video_job_egress_keeps_status_and_identity_and_refuses_what_a_dialect_lacks() {
    use Dialect::{OpenAi, Xai};
    // The same job in each dialect's shape; `video_1` is also the id the route supplies.
    let openai = |status| json!({"id": "video_1", "status": status});
    let xai = |status| json!({"request_id": "video_1", "status": status});
    // OpenAI shape produced from an xAI job: gains `object`.
    let from_xai = |status| json!({"id": "video_1", "object": "video", "status": status});
    // (source, phase, wire, destination, expected wire; None means refused)
    let cases = [
        (OpenAi, Phase::Job, openai("queued"), OpenAi, Some(openai("queued"))),
        (
            OpenAi,
            Phase::Job,
            openai("in_progress"),
            OpenAi,
            Some(openai("in_progress")),
        ),
        (OpenAi, Phase::Job, openai("in_progress"), Xai, Some(xai("pending"))),
        (OpenAi, Phase::Job, openai("completed"), Xai, Some(xai("done"))),
        (OpenAi, Phase::Job, openai("failed"), Xai, Some(xai("failed"))),
        (OpenAi, Phase::Job, openai("expired"), Xai, Some(xai("expired"))),
        (
            OpenAi,
            Phase::Job,
            openai("cancelled"),
            OpenAi,
            Some(openai("cancelled")),
        ),
        (OpenAi, Phase::Job, openai("cancelled"), Xai, None),
        (Xai, Phase::Job, xai("pending"), OpenAi, Some(from_xai("queued"))),
        (Xai, Phase::Job, xai("done"), OpenAi, Some(from_xai("completed"))),
        (Xai, Phase::Job, xai("done"), Xai, Some(xai("done"))),
        (Xai, Phase::Job, xai("expired"), OpenAi, Some(from_xai("expired"))),
        (Xai, Phase::Job, xai("expired"), Xai, Some(xai("expired"))),
        (Xai, Phase::Job, xai("failed"), OpenAi, Some(from_xai("failed"))),
        (Xai, Phase::Job, xai("canceled"), OpenAi, Some(from_xai("cancelled"))),
        // xAI's GET body names neither the job nor, for an acknowledgement, a status. They are
        // written for another dialect, whose job object requires both, and stay implied for xAI.
        (
            Xai,
            Phase::Job,
            json!({"status": "pending"}),
            OpenAi,
            Some(from_xai("queued")),
        ),
        (
            Xai,
            Phase::Job,
            json!({"status": "pending"}),
            Xai,
            Some(json!({"status": "pending"})),
        ),
        (
            Xai,
            Phase::Accepted,
            json!({"request_id": "video_1"}),
            OpenAi,
            Some(from_xai("queued")),
        ),
        (
            Xai,
            Phase::Accepted,
            json!({"request_id": "video_1"}),
            Xai,
            Some(json!({"request_id": "video_1"})),
        ),
        // An xAI job for an OpenAI client names what an OpenAI video object shares with it.
        (
            Xai,
            Phase::Job,
            json!({"status": "done", "model": "grok-imagine-video", "video": {"url": "https://v.x/1.mp4", "duration": 8}}),
            OpenAi,
            Some(json!({
                "id": "video_1",
                "object": "video",
                "status": "completed",
                "model": "grok-imagine-video",
                "video_url": "https://v.x/1.mp4",
                "seconds": "8"
            })),
        ),
        (
            Xai,
            Phase::Job,
            json!({"status": "failed", "error": "moderated"}),
            OpenAi,
            Some(json!({
                "id": "video_1",
                "object": "video",
                "status": "failed",
                "error": {"code": "video_generation_failed", "message": "moderated"}
            })),
        ),
    ];
    for (source, phase, wire, destination, expected) in cases {
        let result = encode_job(source, phase, &wire, destination);
        match expected {
            Some(expected) => assert_eq!(result.unwrap(), expected, "{wire} {phase:?} to {destination:?}"),
            None => assert!(matches!(result, Err(Error::Unsupported)), "{wire}"),
        }
    }
}

#[test]
fn video_options_a_destination_lacks_are_refused_not_dropped() {
    use Action::{Content, Create, Edit, Extend};
    use Dialect::{OpenAi, Xai};
    // (action, source, wire, destination, accepted)
    let cases = [
        (Create, OpenAi, json!({"prompt": "p", "seconds": "8"}), Xai, true),
        (Create, OpenAi, json!({"prompt": "p", "size": "1280x720"}), Xai, false),
        (
            Create,
            OpenAi,
            json!({"prompt": "p", "input_reference": {"image_url": "u"}}),
            Xai,
            false,
        ),
        (Create, Xai, json!({"prompt": "p", "duration": 6}), OpenAi, false),
        (
            Create,
            Xai,
            json!({"prompt": "p", "reference_images": [{"url": "u"}]}),
            OpenAi,
            false,
        ),
        (Create, Xai, json!({"prompt": "p", "resolution": "720p"}), OpenAi, false),
        (Create, Xai, json!({"prompt": "p", "model": "m"}), OpenAi, true),
        (
            Edit,
            Xai,
            json!({"prompt": "p", "output": {"upload_url": "u"}}),
            OpenAi,
            false,
        ),
        (Edit, OpenAi, json!({"prompt": "p", "video": {"id": "v"}}), Xai, true),
        // xAI's extension takes `duration`, not `seconds` (docs.x.ai videos.md, POST /v1/videos/extensions).
        (
            Extend,
            OpenAi,
            json!({"prompt": "p", "seconds": "4", "video": {"id": "v"}}),
            Xai,
            false,
        ),
        (Extend, Xai, json!({"prompt": "p", "duration": 4}), OpenAi, false),
        (
            Extend,
            Xai,
            json!({"prompt": "p", "duration": 4, "video": {"url": "u"}}),
            Xai,
            true,
        ),
        (Extend, Xai, json!({"prompt": "p", "resolution": "720p"}), Xai, false),
        (Extend, Xai, json!({"prompt": "p", "seconds": "4"}), Xai, false),
        (Extend, Xai, json!({"prompt": "p", "user": "u"}), Xai, false),
        // xAI's edit takes neither `duration`, `aspect_ratio` nor `resolution`.
        (Edit, Xai, json!({"prompt": "p", "resolution": "720p"}), Xai, false),
        (Edit, Xai, json!({"prompt": "p", "duration": 4}), Xai, false),
        (Edit, Xai, json!({"prompt": "p", "aspect_ratio": "16:9"}), Xai, false),
        (
            Edit,
            Xai,
            json!({"prompt": "p", "model": "m", "user": "u", "video": {"url": "u"}}),
            Xai,
            true,
        ),
        // OpenAI's edit and extension bodies list no `model`.
        (
            Edit,
            OpenAi,
            json!({"prompt": "p", "model": "sora-2", "video": {"id": "v"}}),
            OpenAi,
            false,
        ),
        (
            Extend,
            OpenAi,
            json!({"prompt": "p", "model": "sora-2", "video": {"id": "v"}}),
            OpenAi,
            false,
        ),
        (
            Extend,
            OpenAi,
            json!({"prompt": "p", "seconds": "4", "video": {"id": "v"}}),
            OpenAi,
            true,
        ),
        (Create, Xai, json!({"prompt": "p", "user": "u"}), Xai, true),
        (Create, Xai, json!({"prompt": "p", "user": "u"}), OpenAi, false),
        (Content, OpenAi, json!({"variant": "video"}), Xai, false),
        (Content, OpenAi, json!({"variant": "video"}), OpenAi, true),
    ];
    for (action, source, wire, destination, accepted) in cases {
        let mut mapped = Mapped::new();
        let id = (action != Create).then_some("v");
        let operation = decode(
            &mut mapped,
            source,
            Phase::Request(action),
            id,
            &serde_json::to_vec(&wire).unwrap(),
            5,
        )
        .unwrap()
        .operation;
        let stored = encode::scratch(&mut mapped.writer, |e| operation.write(operation.root(), e)).unwrap();
        let mut input = Source::new(&mut mapped.writer).unwrap();
        input.push_scratch(stored).unwrap();
        let len = input.len();
        let mut restored = Document::parse(&mut mapped.writer, input, len).unwrap();
        provenance::restore_bindings(&mut restored).unwrap();
        let result = encode_video(&mut mapped.writer, &restored, destination);
        if accepted {
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes(&result.unwrap().unwrap())).unwrap(),
                wire
            );
        } else {
            assert!(matches!(result, Err(Error::Unsupported)), "{wire}");
        }
    }
}

#[test]
fn video_usage_is_what_the_body_reports_whatever_the_job_status() {
    let usage = |ticks, input, output, total| Usage {
        cost_in_usd_ticks: ticks,
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
    };
    // (wire, expected). xAI's `usage` has no status condition, so a pending poll may report it
    // (E-Q13); absent, null or empty usage reports nothing. The job table decides the charge.
    let cases = [
        (
            json!({"status": "done", "usage": {"cost_in_usd_ticks": 120000000}}),
            Some(usage(Some(120000000), None, None, None)),
        ),
        (
            json!({"status": "done", "usage": {"cost_in_usd_ticks": 5, "input_tokens": 1, "output_tokens": 2, "total_tokens": 3}}),
            Some(usage(Some(5), Some(1), Some(2), Some(3))),
        ),
        (
            json!({"status": "failed", "usage": {"cost_in_usd_ticks": 0}}),
            Some(usage(Some(0), None, None, None)),
        ),
        (
            json!({"status": "pending", "usage": {"cost_in_usd_ticks": 7}}),
            Some(usage(Some(7), None, None, None)),
        ),
        (json!({"status": "done"}), None),
        (json!({"status": "done", "usage": null}), None),
        (json!({"status": "done", "usage": {}}), None),
        (json!({"status": "done", "usage": {"cost_in_usd_ticks": null}}), None),
        (json!({"status": "pending"}), None),
    ];
    for (wire, expected) in cases {
        let mut mapped = Mapped::new();
        let mut decoder = Decoder::new(
            &mut mapped.writer,
            Dialect::Xai,
            Phase::Job,
            Some("r"),
            serde_json::to_vec(&wire).unwrap().len() as u64,
        )
        .unwrap();
        decoder
            .advance(&mut mapped.writer, &serde_json::to_vec(&wire).unwrap())
            .unwrap();
        let decoded = decoder.finish(&mut mapped.writer).unwrap();
        assert_eq!(decoded.usage, expected, "{wire}");
    }
}
