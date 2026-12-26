//! The loopback upstreams: an HTTP mock that answers Antigravity, Devin and Interactions
//! requests by path, and a browser on the `/v1/ws` relay that answers AI Studio's.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

use super::http::{header, read_message};
use super::{ARGS_CITY, INPUT, OUTPUT, REPORTED, TEXT, TOOL, WAIT};

/// One upstream request: method, path with query, and body.
#[derive(Clone, Debug)]
pub struct Hit {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
}

pub type Hits = Arc<Mutex<Vec<Hit>>>;

/// A mock that answers by request path; anything that is not a generation gets 404.
pub fn http_mock() -> (String, Hits) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let hits = Hits::default();
    let record = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let record = record.clone();
            thread::spawn(move || {
                let Some((head, body)) = read_message(&mut stream) else {
                    return;
                };
                let mut line = head.split_whitespace();
                let method = line.next().unwrap_or_default().to_owned();
                let path = line.next().unwrap_or_default().to_owned();
                let interaction = header(&head, "accept").is_some_and(|v| v.contains("event-stream"));
                let answer = answer(&path, &body, interaction);
                record.lock().unwrap().push(Hit { method, path, body });
                let (status, kind, body) = answer;
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    (url, hits)
}

fn answer(path: &str, body: &[u8], accepts_sse: bool) -> (u16, &'static str, Vec<u8>) {
    const SSE: &str = "text/event-stream";
    const JSON: &str = "application/json";
    let request: Value = serde_json::from_slice(body).unwrap_or_default();
    let model = request["model"].as_str().unwrap_or_default();
    if path.starts_with("/v1internal:streamGenerateContent") {
        let events = gemini_chunks(model).map(|c| format!("data: {}\n\n", json!({"response": c})));
        (200, SSE, events.collect::<String>().into_bytes())
    } else if path == "/v1internal:generateContent" {
        let answer = json!({"response": gemini_full(model)});
        (200, JSON, answer.to_string().into_bytes())
    } else if path == "/v1internal:fetchAvailableModels" {
        (200, JSON, b"{}".to_vec())
    } else if path == "/v1beta/interactions" {
        if request["stream"] == true || accepts_sse {
            (200, SSE, interaction_events(model).into_bytes())
        } else {
            (200, JSON, interaction(model).to_string().into_bytes())
        }
    } else if path.ends_with("/GetChatMessage") {
        (200, "application/connect+proto", devin_frames())
    } else {
        (404, JSON, b"{}".to_vec())
    }
}

fn gemini_usage() -> Value {
    json!({"promptTokenCount": INPUT, "candidatesTokenCount": OUTPUT, "totalTokenCount": REPORTED})
}

fn gemini_response(model: &str, parts: Value, last: bool) -> Value {
    let mut candidate = json!({"content": {"role": "model", "parts": parts}, "index": 0});
    let mut response = json!({"modelVersion": model, "responseId": "r1"});
    if last {
        candidate["finishReason"] = json!("STOP");
        response["usageMetadata"] = gemini_usage();
    }
    response["candidates"] = json!([candidate]);
    response
}

fn call_part() -> Value {
    json!({"functionCall": {"name": TOOL, "args": {"city": ARGS_CITY}}})
}

fn gemini_full(model: &str) -> Value {
    gemini_response(model, json!([{"text": TEXT}, call_part()]), true)
}

fn gemini_chunks(model: &str) -> std::array::IntoIter<Value, 2> {
    [
        gemini_response(model, json!([{"text": TEXT}]), false),
        gemini_response(model, json!([call_part()]), true),
    ]
    .into_iter()
}

fn interaction_usage() -> Value {
    json!({"total_input_tokens": INPUT, "total_output_tokens": OUTPUT, "total_tokens": REPORTED})
}

fn interaction(model: &str) -> Value {
    json!({"id": "i1", "object": "interaction", "model": model, "status": "completed",
        "steps": [{"type": "model_output", "content": [{"type": "text", "text": TEXT}]},
            {"type": "function_call", "id": "call_1", "name": TOOL, "arguments": {"city": ARGS_CITY}}],
        "usage": interaction_usage()})
}

/// The Interactions stream events.
fn interaction_events(model: &str) -> String {
    let head = json!({"id": "i1", "object": "interaction", "model": model, "status": "in_progress"});
    let mut done = json!({"id": "i1", "object": "interaction", "model": model, "status": "completed"});
    done["usage"] = interaction_usage();
    let args = json!({"city": ARGS_CITY}).to_string();
    let events = [
        json!({"event_type": "interaction.created", "interaction": head}),
        json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
        json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": TEXT}}),
        json!({"event_type": "step.stop", "index": 0}),
        json!({"event_type": "step.start", "index": 1,
            "step": {"type": "function_call", "id": "call_1", "name": TOOL, "arguments": {}}}),
        json!({"event_type": "step.delta", "index": 1, "delta": {"type": "arguments_delta", "arguments": args}}),
        json!({"event_type": "step.stop", "index": 1}),
        json!({"event_type": "interaction.completed", "interaction": done}),
    ];
    let framed = |e: &Value| format!("event: {}\ndata: {e}\n\n", e["event_type"].as_str().unwrap());
    events.iter().map(framed).collect()
}

/// A protobuf length-delimited field; `value` stays below 128 bytes.
fn field(number: u8, value: &[u8]) -> Vec<u8> {
    assert!(value.len() < 128);
    let mut out = vec![number << 3 | 2, value.len() as u8];
    out.extend_from_slice(value);
    out
}

fn frame(out: &mut Vec<u8>, flags: u8, payload: &[u8]) {
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
}

/// The Connect frames that `devin_wire.rs` reads: text (field 3), a tool call (field 6:
/// id, name, arguments), usage (field 7: prompt 2, completion 3) and the empty trailer.
fn devin_frames() -> Vec<u8> {
    let args = json!({"city": ARGS_CITY}).to_string();
    let mut call = field(1, b"call_1");
    call.extend(field(2, TOOL.as_bytes()));
    call.extend(field(3, args.as_bytes()));
    let mut out = Vec::new();
    frame(&mut out, 0, &field(3, TEXT.as_bytes()));
    frame(&mut out, 0, &field(6, &call));
    frame(&mut out, 0, &field(7, &[0x10, INPUT as u8, 0x18, OUTPUT as u8]));
    frame(&mut out, 2, b"{}");
    out
}

/// A browser on the relay (`wsrelay.rs` message types). It records each
/// relayed request and answers it by its URL.
pub fn relay_browser(port: u16, key: &str) -> Hits {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let request = format!(
        "GET /v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    assert!(head.starts_with("HTTP/1.1 101"), "relay upgrade: {head}");
    socket.set_read_timeout(None).unwrap();
    let hits = Hits::default();
    let record = hits.clone();
    thread::spawn(move || {
        while let Some((opcode, payload)) = read_frame(&mut socket) {
            match opcode {
                1 | 2 => relay_answer(&mut socket, &payload, &record),
                9 => send_frame(&mut socket, 10, &payload),
                8 => return,
                _ => {}
            }
        }
    });
    hits
}

fn relay_answer(socket: &mut TcpStream, message: &[u8], record: &Hits) {
    let message: Value = serde_json::from_slice(message).unwrap();
    if message["type"] != "http_request" {
        return;
    }
    let payload = &message["payload"];
    let url = payload["url"].as_str().unwrap_or_default().to_owned();
    record.lock().unwrap().push(Hit {
        method: payload["method"].as_str().unwrap_or_default().to_owned(),
        path: url.clone(),
        body: payload["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
    });
    let model = url.split("/models/").nth(1).and_then(|rest| rest.split(':').next());
    let model = model.unwrap_or_default();
    let mut send = |kind: &str, payload: Value| {
        let reply = json!({"id": message["id"], "type": kind, "payload": payload});
        send_frame(socket, 1, reply.to_string().as_bytes());
    };
    let headers = json!({"Content-Type": ["application/json"]});
    if url.contains(":streamGenerateContent") {
        send("stream_start", json!({"status": 200, "headers": headers}));
        for chunk in gemini_chunks(model) {
            send("stream_chunk", json!({"data": format!("data: {chunk}\r\n\r\n")}));
        }
        send("stream_end", json!({}));
    } else {
        let body = gemini_full(model).to_string();
        send(
            "http_response",
            json!({"status": 200, "headers": headers, "body": body}),
        );
    }
}

fn read_frame(socket: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    socket.read_exact(&mut head).ok()?;
    let mut length = u64::from(head[1] & 0x7f);
    if length == 126 {
        let mut wide = [0u8; 2];
        socket.read_exact(&mut wide).ok()?;
        length = u64::from(u16::from_be_bytes(wide));
    } else if length == 127 {
        let mut wide = [0u8; 8];
        socket.read_exact(&mut wide).ok()?;
        length = u64::from_be_bytes(wide);
    }
    let mut payload = vec![0; length as usize];
    socket.read_exact(&mut payload).ok()?;
    Some((head[0] & 0x0f, payload))
}

/// A final client frame, masked with a zero key; `payload` stays below 64 KiB.
fn send_frame(socket: &mut TcpStream, opcode: u8, payload: &[u8]) {
    let mut frame = vec![0x80 | opcode];
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    }
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(payload);
    let _ = socket.write_all(&frame);
}
