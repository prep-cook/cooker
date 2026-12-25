//! Decoding of discovery and token responses.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Str,
    Int,
}

/// The result of decoding a flat Go struct of string and int fields.
#[derive(Default)]
pub(super) struct Decoded {
    pub(super) strs: HashMap<&'static str, String>,
    pub(super) ints: HashMap<&'static str, i64>,
}

impl Decoded {
    pub(super) fn s(&self, key: &str) -> String {
        self.strs.get(key).cloned().unwrap_or_default()
    }

    pub(super) fn i(&self, key: &str) -> i64 {
        self.ints.get(key).copied().unwrap_or_default()
    }
}

/// `json.Unmarshal` into a struct whose fields are strings and ints: keys match the
/// field name exactly or case-insensitively, the last occurrence wins, null leaves a
/// field unset, and the first type mismatch is the error (Go keeps decoding, then
/// returns it). `go_type` is the struct as Go prints it; `field_prefix` its name in
/// field errors (empty for anonymous structs).
// ponytail: syntax errors report a fixed text instead of Go's scanner message (for
// example "invalid character 'o' in literal null"); only CLI login output and refresh
// error messages differ.
pub(super) fn go_unmarshal(
    body: &[u8],
    fields: &[(&'static str, Field)],
    go_type: &str,
    field_prefix: &str,
) -> Result<Decoded, String> {
    if !gj::valid(body) {
        return Err("invalid JSON input".into());
    }
    let root = gj::parse(body);
    let kind_name = |r: &gj::Res<'_>| match r.kind {
        Kind::String => "string",
        Kind::Number => "number",
        Kind::True | Kind::False => "bool",
        Kind::Json if r.is_array() => "array",
        Kind::Json => "object",
        Kind::Null => "null",
    };
    match root.kind {
        Kind::Null => return Ok(Decoded::default()),
        Kind::Json if root.is_object() => {}
        _ => {
            return Err(format!(
                "json: cannot unmarshal {} into Go value of type {go_type}",
                kind_name(&root)
            ));
        }
    }
    let mut out = Decoded::default();
    let mut first_error: Option<String> = None;
    root.each(|key, value| {
        let key = key.str();
        let field = fields
            .iter()
            .find(|(name, _)| *name == key)
            .or_else(|| fields.iter().find(|(name, _)| name.go_eq_fold(&key)));
        let Some(&(name, kind)) = field else { return true };
        let mismatch = |what: &str| {
            let ty = if kind == Field::Str { "string" } else { "int" };
            format!("json: cannot unmarshal {what} into Go struct field {field_prefix}.{name} of type {ty}")
        };
        match (kind, value.kind) {
            (_, Kind::Null) => {}
            (Field::Str, Kind::String) => {
                out.strs.insert(name, gj::go_unquote(value.raw()).unwrap_or_default());
            }
            (Field::Int, Kind::Number) => match std::str::from_utf8(value.raw())
                .ok()
                .and_then(|n| n.parse::<i64>().ok())
            {
                Some(n) => {
                    out.ints.insert(name, n);
                }
                // ponytail: Go quotes the number ("number 1.5 into ..."); the value is
                // response data that reaches logs and returned errors, so the message
                // names only its kind.
                None => {
                    first_error.get_or_insert_with(|| mismatch("number"));
                }
            },
            _ => {
                first_error.get_or_insert_with(|| mismatch(kind_name(&value)));
            }
        }
        true
    });
    match first_error {
        Some(error) => Err(error),
        None => Ok(out),
    }
}

pub(super) const DISCOVERY_TYPE: &str = r#"struct { DeviceAuthorizationEndpoint string "json:\"device_authorization_endpoint\""; TokenEndpoint string "json:\"token_endpoint\"" }"#;

pub(super) const TOKEN_TYPE: &str = r#"struct { Error string "json:\"error\""; ErrorDescription string "json:\"error_description\""; AccessToken string "json:\"access_token\""; RefreshToken string "json:\"refresh_token\""; IDToken string "json:\"id_token\""; TokenType string "json:\"token_type\""; ExpiresIn int "json:\"expires_in\"" }"#;

pub(super) const REFRESH_TYPE: &str = r#"struct { AccessToken string "json:\"access_token\""; RefreshToken string "json:\"refresh_token\""; IDToken string "json:\"id_token\""; TokenType string "json:\"token_type\""; ExpiresIn int "json:\"expires_in\"" }"#;

pub(super) const TOKEN_FIELDS: [(&str, Field); 7] = [
    ("error", Field::Str),
    ("error_description", Field::Str),
    ("access_token", Field::Str),
    ("refresh_token", Field::Str),
    ("id_token", Field::Str),
    ("token_type", Field::Str),
    ("expires_in", Field::Int),
];
