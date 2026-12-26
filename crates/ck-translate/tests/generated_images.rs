//! Images a Responses model draws with its image tool, at Chat and Gemini clients.

#[path = "semantic/mod.rs"]
mod semantic;

use base64::{Engine, engine::general_purpose::STANDARD};
use ck_provider::codec::{
    self, BodyMode, Error, Operation, ResponseEgress, ResponseIngress,
    document::Value as Node,
    event::{Direction, Identity, Kind, LocalId},
    responses,
};
use ck_stream::{Read, ScratchLease, Store, Writer};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

const LIMIT: u64 = 1 << 20;
const MODES: [BodyMode; 2] = [BodyMode::Buffered, BodyMode::Streaming];
const PREVIEW: &str = "cHJldmlldw==";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Client {
    Chat,
    Gemini,
}
const CLIENTS: [Client; 2] = [Client::Chat, Client::Gemini];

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

fn message(id: &str, text: &str) -> Value {
    json!({"id":id,"type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]})
}

fn image(id: &str, format: &Value, data: &str) -> Value {
    json!({"id":id,"type":"image_generation_call","status":"completed","output_format":format,"result":data})
}

/// The upstream's body with the output `items`. A stream shows a preview before each image.
fn upstream(items: &[Value], mode: BodyMode) -> String {
    let response = json!({"id":"resp_i","model":"m","created_at":1,"status":"completed","output":items});
    if mode == BodyMode::Buffered {
        return response.to_string();
    }
    let mut events = vec![json!({"type":"response.created",
        "response":{"id":"resp_i","model":"m","created_at":1,"status":"in_progress"}})];
    for (index, item) in items.iter().enumerate() {
        if item["type"] == "image_generation_call" {
            let id = &item["id"];
            events.push(json!({"type":"response.output_item.added","output_index":index,
                "item":{"id":id,"type":"image_generation_call"}}));
            events.push(
                json!({"type":"response.image_generation_call.partial_image","output_index":index,
                "item_id":id,"partial_image_index":0,"partial_image_b64":PREVIEW}),
            );
        }
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":response}));
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

/// Runs an answer with `items` through the ingress, and its canonical records without those of
/// kind `lost` through the egress of `client`. Returns the canonical records and the client's body.
fn answer(
    items: &[Value],
    (upstream_mode, client, mode): (BodyMode, Client, BodyMode),
    lost: Option<Kind>,
) -> (String, codec::Result<String>) {
    let mut m = Mapped::new();
    let mut ingress =
        responses::response::Ingress::new(&mut m.writer, identity(), Operation::Generate, upstream_mode, LIMIT)
            .unwrap();
    for chunk in upstream(items, upstream_mode).as_bytes().chunks(4096) {
        ingress.advance(&mut m.writer, chunk).unwrap();
    }
    ingress.finish(&mut m.writer).unwrap();
    let canonical = String::from_utf8(m.output(&m.writer)).unwrap();
    let mut records = republished(&mut m, lost);
    let owner = &mut records;
    let result = match client {
        Client::Chat => {
            let egress =
                ck_translate::chat::egress::Egress::new(owner, identity(), Operation::Generate, mode, false, |_| {});
            deliver(&m.store, owner, egress.unwrap())
        }
        Client::Gemini => {
            let egress =
                ck_translate::gemini::egress::Egress::new(owner, identity(), Operation::Generate, mode, |_| {});
            deliver(&m.store, owner, egress.unwrap())
        }
    };
    (canonical, result)
}

/// The canonical records in a stream of their own, numbered anew without those of kind `lost`.
fn republished(m: &mut Mapped, lost: Option<Kind>) -> Writer {
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut target = m.store.create().unwrap();
    let mut seq = 0;
    while let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        let record = lease.record();
        let (kind, mut doc) = codec::internal::decode(&mut m.writer, lease).unwrap();
        if lost == Some(kind) {
            continue;
        }
        let x = doc.required(doc.root(), "x_ck").unwrap();
        doc.set(x, "seq", Node::Unsigned(seq)).unwrap();
        codec::encode::publish(&mut target, record.kind, 0, |e| {
            if let Some(name) = kind.name() {
                e.bytes(b"event: ")?;
                e.bytes(name.as_bytes())?;
                e.bytes(b"\n")?;
            }
            e.bytes(b"id: ")?;
            e.unsigned(seq)?;
            e.bytes(b"\ndata: ")?;
            doc.write(doc.root(), e)?;
            e.bytes(b"\n\n")
        })
        .unwrap();
        seq += 1;
    }
    target
}

fn deliver(store: &Store, owner: &mut Writer, mut egress: impl ResponseEgress) -> codec::Result<String> {
    let mut reader = store.reader(owner.id(), 0).unwrap();
    let mut output = Vec::new();
    while let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        egress.advance(owner, lease, |part| {
            output.extend_from_slice(&bytes(&part));
            Ok(())
        })?;
    }
    egress.finish()?;
    Ok(String::from_utf8(output).unwrap())
}

/// The client's texts, joined where they are adjacent, and its images, in the order of `body`.
fn pieces(body: &str, client: Client, mode: BodyMode) -> Vec<Value> {
    let records: Vec<Value> = if mode == BodyMode::Buffered {
        vec![serde_json::from_str(body).unwrap()]
    } else {
        body.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    };
    let mut found = Vec::new();
    for record in &records {
        if client == Client::Chat {
            let choice = &record["choices"][0];
            let part = if mode == BodyMode::Buffered {
                &choice["message"]
            } else {
                &choice["delta"]
            };
            found.push(part["content"].clone());
            found.extend(part["images"].as_array().into_iter().flatten().cloned());
        } else {
            let parts = record["candidates"][0]["content"]["parts"].as_array();
            for part in parts.into_iter().flatten() {
                found.push(part.get("text").unwrap_or(part).clone());
            }
        }
    }
    let mut joined: Vec<Value> = Vec::new();
    for piece in found {
        match (joined.last_mut(), piece) {
            (_, Value::Null) => (),
            (Some(Value::String(text)), Value::String(more)) => text.push_str(&more),
            (_, Value::String(text)) if text.is_empty() => (),
            (_, piece) => joined.push(piece),
        }
    }
    joined
}

/// The image with `index` as `client` gets it.
fn native(client: Client, index: usize, mime: &str, data: &str) -> Value {
    match client {
        Client::Chat => {
            json!({"type":"image_url","index":index,"image_url":{"url":format!("data:{mime};base64,{data}")}})
        }
        Client::Gemini => json!({"inlineData":{"mimeType":mime,"data":data}}),
    }
}

/// Every way through the codecs: upstream body, client and client body.
fn routes() -> impl Iterator<Item = (BodyMode, Client, BodyMode)> {
    MODES.into_iter().flat_map(|upstream| {
        CLIENTS
            .into_iter()
            .flat_map(move |client| MODES.into_iter().map(move |mode| (upstream, client, mode)))
    })
}

#[test]
fn finished_images_keep_their_place_and_previews_are_left_out() {
    let items = [
        message("a", "before"),
        image("i", &json!("png"), "AAEC"),
        message("b", "after"),
        image("j", &json!("webp"), "BAUG"),
    ];
    for route in routes() {
        let (_, client, mode) = route;
        let (_, body) = answer(&items, route, None);
        let body = body.unwrap();
        assert!(!body.contains(PREVIEW), "{route:?}: {body}");
        let first = native(client, 0, "image/png", "AAEC");
        let second = native(client, 1, "image/webp", "BAUG");
        // A whole Chat message holds its text and its images in two members.
        let expected = if client == Client::Chat && mode == BodyMode::Buffered {
            vec![json!("beforeafter"), first, second]
        } else {
            vec![json!("before"), first, json!("after"), second]
        };
        assert_eq!(pieces(&body, client, mode), expected, "{route:?}: {body}");
    }
}

#[test]
fn an_image_of_several_data_records_arrives_whole() {
    let raw: Vec<u8> = (0..100_000_u32).map(|i| (i % 251) as u8).collect();
    let data = STANDARD.encode(raw);
    for route in routes() {
        let (_, client, mode) = route;
        let (canonical, body) = answer(&[image("i", &json!("png"), &data)], route, None);
        let records = canonical.matches("event: x_ck.data\n").count();
        assert!(records >= 3, "{route:?}: {records} data records");
        let pieces = pieces(&body.unwrap(), client, mode);
        // Not `assert_eq`, which would print the image.
        assert!(pieces == [native(client, 0, "image/png", &data)], "{route:?}");
    }
}

#[test]
fn the_output_format_names_the_media_type() {
    for (format, mime) in [
        (json!("jpeg"), "image/jpeg"),
        (json!("webp"), "image/webp"),
        (json!("gif"), "image/gif"),
        (Value::Null, "image/png"),
    ] {
        for route in routes() {
            let (_, client, mode) = route;
            let (_, body) = answer(&[image("i", &format, "AAEC")], route, None);
            let expected = [native(client, 0, mime, "AAEC")];
            assert_eq!(pieces(&body.unwrap(), client, mode), expected, "{route:?} {format}");
        }
    }
}

#[test]
fn an_image_without_a_byte_is_left_out() {
    let items = [image("i", &json!("png"), ""), image("j", &json!("png"), "AAEC")];
    for route in routes() {
        let (_, client, mode) = route;
        let (_, body) = answer(&items, route, None);
        let expected = [native(client, 0, "image/png", "AAEC")];
        assert_eq!(pieces(&body.unwrap(), client, mode), expected, "{route:?}");
    }
}

#[test]
fn an_answer_that_ends_inside_an_image_is_truncated() {
    let items = [message("a", "before"), image("i", &json!("png"), "AAEC")];
    for route in routes() {
        let (_, result) = answer(&items, route, Some(Kind::MediaEnd));
        assert!(matches!(result, Err(Error::Truncated)), "{route:?}: {result:?}");
    }
}
