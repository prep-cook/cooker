//! Session identifiers derived from the conversation.

use super::*;

/// Go `Enrich`'s derived identity: computed only when the request carries no explicit
/// session signal and no execution session.
pub fn derived_id(
    format: Format,
    headers: &HeaderMap,
    payload: &[u8],
    execution_session: Option<&str>,
    caller_scope: &str,
) -> Option<String> {
    derived_from(format, headers, &Body::new(payload), execution_session, caller_scope)
}

/// [`derived_id`] on a body already read.
pub(super) fn derived_from(
    format: Format,
    headers: &HeaderMap,
    body: &Body<'_>,
    execution_session: Option<&str>,
    caller_scope: &str,
) -> Option<String> {
    let execution = execution_session.map(normalize_explicit_id).unwrap_or_default();
    if !execution.is_empty() || names_session(headers, body) {
        return None;
    }
    Some(derive_id(format, body.json, caller_scope)).filter(|id| !id.is_empty())
}

/// Go `DeriveID`: a stable identity from the leading instructions and the first
/// complete user input, scoped to the caller. Empty when there is no user input.
pub fn derive_id(format: Format, payload: &[u8], caller_scope: &str) -> String {
    if payload.is_empty() {
        return String::new();
    }
    // Go `json.Unmarshal` into `map[string]any`: a JSON null decodes to an empty map.
    let body = match GoValue::parse_f64(payload) {
        Some(GoValue::Null) => Object::new(),
        Some(value) => match value.into_object() {
            Ok(body) => body,
            Err(_) => return String::new(),
        },
        None => return String::new(),
    };
    let resource = if matches!(format, Format::Gemini | Format::Antigravity) {
        let request = match body.get("request") {
            Some(GoValue::Object(request)) => request,
            _ => &body,
        };
        string_field(request, &["cachedContent", "cached_content"])
    } else {
        String::new()
    };
    let (instructions, user) = match format {
        Format::Gemini | Format::Antigravity => gemini_root(&body),
        Format::Interactions => interactions_root(&body),
        Format::OpenAIResponse | Format::Codex => responses_root(&body),
        Format::Claude => messages_root(&body, true),
        Format::OpenAI => messages_root(&body, false),
    };
    if user.is_empty() {
        return String::new();
    }
    // Go `canonicalRoot` field order and omitempty rules.
    let string = |out: &mut Vec<u8>, s: &str| json::marshal_str(out, s.as_bytes(), true);
    let mut out = b"{\"version\":\"cpa-session-root-v1\",\"format\":".to_vec();
    string(&mut out, format.as_str());
    out.extend_from_slice(b",\"caller_scope\":");
    string(&mut out, caller_scope.trim());
    if !instructions.is_empty() {
        out.extend_from_slice(b",\"instructions\":[");
        for (i, instruction) in instructions.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            string(&mut out, instruction);
        }
        out.push(b']');
    }
    out.extend_from_slice(b",\"user\":[");
    for (i, part) in user.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(b"{\"kind\":");
        string(&mut out, &part.kind);
        if !part.mime.is_empty() {
            out.extend_from_slice(b",\"mime\":");
            string(&mut out, &part.mime);
        }
        out.extend_from_slice(b",\"value\":");
        string(&mut out, &part.value);
        out.push(b'}');
    }
    out.push(b']');
    if !resource.is_empty() {
        out.extend_from_slice(b",\"resource\":");
        string(&mut out, &resource);
    }
    out.push(b'}');
    format!("ctx:v1:{}", hex(&Sha256::digest(&out)))
}

/// Go `extractMessageHashIDs`: an FNV-64a hash of the system prompt and first user
/// message (primary), and with the first assistant reply (primary, short hash as
/// fallback) once the conversation has one.
pub(super) fn message_hash_ids(payload: &[u8]) -> (String, String) {
    let (mut system, mut user, mut assistant) = (Vec::new(), Vec::new(), Vec::new());
    // Go `truncateString(s, 100)` slices bytes, which may split a rune.
    let take = |s: &[u8]| s[..s.len().min(100)].to_vec();
    let messages = json::get(payload, "messages");
    if messages.is_array() {
        messages.each(|_, message| {
            let content = message_content(&message.get("content"));
            if content.is_empty() {
                return true;
            }
            match &*message.get("role").str() {
                "system" if system.is_empty() => system = take(&content),
                "user" if user.is_empty() => user = take(&content),
                "assistant" if assistant.is_empty() => assistant = take(&content),
                _ => {}
            }
            system.is_empty() || user.is_empty() || assistant.is_empty()
        });
    }
    if system.is_empty() {
        let top = json::get(payload, "system");
        if top.is_array() {
            top.each(|_, part| {
                let text = part.get("text").bytes();
                if !text.is_empty() && system.is_empty() {
                    system = take(&text);
                    return false;
                }
                true
            });
        } else if top.kind == Kind::String {
            system = take(&top.bytes());
        }
    }
    if system.is_empty() && user.is_empty() {
        let instruction = json::get(payload, "systemInstruction.parts");
        if instruction.is_array() {
            instruction.each(|_, part| {
                let text = part.get("text").bytes();
                if !text.is_empty() && system.is_empty() {
                    system = take(&text);
                    return false;
                }
                true
            });
        }
        let contents = json::get(payload, "contents");
        if contents.is_array() {
            contents.each(|_, message| {
                let role = message.get("role").str().into_owned();
                message.get("parts").each(|_, part| {
                    let text = part.get("text").bytes();
                    if text.is_empty() {
                        return true;
                    }
                    match role.as_str() {
                        "user" if user.is_empty() => user = take(&text),
                        "model" if assistant.is_empty() => assistant = take(&text),
                        _ => {}
                    }
                    false
                });
                user.is_empty() || assistant.is_empty()
            });
        }
    }
    if system.is_empty() && user.is_empty() {
        let instructions = json::get(payload, "instructions").bytes();
        if !instructions.is_empty() {
            system = take(&instructions);
        }
        let input = json::get(payload, "input");
        if input.is_array() {
            input.each(|_, item| {
                let kind = item.get("type").str().into_owned();
                if kind == "reasoning" || (!kind.is_empty() && kind != "message") {
                    return true;
                }
                let role = item.get("role").str().into_owned();
                if kind.is_empty() && role.is_empty() {
                    return true;
                }
                let content = item.get("content");
                let text = if content.kind == Kind::String {
                    content.bytes().into_owned()
                } else {
                    joined_text(&content, &["input_text", "output_text", "text"])
                };
                if text.is_empty() {
                    return true;
                }
                match role.as_str() {
                    "developer" | "system" if system.is_empty() => system = take(&text),
                    "user" if user.is_empty() => user = take(&text),
                    "assistant" if assistant.is_empty() => assistant = take(&text),
                    _ => {}
                }
                user.is_empty() || assistant.is_empty()
            });
        }
    }
    if user.is_empty() {
        return Default::default();
    }
    let short = session_hash(&system, &user, &[]);
    if assistant.is_empty() {
        return (short, String::new());
    }
    (session_hash(&system, &user, &assistant), short)
}

/// Go `extractMessageContent`.
fn message_content(content: &Res<'_>) -> Vec<u8> {
    if content.kind == Kind::String {
        return content.bytes().into_owned();
    }
    joined_text(content, &["text"])
}

/// The `text` of array parts whose `type` is one of `types`, joined by spaces (Go
/// `extractMessageContent` and `extractResponsesAPIContent`).
fn joined_text(content: &Res<'_>, types: &[&str]) -> Vec<u8> {
    if !content.is_array() {
        return Vec::new();
    }
    let mut texts: Vec<Vec<u8>> = Vec::new();
    content.each(|_, part| {
        if types.contains(&&*part.get("type").str()) {
            let text = part.get("text").bytes();
            if !text.is_empty() {
                texts.push(text.into_owned());
            }
        }
        true
    });
    texts.join(&b' ')
}

/// Go `computeSessionHash`: FNV-64a over the labelled parts.
fn session_hash(system: &[u8], user: &[u8], assistant: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut write = |bytes: &[u8]| {
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for (label, value) in [(&b"sys:"[..], system), (b"usr:", user), (b"ast:", assistant)] {
        if !value.is_empty() {
            write(label);
            write(value);
            write(b"\n");
        }
    }
    format!("msg:{hash:016x}")
}
