//! The stored token file: encoding, merging and saving.

use super::*;

/// Persisted credential fields (MetaTokenStorage). `type` and `auth_kind` are forced on
/// write and have no field.
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct TokenStorage {
    pub access_token: String,
    pub dca_token: String,
    pub api_key: String,
    pub token_type: String,
    pub expires_in: i64,
    pub expired: String,
    pub dca_expired: String,
    pub dca_expires_at: i64,
    pub last_refresh: String,
    pub base_url: String,
    pub email: String,
    pub name: String,
}

impl std::fmt::Debug for TokenStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenStorage")
            .field("access_token", &crate::redact::MASK)
            .field("dca_token", &crate::redact::MASK)
            .field("api_key", &crate::redact::MASK)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("expired", &self.expired)
            .field("dca_expired", &self.dca_expired)
            .field("dca_expires_at", &self.dca_expires_at)
            .field("last_refresh", &self.last_refresh)
            .field("base_url", &crate::redact::url(&self.base_url))
            .field("email", &self.email)
            .field("name", &self.name)
            .finish()
    }
}

/// CreateTokenStorage. With a minted key the key is the access token and `expired` stays
/// empty; without one the DCA token is used and its expiry is tracked.
pub fn create_token_storage(bundle: &Bundle, now: DateTime<Utc>) -> TokenStorage {
    let dca_expired = if bundle.token.expires_at > 0 {
        DateTime::from_timestamp(bundle.token.expires_at, 0)
            .map(rfc3339_utc)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let (mut api_key, mut base_url) = (String::new(), DEFAULT_API_BASE_URL.to_owned());
    let (mut email, mut name) = (bundle.email.clone(), bundle.name.clone());
    if let Some(minted) = &bundle.minted {
        api_key = minted.api_key.clone();
        if !minted.base_url.trim().is_empty() {
            base_url = minted.base_url.trim().to_owned();
        }
        if !minted.user_email.is_empty() {
            email = minted.user_email.clone();
        }
        if !minted.user_full_name.is_empty() {
            name = minted.user_full_name.clone();
        }
    }
    let (access_token, expired) = if api_key.is_empty() {
        (bundle.token.access_token.clone(), dca_expired.clone())
    } else {
        (api_key.clone(), String::new())
    };
    TokenStorage {
        access_token,
        dca_token: bundle.token.access_token.clone(),
        api_key,
        token_type: bundle.token.token_type.clone(),
        expires_in: bundle.token.expires_in,
        expired,
        dca_expired,
        dca_expires_at: bundle.token.expires_at,
        last_refresh: rfc3339_utc(now),
        base_url,
        email,
        name,
    }
}

/// CredentialFileName: a readable account name plus an identity hash, so distinct emails
/// that sanitize identically never share a file.
pub fn credential_file_name(email: &str, sub: &str) -> String {
    let hash = |s: &str| hex8(&Sha256::digest(s.as_bytes()));
    let clean = email.trim();
    if !clean.is_empty() {
        let mut sanitized: String = clean
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        sanitized.truncate(120);
        return format!("meta-{sanitized}-{}.json", hash(clean));
    }
    let sub = sub.trim();
    if !sub.is_empty() {
        return format!("meta-{}.json", hash(sub));
    }
    "meta-oauth.json".into()
}

fn hex8(digest: &[u8]) -> String {
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Fields the custom writer owns. They are never restored from disk or metadata.
const CREDENTIAL_FIELDS: [&str; 11] = [
    "type",
    "auth_kind",
    "access_token",
    "token_type",
    "dca_token",
    "api_key",
    "expires_in",
    "expired",
    "dca_expired",
    "dca_expires_at",
    "last_refresh",
];

/// A Go `map[string]any` as the custom writer sees it.
pub(crate) type GoMap = BTreeMap<String, GoValue>;

/// Go `json.Unmarshal` into `map[string]any`: numbers become float64, so they re-encode
/// in Go's float form (`1.0` -> `1`, `1e21` -> `1e+21`). A number that overflows float64
/// becomes `null` and marks the decode as failed (Go keeps the partial map and returns an
/// error). `None` when Go leaves the map nil: invalid JSON or a non-object.
pub(crate) fn go_map_from_json(raw: &[u8]) -> Option<(GoMap, bool)> {
    check_valid(raw).ok()?;
    match GoValue::parse(raw)?.into_object() {
        Ok(map) => {
            // Go keeps decoding after an overflow and keeps the error even when a later
            // duplicate key overwrites the value, so every number in the document counts.
            let mut clean = all_numbers_finite(raw);
            let mut value = GoValue::Object(map);
            value.visit_mut(|v| {
                if let GoValue::Number(literal) = v {
                    *v = match go_float(literal) {
                        Some(number) => GoValue::Number(number),
                        None => {
                            clean = false;
                            GoValue::Null
                        }
                    };
                }
            });
            Some((value.into_object().ok()?, clean))
        }
        _ => None,
    }
}

/// Whether every number literal in valid JSON `raw` fits a float64, in one scan: outside
/// strings, a number is the only token that starts with `-` or a digit.
fn all_numbers_finite(raw: &[u8]) -> bool {
    let mut i = 0;
    while let Some(&c) = raw.get(i) {
        match c {
            b'"' => {
                i += 1;
                while let Some(&c) = raw.get(i) {
                    i += if c == b'\\' { 2 } else { 1 };
                    if c == b'"' {
                        break;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while raw
                    .get(i)
                    .is_some_and(|c| matches!(c, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'))
                {
                    i += 1;
                }
                if go_float(&String::from_utf8_lossy(&raw[start..i])).is_none() {
                    return false;
                }
            }
            _ => i += 1,
        }
    }
    true
}

/// Go's encoding of a float64 decoded from `literal`, or `None` when the literal
/// overflows float64 (Go: UnmarshalTypeError).
fn go_float(literal: &str) -> Option<String> {
    gj::json_float(literal.parse::<f64>().ok()?)
}

/// SaveTokenToFile's content. With a `snapshot` (managed saves) its non-credential keys
/// override storage; without one, non-credential keys from `disk` fill only missing keys.
pub(crate) fn encode_token_file(storage: &TokenStorage, snapshot: Option<&GoMap>, disk: Option<&[u8]>) -> String {
    let s = |v: &str| GoValue::String(v.to_owned());
    let mut data = GoMap::new();
    data.insert("type".into(), s("meta"));
    data.insert("auth_kind".into(), s("oauth"));
    data.insert("access_token".into(), s(&storage.access_token));
    let optional = [
        ("dca_token", &storage.dca_token),
        ("api_key", &storage.api_key),
        ("token_type", &storage.token_type),
        ("expired", &storage.expired),
        ("dca_expired", &storage.dca_expired),
        ("last_refresh", &storage.last_refresh),
        ("base_url", &storage.base_url),
        ("email", &storage.email),
        ("name", &storage.name),
    ];
    for (key, value) in optional {
        if !value.is_empty() {
            data.insert(key.into(), s(value));
        }
    }
    if storage.expires_in > 0 {
        data.insert("expires_in".into(), GoValue::Number(storage.expires_in.to_string()));
    }
    if storage.dca_expires_at > 0 {
        data.insert(
            "dca_expires_at".into(),
            GoValue::Number(storage.dca_expires_at.to_string()),
        );
    }
    // Go ignores the decode error and uses whatever the map holds.
    let from_disk = if snapshot.is_none() {
        disk.and_then(go_map_from_json).map(|(map, _)| map)
    } else {
        None
    };
    if let Some(metadata) = snapshot.or(from_disk.as_ref()) {
        for (key, value) in metadata {
            if CREDENTIAL_FIELDS.contains(&key.as_str()) {
                continue;
            }
            if snapshot.is_some() || !data.contains_key(key) {
                data.insert(key.clone(), value.clone());
            }
        }
    }
    String::from_utf8_lossy(&GoValue::Object(data).encode_indented()).into_owned()
}

/// SaveTokenToFile: indented JSON plus newline, atomically replaced through a private
/// temporary file in the same directory.
pub(crate) fn save_token_file(path: &Path, storage: &TokenStorage, snapshot: Option<&GoMap>) -> std::io::Result<()> {
    let disk = if snapshot.is_none() {
        std::fs::read(path).ok()
    } else {
        None
    };
    write_private(path, encode_token_file(storage, snapshot, disk.as_deref()).as_bytes())
}

/// `IsAuthTokenPayloadKey`: token fields a re-login always replaces.
fn is_token_payload_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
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

/// `MergeExistingAuthMetadata` for a login that lands on an existing file: user settings
/// survive, token payload (and Meta's key material) does not. Returns the disabled flag
/// the file carried, unless the new metadata sets one.
pub(crate) fn merge_existing(metadata: &mut GoMap, existing: &GoMap, provider: &str) -> Option<bool> {
    let disabled = match (metadata.contains_key("disabled"), existing.get("disabled")) {
        (false, Some(GoValue::Bool(b))) => Some(*b),
        _ => None,
    };
    let meta = provider.trim().eq_ignore_ascii_case("meta");
    for (key, value) in existing {
        if is_token_payload_key(key) {
            continue;
        }
        if meta
            && matches!(
                canonical_key(key),
                "api_key" | "dca_token" | "dca_expired" | "dca_expires_at"
            )
        {
            continue;
        }
        metadata.entry(key.clone()).or_insert_with(|| value.clone());
    }
    disabled
}

/// `NormalizeCredentialMetadata`: alias keys become canonical; an explicit canonical key wins.
pub(crate) fn normalize_metadata(metadata: &mut GoMap) {
    let aliases: Vec<String> = metadata
        .keys()
        .filter(|k| canonical_key(k) != k.as_str())
        .cloned()
        .collect();
    for alias in aliases {
        let canonical = canonical_key(&alias).to_owned();
        if let Some(value) = metadata.remove(&alias) {
            metadata.entry(canonical).or_insert(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An existing credential at encoding/json's depth limit converts its numbers to
    /// float64 on a 2 MiB stack; an overflowing literal anywhere marks it unclean.
    #[test]
    fn go_map_from_json_handles_the_depth_limit() {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| {
                let deep = |leaf: &str| format!(r#"{{"a":{}{leaf}{}}}"#, r#"[{"d":"#.repeat(4_999), "}]".repeat(4_999));
                let (map, clean) = go_map_from_json(deep("1.50").as_bytes()).unwrap();
                assert!(clean);
                assert_eq!(GoValue::Object(map).marshal(), deep("1.5").into_bytes());
                let (map, clean) = go_map_from_json(deep(r#"["x\"1e400",1e400]"#).as_bytes()).unwrap();
                assert!(!clean);
                assert_eq!(
                    GoValue::Object(map).marshal(),
                    deep(r#"["x\"1e400",null]"#).into_bytes()
                );
                let (_, clean) = go_map_from_json(deep(r#""-1e400""#).as_bytes()).unwrap();
                assert!(clean, "a number inside a string does not count");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn go_float_matches_strconv() {
        // Expected strings from Go: json.Marshal(float64(x)).
        for (literal, go) in [
            ("1", "1"),
            ("1.0", "1"),
            ("0.10", "0.1"),
            ("1e3", "1000"),
            ("1e21", "1e+21"),
            ("1.5e-7", "1.5e-7"),
            ("1e-10", "1e-10"),
            ("0.000001", "0.000001"),
            ("-2.50", "-2.5"),
            ("9007199254740993", "9007199254740992"),
            ("123456789012345678901", "123456789012345680000"),
        ] {
            assert_eq!(go_float(literal).as_deref(), Some(go), "{literal}");
        }
        assert_eq!(go_float("1e400"), None, "float64 overflow is a decode error");
    }

    #[test]
    fn merge_skips_token_payload_and_meta_key_material() {
        let mut metadata = GoMap::new();
        metadata.insert("email".into(), GoValue::String("new@x".into()));
        let (existing, clean) = go_map_from_json(
            br#"{"email":"old@x","EXPIRED":"x","api-key":"k","dca_token":"d","prefix":"p","disabled":true}"#,
        )
        .unwrap();
        assert!(clean);
        assert_eq!(merge_existing(&mut metadata, &existing, "meta"), Some(true));
        let keys: Vec<&str> = metadata.keys().map(String::as_str).collect();
        assert_eq!(keys, ["disabled", "email", "prefix"]);
        assert_eq!(metadata["email"], GoValue::String("new@x".into()));
        // Other providers keep the key material.
        let mut other = GoMap::new();
        merge_existing(&mut other, &existing, "kimi");
        assert!(other.contains_key("api-key") && other.contains_key("dca_token"));
    }
}
