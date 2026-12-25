//! The one generation request each upstream received, member by member.

use serde_json::{Value, json};

use super::upstream::Hit;
use super::{Client, Provider, SYSTEM, TOOL, USER, schema};

/// Method, path, system text, user turn and tool declaration.
pub fn check(provider: Provider, model: &str, client: Client, stream: bool, hit: &Hit) -> Result<(), String> {
    let streams = stream || model.starts_with("claude");
    let path = match provider {
        Provider::Antigravity if streams => "/v1internal:streamGenerateContent?alt=sse".to_owned(),
        Provider::Antigravity => "/v1internal:generateContent".to_owned(),
        Provider::Devin => "/exa.api_server_pb.ApiServerService/GetChatMessage".to_owned(),
        Provider::Interactions => "/v1beta/interactions".to_owned(),
        Provider::AiStudio => {
            let action = if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:{action}")
        }
    };
    if (hit.method.as_str(), hit.path.as_str()) != ("POST", path.as_str()) {
        return Err(format!("upstream {} {}, want POST {path}", hit.method, hit.path));
    }
    if provider == Provider::Devin {
        return devin(&hit.body);
    }
    let body: Value = serde_json::from_slice(&hit.body).map_err(|e| format!("upstream body: {e}"))?;
    match provider {
        Provider::Antigravity => {
            members(&body, &[("/model", json!(model)), ("/project", json!("p"))])?;
            gemini(&body["request"], "parameters")
        }
        Provider::Interactions => members(
            &body,
            &[
                ("/model", json!(model)),
                ("/system_instruction", json!(SYSTEM)),
                (
                    "/input",
                    json!([{"type": "user_input", "content": [{"type": "text", "text": USER}]}]),
                ),
                ("/tools/0/type", json!("function")),
                ("/tools/0/name", json!(TOOL)),
                ("/tools/0/parameters", schema()),
            ],
        ),
        // A Gemini client's declaration is sent as it came.
        _ if client == Client::Gemini => gemini(&body, "parameters"),
        _ => gemini(&body, "parametersJsonSchema"),
    }
}

fn gemini(body: &Value, parameters: &str) -> Result<(), String> {
    let declared = format!("/tools/0/functionDeclarations/0/{parameters}");
    members(
        body,
        &[
            ("/systemInstruction/parts", json!([{"text": SYSTEM}])),
            ("/contents", json!([{"role": "user", "parts": [{"text": USER}]}])),
            ("/tools/0/functionDeclarations/0/name", json!(TOOL)),
            (&declared, schema()),
        ],
    )
}

fn members(body: &Value, wanted: &[(&str, Value)]) -> Result<(), String> {
    for (pointer, want) in wanted {
        let found = body.pointer(pointer);
        if found != Some(want) {
            return Err(format!("upstream {pointer} is {found:?}, want {want}: {body}"));
        }
    }
    Ok(())
}

/// One protobuf field: its number, its varint (else 0) and its bytes (else empty).
type Field<'a> = (u64, u64, &'a [u8]);

fn varint(data: &mut &[u8]) -> u64 {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = data.split_first().expect("varint");
        *data = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if *byte < 0x80 {
            break;
        }
    }
    value
}

fn fields(mut data: &[u8]) -> Vec<Field<'_>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let tag = varint(&mut data);
        let (value, length) = match tag & 7 {
            0 => (varint(&mut data), 0),
            1 => (0, 8),
            2 => (0, varint(&mut data) as usize),
            wire => panic!("wire type {wire}"),
        };
        let (bytes, rest) = data.split_at(length);
        data = rest;
        out.push((tag >> 3, value, bytes));
    }
    out
}

/// The byte fields numbered `number`, in order.
fn all<'a>(message: &[Field<'a>], number: u64) -> Vec<&'a [u8]> {
    message.iter().filter(|f| f.0 == number).map(|f| f.2).collect()
}

/// One uncompressed Connect frame of `GetChatMessageRequest`, numbered as
/// `ck-provider/src/devin_wire.rs` `build_chat_request`: system 2, prompt 3 (source 2, where
/// 1 is the user; content 3), tool 10 (name 1, schema 3), model uid 21. A `swe-2` request
/// without an effort goes out as `swe-2-high` (`devin_models.rs` `resolve_in`).
fn devin(body: &[u8]) -> Result<(), String> {
    let (head, proto) = body.split_at_checked(5).ok_or("upstream frame is short")?;
    if head[0] != 0 || head[1..] != (proto.len() as u32).to_be_bytes() {
        return Err(format!("upstream frame header {head:?} over {} bytes", proto.len()));
    }
    let request = fields(proto);
    let prompts: Vec<(Vec<u64>, Vec<&[u8]>)> = all(&request, 3)
        .into_iter()
        .map(|prompt| {
            let prompt = fields(prompt);
            let source = prompt.iter().filter(|f| f.0 == 2).map(|f| f.1).collect();
            (source, all(&prompt, 3))
        })
        .collect();
    let tools: Vec<(Vec<&[u8]>, Value)> = all(&request, 10)
        .into_iter()
        .map(|tool| {
            let tool = fields(tool);
            let parameters = all(&tool, 3).concat();
            (all(&tool, 1), serde_json::from_slice(&parameters).unwrap_or_default())
        })
        .collect();
    let ok = all(&request, 2) == [SYSTEM.as_bytes()]
        && prompts == [(vec![1], vec![USER.as_bytes()])]
        && tools == [(vec![TOOL.as_bytes()], schema())]
        && all(&request, 21) == [b"swe-2-high".as_slice()];
    if ok {
        Ok(())
    } else {
        let (system, uid) = (all(&request, 2), all(&request, 21));
        Err(format!(
            "upstream system {system:?}, prompts {prompts:?}, tools {tools:?}, uid {uid:?}"
        ))
    }
}
