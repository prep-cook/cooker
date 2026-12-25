//! Realtime call bodies: SDP and session shaping.

use super::*;

/// Why a call request could not be shaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShapeError {
    /// HTTP 400 with Go's message.
    Invalid(String),
    /// Go assigns into a nil map (a `null` request or session); gin's recovery answers
    /// 500 with no body.
    NilMap,
}

pub(super) fn invalid(message: impl Into<String>) -> ShapeError {
    ShapeError::Invalid(message.into())
}

/// `strings.TrimSpace` on a Go string.
pub(super) fn trim(s: &str) -> &str {
    std::str::from_utf8(trim_space(s.as_bytes())).unwrap_or(s)
}

/// The media type when `mime.ParseMediaType` succeeds.
fn media(content_type: &str) -> Option<String> {
    match parse_media_type(content_type) {
        MediaType::Ok(media, _) => Some(media),
        _ => None,
    }
}

fn is_sdp(media: Option<&str>) -> bool {
    matches!(media, Some("application/sdp" | "text/plain"))
}

/// `prepareCallRequest`: multipart SDP + session becomes `{"sdp","session"}` JSON; any
/// other body passes through with its model (default `gpt-live-1-codex`).
pub fn prepare(body: &[u8], content_type: &str) -> Result<Call, ShapeError> {
    if let MediaType::Ok(media, params) = parse_media_type(content_type)
        && media == "multipart/form-data"
    {
        let boundary = params.get("boundary").map(|b| trim(b)).unwrap_or_default();
        return multipart_call(body, boundary);
    }
    let mut model = model_from_json(body);
    if model.is_empty() {
        model = DEFAULT_MODEL.into();
    }
    let content_type = if trim(content_type).is_empty() {
        "application/json"
    } else {
        content_type
    };
    Ok(Call {
        body: body.to_vec(),
        content_type: content_type.into(),
        model,
    })
}

/// `applyClientSecretCallSession`: the ephemeral key's session replaces the request's.
pub fn apply_client_secret(call: Call, session: &[u8]) -> Result<Call, ShapeError> {
    if session.is_empty() {
        return Ok(call);
    }
    let media = media(&call.content_type);
    let body = if is_sdp(media.as_deref()) {
        encode_call(&call.body, Some(session))
    } else if media.as_deref() == Some("application/json") {
        let mut payload = unmarshal_raw_map(&call.body)
            .map_err(|e| invalid(format!("failed to decode Realtime call request: {e}")))?
            .ok_or(ShapeError::NilMap)?;
        payload.insert("session".into(), session.to_vec());
        marshal_raw_map(&payload)
    } else {
        return Err(invalid("Realtime client secrets require an SDP or JSON call request"));
    };
    Ok(Call {
        body,
        content_type: "application/json".into(),
        model: model_from_json(session),
    })
}

#[derive(Clone, Copy)]
pub enum ModelCarrier {
    Selected,
    Absent,
    Unavailable,
}

/// `rewriteCallRequestModel`: the upstream model replaces `session.model`, or a
/// top-level `model` when there is no session. Returns the upstream model.
pub fn rewrite_model(call: Call) -> Result<(Call, ModelCarrier), ShapeError> {
    let upstream = codex_model(&call.model);
    let unchanged = |call: Call| Call {
        model: upstream.clone(),
        ..call
    };
    if media(&call.content_type).as_deref() != Some("application/json") || trim_space(&call.body).is_empty() {
        return Ok((unchanged(call), ModelCarrier::Unavailable));
    }
    let Some(mut payload) =
        unmarshal_raw_map(&call.body).map_err(|e| invalid(format!("failed to decode Realtime call request: {e}")))?
    else {
        return Ok((unchanged(call), ModelCarrier::Unavailable));
    };
    let encoded_model = gj::quote(&upstream);
    if let Some(raw) = payload.get("session") {
        let mut session = unmarshal_raw_map(raw)
            .map_err(|e| invalid(format!("failed to decode Realtime session: {e}")))?
            .ok_or(ShapeError::NilMap)?;
        session.insert("model".into(), encoded_model);
        payload.insert("session".into(), marshal_raw_map(&session));
    } else if payload.contains_key("model") {
        payload.insert("model".into(), encoded_model);
    } else {
        return Ok((unchanged(call), ModelCarrier::Absent));
    }
    Ok((
        Call {
            body: marshal_raw_map(&payload),
            content_type: call.content_type,
            model: upstream,
        },
        ModelCarrier::Selected,
    ))
}

/// `callRequestSDP`: the client's offer, for the media relay.
pub fn request_sdp(body: &[u8], content_type: &str) -> Result<String, String> {
    let media = media(content_type);
    if is_sdp(media.as_deref()) {
        if trim_space(body).is_empty() {
            return Err("Codex live call request requires an SDP offer".into());
        }
        return Ok(String::from_utf8_lossy(body).into_owned());
    }
    if media.as_deref() != Some("application/json") {
        return Err("Codex live media relay requires an SDP or JSON call request".into());
    }
    let sdp = unmarshal_sdp(body).map_err(|e| format!("failed to decode Codex live call request: {e}"))?;
    if trim(&sdp).is_empty() {
        return Err("Codex live call request requires an SDP offer".into());
    }
    Ok(sdp)
}

/// `replaceCallRequestSDP`: the relay's own offer replaces the client's.
pub fn replace_sdp(
    body: &[u8],
    content_type: &str,
    sdp: &str,
    carrier: ModelCarrier,
) -> Result<(Vec<u8>, String, ModelCarrier), ShapeError> {
    let media = media(content_type);
    if is_sdp(media.as_deref()) {
        return Ok((
            encode_call(sdp.as_bytes(), None),
            "application/json".into(),
            ModelCarrier::Absent,
        ));
    }
    if media.as_deref() != Some("application/json") {
        return Err(invalid("Codex live media relay requires an SDP or JSON call request"));
    }
    let mut payload = unmarshal_raw_map(body)
        .map_err(|e| invalid(format!("failed to decode Codex live call request: {e}")))?
        .ok_or(ShapeError::NilMap)?;
    payload.insert("sdp".into(), gj::quote(sdp));
    Ok((marshal_raw_map(&payload), "application/json".into(), carrier))
}

/// `callResponseSDP`: the upstream answer, JSON-wrapped or raw.
pub fn response_sdp(body: &[u8], content_type: &str) -> Result<String, String> {
    if media(content_type).as_deref() == Some("application/json") {
        let sdp = unmarshal_sdp(body).map_err(|e| format!("failed to decode Codex live response: {e}"))?;
        if trim(&sdp).is_empty() {
            return Err("Codex live response requires an SDP answer".into());
        }
        return Ok(sdp);
    }
    if trim_space(body).is_empty() {
        return Err("Codex live response requires an SDP answer".into());
    }
    Ok(String::from_utf8_lossy(body).into_owned())
}

/// A request log copy of a live body without SDP ICE credentials: each `a=ice-ufrag:`
/// and `a=ice-pwd:` value becomes `[REDACTED]`, whether the SDP is raw, a multipart
/// field or a JSON string. Go logs these bodies unchanged.
pub fn redact_sdp(body: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    // In a JSON string the `=` may be escaped as `\u003d`.
    const NEEDLES: [&[u8]; 6] = [
        b"a=ice-ufrag:",
        b"a=ice-pwd:",
        b"a\\u003dice-ufrag:",
        b"a\\u003dice-pwd:",
        b"a\\u003Dice-ufrag:",
        b"a\\u003Dice-pwd:",
    ];
    let mut out: Option<Vec<u8>> = None;
    let (mut copied, mut at) = (0, 0);
    while at < body.len() {
        let Some(needle) = NEEDLES.iter().find(|n| body[at..].starts_with(n)) else {
            at += 1;
            continue;
        };
        let value = at + needle.len();
        let end = credential_end(body, value);
        if end > value {
            let out = out.get_or_insert_with(|| Vec::with_capacity(body.len()));
            out.extend_from_slice(&body[copied..value]);
            out.extend_from_slice(b"[REDACTED]");
            copied = end;
        }
        at = end;
    }
    match out {
        None => body.into(),
        Some(mut out) => {
            out.extend_from_slice(&body[copied..]);
            out.into()
        }
    }
}

/// Where an ICE credential starting at `at` ends: at the line end, or in a JSON string at
/// its closing quote or an escaped line end (`\r`, `\n`, `\u000d`, `\u000a`). Other JSON
/// escapes, such as `\/` or `\u0073`, are part of the value.
fn credential_end(body: &[u8], mut at: usize) -> usize {
    while let Some(&byte) = body.get(at) {
        match byte {
            b'\r' | b'\n' | b'"' => break,
            b'\\' => {
                let escape = &body[at + 1..];
                let line_end = matches!(escape.first(), Some(b'r' | b'n'))
                    || escape
                        .get(..5)
                        .is_some_and(|u| u.eq_ignore_ascii_case(b"u000d") || u.eq_ignore_ascii_case(b"u000a"));
                if line_end {
                    break;
                }
                at += if escape.first() == Some(&b'u') { 6 } else { 2 };
            }
            _ => at += 1,
        }
    }
    at.min(body.len())
}

/// `modelFromJSON`: `session.model`, else `model`, trimmed; empty when Go's decode into
/// `struct{Model; Session struct{Model}}` fails at all.
pub fn model_from_json(body: &[u8]) -> String {
    if check_valid(body).is_err() {
        return String::new();
    }
    let root = gj::parse(body);
    if root.kind == Kind::Null {
        return String::new();
    }
    if !root.is_object() {
        return String::new();
    }
    let (mut model, mut session_model, mut failed) = (String::new(), String::new(), false);
    // A string sets the field, null leaves it, anything else is a type error.
    let store = |slot: &mut String, value: &gj::Res<'_>| match value.kind {
        Kind::String => {
            *slot = gj::go_unquote(&value.raw).unwrap_or_default();
            true
        }
        Kind::Null => true,
        _ => false,
    };
    root.each(|key, value| {
        let key = gj::go_unquote(&key.raw).unwrap_or_default();
        if field_is(&key, "model") {
            failed |= !store(&mut model, &value);
        } else if field_is(&key, "session") {
            match value.kind {
                Kind::Null => {}
                // A repeated session decodes into the same struct: fields merge.
                Kind::Json if value.is_object() => value.each(|key, value| {
                    if field_is(&gj::go_unquote(&key.raw).unwrap_or_default(), "model") {
                        failed |= !store(&mut session_model, &value);
                    }
                    true
                }),
                _ => failed = true,
            }
        }
        true
    });
    if failed {
        return String::new();
    }
    match trim(&session_model) {
        "" => trim(&model).to_owned(),
        session => session.to_owned(),
    }
}

/// encoding/json field matching: exact, else Go's case fold.
pub(super) fn field_is(key: &str, name: &str) -> bool {
    key == name || fold(key) == fold(name)
}

/// `json.Unmarshal(body, &struct{ SDP string `json:"sdp"` })`.
fn unmarshal_sdp(body: &[u8]) -> Result<String, String> {
    check_valid(body)?;
    let root = gj::parse(body);
    if root.kind == Kind::Null {
        return Ok(String::new());
    }
    if !root.is_object() {
        return Err(format!(
            r#"json: cannot unmarshal {} into Go value of type struct {{ SDP string "json:\"sdp\"" }}"#,
            kind_name(&root)
        ));
    }
    let (mut sdp, mut error) = (String::new(), None);
    root.each(|key, value| {
        if !field_is(&gj::go_unquote(&key.raw).unwrap_or_default(), "sdp") {
            return true;
        }
        match value.kind {
            Kind::String => sdp = gj::go_unquote(&value.raw).unwrap_or_default(),
            Kind::Null => {}
            _ => {
                error.get_or_insert_with(|| {
                    format!(
                        "json: cannot unmarshal {} into Go struct field .sdp of type string",
                        kind_name(&value)
                    )
                });
            }
        }
        true
    });
    error.map_or(Ok(sdp), Err)
}

/// `json.Unmarshal` into `map[string]json.RawMessage`: `None` is Go's nil map (`null`).
pub(super) fn unmarshal_raw_map(body: &[u8]) -> Result<Option<BTreeMap<String, Vec<u8>>>, String> {
    check_valid(body)?;
    let root = gj::parse(body);
    if root.kind == Kind::Null {
        return Ok(None);
    }
    if !root.is_object() {
        return Err(format!(
            "json: cannot unmarshal {} into Go value of type map[string]json.RawMessage",
            kind_name(&root)
        ));
    }
    let mut map = BTreeMap::new();
    root.each(|key, value| {
        map.insert(gj::go_unquote(&key.raw).unwrap_or_default(), value.raw.to_vec());
        true
    });
    Ok(Some(map))
}

/// `json.Marshal(map[string]json.RawMessage)`: sorted keys, compacted HTML-escaped values.
pub(super) fn marshal_raw_map(map: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = vec![b'{'];
    for (i, (key, value)) in map.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, key.as_bytes(), true);
        out.push(b':');
        out.extend_from_slice(&gj::compact(value, true));
    }
    out.push(b'}');
    out
}

/// `encodeCallRequest`: `{"sdp":...,"session":...}`, session omitted when empty.
fn encode_call(sdp: &[u8], session: Option<&[u8]>) -> Vec<u8> {
    let mut out = b"{\"sdp\":".to_vec();
    gj::marshal_str(&mut out, sdp, true);
    if let Some(session) = session.filter(|s| !s.is_empty()) {
        out.extend_from_slice(b",\"session\":");
        out.extend_from_slice(&gj::compact(session, true));
    }
    out.push(b'}');
    out
}

/// `multipartCallRequest`.
fn multipart_call(body: &[u8], boundary: &str) -> Result<Call, ShapeError> {
    if boundary.is_empty() {
        return Err(invalid("Codex live multipart boundary is missing"));
    }
    let mut reader = form::Reader::new(body, boundary);
    let (mut sdp, mut session, mut model) = (None, None, String::new());
    loop {
        let part = match reader.next_part() {
            Ok(Some(part)) => part,
            Ok(None) => break,
            Err(e) => return Err(invalid(format!("failed to parse Codex live multipart body: {e}"))),
        };
        // `io.ReadAll(part)`: Go's `NextPart` decodes quoted-printable parts on read.
        let (raw, read_error) = reader.body();
        let data = if part.quoted_printable {
            form::quoted_printable(&raw, read_error)
        } else {
            read_error.map_or(Ok(raw), Err)
        }
        .map_err(|e| invalid(format!("failed to read Codex live multipart field: {e}")))?;
        match part.name.as_str() {
            "sdp" => sdp = Some(data),
            "session" => {
                if !gj::std_valid(&data) {
                    return Err(invalid("Codex live session field must contain valid JSON"));
                }
                model = model_from_json(&data);
                session = Some(data);
            }
            _ => {}
        }
    }
    let sdp = sdp.ok_or_else(|| invalid("Codex live multipart body requires an sdp field"))?;
    if model.is_empty() {
        model = DEFAULT_MODEL.into();
    }
    Ok(Call {
        body: encode_call(&sdp, session.as_deref()),
        content_type: "application/json".into(),
        model,
    })
}

/// `codexRealtimeModel`: OpenAI Realtime model names map to the Codex live model.
pub fn codex_model(model: &str) -> String {
    let trimmed = trim(model);
    let lower = trimmed.go_lower();
    if lower.is_empty()
        || lower == "gpt-realtime"
        || lower.starts_with("gpt-realtime-")
        || lower.contains("realtime-preview")
    {
        return DEFAULT_MODEL.into();
    }
    trimmed.into()
}
