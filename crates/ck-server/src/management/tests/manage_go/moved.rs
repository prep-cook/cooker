//! The credential requests of the recording, sent to the `/admin/v0` operations that took
//! them over. Go's answer is still what the new one has to say, in the new shape. What the
//! new operations changed on purpose is listed in [`send`].

use super::*;
use crate::runtime::state::Runtime;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

pub(super) struct Server<'a> {
    pub(super) base: &'a str,
    pub(super) rt: &'a Arc<Runtime>,
}

/// What an operation answered.
pub(super) struct Answer {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }

    /// The `detail` of a refusal.
    fn detail(&self) -> String {
        self.json()["errors"][0]["detail"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

fn segment(id: &str) -> String {
    id.bytes().map(|byte| format!("%{byte:02X}")).collect()
}

/// The value of `key` in the query of `path`.
fn query(path: &str, key: &str) -> Option<String> {
    let query = path.split_once('?')?.1;
    let mut pairs = url::form_urlencoded::parse(query.as_bytes());
    pairs.find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

/// `body` without its `name`, every other byte as recorded: numbers keep their spelling.
fn without_name(body: &str, name: &str) -> String {
    let member = format!("\"name\":{}", json!(name));
    body.replacen(&format!("{member},"), "", 1).replacen(&member, "", 1)
}

/// The recorded account serves every listed model and accepts text tests on all of them.
fn recorded_models(answer: &Value) -> Value {
    let mut models = answer["models"].clone();
    for model in models.as_array_mut().unwrap() {
        model["excluded"] = false.into();
        model["testable"] = true.into();
    }
    models
}

/// Go's catalog names in the spelling of the new API.
fn snake_case(models: &Value) -> Value {
    let renamed = |key: &str| {
        let mut out = String::new();
        for c in key.chars() {
            if c.is_ascii_uppercase() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        }
        out
    };
    let model = |model: &Value| -> Value {
        let members = model.as_object().unwrap().iter();
        members.map(|(key, value)| (renamed(key), value.clone())).collect()
    };
    models.as_array().unwrap().iter().map(model).collect()
}

impl Server<'_> {
    async fn call(&self, method: &str, path: &str, headers: &[(&str, &str)], body: String) -> Answer {
        let mut request = wreq::Client::new()
            .request(method.parse().unwrap(), format!("{}/admin/v0{path}", self.base))
            .header("X-Test-Peer", "127.0.0.1:1")
            .bearer_auth("fake-secret")
            .body(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let answer = request.send().await.unwrap();
        let status = answer.status().as_u16();
        let headers = answer.headers().iter();
        let headers = headers.map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into()));
        Answer {
            status,
            headers: headers.collect(),
            body: answer.text().await.unwrap(),
        }
    }

    /// The hash to write `id` with; one that no document has when there is no such credential.
    async fn hash(&self, id: &str) -> String {
        let path = format!("/credentials/{}", segment(id));
        let shown = self.call("GET", &path, &[], String::new()).await;
        let hash = shown.json()["document_hash"].as_str().map(str::to_owned);
        hash.unwrap_or_else(|| "0".repeat(64))
    }

    /// Sends one write of `id` with the hash of its document as it is now.
    async fn write(&self, method: &str, id: &str, body: String) -> Answer {
        let condition = format!("\"{}\"", self.hash(id).await);
        let path = format!("/credentials/{}", segment(id));
        self.call(method, &path, &[("If-Match", &condition)], body).await
    }

    fn documents(&self) -> Vec<(String, String)> {
        let documents = self.rt.store().credential_backend().documents().unwrap();
        let named = documents.iter().map(|(path, bytes)| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, format!("{:x}", Sha256::digest(bytes)))
        });
        named.collect()
    }

    /// Deletes `names` together, each with the hash of its stored document.
    async fn delete(&self, names: &[String]) -> Answer {
        let stored: HashMap<_, _> = self.documents().into_iter().collect();
        let deletion = |name: &String| {
            let hash = stored.get(name).cloned().unwrap_or_else(|| "0".repeat(64));
            json!({"id": name, "document_hash": hash})
        };
        let batch = json!({"deletions": names.iter().map(deletion).collect::<Vec<_>>()});
        self.call("POST", "/credentials/batch", &[], batch.to_string()).await
    }
}

/// Sends the recorded request `method path` when it is one of the credential area, and holds
/// the answer to `step`. `false` for a request of another area. `show` replaces what differs
/// on each side of an answer: Go's when the flag is set.
pub(super) async fn send(
    server: &Server<'_>,
    (method, path): (&str, &str),
    body: String,
    step: &Value,
    at: &str,
    show: impl Fn(&Value, bool) -> Value,
) -> bool {
    let route = path.split('?').next().unwrap();
    let want = &step["response"];
    let go = step["status"].as_u64().unwrap() as u16;
    let sent: Value = serde_json::from_str(&body).unwrap_or_default();
    let named = || sent["name"].as_str().map(str::to_owned);
    // A request that names no credential has no path of its own any more.
    let bare = async |tail: String| {
        let path = format!("/credentials/{tail}");
        server.call(method, &path, &[], String::new()).await
    };
    match (method, route) {
        ("GET", "/credentials") => list(server, path, step, at, show).await,
        ("POST", "/credentials") => upload(server, path, body, step, at).await,
        ("GET", "/credentials/download") => {
            download(server, path, step, at).await;
        }
        ("PATCH", "/credentials/status" | "/credentials/fields") => {
            edit(server, route.ends_with("status"), &body, step, at).await;
        }
        ("DELETE", "/credentials") => delete(server, path, &sent, step, at).await,
        ("GET", "/credentials/models") => {
            let id = query(path, "name").unwrap();
            let tail = format!("/credentials/{}/models", segment(&id));
            let got = server.call("GET", &tail, &[], String::new()).await;
            let mut models = got.json()["models"].take();
            super::creds::drop_later_models(&mut models);
            assert_eq!((got.status, models), (go, recorded_models(want)), "{at}");
        }
        ("POST", "/credentials/refresh") => {
            let id = named().unwrap_or_default();
            let got = bare(format!("{}/refresh", segment(&id))).await;
            assert_eq!(got.status, 404, "{at}: {}", got.body);
        }
        ("POST", "/routing/cooldown/reset") => {
            let index = sent["auth_index"].as_str().unwrap_or_default();
            let all = server.rt.store().snapshot();
            let id = all
                .iter()
                .find(|c| credentials::auth_index(c) == index)
                .map(|c| c.id.clone());
            let id = id.unwrap_or_else(|| index.to_owned());
            let got = bare(format!("{}/cooldown/reset", segment(&id))).await;
            assert_eq!(got.status, if go == 200 { 200 } else { 404 }, "{at}: {}", got.body);
            if go == 200 {
                // Go's harness registers models only for runtime credentials, so a file's
                // list is empty there; here the credential is disabled by this step.
                let mut models = got.json()["models"].take();
                super::creds::drop_later_models(&mut models);
                assert_eq!(models, want["models"], "{at}");
            }
        }
        _ => {
            let Some(channel) = route.strip_prefix("/routing/model-definitions/") else {
                return false;
            };
            let tail = format!("/models/definitions?channel={channel}");
            let got = server.call("GET", &tail, &[], String::new()).await;
            assert_eq!(got.status, go, "{at}: {}", got.body);
            if go == 200 {
                let mut got = got.json();
                super::creds::drop_later_models(&mut got);
                assert_eq!(got["channel"], want["channel"], "{at}");
                assert_eq!(got["models"], snake_case(&want["models"]), "{at}");
            }
        }
    }
    true
}

async fn list(server: &Server<'_>, path: &str, step: &Value, at: &str, show: impl Fn(&Value, bool) -> Value) {
    let go = step["status"].as_u64().unwrap() as u16;
    let number = |key: &str| query(path, key).map(|text| text.parse::<usize>().ok().filter(|n| *n > 0));
    let get = async |tail: String| {
        server
            .call("GET", &format!("/credentials{tail}"), &[], String::new())
            .await
    };
    if query(path, "type").is_some() || go == 400 {
        // An unknown filter, as `type` always was, is refused now; so are the page numbers.
        let tail = &path["/credentials".len()..];
        assert_eq!(get(tail.to_owned()).await.status, 400, "{at}");
        return;
    }
    let mut got = if let Some(Some(size)) = number("page_size") {
        // Page `n` is reached by following `next` from the first one.
        let mut got = get(format!("?limit={size}")).await;
        for _ in 1..number("page").unwrap().unwrap() {
            let next = got.json()["links"][0]["href"].as_str().unwrap().to_owned();
            got = get(next).await;
        }
        assert_eq!(
            got.json()["links"] != json!([]),
            step["response"]["has_more"] == true,
            "{at}"
        );
        got.json()
    } else {
        get(path["/credentials".len()..].to_owned()).await.json()
    };
    assert!(got["observed_at"].is_string(), "{at}");
    let mut want = step["response"]["files"].clone();
    for file in want.as_array_mut().unwrap() {
        let fields = file.as_object_mut().unwrap();
        fields.shift_remove("type");
        fields.shift_remove("modtime");
        if fields["runtime_only"] != true {
            fields.shift_remove("created_at");
        }
        // Go lists a credential no executor serves as active; cooker lists it as an error, so
        // it is not mistaken for a usable account.
        let provider = file["provider"].as_str().unwrap_or_default();
        if file["status"] == "active" && !server.rt.executors.supports(provider) {
            file["status"] = json!("error");
            file["unavailable"] = json!(true);
            file["status_message"] = json!("unsupported credential type");
        }
    }
    for row in got["credentials"].as_array_mut().unwrap() {
        let row = row.as_object_mut().unwrap();
        assert_eq!(row.shift_remove("verification_url"), Some(Value::Null), "{at}");
        assert!(row.shift_remove("document_hash").is_some(), "{at}: {row:?} has no hash");
        // Go marks a credential with a `quota_probe` on its v0 route only, which is not recorded.
        let probed = row.shift_remove("supports_quota").is_some();
        assert!(!probed || row["id"] == "claude-a.json", "{at}: {row:?}");
    }
    let got = &got["credentials"];
    same_key_order(&want, got, at).unwrap();
    assert_eq!(show(got, false), show(&want, true), "{at}");
}

async fn upload(server: &Server<'_>, path: &str, body: String, step: &Value, at: &str) {
    let (want, go) = (&step["response"], step["status"].as_u64().unwrap() as u16);
    let name = query(path, "name").unwrap_or_default();
    let stored = server.documents().into_iter().find(|(stored, _)| *stored == name);
    let replaced = stored.map(|(_, hash)| format!("\"{hash}\""));
    let condition = match &replaced {
        Some(hash) => ("If-Match", hash.as_str()),
        None => ("If-None-Match", "*"),
    };
    let mut headers = vec![condition];
    if let Some(content_type) = step["content_type"].as_str() {
        headers.push(("Content-Type", content_type));
    }
    let got = server.call("POST", path, &headers, body).await;
    assert_eq!(got.status, go, "{at}: {}", got.body);
    let refusal = |go: &Value, here: &Value| {
        let (mut go, here) = (go.as_str().unwrap(), here.as_str().unwrap());
        // Go quotes the refused header line, which may hold a token; cooker names the reason only.
        if go.starts_with("invalid multipart form: ") {
            go = go.split_once(": \"").map_or(go, |(reason, _)| reason);
        }
        // A JSON parser words its errors its own way; the prefix is Go's.
        let parser = "invalid auth file: ";
        assert!(
            go == here || go.starts_with(parser) && here.starts_with(parser),
            "{at}: {go}, here {here}"
        );
    };
    match go {
        200 if !name.is_empty() => assert_eq!(got.json()["saved"], json!([name]), "{at}"),
        200 => assert_eq!(got.json()["failed"], json!([]), "{at}"),
        207 => {
            let got = got.json();
            assert_eq!(got["saved"], want["files"], "{at}");
            let (failed, wanted) = (got["failed"].as_array().unwrap(), want["failed"].as_array().unwrap());
            assert_eq!(failed.len(), wanted.len(), "{at}");
            for (got, want) in failed.iter().zip(wanted) {
                assert_eq!(got["name"], want["name"], "{at}");
                refusal(&want["error"], &got["detail"]);
            }
        }
        _ => refusal(&want["error"], &got.detail().into()),
    }
}

async fn delete(server: &Server<'_>, path: &str, sent: &Value, step: &Value, at: &str) {
    let (want, go) = (&step["response"], step["status"].as_u64().unwrap() as u16);
    if query(path, "all").is_some() {
        // No request deletes all of them: each one is named.
        let names: Vec<String> = server.documents().into_iter().map(|(name, _)| name).collect();
        let got = server.delete(&names).await;
        assert_eq!((got.status, &got.json()["deleted"]), (200, &want["deleted"]), "{at}");
        return;
    }
    if let Some(name) = query(path, "name") {
        let got = server.write("DELETE", &name, String::new()).await;
        assert_eq!(got.status, if go == 200 { 204 } else { go }, "{at}: {}", got.body);
        return;
    }
    let names = sent["names"].as_array().or(sent.as_array());
    let Some(names) = names else {
        let got = server.call("DELETE", "/credentials", &[], String::new()).await;
        assert_eq!(got.status, 404, "{at}: a deletion without a name");
        return;
    };
    let names: Vec<String> = names.iter().map(|name| name.as_str().unwrap().to_owned()).collect();
    let before = server.documents();
    let got = server.delete(&names).await;
    // Go deleted what it could; a batch with one wrong name is refused as a whole now.
    assert!([404, 412].contains(&got.status), "{at}: {} {}", got.status, got.body);
    assert_eq!(server.documents(), before, "{at}");
    let deleted: Vec<String> = serde_json::from_value(want["files"].clone()).unwrap_or_default();
    if !deleted.is_empty() {
        assert_eq!(server.delete(&deleted).await.status, 200, "{at}");
    }
}

async fn download(server: &Server<'_>, path: &str, step: &Value, at: &str) {
    let go = step["status"].as_u64().unwrap() as u16;
    let id = query(path, "name").unwrap_or_default();
    let tail = format!("/credentials/{}/download", segment(&id));
    let got = server.call("GET", &tail, &[], String::new()).await;
    // A name that names no stored document is not found, whatever it looks like.
    assert_eq!(got.status, if go == 200 { 200 } else { 404 }, "{at}: {}", got.body);
    if go == 200 {
        assert_eq!(Some(got.body.as_str()), step["raw_response"].as_str(), "{at}");
        for (header, value) in step["resp_headers"].as_object().unwrap() {
            let sent = got.headers.get(&header.to_ascii_lowercase());
            assert_eq!(sent.map(String::as_str), value.as_str(), "{at}: header {header}");
        }
    }
}

/// A recorded toggle (`toggle`) or fields edit.
async fn edit(server: &Server<'_>, toggle: bool, body: &str, step: &Value, at: &str) {
    let go = step["status"].as_u64().unwrap() as u16;
    let sent: Value = serde_json::from_str(body).unwrap_or_default();
    // Go reads a lone surrogate, which this parser refuses; the name comes first there.
    let first = body.strip_prefix(r#"{"name":""#).and_then(|rest| rest.split_once('"'));
    let named = sent["name"].as_str().or(first.map(|(name, _)| name)).map(str::to_owned);
    if named.is_none() && !sent.is_null() {
        assert_eq!(
            server.call("PATCH", "/credentials/", &[], String::new()).await.status,
            404,
            "{at}"
        );
    } else if !sent["auth_index"].is_string() {
        // A step with an index that disagrees with the name is left out: the path names one
        // credential, so there is no such request any more.
        let id = named.unwrap_or_else(|| "claude-a.json".into());
        let edit = without_name(body, &id);
        let got = server.write("PATCH", &id, edit).await;
        assert_eq!(got.status, go, "{at}: {}", got.body);
        if go == 200 {
            let shown = got.json();
            assert_eq!(shown["id"], id.as_str(), "{at}");
            if toggle {
                assert_eq!(shown["disabled"], sent["disabled"], "{at}");
            }
        } else if !toggle && go == 400 {
            assert_eq!(Some(got.detail().as_str()), step["response"]["error"].as_str(), "{at}");
        }
    }
}
