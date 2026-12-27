//! Vertex service-account credentials (internal/auth/vertex, internal/cmd/vertex_import.go)
//! and the Google JWT token source the Vertex executor uses (golang.org/x/oauth2/google
//! `CredentialsFromJSON` with the cloud-platform scope, v0.30.0).
//!
//! Go creates a fresh token source for every request, so every Vertex request with a
//! service account first exchanges a signed JWT at the key's `token_uri`. RS256 with
//! PKCS#1 v1.5 is deterministic, so the exchange is byte-identical to Go's for the same
//! clock second.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::gostr::trim_space;
use crate::json::{self as gj, GoValue};
use base64::Engine;
use bytes::Bytes;
use serde_json::{Map, Value};

use crate::proxy::{self, GoHeaders};
use serde::Deserialize;
use serde::de::value::MapDeserializer;

mod private_key;
pub use private_key::{PemBlock, normalize_service_account, pem_decode, pem_encode, sanitize_private_key};
use private_key::{parse_pkcs1, parse_pkcs8_rsa};

/// `https://www.googleapis.com/auth/cloud-platform`, the only scope Vertex asks for.
pub const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// `google.JWTTokenURL`, used when a key has no `token_uri`.
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// The key-file fields the JWT token source reads.
#[derive(Default, Deserialize)]
#[serde(default)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: String,
    client_email: String,
    private_key: String,
    private_key_id: String,
    token_uri: String,
    audience: String,
}

/// `oauth2/internal.ParseKey`: a PEM block or bare DER, PKCS#8 then PKCS#1, RSA only.
fn signing_key(pem: &str) -> Result<btls::pkey::PKey<btls::pkey::Private>, String> {
    let der = pem_decode(pem.as_bytes()).map_or_else(|| pem.as_bytes().to_vec(), |b| b.bytes);
    let rsa = match parse_pkcs8_rsa(&der) {
        Ok(rsa) => rsa,
        Err(true) => return Err("private key is invalid".into()),
        Err(false) => parse_pkcs1(&der)
            .map_err(|e| format!("private key should be a PEM or plain PKCS1 or PKCS8; parse error: {e}"))?,
    };
    btls::pkey::PKey::from_rsa(rsa).map_err(|e| e.to_string())
}

fn b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn quote(s: &str) -> String {
    let mut out = Vec::new();
    gj::marshal_str(&mut out, s.as_bytes(), true);
    String::from_utf8(out).unwrap_or_default()
}

/// `jws.Encode` of the service account's claim set at `now` (Unix seconds): issued ten
/// seconds early, valid for an hour.
pub fn signed_assertion(key: &KeyFileView<'_>, now: i64) -> Result<String, String> {
    let pkey = signing_key(key.private_key)?;
    let mut header = String::from(r#"{"alg":"RS256","typ":"JWT""#);
    if !key.private_key_id.is_empty() {
        header.push_str(&format!(r#","kid":{}"#, quote(key.private_key_id)));
    }
    header.push('}');
    let iat = now - 10;
    let mut claims = format!(r#"{{"iss":{}"#, quote(key.client_email));
    claims.push_str(&format!(r#","scope":{}"#, quote(SCOPE)));
    claims.push_str(&format!(
        r#","aud":{},"exp":{},"iat":{iat}}}"#,
        quote(key.audience),
        iat + 3600
    ));
    let signing_input = format!("{}.{}", b64url(header.as_bytes()), b64url(claims.as_bytes()));
    let mut signer = btls::sign::Signer::new(btls::hash::MessageDigest::sha256(), &pkey).map_err(|e| e.to_string())?;
    let signature = signer
        .sign_oneshot_to_vec(signing_input.as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(format!("{signing_input}.{}", b64url(&signature)))
}

/// The service-account fields the JWT needs, with Go's defaults applied.
pub struct KeyFileView<'a> {
    pub client_email: &'a str,
    pub private_key: &'a str,
    pub private_key_id: &'a str,
    /// `aud`: the key's `audience`, else the token URL.
    pub audience: &'a str,
}

/// The token request for a key file: Go's `jwtSource` URL and form body, signed at
/// `now` (Unix seconds), after `CredentialsFromJSON` decoded the key.
pub fn token_request(sa: &Map<String, Value>, now: i64) -> Result<(String, String), String> {
    let fields = sa.iter().map(|(key, value)| (key.as_str(), value));
    let file = KeyFile::deserialize(MapDeserializer::<_, serde_json::Error>::new(fields))
        .map_err(|_| "invalid service account fields")?;
    match file.kind.as_str() {
        "service_account" => {}
        "authorized_user" => return Err("oauth2: token expired and refresh token is not set".into()),
        "" => return Err("missing 'type' field in credentials".into()),
        other => return Err(format!("unknown credential type: {}", crate::gostr::quote(other))),
    }
    let token_url = if file.token_uri.is_empty() {
        DEFAULT_TOKEN_URL
    } else {
        file.token_uri.as_str()
    };
    let audience = if file.audience.is_empty() {
        token_url
    } else {
        file.audience.as_str()
    };
    let assertion = signed_assertion(
        &KeyFileView {
            client_email: &file.client_email,
            private_key: &file.private_key,
            private_key_id: &file.private_key_id,
            audience,
        },
        now,
    )?;
    let body = format!(
        "assertion={}&grant_type={}",
        crate::gostr::query_escape(&assertion),
        crate::gostr::query_escape(GRANT_TYPE)
    );
    Ok((token_url.to_owned(), body))
}

/// One token from the key file: `google.CredentialsFromJSON(...).TokenSource.Token()`.
/// Returns the access token, which may be empty (Go then sends no `Authorization`).
pub async fn access_token(client: &wreq::Client, sa: &Map<String, Value>, now: i64) -> Result<String, String> {
    // Only fixed classes and HTTP status codes may reach the log or the caller.
    let (token_url, body) = token_request(sa, now).map_err(|_| "invalid service account")?;
    let token_url = token_url.as_str();
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/x-www-form-urlencoded");
    let upstream = proxy::send(client, token_url, headers, Bytes::from(body), None)
        .await
        .map_err(|_| "token request failed")?;
    if !(200..=299).contains(&upstream.status) {
        return Err(format!("HTTP {}", upstream.status));
    }
    let data = proxy::read_all(upstream.body, 1 << 20, false)
        .await
        .map_err(|_| "token response read failed")?;
    parse_token(&data)
}

/// Keep the token response contract, including an integer lifetime if supplied.
fn parse_token(data: &[u8]) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Token {
        access_token: Option<String>,
        #[serde(rename = "expires_in")]
        _expires_in: Option<i64>,
    }
    // A struct alone would also accept a positional array as a token response.
    let invalid = "invalid token response";
    let fields: Option<Map<String, Value>> = serde_json::from_slice(data).map_err(|_| invalid)?;
    let token = Token::deserialize(MapDeserializer::<_, serde_json::Error>::new(
        fields.unwrap_or_default().into_iter(),
    ))
    .map_err(|_| invalid)?;
    Ok(token.access_token.unwrap_or_default())
}

/// `sanitizeFilePart`.
pub(crate) fn file_part(s: &str) -> String {
    s.trim().replace(['/', '\\', ':'], "_").replace(' ', "-")
}

/// `labelForVertex`.
fn label(project: &str, email: &str) -> String {
    match (project.trim(), email.trim()) {
        ("", "") => "vertex".into(),
        (p, "") => p.into(),
        ("", e) => e.into(),
        (p, e) => format!("{p} ({e})"),
    }
}

/// The file name of a service account's document. The address keeps two accounts of one
/// project apart; a key without one is named by its project alone.
fn document_name(prefix: &str, project: &str, email: &str) -> String {
    let parts = [prefix, project, email].map(file_part);
    let parts: Vec<String> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    format!("vertex-{}.json", parts.join("-"))
}

/// Import a service account under an optional single-segment prefix.
pub fn import(
    auth_dir: &Path,
    key_path: &str,
    prefix: &str,
    save: Option<&crate::login_store::LoginSave>,
) -> Result<PathBuf, String> {
    let path = key_path.trim();
    if path.is_empty() {
        return Err("vertex-import: missing service account key path".into());
    }
    let data = std::fs::read(path).map_err(|e| format!("vertex-import: read file failed: {path}: {e}"))?;
    let prefix = prefix.trim().trim_matches('/');
    if prefix.contains('/') {
        return Err(format!(
            "vertex-import: prefix must be a single segment (no '/' allowed): {prefix:?}"
        ));
    }
    let mut upload = upload(auth_dir, &data, None, Some(prefix)).map_err(import_error)?;
    // Both name the document, whose path is printed.
    for (field, value) in [("project_id", &upload.project), ("client_email", &upload.email)] {
        if ck_config::sensitive::found(value) {
            return Err(format!("vertex-import: {field} holds a secret or a card number"));
        }
    }
    if upload.email.is_empty() {
        tracing::warn!("vertex-import: client_email missing in service account json");
    }
    let out = upload.path.clone();
    println!("Saving credentials to {}", out.display());
    crate::login_store::save_login(save, std::slice::from_ref(&out), || {
        upload.write().map_err(import_error)
    })?;
    Ok(out)
}

fn import_error(error: UploadError) -> String {
    match error {
        UploadError::InvalidJson(e) => format!("vertex-import: invalid service account json: {e}"),
        UploadError::InvalidServiceAccount(e) => format!("vertex-import: {e}"),
        UploadError::ProjectMissing => "vertex-import: project_id missing in service account json".into(),
        UploadError::Save(e) => format!("vertex-import: save credential failed: {e}"),
    }
}

/// A checked service account ready for its durable writer.
#[derive(Clone)]
pub struct Upload {
    pub path: PathBuf,
    pub project: String,
    pub email: String,
    pub location: String,
    pub(crate) metadata: BTreeMap<String, GoValue>,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upload")
            .field("path", &self.path)
            .field("project", &self.project)
            .field("email", &self.email)
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

impl Upload {
    /// Read the previous document inside the owner's transaction so a CLI key
    /// rotation keeps the operator's settings, including the region.
    pub fn write(&mut self) -> Result<(), UploadError> {
        let mut disabled = false;
        match std::fs::read(&self.path) {
            Ok(raw) => {
                let Some(GoValue::Object(ref existing)) = crate::credentials::parse_document(&raw) else {
                    return Err(UploadError::Save("invalid existing credential".into()));
                };
                if existing.contains_key("prefix")
                    && matches!(self.metadata.get("prefix"),Some(GoValue::String(s)) if s.is_empty())
                {
                    self.metadata.remove("prefix");
                }
                disabled = crate::meta_auth::merge_existing(&mut self.metadata, existing, "vertex").unwrap_or(false);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(UploadError::Save(error.to_string())),
        }
        self.metadata
            .entry("label".into())
            .or_insert_with(|| GoValue::String(label(&self.project, &self.email)));
        let location = self
            .metadata
            .entry("location".into())
            .or_insert_with(|| GoValue::String(self.location.clone()));
        if let GoValue::String(location) = location {
            self.location = location.clone();
        }
        crate::credentials::normalize_document(&mut self.metadata);
        if let Some(weight) = self.metadata.get("weight") {
            let json: Value = serde_json::from_slice(&weight.marshal()).unwrap_or(Value::Null);
            crate::credentials::parse_weight(&json)
                .map_err(|e| UploadError::Save(format!("auth filestore: invalid metadata weight: {e}")))?;
        }
        self.metadata.insert("disabled".to_owned(), GoValue::Bool(disabled));
        let contents = GoValue::Object(std::mem::take(&mut self.metadata)).encode_indented();
        crate::login_store::write_private(&self.path, &contents).map_err(|e| UploadError::Save(e.to_string()))
    }
}

/// Why a service account import failed.
#[derive(Debug)]
pub enum UploadError {
    InvalidJson(String),
    InvalidServiceAccount(String),
    ProjectMissing,
    Save(String),
}

/// Management imports use no prefix. Hydrate the working file before calling
/// [`Upload::write`] so a key rotation keeps the operator's settings.
pub fn import_upload(auth_dir: &Path, data: &[u8], location: &str) -> Result<Upload, UploadError> {
    upload(auth_dir, data, Some(location), None)
}

fn upload(auth_dir: &Path, data: &[u8], location: Option<&str>, prefix: Option<&str>) -> Result<Upload, UploadError> {
    let account: Map<String, Value> =
        serde_json::from_slice(data).map_err(|e| UploadError::InvalidJson(e.to_string()))?;
    let sa = normalize_service_account(&account).map_err(UploadError::InvalidServiceAccount)?;
    let text = |key: &str| {
        sa.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let (project, email) = (text("project_id"), text("client_email"));
    if project.is_empty() {
        return Err(UploadError::ProjectMissing);
    }
    let path = auth_dir.join(document_name(prefix.unwrap_or_default(), &project, &email));
    let mut metadata = BTreeMap::new();
    if let Some(prefix) = prefix {
        metadata.insert("prefix".into(), GoValue::String(prefix.to_owned()));
    }
    let normalized = crate::vertex::normalized_location(location.unwrap_or_default()).to_owned();
    if location.is_some() {
        metadata.insert("location".into(), GoValue::String(normalized.clone()));
    }
    metadata.insert("email".into(), GoValue::String(email.clone()));
    metadata.insert("project_id".into(), GoValue::String(project.clone()));
    metadata.insert("service_account".into(), GoValue::from_json(&Value::Object(sa)));
    metadata.insert("type".into(), GoValue::String("vertex".into()));
    Ok(Upload {
        path,
        project,
        email,
        location: normalized,
        metadata,
    })
}
