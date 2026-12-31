#[allow(dead_code, reason = "shared mapped codec harness")]
mod semantic;

#[path = "images_codec/canonical.rs"]
mod canonical;
#[path = "images_codec/deferred.rs"]
mod deferred;
#[path = "images_codec/edit_forms.rs"]
mod edit_forms;
#[path = "images_codec/requests.rs"]
mod requests;
#[path = "images_codec/response_delivery.rs"]
mod response_delivery;

use base64::Engine;
use ck_provider::codec::images::{Destination, Ingress, Wire};
use ck_provider::codec::{
    BodyMode, Error, ResponseEgress, ResponseIngress,
    event::{Direction, Identity, LocalId},
};
use ck_stream::{Read, ScratchLease};
use ck_translate::images::{Delivery, Egress, Format};
use edit_forms::{file, form, text};
use semantic::Mapped;
use serde_json::{Value, json};

/// Client or canonical bytes with each creation time read since `started` written as 0.
/// A 0 already there fails: a source without a time gets the present one.
fn timeless(raw: &[u8], started: u64) -> Vec<u8> {
    let mut text = String::from_utf8(raw.to_vec()).unwrap();
    for key in [r#""created":"#, r#""created_at":"#] {
        assert!(!text.contains(&format!("{key}0")), "{text}");
        for time in started..=ck_provider::codec::unix_now() {
            text = text.replace(&format!("{key}{time}"), &format!("{key}0"));
        }
    }
    text.into_bytes()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

fn identity(direction: Direction) -> Identity {
    Identity {
        request_id: LocalId::new("images-request").unwrap(),
        stream_id: LocalId::new("images-stream").unwrap(),
        attempt: 0,
        direction,
    }
}

/// Image bytes that are not text: every byte value, CR LF runs and a boundary-like line.
fn image(len: usize) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n--xyz\r\n".to_vec();
    out.extend((0..len).map(|i| (i * 7 + i / 251) as u8));
    out
}

#[test]
fn image_edit_forms_keep_order_bytes_and_unknown_fields_for_every_destination() {
    let first = image(300);
    let second = image(5);
    let mask = vec![0u8, 255, 13, 10];
    let parts = vec![
        text("model", "gpt-image-2"),
        file("image[]", "a \\\"1\\\".png", Some("image/png"), &first),
        text("prompt", "put a hat on it\nplease"),
        file("image", "b.jpg", Some("image/jpeg"), &second),
        text("n", "2"),
        text("stream", "true"),
        text("future", "kept"),
        file("mask", "m.png", Some("image/png"), &mask),
    ];
    let boundary = "b".repeat(32);
    let data_url = |mime: &str, data: &[u8]| format!("data:{mime};base64,{}", b64(data));
    // xAI cannot express a mask, a count above its own or a stream flag.
    assert_eq!(form(&parts, Destination::Xai), Err(400));
    let openai = form(&parts, Destination::OpenAi).unwrap();
    let body: Value = serde_json::from_slice(&openai).unwrap();
    assert_eq!(
        body,
        json!({
            "model":"gpt-image-2","prompt":"put a hat on it\nplease","n":2,"stream":true,
            "images":[{"image_url":data_url("image/png",&first)},{"image_url":data_url("image/jpeg",&second)}],
            "mask":{"image_url":data_url("image/png",&mask)},"future":"kept"
        })
    );
    let rebuilt = form(&parts, Destination::OpenAiForm(&boundary)).unwrap();
    // Re-read the rebuilt form: same parts, bytes and filenames; `image[]` for several inputs.
    let mut expected = Vec::new();
    let head =
        |name: &str, extra: &str| format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"{extra}\r\n");
    for (name, value) in [
        ("model", "gpt-image-2"),
        ("prompt", "put a hat on it\nplease"),
        ("n", "2"),
        ("stream", "true"),
    ] {
        expected.extend_from_slice(format!("{}\r\n{value}\r\n", head(name, "")).as_bytes());
    }
    for (name, filename, mime, data) in [
        ("image[]", "a %221%22.png", "image/png", &first),
        ("image[]", "b.jpg", "image/jpeg", &second),
        ("mask", "m.png", "image/png", &mask),
    ] {
        expected.extend_from_slice(
            format!(
                "{}Content-Type: {mime}\r\n\r\n",
                head(name, &format!("; filename=\"{filename}\""))
            )
            .as_bytes(),
        );
        expected.extend_from_slice(data);
        expected.extend_from_slice(b"\r\n");
    }
    expected.extend_from_slice(format!("{}\r\nkept\r\n--{boundary}--\r\n", head("future", "")).as_bytes());
    assert_eq!(rebuilt, expected);

    // xAI and Codex take the same inputs as data URLs, without the mask xAI lacks.
    let plain = vec![
        text("prompt", "p"),
        file("image", "one.png", Some("image/png"), &first),
        text("response_format", "url"),
    ];
    let xai: Value = serde_json::from_slice(&form(&plain, Destination::Xai).unwrap()).unwrap();
    assert_eq!(
        xai,
        json!({"prompt":"p","response_format":"url","image":{"type":"image_url","url":data_url("image/png",&first)}})
    );
    let codex: Value = serde_json::from_slice(&form(&plain, Destination::Codex("m")).unwrap()).unwrap();
    assert_eq!(
        codex["input"][0]["content"][1],
        json!({"type":"input_image","image_url":data_url("image/png",&first)})
    );
    let one = String::from_utf8_lossy(&form(&plain, Destination::OpenAiForm(&boundary)).unwrap()).into_owned();
    assert!(one.contains("name=\"image\"; filename=\"one.png\""));
}

// ---- responses ----

struct Run {
    /// The client's HTTP status.
    status: u16,
    /// Subjects the egress reported as dropped.
    dropped: Vec<&'static str>,
    canonical: Vec<u8>,
    client: Vec<u8>,
    ingress: Result<(), Error>,
    egress: Result<(), Error>,
}

fn drain(
    mapped: &mut Mapped,
    egress: &mut Egress,
    reader: &mut ck_stream::Reader,
    client: &mut Vec<u8>,
) -> Result<(), Error> {
    while let std::task::Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        egress.advance(&mut mapped.writer, lease, |out| {
            client.extend(bytes(&out));
            Ok(())
        })?;
    }
    Ok(())
}

fn run(wire: Wire, mode: BodyMode, body: &[u8], chunk: usize, format: Format, delivery: Delivery) -> Run {
    let mut mapped = Mapped::new();
    let limit = body.len() as u64 * 2 + 4096;
    let ingress = Ingress::new(&mut mapped.writer, identity(Direction::Response), wire, mode, limit).unwrap();
    run_ingress(mapped, ingress, body, chunk, format, delivery)
}

/// `body` through `ingress` and the client's egress.
fn run_ingress(
    mut mapped: Mapped,
    mut ingress: Ingress,
    body: &[u8],
    chunk: usize,
    format: Format,
    delivery: Delivery,
) -> Run {
    let dropped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = dropped.clone();
    let mut egress = Egress::new(
        &mut mapped.writer,
        Some(identity(Direction::Response)),
        format,
        delivery,
    )
    .unwrap()
    .on_drop(move |d| sink.lock().unwrap().push(d.subject));
    let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
    let mut client = Vec::new();
    let mut ingress_result = Ok(());
    let mut egress_result = Ok(());
    for piece in body.chunks(chunk) {
        ingress_result = ingress.advance(&mut mapped.writer, piece);
        if ingress_result.is_err() {
            break;
        }
        egress_result = egress_result.and_then(|()| drain(&mut mapped, &mut egress, &mut reader, &mut client));
    }
    if ingress_result.is_ok() {
        ingress_result = ingress.finish(&mut mapped.writer);
    }
    egress_result = egress_result.and_then(|()| drain(&mut mapped, &mut egress, &mut reader, &mut client));
    if egress_result.is_ok() {
        egress_result = egress.finish();
    }
    Run {
        status: egress.status(),
        dropped: dropped.lock().unwrap().clone(),
        canonical: mapped.output(&mapped.writer),
        client,
        ingress: ingress_result,
        egress: egress_result,
    }
}

/// Canonical records as (event name, data JSON).
fn records(canonical: &[u8]) -> Vec<(String, Value)> {
    let text = std::str::from_utf8(canonical).unwrap();
    text.split("\n\n")
        .filter(|record| !record.is_empty())
        .map(|record| {
            assert!(record.len() < 50_000, "record of {} bytes", record.len());
            let mut name = String::new();
            let mut data = Value::Null;
            for line in record.lines() {
                if let Some(value) = line.strip_prefix("event: ") {
                    name = value.to_owned();
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(value).unwrap();
                }
            }
            (name, data)
        })
        .collect()
}

fn count(canonical: &[u8], event: &str) -> usize {
    records(canonical).iter().filter(|(name, _)| name == event).count()
}

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for event in events {
        out.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap_or("message")
        ));
    }
    out.into_bytes()
}

fn client_json(run: &Run) -> Value {
    serde_json::from_slice(&run.client).unwrap()
}

fn sse_events(client: &[u8]) -> Vec<(String, Value)> {
    std::str::from_utf8(client)
        .unwrap()
        .split("\n\n")
        .filter(|event| !event.is_empty())
        .map(|event| {
            let (name, data) = event.strip_prefix("event: ").unwrap().split_once("\ndata: ").unwrap();
            (name.to_owned(), serde_json::from_str(data).unwrap())
        })
        .collect()
}

const USAGE: fn() -> Value = || {
    json!({"input_tokens":50,"output_tokens":1056,"total_tokens":1106,
        "input_tokens_details":{"text_tokens":50,"image_tokens":0},"output_tokens_details":{"text_tokens":0,"image_tokens":1056}})
};

#[test]
fn image_responses_become_one_canonical_stream_and_return_in_the_clients_form() {
    canonical::assert_client_delivery();
    canonical::assert_source_metadata();
    canonical::assert_preview_field_drops();
    canonical::assert_xai_storage_members();
}

#[test]
fn image_usage_is_published_once_before_the_images() {
    let b = b64(&image(10));
    let xai = serde_json::to_vec(&json!({"created":1,"data":[{"url":"u1"},{"url":"u2"}],
        "usage":{"cost_in_usd_ticks":7,"input_tokens":1}}))
    .unwrap();
    let two = sse(&[
        json!({"type":"image_edit.completed","b64_json":b,"usage":USAGE()}),
        json!({"type":"image_edit.completed","b64_json":b,"usage":USAGE()}),
    ]);
    let codex = sse(&[
        json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":b}}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":1},"tool_usage":{"image_gen":USAGE()}}}),
    ]);
    for (label, wire, mode, body, usages) in [
        ("xAI", Wire::Xai, BodyMode::Buffered, xai, 1),
        ("two completions", Wire::OpenAi, BodyMode::Streaming, two, 1),
        ("Codex main and tool", Wire::Codex, BodyMode::Streaming, codex, 2),
    ] {
        let result = run(wire, mode, &body, 3, Format::Json, Delivery::Base64);
        result.ingress.unwrap_or_else(|e| panic!("{label}: {e}"));
        let records = records(&result.canonical);
        assert_eq!(
            records.iter().filter(|(n, _)| n == "x_ck.usage").count(),
            usages,
            "{label}"
        );
        let usage = records.iter().position(|(n, _)| n == "x_ck.usage").unwrap();
        let first = records
            .iter()
            .position(|(n, _)| n == "x_ck.media.start" || n == "x_ck.operation")
            .unwrap();
        assert!(usage < first, "{label}");
    }
    // The event is `{usage: UsageSnapshot}`: the accounting reader requires that member, the
    // counts are canonical, and the provider's own fields (`cost_in_usd_ticks`) stay in `native`.
    let snapshot = |wire: Wire, body: Value, mode: BodyMode| {
        let body = if mode == BodyMode::Streaming {
            sse(&[body])
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let result = run(wire, mode, &body, 4, Format::Json, Delivery::Url);
        result.ingress.unwrap();
        records(&result.canonical)
            .into_iter()
            .filter(|(n, _)| n == "x_ck.usage")
            .map(|(_, record)| record)
            .collect::<Vec<_>>()
    };
    let xai_usage = json!({"cost_in_usd_ticks":7,"input_tokens":10,"output_tokens":20,"total_tokens":30,
        "input_tokens_details":{"cached_tokens":4,"image_tokens":1,"text_tokens":9},
        "output_tokens_details":{"image_tokens":15,"reasoning_tokens":2,"text_tokens":3}});
    let usage = snapshot(
        Wire::Xai,
        json!({"created":1,"data":[{"url":"u"}],"usage":xai_usage}),
        BodyMode::Buffered,
    );
    assert_eq!(usage.len(), 1);
    assert!(usage[0].get("native").is_none() && usage[0].get("final").is_none());
    assert_eq!(
        usage[0]["usage"],
        json!({"native":{"protocol":"xai-images","value":xai_usage},"final":true,
            "input_tokens":10,"output_tokens":20,"total_tokens":30,"cache_read_tokens":4,"reasoning_tokens":2,
            "details":{"input_text_tokens":9,"input_image_tokens":1,"output_text_tokens":3,"output_image_tokens":15}})
    );
    // A null count stays out of the canonical counts; the native value keeps it.
    let usage = snapshot(
        Wire::OpenAi,
        json!({"type":"image_generation.completed","b64_json":"AAEC","usage":{"input_tokens":null,"output_tokens":3}}),
        BodyMode::Streaming,
    );
    assert_eq!(usage[0]["usage"]["output_tokens"], 3);
    assert!(usage[0]["usage"].get("input_tokens").is_none());
    assert_eq!(usage[0]["usage"]["native"]["value"]["input_tokens"], Value::Null);
    let tool = records(
        &run(
            Wire::Codex,
            BodyMode::Streaming,
            &sse(&[
                json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":"AAEC"}}),
                json!({"type":"response.completed","response":{"tools":[{"type":"image_generation","model":"gpt-image-2"}],
            "tool_usage":{"image_gen":USAGE()}}}),
            ]),
            5,
            Format::Json,
            Delivery::Base64,
        )
        .canonical,
    )
    .into_iter()
    .find(|(n, _)| n == "x_ck.usage")
    .unwrap()
    .1;
    assert_eq!(tool["scope"], "tool:gpt-image-2");
    assert_eq!(tool["usage"]["details"]["output_image_tokens"], 1056);
}

#[test]
fn incomplete_or_failed_image_responses_end_in_error_never_success() {
    let b = "AAEC";
    let completed = json!({"type":"image_generation.completed","b64_json":b});
    let cases: Vec<(&str, Wire, BodyMode, Vec<u8>)> = vec![
        (
            "previews only",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.partial_image","partial_image_index":0,"b64_json":b})]),
        ),
        ("no events", Wire::OpenAi, BodyMode::Streaming, Vec::new()),
        (
            "error event",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"error","error":{"message":"x"}})]),
        ),
        (
            "error member",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.completed","error":{}})]),
        ),
        (
            "error member beside an image",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.completed","b64_json":b,"error":{}})]),
        ),
        (
            "error without a type, before an image",
            Wire::OpenAi,
            BodyMode::Streaming,
            [
                b"data: {\"error\":{\"message\":\"x\"}}\n\n".to_vec(),
                sse(std::slice::from_ref(&completed)),
            ]
            .concat(),
        ),
        (
            "preview with a URL",
            Wire::OpenAi,
            BodyMode::Streaming,
            [
                sse(&[json!({"type":"image_generation.partial_image","url":"https://x/a.png"})]),
                sse(std::slice::from_ref(&completed)),
            ]
            .concat(),
        ),
        (
            "Codex event of a known family that is not JSON",
            Wire::Codex,
            BodyMode::Streaming,
            [
                b"event: response.output_item.done\ndata: nope\n\n".to_vec(),
                sse(&[
                    json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":b}}),
                    json!({"type":"response.completed","response":{}}),
                ]),
            ]
            .concat(),
        ),
        (
            "cut event",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(std::slice::from_ref(&completed))[..40].to_vec(),
        ),
        (
            "neither bytes nor URL",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.completed"})]),
        ),
        (
            "both bytes and URL",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.completed","b64_json":b,"url":"u"})]),
        ),
        (
            "empty base64",
            Wire::OpenAi,
            BodyMode::Buffered,
            br#"{"created":1,"data":[{"b64_json":""}]}"#.to_vec(),
        ),
        (
            "empty URL",
            Wire::Xai,
            BodyMode::Buffered,
            br#"{"created":1,"data":[{"url":""}]}"#.to_vec(),
        ),
        (
            "null bytes and no URL",
            Wire::OpenAi,
            BodyMode::Buffered,
            br#"{"created":1,"data":[{"b64_json":null,"url":null}]}"#.to_vec(),
        ),
        (
            "bad base64",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[json!({"type":"image_generation.completed","b64_json":"AA*C"})]),
        ),
        (
            "empty data",
            Wire::OpenAi,
            BodyMode::Buffered,
            br#"{"created":1,"data":[]}"#.to_vec(),
        ),
        (
            "missing data",
            Wire::OpenAi,
            BodyMode::Buffered,
            br#"{"created":1}"#.to_vec(),
        ),
        (
            "upstream error body",
            Wire::Xai,
            BodyMode::Buffered,
            br#"{"error":{"code":"internal_error","message":"m"}}"#.to_vec(),
        ),
        (
            "truncated JSON",
            Wire::OpenAi,
            BodyMode::Buffered,
            br#"{"created":1,"data":[{"b64_json":"AA"#.to_vec(),
        ),
        (
            "Codex without completion",
            Wire::Codex,
            BodyMode::Streaming,
            sse(&[json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":b}})]),
        ),
        (
            "Codex completion without images",
            Wire::Codex,
            BodyMode::Streaming,
            sse(&[json!({"type":"response.completed","response":{}})]),
        ),
        (
            "Codex failure",
            Wire::Codex,
            BodyMode::Streaming,
            sse(&[json!({"type":"response.failed","response":{}})]),
        ),
    ];
    for (label, wire, mode, body) in cases {
        for chunk in [body.len().max(1), 1] {
            let result = run(wire, mode, &body, chunk, Format::Json, Delivery::Base64);
            assert!(result.ingress.is_err(), "{label}: accepted");
            assert!(result.egress.is_err(), "{label}: egress completed");
            assert!(result.client.is_empty(), "{label}: body before completion");
            assert_eq!(count(&result.canonical, "x_ck.error"), 1, "{label}");
            assert_eq!(count(&result.canonical, "x_ck.done"), 0, "{label}");
        }
    }
    // A body read failure ends the stream in error whatever the ingress holds.
    let mut mapped = Mapped::new();
    let mut ingress = Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Wire::OpenAi,
        BodyMode::Streaming,
        4096,
    )
    .unwrap();
    ingress
        .advance(
            &mut mapped.writer,
            b"event: image_generation.completed\ndata: {\"type\"",
        )
        .unwrap();
    ingress.fail(&mut mapped.writer, 502, "upstream").unwrap();
    assert!(matches!(ingress.advance(&mut mapped.writer, b" "), Err(Error::Closed)));
    assert_eq!(count(&mapped.output(&mapped.writer), "x_ck.error"), 1);
}
