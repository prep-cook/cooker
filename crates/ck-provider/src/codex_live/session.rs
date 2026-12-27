//! Client secrets, session payloads and upstream handshake headers input.

use super::*;

/// `bearerToken`: the trimmed token after a case-insensitive `Bearer `.
pub fn bearer_token(authorization: &str) -> &str {
    let value = trim(authorization);
    match value.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => trim(&value[7..]),
        _ => "",
    }
}

/// Why a client-secret session was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// HTTP 501 `not_supported_error`.
    Unsupported(String),
    /// HTTP 400 `invalid_session`.
    Invalid(String),
}

/// `normalizeClientSecretSession`: the session shown to the client and the one sent
/// upstream (Codex model), both as Go's `map[string]any` marshals them.
pub fn normalize_client_secret_session(session: &[u8]) -> Result<(Vec<u8>, Vec<u8>), SessionError> {
    let trimmed = trim_space(session);
    let session = if trimmed.is_empty() || trimmed == b"null" {
        br#"{"type":"realtime","model":"gpt-realtime"}"#.as_slice()
    } else {
        session
    };
    let invalid = || SessionError::Invalid("session must be a valid JSON object".into());
    // The clone below recurses once per level.
    if gj::too_deep(session) {
        return Err(invalid());
    }
    let Some(Ok(mut map)) = GoValue::parse_f64(session).map(GoValue::into_object) else {
        return Err(invalid());
    };
    let string = |map: &BTreeMap<String, GoValue>, key: &str| match map.get(key) {
        Some(GoValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    let mut kind = string(&map, "type");
    if trim(&kind).is_empty() {
        kind = "realtime".into();
        map.insert("type".into(), GoValue::String(kind.clone()));
    }
    if kind != "realtime" {
        return Err(SessionError::Unsupported(format!(
            "Realtime session type is not supported by the Codex OAuth upstream: {}",
            go_quote(&kind)
        )));
    }
    let mut model = string(&map, "model");
    if trim(&model).is_empty() {
        model = DEFAULT_STANDARD_MODEL.into();
        map.insert("model".into(), GoValue::String(model.clone()));
    }
    let client = GoValue::Object(map.clone()).marshal();
    map.insert("model".into(), GoValue::String(codex_model(&model)));
    Ok((client, GoValue::Object(map).marshal()))
}

/// `clientSecretCreateRequest` as `json.Unmarshal` decodes it: the raw `session` (empty
/// when absent) and `expires_after` (`None` when absent or null). `None` is any decode
/// error; Go answers every one with the same message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SecretRequest {
    pub session: Vec<u8>,
    pub expires_after: Option<(String, i64)>,
}

pub fn decode_secret_request(body: &[u8]) -> Option<SecretRequest> {
    let mut request = SecretRequest::default();
    if trim_space(body).is_empty() {
        return Some(request);
    }
    check_valid(body).ok()?;
    let root = gj::parse(body);
    if root.kind == Kind::Null {
        return Some(request);
    }
    if !root.is_object() {
        return None;
    }
    let mut ok = true;
    root.each(|key, value| {
        let key = gj::go_unquote(&key.raw).unwrap_or_default();
        if field_is(&key, "session") {
            request.session = value.raw.to_vec();
        } else if field_is(&key, "expires_after") {
            match value.kind {
                Kind::Null => request.expires_after = None,
                Kind::Json if value.is_object() => {
                    // A repeated object decodes into the same struct: fields merge.
                    let (anchor, seconds) = request.expires_after.get_or_insert_with(Default::default);
                    value.each(|key, value| {
                        let key = gj::go_unquote(&key.raw).unwrap_or_default();
                        match value.kind {
                            Kind::Null => {}
                            Kind::String if field_is(&key, "anchor") => {
                                *anchor = gj::go_unquote(&value.raw).unwrap_or_default();
                            }
                            Kind::Number if field_is(&key, "seconds") => {
                                match std::str::from_utf8(&value.raw).ok().and_then(|n| n.parse::<i64>().ok()) {
                                    Some(n) => *seconds = n,
                                    None => ok = false,
                                }
                            }
                            _ if field_is(&key, "anchor") || field_is(&key, "seconds") => ok = false,
                            _ => {}
                        }
                        true
                    });
                }
                _ => ok = false,
            }
        }
        true
    });
    ok.then_some(request)
}

/// `clientSecretLifetime`: ten minutes by default, else 10 s to 2 h from `created_at`.
pub fn client_secret_lifetime(expires_after: Option<&(String, i64)>) -> Result<Duration, String> {
    let Some((anchor, seconds)) = expires_after else {
        return Ok(Duration::from_secs(600));
    };
    if !anchor.is_empty() && anchor != "created_at" {
        return Err("expires_after.anchor must be created_at".into());
    }
    if !(10..=7200).contains(seconds) {
        return Err("expires_after.seconds must be between 10 and 7200".into());
    }
    Ok(Duration::from_secs(*seconds as u64))
}

/// `realtimeSessionResponse`: the client session with `id`, `object` and `expires_at`.
pub fn session_response(session: &[u8], id: &str, expires_at: i64) -> Option<GoValue> {
    let Some(Ok(mut map)) = GoValue::parse_f64(session).map(GoValue::into_object) else {
        return None;
    };
    map.insert("id".into(), GoValue::String(id.into()));
    map.insert("object".into(), GoValue::String("realtime.session".into()));
    map.insert("expires_at".into(), GoValue::Number(expires_at.to_string()));
    Some(GoValue::Object(map))
}

/// `realtimeSessionUpdate`: the key's session minus the fields a `session.update` may
/// not carry.
pub fn session_update(session: &[u8]) -> Result<Vec<u8>, String> {
    let Some(mut map) = unmarshal_raw_map(session)? else {
        return Ok(b"null".to_vec());
    };
    for field in ["model", "id", "object", "expires_at", "client_secret"] {
        map.remove(field);
    }
    Ok(marshal_raw_map(&map))
}
