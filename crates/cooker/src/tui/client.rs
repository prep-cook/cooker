//! Management API client with authenticated requests, URL redaction and no redirects.
use ck_config::gostr::GoStr;
use ck_server::management::api::{API_VERSION, API_VERSION_HEADER};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value};

mod errors;
mod owner;

/// A JSON object as Go decodes it into `map[string]any`.
pub type Object = Map<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientKey {
    pub id: String,
    pub rev: u64,
}

/// An authorized original document and its content precondition; never debug-print it.
#[derive(Clone)]
pub struct CredentialSource {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

pub struct CredentialSources {
    pub auth_dir: std::path::PathBuf,
    pub documents: BTreeMap<String, CredentialSource>,
}

/// Go `NewClientWithBaseURL`'s base URL rules.
pub fn normalize_base_url(raw: &str) -> String {
    let base = raw.trim();
    if base.is_empty() {
        return "http://127.0.0.1:8317".into();
    }
    let lower = base.go_lower();
    let base = if lower.starts_with("http://") || lower.starts_with("https://") {
        base.to_owned()
    } else {
        format!("http://{base}")
    };
    base.trim_end_matches('/').to_owned()
}

/// Go `url.QueryEscape`.
pub fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Go `json.Marshal` of a `map[string]any`: keys sorted, `<`, `>` and `&` escaped.
pub fn marshal_map(pairs: Vec<(&str, Value)>) -> String {
    let mut pairs = pairs;
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    let map: Object = pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    Value::Object(map)
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

struct Response {
    status: u16,
    body: Vec<u8>,
    revision: Option<u64>,
}

/// A credential as the list showed it.
#[derive(Clone, Default)]
pub struct AuthFile {
    pub id: String,
    /// Hash of the document that an edit was decided on.
    pub hash: String,
}

impl AuthFile {
    pub fn of(row: &Object) -> Self {
        let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        AuthFile {
            id: text("id"),
            hash: text("document_hash"),
        }
    }

    fn path(&self) -> String {
        // A path has no `+` for a space.
        format!("/admin/v0/credentials/{}", query_escape(&self.id).replace('+', "%20"))
    }
}

pub struct Client {
    base_url: String,
    secret: Mutex<String>,
    http: wreq::Client,
}

impl Client {
    pub fn new(base_url: &str, secret: &str) -> Self {
        Client {
            base_url: normalize_base_url(base_url),
            secret: Mutex::new(secret.trim().to_owned()),
            http: ck_provider::proxy::default_client(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Go `SetSecretKey`.
    pub fn set_secret_key(&self, secret: &str) {
        *self.secret.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = secret.trim().to_owned();
    }

    fn secret(&self) -> String {
        self.secret
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn request(&self, method: wreq::Method, path: &str, body: Option<String>) -> Result<(u16, Vec<u8>), String> {
        let response = self.exchange(method, path, body, None).await?;
        Ok((response.status, response.body))
    }

    /// One exchange with the operator-selected server. Never forward credentials,
    /// callback bodies, or state-bearing URLs to a redirect target.
    async fn exchange(
        &self,
        method: wreq::Method,
        path: &str,
        body: Option<String>,
        if_match: Option<&str>,
    ) -> Result<Response, String> {
        let url = format!("{}{path}", self.base_url);
        let mut op = method.as_str().go_lower();
        op[..1].make_ascii_uppercase();
        let fail = |reason: &str| {
            format!(
                "{op} {}: {reason}",
                ck_config::gostr::quote(ck_provider::redact::url(&url))
            )
        };
        let mut target = url::Url::parse(&url).map_err(|e| fail(&e.to_string()))?;
        let secret = self.secret();
        if !secret.is_empty() {
            // wreq turns URL userinfo into Basic auth. The Bearer key replaces it.
            let _ = target.set_username("");
            let _ = target.set_password(None);
        }
        let mut request = self
            .http
            .request(method, target.as_str())
            .redirect(wreq::redirect::Policy::none());
        if !secret.is_empty() {
            // Not `bearer_auth`: its string conversion refuses a non-ASCII key.
            request = request.auth(format!("Bearer {secret}").into_bytes());
        }
        if path.starts_with("/admin/v0/") {
            request = request.header(API_VERSION_HEADER, API_VERSION);
        }
        if let Some(tag) = if_match {
            request = request.header("If-Match", format!("\"{tag}\""));
        }
        if let Some(body) = body {
            request = request.header("Content-Type", "application/json").body(body);
        }
        let mut headers_seen = false;
        let exchange = async {
            let response = request.send().await.map_err(|e| fail(&cause(&e)))?;
            headers_seen = true;
            let status = response.status().as_u16();
            if response.status().is_redirection() {
                return Err("management requests must use the final management URL without redirects".into());
            }
            let revision = response
                .headers()
                .get("ETag")
                .and_then(|tag| tag.to_str().ok())
                .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"')?.parse().ok());
            let body = response.bytes().await.map_err(|e| cause(&e))?.to_vec();
            Ok(Response { status, body, revision })
        };
        match tokio::time::timeout(Duration::from_secs(10), exchange).await {
            Ok(result) => result,
            Err(_) if headers_seen => {
                Err("context deadline exceeded (Client.Timeout or context cancellation while reading body)".into())
            }
            Err(_) => Err(fail(
                "context deadline exceeded (Client.Timeout exceeded while awaiting headers)",
            )),
        }
    }

    /// Go `get`/`put`/`patch`: a status of 400 or more is `HTTP <code>: <body>`.
    async fn checked(&self, method: wreq::Method, path: &str, body: Option<String>) -> Result<Vec<u8>, String> {
        let (code, data) = self.request(method, path, body).await?;
        if code >= 400 {
            return Err(self.http_error(code, &data));
        }
        Ok(data)
    }

    /// The global revision an apply names; the operations carry their own conditions.
    async fn revision(&self) -> Result<u64, String> {
        let head = self.get_json("/admin/v0/config/revisions?limit=1").await?;
        let revisions = head.get("revisions").and_then(Value::as_array);
        match revisions.ok_or("invalid configuration revision response")?.first() {
            Some(latest) => latest.get("rev").and_then(Value::as_u64),
            None => Some(0),
        }
        .ok_or_else(|| "invalid configuration revision response".to_owned())
    }

    /// Atomic owner applies require a completed revision receipt.
    async fn apply(&self, body: String) -> Result<(), String> {
        let revision = self.revision().await?;
        let response = self
            .exchange(
                wreq::Method::POST,
                "/admin/v0/config/apply",
                Some(body),
                Some(&revision.to_string()),
            )
            .await?;
        self.check_owner_commit(response.status, &response.body)
    }

    /// Go `getJSON`.
    pub async fn get_json(&self, path: &str) -> Result<Object, String> {
        let data = self.checked(wreq::Method::GET, path, None).await?;
        json_object(&data)
    }

    /// Go `postJSON`: a failure is `HTTP <code>` only.
    async fn post_json(&self, path: &str, body: String) -> Result<(), String> {
        let (code, _) = self.request(wreq::Method::POST, path, Some(body)).await?;
        if code >= 400 {
            return Err(format!("HTTP {code}"));
        }
        Ok(())
    }

    /// A DELETE whose failure is Go's `delete failed (HTTP <code>)`.
    async fn delete(&self, path: &str, failure: &str) -> Result<(), String> {
        let (code, _) = self.request(wreq::Method::DELETE, path, None).await?;
        if code >= 400 {
            return Err(failure.replace("{code}", &code.to_string()));
        }
        Ok(())
    }

    pub async fn get_config(&self) -> Result<Object, String> {
        self.get_json("/admin/v0/config/effective").await
    }

    pub async fn config_for_edit(&self) -> Result<(Object, u64), String> {
        let response = self
            .exchange(wreq::Method::GET, "/admin/v0/config/effective", None, None)
            .await?;
        if response.status != 200 {
            return Err(self.http_error(response.status, &response.body));
        }
        Ok((
            json_object(&response.body)?,
            response.revision.ok_or("effective configuration has no revision")?,
        ))
    }

    pub async fn get_auth_files(&self) -> Result<Vec<Object>, String> {
        extract_list(&self.get_json("/admin/v0/credentials").await?, "credentials")
    }

    pub async fn toggle_auth_file(&self, file: &AuthFile, disabled: bool) -> Result<(), String> {
        self.patch_auth_file_fields(file, vec![("disabled", disabled.into())])
            .await
    }

    pub async fn patch_auth_file_fields(&self, file: &AuthFile, fields: Vec<(&str, Value)>) -> Result<(), String> {
        let body = marshal_map(fields);
        let answer = self
            .exchange(wreq::Method::PATCH, &file.path(), Some(body), Some(&file.hash))
            .await?;
        if answer.status >= 400 {
            return Err(self.http_error(answer.status, &answer.body));
        }
        Ok(())
    }

    pub async fn refresh_auth_file(&self, file: &AuthFile) -> Result<(), String> {
        let path = format!("{}/refresh", file.path());
        self.post_json(&path, String::new()).await
    }

    /// Go `GetLogs`: new lines and the latest timestamp (never below `after`).
    pub async fn get_logs(&self, after: i64, limit: i64) -> Result<(Vec<String>, i64), String> {
        // url.Values.Encode sorts the keys.
        let mut query = Vec::new();
        if after > 0 {
            query.push(format!("after={after}"));
        }
        if limit > 0 {
            query.push(format!("limit={limit}"));
        }
        let mut path = "/admin/v0/logs".to_owned();
        if !query.is_empty() {
            path = format!("{path}?{}", query.join("&"));
        }
        let wrapper = self.get_json(&path).await?;
        let lines = strings(wrapper.get("lines"))?;
        let latest = match wrapper.get("latest_timestamp").and_then(Value::as_f64) {
            Some(f) => (f as i64).max(after),
            None => after,
        };
        Ok((lines, latest))
    }

    pub async fn get_client_keys(&self) -> Result<Vec<ClientKey>, String> {
        extract_list(
            &self.get_json("/admin/v0/config/resources/client-key").await?,
            "resources",
        )?
        .into_iter()
        .map(|item| {
            let id = item.get("id").and_then(Value::as_str).ok_or("missing client-key id")?;
            let rev = item
                .get("rev")
                .and_then(Value::as_u64)
                .ok_or("missing client-key revision")?;
            Ok(ClientKey { id: id.to_owned(), rev })
        })
        .collect()
    }

    pub async fn add_client_key(&self, key: &str) -> Result<(), String> {
        if key == "$secret" {
            return Err("enter a new client key".into());
        }
        let id = format!(
            "tui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        );
        let body = serde_json::json!({"ops": [{"op": "put", "kind": "client-key", "id": id, "spec": {"key": key}, "if_absent": true}]}).to_string();
        self.apply(body).await
    }

    pub async fn edit_client_key(&self, key: &ClientKey, value: &str) -> Result<(), String> {
        if value == "$secret" {
            return Err("enter a new client key".into());
        }
        let body = serde_json::json!({"ops": [{"op": "patch", "kind": "client-key", "id": key.id, "patch": {"key": value}, "if_rev": key.rev}]}).to_string();
        self.apply(body).await
    }

    pub async fn delete_client_key(&self, key: &ClientKey) -> Result<(), String> {
        let body =
            serde_json::json!({"ops": [{"op": "delete", "kind": "client-key", "id": key.id, "if_rev": key.rev}]})
                .to_string();
        self.apply(body).await
    }

    /// Copy explicitly reveals one secret; ordinary reads never disclose key material.
    pub async fn reveal_client_key(&self, key: &ClientKey) -> Result<String, String> {
        let export = self.get_json("/admin/v0/config/export?include_secrets=true").await?;
        let resources = extract_list(&export, "resources")?;
        let resource = resources
            .iter()
            .find(|r| {
                r.get("kind").and_then(Value::as_str) == Some("client-key")
                    && r.get("id").and_then(Value::as_str) == Some(key.id.as_str())
            })
            .ok_or("client key no longer exists")?;
        let value = resource
            .get("spec")
            .and_then(|v| v.get("key"))
            .and_then(Value::as_str)
            .filter(|v| *v != "$secret")
            .ok_or("client key was not revealed")?;
        Ok(value.to_owned())
    }

    /// Starts a sign-in whose callback this machine may take; the started one.
    pub async fn start_sign_in(&self, provider: &str) -> Result<Object, String> {
        let body = marshal_map(vec![("provider", provider.into()), ("webui", true.into())]);
        let data = self
            .checked(wreq::Method::POST, "/admin/v0/sign-ins", Some(body))
            .await?;
        json_object(&data)
    }

    /// The status and the error of a sign-in. One the server no longer has is a failed one.
    pub async fn sign_in_status(&self, id: &str) -> Result<(String, String), String> {
        let path = format!("/admin/v0/sign-ins/{}", query_escape(id));
        let (code, data) = self.request(wreq::Method::GET, &path, None).await?;
        if code == 404 {
            return Ok(("failed".into(), "unknown or expired sign-in".into()));
        }
        if code >= 400 {
            return Err(self.http_error(code, &data));
        }
        let sign_in = json_object(&data)?;
        let text = |k: &str| sign_in.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let error = text("error");
        let shown = ck_provider::redact::urls_in(&error);
        Ok((text("status"), self.without_key(&error, &shown)))
    }

    pub async fn cancel_sign_in(&self, id: &str) -> Result<(), String> {
        let path = format!("/admin/v0/sign-ins/{}", query_escape(id));
        self.delete(&path, "HTTP {code}").await
    }

    /// Hands the sign-in the address the browser ended on.
    pub async fn submit_sign_in_callback(&self, id: &str, redirect_url: &str) -> Result<(), String> {
        let path = format!("/admin/v0/sign-ins/{}/callback", query_escape(id));
        let body = marshal_map(vec![("redirect_url", redirect_url.into())]);
        self.post_json(&path, body).await
    }
}

fn json_object(data: &[u8]) -> Result<Object, String> {
    match serde_json::from_slice::<Value>(data).map_err(|e| json_error(data, &e))? {
        Value::Object(o) => Ok(o),
        Value::Null => Ok(Object::new()),
        other => Err(type_error(&other, "map[string]interface {}")),
    }
}

pub(super) fn key_list(cfg: &Object, family: &str) -> Vec<Object> {
    let providers = value_at(cfg, &format!("api-keys/{family}"));
    let mut keys = Vec::new();
    for provider in providers.and_then(Value::as_array).into_iter().flatten() {
        let Some(entry) = provider.as_object() else { continue };
        if family == "openai-compatibility" {
            keys.push(entry.clone());
            continue;
        }
        for key in entry.get("keys").and_then(Value::as_array).into_iter().flatten() {
            let mut item = entry.clone();
            if let Some(key) = key.as_object() {
                item.extend(key.clone());
            }
            keys.push(item);
        }
    }
    keys
}

pub fn value_at<'a>(cfg: &'a Object, path: &str) -> Option<&'a Value> {
    let (head, rest) = path.split_once('/').unwrap_or((path, ""));
    let mut value = cfg.get(head)?;
    for part in rest.split('/').filter(|part| !part.is_empty()) {
        value = value.get(part)?;
    }
    Some(value)
}

/// The innermost cause of a request error.
fn cause(e: &wreq::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// The JSON kind encoding/json names in an `UnmarshalTypeError`.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// encoding/json's `UnmarshalTypeError` text.
fn type_error(v: &Value, target: &str) -> String {
    format!("json: cannot unmarshal {} into Go value of type {target}", kind(v))
}

/// encoding/json's `quoteChar`: the byte as a rune, `strconv`-quoted in single quotes.
fn quote_char(b: u8) -> String {
    match b {
        b'\'' => "'\\''".into(),
        b'"' => "'\"'".into(),
        b => {
            let q = ck_config::gostr::quote(char::from(b).to_string());
            format!("'{}'", &q[1..q.len() - 1])
        }
    }
}

/// What Go's scanner says when the input ends inside a top-level literal or number
/// (`scanner.eof` feeds it a space); `None` where it says "unexpected end of JSON input".
fn eof_error(value: &[u8]) -> Option<String> {
    for word in ["true", "false", "null"] {
        if !value.is_empty() && value.len() < word.len() && word.as_bytes().starts_with(value) {
            let expecting = word.as_bytes()[value.len()] as char;
            return Some(format!(
                "invalid character ' ' in literal {word} (expecting '{expecting}')"
            ));
        }
    }
    let numeric = value
        .iter()
        .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'));
    let context = match (value.last()?, value.len()) {
        (b'-', 1) => "in numeric literal",
        (b'.', _) => "after decimal point in numeric literal",
        (b'e' | b'E' | b'+' | b'-', _) => "in exponent of numeric literal",
        _ => return None,
    };
    numeric.then(|| format!("invalid character ' ' {context}"))
}

/// encoding/json's syntax error text for the common cases.
// ponytail: an error inside a document keeps serde's wording.
fn json_error(data: &[u8], e: &serde_json::Error) -> String {
    let space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
    let start = data.iter().position(|b| !space(b)).unwrap_or(data.len());
    let value = &data[start..];
    let Some(&first) = value.first() else {
        return "unexpected end of JSON input".into();
    };
    if !matches!(first, b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n') {
        return format!("invalid character {} looking for beginning of value", quote_char(first));
    }
    if e.is_eof() {
        let end = value.iter().rposition(|b| !space(b)).map_or(0, |i| i + 1);
        return eof_error(&value[..end]).unwrap_or_else(|| "unexpected end of JSON input".into());
    }
    if e.to_string().starts_with("trailing characters") {
        let mut stream = serde_json::Deserializer::from_slice(data).into_iter::<Value>();
        let _ = stream.next();
        if let Some(&b) = data[stream.byte_offset()..].iter().find(|b| !space(b)) {
            return format!("invalid character {} after top-level value", quote_char(b));
        }
    }
    e.to_string()
}

/// Go `extractList`: a missing or null member is no list; elements must be objects
/// (a null element is an empty map).
fn extract_list(wrapper: &Object, key: &str) -> Result<Vec<Object>, String> {
    match wrapper.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Object(o) => Ok(o.clone()),
                Value::Null => Ok(Object::new()),
                other => Err(type_error(other, "map[string]interface {}")),
            })
            .collect(),
        Some(other) => Err(type_error(other, "[]map[string]interface {}")),
    }
}

/// A JSON `[]string` as Go decodes it (null elements are empty strings).
fn strings(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => Ok(s.clone()),
                Value::Null => Ok(String::new()),
                other => Err(type_error(other, "string")),
            })
            .collect(),
        Some(other) => Err(type_error(other, "[]string")),
    }
}

#[cfg(test)]
mod tests;
