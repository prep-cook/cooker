//! The gate of `crates/AGENTS.md`, rule `sensitive-values`: a secret or a card number
//! planted in any plain text the management API writes is refused with 400 and leaves no
//! trace in the response, the log or a file. A new write path needs a row here.
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde_json::{Value, json};
use wreq::{Method, RequestBuilder};

use super::admin_contract::{Fixture, batch_document, new_document};

#[path = "sensitive_values/passkeys.rs"]
mod passkeys;

const DOCUMENT: &str = r#"{"type":"claude","disabled":false,"access_token":"gate-fixture"}"#;

/// One planted value and the part of it that must not show anywhere.
struct Planted {
    text: String,
    trace: String,
}

/// Every format, assembled from made-up parts so that no source file holds one.
fn planted() -> Vec<Planted> {
    let base64 = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
    let hex = |part: &str| part.repeat(4);
    let same = |text: String| Planted {
        trace: text.clone(),
        text,
    };
    vec![
        same(format!("sk-{}", hex("0a1b2c3d"))),
        same(format!("ghp_{}", hex("A1b2C3d4E"))),
        Planted {
            text: format!("Bearer {}", hex("4d3c2b1a")),
            trace: hex("4d3c2b1a"),
        },
        same(format!(
            "{}.{}.{}",
            base64(r#"{"alg":"HS256"}"#),
            base64(r#"{"sub":"made-up"}"#),
            hex("c2ln")
        )),
        same(["4111", "1111", "1111", "1111"].concat()),
        same(["5555", "5555", "5555", "4444"].join(" ")),
    ]
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `test` and returns what it logged. Store writes run on blocking threads, so every
/// thread of the runtime gets the subscriber.
fn logged(test: impl Future<Output = ()>) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    // With one subscriber alive, a callsite first reached by another test is cached as off.
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let log = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let thread_log = log.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&thread_log)))
        .build()
        .unwrap();
    let guard = tracing::dispatcher::set_default(&log);
    tracing::callsite::rebuild_interest_cache();
    runtime.block_on(test);
    drop((runtime, guard, second));
    let bytes = captured.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// The bytes of every file under `dir`: the database, its credential cache and logs.
fn files(dir: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        bytes.extend(if path.is_dir() {
            files(&path)
        } else {
            std::fs::read(&path).unwrap()
        });
    }
    bytes
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes.windows(text.len()).any(|window| window == text.as_bytes())
}

/// `text` as a URL holds it; the planted values have no other character to escape.
fn escaped(text: &str) -> String {
    text.replace(' ', "%20")
}

/// A provider spec with `extra` fields.
fn provider(extra: Value) -> Value {
    let mut spec = json!({"type": "claude", "base-url": "http://127.0.0.1:1", "keys": [{"api-key": "gate-key"}]});
    let extra = extra.as_object().unwrap().clone();
    spec.as_object_mut().unwrap().extend(extra);
    spec
}

type Row = (&'static str, RequestBuilder, &'static str);

/// Writes of one resource: what is written, the request and the pointer it must name.
async fn resource_rows(f: &Fixture, text: &str) -> Vec<Row> {
    let main = "/admin/v0/config/resources/provider/main";
    let put = |spec: Value| {
        f.request(Method::PUT, "/admin/v0/config/resources/provider/new")
            .header("if-none-match", "*")
            .json(&json!({"spec": provider(spec)}))
    };
    let at_id = |kind: &str, spec: Value| {
        f.request(
            Method::PUT,
            &format!("/admin/v0/config/resources/{kind}/{}", escaped(text)),
        )
        .header("if-none-match", "*")
        .json(&json!({"spec": spec}))
    };
    let described = json!({"spec": provider(json!({})), "description": text});
    let aliases = json!({"spec": {"model-alias": {"codex": [{"name": "m", "alias": text}]}}});
    vec![
        (
            "description",
            f.write(Method::PUT, main).await.json(&described),
            "/description",
        ),
        ("provider id", at_id("provider", provider(json!({}))), "/id"),
        (
            "client key id",
            at_id("client-key", json!({"key": "gate-client"})),
            "/id",
        ),
        (
            "router id",
            at_id("router", json!({"name": "gate", "models": ["m"]})),
            "/id",
        ),
        ("name", put(json!({"name": text})), "/name"),
        ("prefix", put(json!({"prefix": text})), "/prefix"),
        (
            "model name",
            put(json!({"models": [{"name": text, "alias": "m"}]})),
            "/models/0/name",
        ),
        (
            "model alias",
            put(json!({"models": [{"name": "m", "alias": text}]})),
            "/models/0/alias",
        ),
        (
            "model display name",
            put(json!({"models": [{"name": "m", "display-name": text}]})),
            "/models/0/display-name",
        ),
        (
            "provider key id",
            put(json!({"keys": [{"api-key": "gate-key", "@id": text}]})),
            "/keys/0/@id",
        ),
        (
            "oauth alias",
            f.write(Method::PUT, "/admin/v0/config/resources/setting/oauth")
                .await
                .json(&aliases),
            "/model-alias/codex/0/alias",
        ),
        (
            "service name",
            f.write(Method::PATCH, "/admin/v0/config/resources/setting/server")
                .await
                .json(&json!({"discovery": {"service-name": text}})),
            "/discovery/service-name",
        ),
        (
            "patched name",
            f.write(Method::PATCH, main).await.json(&json!({"name": text})),
            "/name",
        ),
    ]
}

/// The message of a write of one resource.
async fn message_rows(f: &Fixture, text: &str) -> Vec<Row> {
    let main = format!("/admin/v0/config/resources/provider/main?message={}", escaped(text));
    vec![
        (
            "PUT message",
            f.write(Method::PUT, &main)
                .await
                .json(&json!({"spec": provider(json!({}))})),
            "/message",
        ),
        (
            "PATCH message",
            f.write(Method::PATCH, &main).await.json(&json!({"prefix": "p"})),
            "/message",
        ),
        ("DELETE message", f.write(Method::DELETE, &main).await, "/message"),
    ]
}

/// Writes of several resources: apply, import and restore.
fn collection_rows(f: &Fixture, tag: &str, export: &Value, text: &str) -> Vec<Row> {
    let replace = |path: &str| f.request(Method::POST, path).header("if-match", tag);
    let apply = |body: Value| replace("/admin/v0/config/apply").json(&body);
    let op = |op: Value| apply(json!({"ops": [op]}));
    let put = |id: &str, description: &str| json!({"op": "put", "kind": "provider", "id": id, "spec": provider(json!({})), "description": description});
    let import = |field: &str, value: Value| {
        let mut export = export.clone();
        let resources = export["resources"].as_array_mut().unwrap();
        let main = resources.iter_mut().find(|r| r["id"] == "main").unwrap();
        // The key is sent again: a masked one has no stored value under another id.
        main["spec"]["keys"] = provider(json!({}))["keys"].clone();
        *main.pointer_mut(field).unwrap() = value;
        replace("/admin/v0/config/import").json(&export)
    };
    let yaml = |query: &str, name: &str| {
        let name = Value::from(name);
        replace(&format!("/admin/v0/config/import{query}"))
            .header("content-type", "application/yaml")
            .body(format!(
                "api-keys: {{claude: [{{name: {name}, keys: [{{api-key: gate-key}}]}}]}}\n"
            ))
    };
    let message = format!("?message={}", escaped(text));
    let honest = put("new", "");
    let refs = json!([{"ref": text, "key": "gate-control"}]);
    vec![
        ("applied description", op(put("new", text)), "/description"),
        ("applied id", op(put(text, "")), "/id"),
        (
            "applied patch",
            op(json!({"op": "patch", "kind": "provider", "id": "main", "patch": {"name": text}})),
            "/name",
        ),
        (
            "applied path",
            op(json!({"op": "set", "path": "/api-keys/claude/0/name", "value": text})),
            "/name",
        ),
        (
            "control key ref",
            op(json!({"op": "set", "path": "/access/control-keys", "value": refs})),
            "/control-keys/0/ref",
        ),
        (
            "apply message",
            apply(json!({"ops": [honest], "message": text})),
            "/message",
        ),
        (
            "apply message in the query",
            replace(&format!("/admin/v0/config/apply{message}")).json(&json!({"ops": [honest]})),
            "/message",
        ),
        (
            "dry run",
            apply(json!({"ops": [put("new", text)], "dry_run": true})),
            "/description",
        ),
        (
            "imported description",
            import("/description", text.into()),
            "/description",
        ),
        ("imported id", import("/id", text.into()), "/id"),
        ("imported name", import("/spec/name", text.into()), "/name"),
        ("imported YAML", yaml("", text), "/name"),
        ("import message", yaml(&message, "honest"), "/message"),
        (
            "restore message",
            replace(&format!("/admin/v0/config/revisions/1/restore{message}")),
            "/message",
        ),
    ]
}

/// A multipart body with one part per file name.
fn form(request: RequestBuilder, field: &str, parts: &[(&str, &str)]) -> RequestBuilder {
    let parts: String = parts
        .iter()
        .map(|(name, data)| {
            format!("--gate\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\n\r\n{data}\r\n")
        })
        .collect();
    request
        .header("content-type", "multipart/form-data; boundary=gate")
        .body(format!("{parts}--gate--\r\n"))
}

/// The stored credential whose fields the gate test edits.
const KEPT: &str = "gate-kept.json";
const CREDENTIALS: &str = "/admin/v0/credentials";
const NOTE_REFUSAL: &str = "note holds a secret or a card number; remove it";

/// The `If-Match` of a write to the stored `document`.
fn etag(document: &[u8]) -> String {
    use sha2::Digest as _;
    format!("\"{:x}\"", sha2::Sha256::digest(document))
}

/// [`DOCUMENT`] with a `note`.
fn noted(note: Value) -> String {
    let mut document: Value = serde_json::from_str(DOCUMENT).unwrap();
    document["note"] = note;
    document.to_string()
}

/// Writes of a credential document: what is written, the request and the refusal's text.
fn credential_rows(f: &Fixture, text: &str) -> Vec<(String, RequestBuilder, &'static str)> {
    let name = format!("{text}.json");
    let refusal = "the file name holds a secret or a card number; rename the file";
    let mut rows = Vec::new();
    let path = CREDENTIALS;
    let post = || f.request(Method::POST, path).header("if-none-match", "*");
    rows.push((
        format!("{path} raw"),
        f.request(Method::POST, &format!("{path}?name={}", escaped(&name)))
            .header("if-none-match", "*")
            .body(DOCUMENT),
        refusal,
    ));
    rows.push((
        format!("{path} form"),
        form(post(), "file", &[(&name, DOCUMENT)]),
        refusal,
    ));
    let both = [("gate-first.json", DOCUMENT), (&name, DOCUMENT)];
    rows.push((format!("{path} form of two"), form(post(), "files", &both), refusal));
    let noted = noted(text.into());
    rows.push((
        format!("{path} raw note"),
        f.request(Method::POST, &format!("{path}?name=gate-note.json"))
            .header("if-none-match", "*")
            .body(noted.clone()),
        NOTE_REFUSAL,
    ));
    let both = [("gate-first.json", DOCUMENT), ("gate-note.json", noted.as_str())];
    rows.push((format!("{path} form note"), form(post(), "files", &both), NOTE_REFUSAL));
    // A line break before the text must not hide it.
    let nested = json!({"text": [format!("first line\n{text}")]});
    for note in [Value::from(text), nested] {
        let request = f
            .request(Method::PATCH, &format!("{CREDENTIALS}/{KEPT}"))
            .header("if-match", etag(DOCUMENT.as_bytes()))
            .json(&json!({"note": note}));
        rows.push((format!("edit {note}"), request, NOTE_REFUSAL));
    }
    let vertex: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/fixtures/vertex_go.json"
    )))
    .unwrap();
    let mut account: Value = serde_json::from_str(vertex["import"][0]["input"].as_str().unwrap()).unwrap();
    account["project_id"] = text.into();
    rows.push((
        "import".to_owned(),
        form(
            f.request(Method::POST, "/admin/v0/credentials/imports"),
            "file",
            &[("account.json", &account.to_string())],
        ),
        "/project_id",
    ));
    rows
}

/// The refusal's body, once the answer is a 400 without a trace of the planted text.
async fn refused(row: &str, request: RequestBuilder, planted: &Planted) -> Value {
    let response = request.send().await.unwrap();
    let (status, headers) = (response.status(), format!("{:?}", response.headers()));
    let body = response.text().await.unwrap();
    assert_eq!(status, 400, "{row}: {body}");
    assert!(
        !headers.contains(&planted.trace) && !body.contains(&planted.trace),
        "{row} repeats the text: {body}"
    );
    serde_json::from_str(&body).unwrap()
}

/// Requests that fail for another reason and name a resource by the planted text.
async fn missing(f: &Fixture, tag: &str, planted: &Planted) {
    let path = format!("/admin/v0/config/resources/provider/{}", escaped(&planted.text));
    let absent = json!({"op": "delete", "kind": "provider", "id": planted.text});
    // A revision named for a resource that is not there is stale.
    let write = |method: Method| f.request(method, &path).header("if-match", "\"1\"");
    for (row, request, status) in [
        ("GET", f.request(Method::GET, &path), 404),
        ("PATCH", write(Method::PATCH).json(&json!({"prefix": "p"})), 412),
        ("DELETE", write(Method::DELETE), 412),
        (
            "apply",
            f.request(Method::POST, "/admin/v0/config/apply")
                .header("if-match", tag)
                .json(&json!({"ops": [absent]})),
            404,
        ),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), status, "{row}");
        let body = response.text().await.unwrap();
        assert!(!body.contains(&planted.trace), "{row} repeats the id: {body}");
    }
}

async fn refuse_all(f: &Fixture, tag: &str, export: &Value, planted: &Planted) {
    let mut rows = resource_rows(f, &planted.text).await;
    rows.extend(message_rows(f, &planted.text).await);
    rows.extend(collection_rows(f, tag, export, &planted.text));
    for (row, request, pointer) in rows {
        let body = refused(row, request, planted).await;
        assert_eq!(body["errors"][0]["code"], "sensitive_value", "{row}: {body}");
        assert_eq!(body["errors"][0]["pointer"], pointer, "{row}: {body}");
    }
    for (row, request, reason) in credential_rows(f, &planted.text) {
        let body = refused(&row, request, planted).await;
        if row == "import" {
            assert_eq!(body["errors"][0]["code"], "sensitive_value", "{row}: {body}");
            assert_eq!(body["errors"][0]["pointer"], reason, "{row}: {body}");
            continue;
        }
        let moved = body["errors"][0]["detail"] == reason && body["errors"][0]["code"] == "sensitive_value";
        assert!(
            moved || body["error"] == reason || body["message"] == reason,
            "{row}: {body}"
        );
    }
    let named = |name: &str| new_document(name, DOCUMENT.as_bytes());
    let batch = json!({"documents": [named("gate-first.json"), named(&format!("{}.json", planted.text))]});
    let request = f
        .request(Method::POST, "/admin/v0/credential-sources/batch")
        .json(&batch);
    let body = refused("credential batch", request, planted).await;
    assert_eq!(body["errors"][0]["code"], "sensitive_value");
    assert_eq!(body["errors"][0]["pointer"], "/documents/1/name");
    let note = new_document("gate-note.json", noted(planted.text.as_str().into()).as_bytes());
    let batch = json!({"documents": [named("gate-first.json"), note]});
    let request = f
        .request(Method::POST, "/admin/v0/credential-sources/batch")
        .json(&batch);
    let body = refused("credential batch note", request, planted).await;
    assert_eq!(body["errors"][0]["code"], "sensitive_value");
    assert_eq!(body["errors"][0]["pointer"], "/documents/1/note");
}

#[test]
fn planted_values_are_refused_on_every_write_path_and_leave_no_trace() {
    let log = logged(async {
        let f = Fixture::new("sensitive-values", false).await;
        // The same searches find honest text, so an empty result means something.
        let honest = json!({"spec": provider(json!({"name": "honest-name"})), "description": "an honest note"});
        let request = f
            .request(Method::PUT, "/admin/v0/config/resources/provider/main")
            .header("if-none-match", "*")
            .json(&honest);
        assert_eq!(request.send().await.unwrap().status(), 200);
        assert!(holds(&files(&f.dir), "an honest note"));
        let request = f
            .request(Method::POST, &format!("{CREDENTIALS}?name={KEPT}"))
            .header("if-none-match", "*")
            .body(DOCUMENT);
        assert_eq!(request.send().await.unwrap().status(), 200);
        let (tag, export) = f.export().await;
        for planted in planted() {
            refuse_all(&f, &tag, &export, &planted).await;
            missing(&f, &tag, &planted).await;
        }
        let (after, _) = f.export().await;
        assert_eq!(after, tag, "a refused write made a revision");
        assert_eq!(f.rt.store().credential_backend().documents().unwrap().len(), 1);
        let bytes = files(&f.dir);
        for planted in planted() {
            assert!(!holds(&bytes, &planted.trace), "a file holds {}", planted.text);
        }
    });
    assert!(log.contains("config resource provider/honest-name added"), "{log}");
    assert!(log.contains("/admin/v0/config/resources/provider/***"), "{log}");
    for planted in planted() {
        let line = log.lines().find(|line| line.contains(&planted.trace));
        assert_eq!(line, None, "the log holds a refused text");
    }
}

/// A document stored under such a name before it was refused can be replaced and deleted.
#[tokio::test]
async fn a_stored_credential_keeps_its_name() {
    let f = Fixture::new("sensitive-stored", false).await;
    let db = f.rt.store().credential_backend();
    let name = format!("{}.json", planted()[0].text);
    let path = db.auth_dir().join(&name);
    db.save(&path, DOCUMENT.as_bytes()).unwrap();
    let stored = || db.read(&path).unwrap().unwrap();
    // Each write sends other contents, so a write that does nothing shows.
    let changed = |token: String| DOCUMENT.replace("gate-fixture", &token);
    let raw = changed("gate-raw".to_owned());
    let request = f
        .request(Method::POST, &format!("{CREDENTIALS}?name={}", escaped(&name)))
        .header("if-match", etag(&stored()))
        .body(raw.clone());
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(stored(), raw.as_bytes(), "raw");
    let part = changed("gate-form".to_owned());
    let post = f.request(Method::POST, CREDENTIALS).header("if-match", etag(&stored()));
    let request = form(post, "file", &[(&name, &part)]);
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(stored(), part.as_bytes(), "form");
    let batched = changed("gate-batch".to_owned());
    let mut document = batch_document(&name, batched.as_bytes());
    document["if_match"] = {
        use sha2::Digest as _;
        format!("{:x}", sha2::Sha256::digest(stored())).into()
    };
    let batch = json!({"documents": [document]});
    let request = f
        .request(Method::POST, "/admin/v0/credential-sources/batch")
        .json(&batch);
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(stored(), batched.as_bytes(), "batch");
    let request = f
        .request(Method::DELETE, &format!("{CREDENTIALS}/{}", escaped(&name)))
        .header("if-match", etag(&stored()));
    assert_eq!(request.send().await.unwrap().status(), 204);
    assert!(db.documents().unwrap().is_empty());
}

/// The fields of a credential refuse a new note with a secret; a note stored before they
/// did stays until it changes.
#[tokio::test]
async fn a_credential_note_is_checked_when_it_changes() {
    let f = Fixture::new("sensitive-note", false).await;
    let db = f.rt.store().credential_backend();
    let path = db.auth_dir().join("a.json");
    let stored = || serde_json::from_slice::<Value>(&db.read(&path).unwrap().unwrap()).unwrap();
    let [old, new] = [0, 1].map(|i| planted().swap_remove(i));
    let upload = |note: Value| {
        let request = f.request(Method::POST, "/admin/v0/credentials?name=a.json");
        let request = match db.read(&path).unwrap() {
            Some(document) => request.header("if-match", etag(&document)),
            None => request.header("if-none-match", "*"),
        };
        request.body(noted(note))
    };
    let patch = |fields: Value| {
        f.request(Method::PATCH, "/admin/v0/credentials/a.json")
            .header("if-match", etag(&db.read(&path).unwrap().unwrap()))
            .json(&fields)
    };
    assert_eq!(upload("honest".into()).send().await.unwrap().status(), 200);
    let card: u64 = ["4111", "1111", "1111", "1111"].concat().parse().unwrap();
    for fields in [
        json!({"note": new.text}),
        json!({"note": card}),
        json!({"note.text": new.text}),
    ] {
        let response = patch(fields.clone()).send().await.unwrap();
        assert_eq!(response.status(), 400, "{fields}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["errors"][0]["detail"], NOTE_REFUSAL, "{fields}");
    }
    let response = upload(card.into()).send().await.unwrap();
    assert_eq!(response.status(), 400, "a number in an uploaded note");
    assert_eq!(stored()["note"], "honest");
    db.save(&path, noted(old.text.as_str().into()).as_bytes()).unwrap();
    f.rt.store().credential_backend().restore(&path).unwrap();
    let writes: [&dyn Fn() -> RequestBuilder; 3] = [
        &|| upload(old.text.as_str().into()),
        &|| patch(json!({"note": old.text})),
        &|| patch(json!({"priority": 3})),
    ];
    for write in writes {
        assert_eq!(write().send().await.unwrap().status(), 200);
        assert_eq!(stored()["note"], old.text.as_str());
    }
    assert_eq!(upload(new.text.as_str().into()).send().await.unwrap().status(), 400);
    assert_eq!(patch(json!({"note": "honest"})).send().await.unwrap().status(), 200);
    assert_eq!(stored()["note"], "honest");
}
