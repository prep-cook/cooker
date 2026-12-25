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

use crate::meta_wire::{self, Slot};
use crate::proxy::{self, GoHeaders};

mod private_key;
pub use private_key::{PemBlock, normalize_service_account, pem_decode, pem_encode, sanitize_private_key};
use private_key::{parse_pkcs1, parse_pkcs8_rsa};

/// `https://www.googleapis.com/auth/cloud-platform`, the only scope Vertex asks for.
pub const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// `google.JWTTokenURL`, used when a key has no `token_uri`.
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// The key-file fields the JWT token source reads.
#[derive(Default)]
struct KeyFile {
    kind: String,
    client_email: String,
    private_key: String,
    private_key_id: String,
    token_uri: String,
    audience: String,
}

impl KeyFile {
    /// `google.CredentialsFromJSON`: Go marshals the normalized map with its keys sorted
    /// and unmarshals it into `credentialsFile` (oauth2 v0.30.0), so a wrongly typed
    /// member of any field fails and, of keys that fold together, the last sorted wins.
    /// The workspace map keeps file order, so the keys are sorted here.
    fn parse(sa: &Map<String, Value>) -> Result<Self, String> {
        let sorted: BTreeMap<&String, &Value> = sa.iter().collect();
        let data = serde_json::to_vec(&sorted).map_err(|e| e.to_string())?;
        let mut f = Self::default();
        let mut unused: [String; 13] = Default::default();
        let mut unused = unused.iter_mut();
        let mut other = || Slot::Str(unused.next().expect("one string per unread field"));
        let mut fields = [
            ("type", Slot::Str(&mut f.kind)),
            ("client_email", Slot::Str(&mut f.client_email)),
            ("private_key_id", Slot::Str(&mut f.private_key_id)),
            ("private_key", Slot::Str(&mut f.private_key)),
            ("auth_uri", other()),
            ("token_uri", Slot::Str(&mut f.token_uri)),
            ("project_id", other()),
            ("universe_domain", other()),
            ("client_secret", other()),
            ("client_id", other()),
            ("refresh_token", other()),
            ("audience", Slot::Str(&mut f.audience)),
            ("subject_token_type", other()),
            ("token_url", other()),
            ("token_info_url", other()),
            ("service_account_impersonation_url", other()),
            ("service_account_impersonation", Slot::Object),
            ("delegates", Slot::Strs),
            ("credential_source", Slot::Object),
            ("quota_project_id", other()),
            ("workforce_pool_user_project", other()),
            ("revoke_url", other()),
            ("source_credentials", Slot::Object),
        ];
        meta_wire::unmarshal(&data, "google", "credentialsFile", &mut fields)?;
        Ok(f)
    }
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
    // ponytail: Go first tries the key as a `web`/`installed` OAuth client file
    // (ConfigFromJSON), whose token source then needs an interactive handler; a Go
    // service-account file never has those members.
    let file = KeyFile::parse(sa)?;
    match file.kind.as_str() {
        "service_account" => {}
        // ponytail: with a refresh token Go refreshes an `authorized_user` key at its token
        // URL, and it runs the external-account, impersonation and GDCH flows for those
        // types. Vertex service-account files carry none of them; without a refresh token
        // Go fails like this.
        "authorized_user" => return Err("oauth2: token expired and refresh token is not set".into()),
        "" => return Err("missing 'type' field in credentials".into()),
        other => return Err(format!("unknown credential type: {}", gostr_quote(other))),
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
    let (token_url, body) = token_request(sa, now)?;
    let token_url = token_url.as_str();
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/x-www-form-urlencoded");
    let upstream = proxy::send(client, token_url, headers, Bytes::from(body), None)
        .await
        .map_err(|e| format!("oauth2: cannot fetch token: {}", String::from_utf8_lossy(&e.body)))?;
    let status = upstream.status;
    let data = proxy::read_all(upstream.body, 1 << 20, false)
        .await
        .map_err(|e| format!("oauth2: cannot fetch token: {}", String::from_utf8_lossy(&e.body)))?;
    if !(200..=299).contains(&status) {
        // oauth2.RetrieveError: the response status line, then the body.
        let reason = http::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or_default();
        return Err(format!(
            "oauth2: cannot fetch token: {status} {reason}\nResponse: {}",
            String::from_utf8_lossy(&data)
        ));
    }
    parse_token(&data)
}

fn gostr_quote(s: &str) -> String {
    crate::gostr::quote(s)
}

/// The access token from a token response, decoded as Go's `jwtSource.Token` does into
/// `struct { oauth2.Token; IDToken string }`: a wrongly typed member fails, and an
/// `id_token` must decode as a JWT claim set.
fn parse_token(data: &[u8]) -> Result<String, String> {
    let (mut access, mut token_type, mut refresh, mut id_token, mut expires_in) = Default::default();
    let mut fields = [
        ("access_token", Slot::Str(&mut access)),
        ("token_type", Slot::Str(&mut token_type)),
        ("refresh_token", Slot::Str(&mut refresh)),
        ("expiry", Slot::Time),
        ("expires_in", Slot::Int(&mut expires_in, "int64")),
        ("id_token", Slot::Str(&mut id_token)),
    ];
    meta_wire::unmarshal(data, "oauth2", "Token", &mut fields)
        .map_err(|e| format!("oauth2: cannot fetch token: {e}"))?;
    if !id_token.is_empty() {
        decode_id_token(&id_token).map_err(|e| format!("oauth2: error decoding JWT token: {e}"))?;
    }
    Ok(access)
}

/// `jws.Decode`: exactly three dot-separated segments; the second is unpadded base64url
/// (line breaks ignored) whose first JSON value decodes into a `jws.ClaimSet`. What
/// follows that value is never read.
fn decode_id_token(token: &str) -> Result<(), String> {
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 {
        return Err("jws: invalid token received".into());
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    let claims: Vec<u8> = segments[1].bytes().filter(|b| *b != b'\r' && *b != b'\n').collect();
    let claims = engine.decode(claims).map_err(|e| format!("illegal base64 data: {e}"))?;
    let Some(start) = claims.iter().position(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n')) else {
        return Err("EOF".into());
    };
    let value = &claims[start..];
    if value.starts_with(b"null") {
        return Ok(());
    }
    if !value.starts_with(b"{") {
        // Any other first value fails: a non-object cannot fill the struct.
        return Err("json: cannot unmarshal into Go value of type jws.ClaimSet".into());
    }
    let end = meta_wire::object_end(value).ok_or("unexpected EOF")?;
    let (mut iss, mut scope, mut aud, mut typ, mut sub, mut prn) = Default::default();
    let (mut exp, mut iat) = (0, 0);
    let mut fields = [
        ("iss", Slot::Str(&mut iss)),
        ("scope", Slot::Str(&mut scope)),
        ("aud", Slot::Str(&mut aud)),
        ("exp", Slot::Int(&mut exp, "int64")),
        ("iat", Slot::Int(&mut iat, "int64")),
        ("typ", Slot::Str(&mut typ)),
        ("sub", Slot::Str(&mut sub)),
        ("prn", Slot::Str(&mut prn)),
    ];
    meta_wire::unmarshal(&value[..end], "jws", "ClaimSet", &mut fields)
}

/// `sanitizeFilePart`.
fn file_part(s: &str) -> String {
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

/// `-vertex-import`: reads a service-account key, normalizes its private key and writes
/// `vertex-[<prefix>-]<project>.json` in `auth_dir`. Errors are Go's log messages.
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
    let data = std::fs::read(path).map_err(|e| {
        format!(
            "vertex-import: read file failed: {}",
            path_error("open", Path::new(path), &e)
        )
    })?;
    let sa = decode_service_account(&data)
        .map_err(|e| format!("vertex-import: invalid service account json: {e}"))
        .and_then(|sa| normalize_decoded(sa).map_err(|e| format!("vertex-import: {e}")))?;
    let text = |sa: &BTreeMap<String, GoValue>, key: &str| match sa.get(key) {
        Some(GoValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    let (email, project) = (text(&sa, "client_email"), text(&sa, "project_id"));
    if project.trim().is_empty() {
        return Err("vertex-import: project_id missing in service account json".into());
    }
    if email.trim().is_empty() {
        tracing::warn!("vertex-import: client_email missing in service account json");
    }
    let prefix = prefix.trim().trim_matches('/');
    if prefix.contains('/') {
        return Err(format!(
            "vertex-import: prefix must be a single segment (no '/' allowed): {}",
            gostr_quote(prefix)
        ));
    }
    let mut base = file_part(&project);
    if !prefix.is_empty() {
        base = format!("{}-{base}", file_part(prefix));
    }
    let mut doc = BTreeMap::new();
    doc.insert("disabled".to_owned(), GoValue::Bool(false));
    doc.insert("email".to_owned(), GoValue::String(email.clone()));
    doc.insert("label".to_owned(), GoValue::String(label(&project, &email)));
    doc.insert("location".to_owned(), GoValue::String("us-central1".into()));
    doc.insert("prefix".to_owned(), GoValue::String(prefix.to_owned()));
    doc.insert("project_id".to_owned(), GoValue::String(project));
    doc.insert("service_account".to_owned(), GoValue::Object(sa));
    doc.insert("type".to_owned(), GoValue::String("vertex".into()));
    // FileTokenStore.Save: filepath.Join (cleaned), MkdirAll of its directory, then
    // VertexCredentialStorage.SaveTokenToFile.
    let out = go_clean(&auth_dir.join(format!("vertex-{base}.json")));
    let save_failed = |e: String| format!("vertex-import: save credential failed: {e}");
    let dir = out.parent().unwrap_or(Path::new("."));
    go_mkdir_all(dir).map_err(|e| save_failed(format!("auth filestore: create dir failed: {e}")))?;
    // misc.LogSavingCredentials.
    println!("Saving credentials to {}", out.display());
    // Private (0600) and atomic, like every other credential writer; Go uses os.Create.
    crate::login_store::save_login(save, std::slice::from_ref(&out), || {
        crate::kimi_auth::write_private(&out, &GoValue::Object(doc).encode_indented()).map_err(|e| {
            save_failed(format!(
                "vertex credential: create file failed: {}",
                path_error("open", &out, &e)
            ))
        })
    })?;
    Ok(out)
}

/// `json.Unmarshal` into `map[string]any` with Go's error text; `None` for `null`.
fn decode_service_account(data: &[u8]) -> Result<Option<BTreeMap<String, GoValue>>, String> {
    // Numbers become float64.
    match GoValue::parse_f64(data).map(GoValue::into_object) {
        Some(Ok(sa)) => Ok(Some(sa)),
        // `null` leaves the map nil.
        Some(Err(GoValue::Null)) => Ok(None),
        Some(Err(other)) => {
            let kind = match other {
                GoValue::Array(_) => "array",
                GoValue::String(_) => "string",
                GoValue::Bool(_) => "bool",
                _ => "number",
            };
            Err(format!(
                "json: cannot unmarshal {kind} into Go value of type map[string]interface {{}}"
            ))
        }
        // Go's syntax error, else the first number beyond float64.
        None => Err(meta_wire::check_valid(data).err().unwrap_or_else(|| {
            let number = first_overflow(&gj::parse(data)).unwrap_or_default();
            format!("json: cannot unmarshal number {number} into Go value of type float64")
        })),
    }
}

/// [`normalize_service_account`] for a decoded Go map; `None` is a nil map.
fn normalize_decoded(sa: Option<BTreeMap<String, GoValue>>) -> Result<BTreeMap<String, GoValue>, String> {
    let mut sa = sa.ok_or("service account payload is empty")?;
    let private_key = match sa.get("private_key") {
        Some(GoValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    if private_key.trim().is_empty() {
        return Err("service account missing private_key".into());
    }
    sa.insert(
        "private_key".into(),
        GoValue::String(sanitize_private_key(&private_key)?),
    );
    Ok(sa)
}

/// A checked service account ready for the Management API's durable writer.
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
    /// Go `VertexCredentialStorage.SaveTokenToFile`, called by the token store's `Save`.
    pub fn write(&mut self) -> Result<(), UploadError> {
        let disabled = std::fs::read(&self.path)
            .ok()
            .and_then(|raw| crate::meta_auth::go_map_from_json(&raw))
            .and_then(|(existing, _)| crate::meta_auth::merge_existing(&mut self.metadata, &existing, "vertex"))
            .unwrap_or(false);
        crate::meta_auth::normalize_metadata(&mut self.metadata);
        if let Some(weight) = self.metadata.get("weight") {
            let json: Value = serde_json::from_slice(&weight.marshal()).unwrap_or(Value::Null);
            crate::credentials::parse_weight(&json)
                .map_err(|e| UploadError::Save(format!("auth filestore: invalid metadata weight: {e}")))?;
        }
        self.metadata.insert("disabled".to_owned(), GoValue::Bool(disabled));
        let contents = GoValue::Object(std::mem::take(&mut self.metadata)).encode_indented();
        let dir = self.path.parent().unwrap_or(Path::new("."));
        go_mkdir_all(dir).map_err(|e| UploadError::Save(format!("auth filestore: create dir failed: {e}")))?;
        crate::kimi_auth::write_private(&self.path, &contents).map_err(|e| {
            UploadError::Save(format!(
                "vertex credential: create file failed: {}",
                path_error("open", &self.path, &e)
            ))
        })
    }
}

/// Why a Management API import failed, with Go's message for each answer.
#[derive(Debug)]
pub enum UploadError {
    InvalidJson(String),
    InvalidServiceAccount(String),
    ProjectMissing,
    Save(String),
}

/// Management `ImportVertexCredential`: like `-vertex-import`, but without a prefix,
/// with the given location (`us-central1` when empty), and saved as the management
/// token store saves: [`Upload::write`] merges settings and `disabled` from the
/// canonical working file. The caller must hydrate that path before invoking it.
pub fn import_upload(auth_dir: &Path, data: &[u8], location: &str) -> Result<Upload, UploadError> {
    let sa = decode_service_account(data).map_err(UploadError::InvalidJson)?;
    let sa = normalize_decoded(sa).map_err(UploadError::InvalidServiceAccount)?;
    // `valueAsString`: `fmt.Sprint` for a value that is not a string, so a numeric
    // project ID 1000000 names `vertex-1e+06.json`, as in Go.
    let text = |key: &str| match sa.get(key) {
        None | Some(GoValue::Null) => String::new(),
        Some(value) => go_sprint(value).trim().to_owned(),
    };
    let (project, email) = (text("project_id"), text("client_email"));
    if project.is_empty() {
        return Err(UploadError::ProjectMissing);
    }
    let location = match location.trim() {
        "" => "us-central1".to_owned(),
        l => l.to_owned(),
    };
    let mut doc = BTreeMap::new();
    doc.insert("email".to_owned(), GoValue::String(email.clone()));
    doc.insert("label".to_owned(), GoValue::String(label(&project, &email)));
    doc.insert("location".to_owned(), GoValue::String(location.clone()));
    doc.insert("project_id".to_owned(), GoValue::String(project.clone()));
    doc.insert("service_account".to_owned(), GoValue::Object(sa));
    doc.insert("type".to_owned(), GoValue::String("vertex".into()));
    let path = go_clean(&auth_dir.join(format!("vertex-{}.json", file_part(&project))));
    Ok(Upload {
        path,
        project,
        email,
        location,
        metadata: doc,
    })
}

/// `fmt.Sprint` of a value `json.Unmarshal` decoded into `any`: numbers are float64
/// printed as `%v`, maps print their keys sorted.
fn go_sprint(value: &GoValue) -> String {
    match value {
        GoValue::Null => "<nil>".into(),
        GoValue::Bool(b) => b.to_string(),
        GoValue::String(s) => s.clone(),
        GoValue::Number(n) => crate::xai_auth::go_float_v(crate::json::parse_float(n.as_bytes())),
        GoValue::Array(items) => format!("[{}]", items.iter().map(go_sprint).collect::<Vec<_>>().join(" ")),
        GoValue::Object(map) => {
            let items: Vec<String> = map.iter().map(|(k, v)| format!("{k}:{}", go_sprint(v))).collect();
            format!("map[{}]", items.join(" "))
        }
    }
}

/// The first number, in document order, that does not fit a float64.
fn first_overflow(value: &gj::Res<'_>) -> Option<String> {
    if value.kind == gj::Kind::Number {
        let raw = String::from_utf8_lossy(value.raw()).into_owned();
        return gj::go_parse_float(value.raw()).is_err().then_some(raw);
    }
    let mut found = None;
    if value.kind == gj::Kind::Json {
        value.each(|_, item| {
            found = first_overflow(&item);
            found.is_none()
        });
    }
    found
}

/// Go's `*fs.PathError` text: `<op> <path>: <errno text>`.
fn path_error(op: &str, path: &Path, e: &std::io::Error) -> String {
    // syscall.Errno strings are strerror in lower case.
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    let mut chars = text.chars();
    let errno: String = chars
        .next()
        .map_or_else(String::new, |c| c.to_lowercase().chain(chars).collect());
    format!("{op} {}: {errno}", path.display())
}

/// `filepath.Clean`, lexically: no `.` elements, `..` folded into its parent, no
/// trailing separator; `.` for an empty result.
fn go_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.iter().collect()
}

/// `os.MkdirAll(dir, 0o700)` with Go's error: an existing non-directory fails as
/// `mkdir <path>: not a directory`, parents are created first, and a failed `mkdir`
/// names the directory it could not create.
fn go_mkdir_all(dir: &Path) -> Result<(), String> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => return Err(format!("mkdir {}: not a directory", dir.display())),
        Err(_) => {}
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        go_mkdir_all(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(_) if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) => Ok(()),
        Err(e) => Err(path_error("mkdir", dir, &e)),
    }
}
