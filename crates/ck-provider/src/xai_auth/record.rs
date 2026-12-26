//! The credential file and its refresh patch.

use super::*;

/// `sanitizeFileSegment`.
fn sanitize_segment(value: &str) -> String {
    value
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

/// `CredentialFileName`.
pub fn credential_file_name(email: &str, subject: &str, now_ms: i64) -> String {
    let email = sanitize_segment(email);
    if !email.is_empty() {
        return format!("xai-{email}.json");
    }
    let subject = sanitize_segment(subject);
    if !subject.is_empty() {
        return format!("xai-{subject}.json");
    }
    format!("xai-{now_ms}.json")
}

/// A finished login: file name, the saved document and label.
#[derive(Clone)]
pub struct LoginRecord {
    pub file_name: String,
    pub metadata: BTreeMap<String, GoValue>,
    pub label: String,
}

fn go_str(s: &str) -> GoValue {
    GoValue::String(s.to_owned())
}

/// The credential Go's login saves before any existing file is merged: `TokenStorage`
/// fields (omitempty) overlaid by the login metadata (sdk/auth/xai.go).
pub fn login_record(tokens: &TokenData, last_refresh: &str, token_endpoint: &str, now_ms: i64) -> LoginRecord {
    let email = tokens.email.trim();
    let mut out = BTreeMap::new();
    // TokenStorage with omitempty.
    for (k, v) in [
        ("id_token", tokens.id_token.as_str()),
        ("token_type", &tokens.token_type),
        ("expired", &tokens.expire),
        ("last_refresh", last_refresh),
        ("email", email),
        ("sub", &tokens.subject),
        ("base_url", DEFAULT_API_BASE_URL),
        ("token_endpoint", token_endpoint),
    ] {
        if !v.is_empty() {
            out.insert(k.to_owned(), go_str(v));
        }
    }
    if tokens.expires_in != 0 {
        out.insert("expires_in".into(), GoValue::Number(tokens.expires_in.to_string()));
    }
    // Login metadata, always present.
    for (k, v) in [
        ("type", "xai"),
        ("access_token", tokens.access_token.as_str()),
        ("refresh_token", &tokens.refresh_token),
        ("id_token", &tokens.id_token),
        ("token_type", &tokens.token_type),
        ("expired", &tokens.expire),
        ("last_refresh", last_refresh),
        ("base_url", DEFAULT_API_BASE_URL),
        ("token_endpoint", token_endpoint),
        ("auth_kind", "oauth"),
    ] {
        out.insert(k.to_owned(), go_str(v));
    }
    out.insert("expires_in".into(), GoValue::Number(tokens.expires_in.to_string()));
    if !email.is_empty() {
        out.insert("email".into(), go_str(email));
    }
    if !tokens.subject.is_empty() {
        out.insert("sub".into(), go_str(&tokens.subject));
    }
    LoginRecord {
        file_name: credential_file_name(email, &tokens.subject, now_ms),
        metadata: out,
        label: if email.is_empty() { "xAI".into() } else { email.into() },
    }
}

/// `IsAuthTokenPayloadKey`.
fn is_token_key(key: &str) -> bool {
    matches!(
        key.trim().go_lower().as_str(),
        "access_token"
            | "refresh_token"
            | "id_token"
            | "session_id"
            | "expired"
            | "last_refresh"
            | "expires_in"
            | "timestamp"
            | "token_type"
            | "user_code"
            | "verification_uri"
            | "verification_uri_complete"
    )
}

/// `CanonicalCredentialMetadataKey`.
fn canonical_key(key: &str) -> &str {
    match key {
        "api-key" => "api_key",
        "base-url" => "base_url",
        "disable-cooling" => "disable_cooling",
        "excluded-models" => "excluded_models",
        "fingerprint-profile" => "fingerprint_profile",
        "model-aliases" => "model_aliases",
        "openapi-location" => "openapi_location",
        "openapi-models" => "openapi_models",
        "proxy-url" => "proxy_url",
        "request-retry" => "request_retry",
        "request-scoped-errors" => "request_scoped_errors",
        "tool-prefix-disabled" => "tool_prefix_disabled",
        other => other,
    }
}

/// The file `Manager.Login` + `FileTokenStore.Save` write: non-token fields of an
/// existing file are kept (`MergeExistingAuthMetadata`), hyphenated keys are renamed
/// (`NormalizeCredentialMetadata`), `disabled` is the existing boolean or false, and a
/// merged `weight` must be valid (`ValidateAuthWeight`) or nothing is written.
pub fn saved_document(
    mut record: BTreeMap<String, GoValue>,
    existing: Option<&[u8]>,
) -> Result<BTreeMap<String, GoValue>, String> {
    let existing = existing
        .and_then(GoValue::parse_f64)
        .and_then(|v| v.into_object().ok())
        .filter(|map| !map.is_empty());
    let mut disabled = false;
    if let Some(existing) = existing {
        if let Some(GoValue::Bool(b)) = existing.get("disabled") {
            disabled = *b;
        }
        for (k, v) in existing {
            if !is_token_key(&k) {
                record.entry(k).or_insert(v);
            }
        }
    }
    let hyphenated: Vec<String> = record
        .keys()
        .filter(|k| canonical_key(k) != k.as_str())
        .cloned()
        .collect();
    for key in hyphenated {
        let value = record.remove(&key).expect("present");
        record.entry(canonical_key(&key).to_owned()).or_insert(value);
    }
    if let Some(weight) = record.get("weight") {
        let json = match weight {
            GoValue::Number(n) => serde_json::from_str(n).unwrap_or(Value::Null),
            GoValue::String(s) => Value::String(s.clone()),
            _ => Value::Null,
        };
        crate::credentials::parse_weight(&json).map_err(|e| format!("auth filestore: invalid metadata weight: {e}"))?;
    }
    record.insert("disabled".into(), GoValue::Bool(disabled));
    Ok(record)
}

/// `xaiMetadataString`: a metadata value as `fmt.Sprint` prints it (JSON numbers are
/// float64 in Go's decoded auth files), trimmed; missing and null are empty.
pub(crate) fn metadata_string(credential: &Credential, key: &str) -> String {
    match credential.metadata.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(value) => go_sprint(value).trim().to_owned(),
    }
}

/// `fmt.Sprint` of a value decoded by `encoding/json` into `any`.
fn go_sprint(value: &Value) -> String {
    match value {
        Value::Null => "<nil>".into(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => go_float_v(n.as_f64().unwrap_or(f64::NAN)),
        Value::Array(items) => format!("[{}]", items.iter().map(go_sprint).collect::<Vec<_>>().join(" ")),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let items: Vec<String> = keys.iter().map(|k| format!("{k}:{}", go_sprint(&map[*k]))).collect();
            format!("map[{}]", items.join(" "))
        }
    }
}

/// `%v` of a float64: `strconv.FormatFloat(f, 'g', -1, 64)`, the shortest digits in
/// exponent form when the decimal exponent is below -4 or at least 6.
pub(crate) fn go_float_v(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf".into() } else { "-Inf".into() };
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("exponent form");
    let exp: i32 = exp.parse().expect("exponent");
    if !(-4..6).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exp.abs());
    }
    format!("{f}")
}

/// Metadata change for a successful refresh (`XAIExecutor.Refresh`).
pub fn refresh_patch(
    credential: &Credential,
    tokens: &TokenData,
    token_endpoint: &str,
    now: DateTime<Utc>,
) -> MetadataPatch {
    let mut patch = MetadataPatch::default();
    let mut set = |k: &str, v: Value| {
        patch.set.insert(k.into(), v);
    };
    set("type", json!("xai"));
    set("auth_kind", json!("oauth"));
    set("access_token", json!(tokens.access_token));
    for (key, value) in [
        ("refresh_token", &tokens.refresh_token),
        ("id_token", &tokens.id_token),
        ("token_type", &tokens.token_type),
        ("expired", &tokens.expire),
        ("email", &tokens.email),
        ("sub", &tokens.subject),
    ] {
        if !value.is_empty() {
            set(key, json!(value));
        }
    }
    if tokens.expires_in > 0 {
        set("expires_in", json!(tokens.expires_in));
    }
    if !token_endpoint.is_empty() {
        set("token_endpoint", json!(token_endpoint));
    }
    if metadata_string(credential, "base_url").is_empty() {
        set("base_url", json!(DEFAULT_API_BASE_URL));
    }
    set("last_refresh", json!(rfc3339_utc(now)));
    patch
}

/// Whether the background loop should refresh: a refresh token and expiry within the
/// SDK lead (`RefreshSoon`; requests keep the current token).
pub fn needs_refresh(credential: &Credential, now: DateTime<Utc>) -> bool {
    !metadata_string(credential, "refresh_token").is_empty()
        && crate::kimi_http::refresh_due(
            credential,
            Some(chrono::Duration::from_std(REFRESH_LEAD).expect("lead fits")),
            now,
        )
}

/// `XAIExecutor.Refresh`: nothing to do without a refresh token.
pub async fn refresh(auth: &XaiAuth, credential: &Credential) -> Result<MetadataPatch, ExecError> {
    let refresh_token = metadata_string(credential, "refresh_token");
    if refresh_token.is_empty() {
        return Ok(MetadataPatch::default());
    }
    let token_endpoint = metadata_string(credential, "token_endpoint");
    let tokens = auth.refresh(&refresh_token, &token_endpoint).await?;
    Ok(refresh_patch(credential, &tokens, &token_endpoint, Utc::now()))
}
