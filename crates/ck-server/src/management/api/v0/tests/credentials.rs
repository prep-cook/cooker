//! The credential operations through the served router.

use axum::body::Bytes;
use axum::http::HeaderMap;
use sha2::{Digest as _, Sha256};

use super::*;

pub(super) mod account_test;
mod account_view;
mod multipart;
mod recovery;

/// The documents of [`seeded`]: one of a served type, one that no executor serves.
pub(super) const A: &str = r#"{"type":"claude","access_token":"fake-a","disabled":false}"#;
pub(super) const B: &str = r#"{"type":"example","access_token":"fake-b","disabled":false}"#;
const ONE: &str = "/admin/v0/credentials/a.json";

pub(super) fn hash_of(document: &str) -> String {
    format!("{:x}", Sha256::digest(document))
}

/// [`served`] with `a.json` and `b.json` stored and loaded.
pub(super) fn seeded(key: &str) -> Served {
    with(key, &[("a.json", A), ("b.json", B)])
}

pub(super) fn with(key: &str, documents: &[(&str, &str)]) -> Served {
    let served = served(key, "http://127.0.0.1:1/latest", false);
    let state = &served.state;
    let db = state.rt.store().credential_backend();
    for (name, document) in documents {
        db.save(&db.auth_dir().join(name), document.as_bytes()).unwrap();
    }
    let disk = state.disk.lock().unwrap();
    state.reconcile_credentials(None);
    drop(disk);
    served
}

/// The bytes of the stored documents.
fn stored(served: &Served) -> Vec<Option<Vec<u8>>> {
    let db = served.state.rt.store().credential_backend();
    ["a.json", "b.json"]
        .map(|name| db.read(&db.auth_dir().join(name)).unwrap())
        .to_vec()
}

async fn send(
    served: &Served,
    (method, path): (&str, &str),
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {KEY}"))
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::from(body.to_owned())).unwrap();
    let response = served.app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let body: Bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, headers, serde_json::from_slice(&body).unwrap_or_default())
}

/// A write without its precondition, with a malformed one or with a stale one is refused, and
/// no document, record or name is changed. A batch is refused as a whole.
#[tokio::test]
async fn a_refused_write_changes_nothing() {
    let served = seeded(KEY);
    let store = served.state.rt.store();
    let revisions = || store.snapshot().iter().map(|c| c.revision).collect::<Vec<_>>();
    let before = revisions();
    let zeros = "0".repeat(64);
    let (stale, own, other) = (
        format!("\"{zeros}\""),
        format!("\"{}\"", hash_of(A)),
        format!("\"{}\"", hash_of(B)),
    );
    let weak = format!("W/{own}");
    let both = format!("{own}, {other}");
    let upload = "/admin/v0/credentials?name=a.json";
    let note = r#"{"note":"x"}"#;
    let toggle = r#"{"disabled":true}"#;
    for (method, path, body) in [
        ("PATCH", ONE, note),
        ("PATCH", ONE, toggle),
        ("DELETE", ONE, ""),
        ("POST", upload, r#"{"type":"claude","access_token":"fake-new"}"#),
    ] {
        for (condition, expected) in [
            (vec![], 428),
            (vec![("if-match", "*")], 428),
            (vec![("if-match", stale.as_str())], 412),
            (vec![("if-match", other.as_str())], 412),
            (vec![("if-match", weak.as_str())], 400),
            (vec![("if-match", both.as_str())], 400),
            (vec![("if-match", own.as_str()), ("if-match", other.as_str())], 400),
        ] {
            let (status, _, _) = send(&served, (method, path), &condition, body).await;
            assert_eq!(status, expected, "{method} {path} {condition:?} {body}");
        }
    }
    let new = [("if-none-match", "*")];
    let (status, _, _) = send(&served, ("POST", upload), &new, r#"{"type":"claude"}"#).await;
    assert_eq!(status, 412, "a stored name is not new");
    let two = |second: Value| json!({"deletions": [{"id": "a.json", "document_hash": hash_of(A)}, second]});
    for (second, expected) in [
        (json!({"id": "b.json"}), 428),
        (json!({"id": "b.json", "document_hash": zeros}), 412),
        (json!({"id": "gone.json", "document_hash": zeros}), 412),
        (json!({"id": "b.json", "document_hash": "x"}), 400),
        (json!({"id": "a.json", "document_hash": hash_of(A)}), 400),
        (json!({"id": "../b.json", "document_hash": hash_of(B)}), 404),
        (json!({"all": true}), 400),
    ] {
        let body = two(second).to_string();
        let (status, _, _) = send(&served, ("POST", "/admin/v0/credentials/batch"), &[], &body).await;
        assert_eq!(status, expected, "{body}");
    }
    assert_eq!(stored(&served), [Some(A.into()), Some(B.into())]);
    assert_eq!(revisions(), before);
}

#[tokio::test]
async fn credential_writes_refuse_a_non_boolean_siwc_flag() {
    use base64::Engine as _;

    let served = seeded(KEY);
    let tag = format!("\"{}\"", hash_of(A));
    for flag in [json!("true"), json!(1)] {
        let doc = json!({"type": "codex", "use_siwc": flag}).to_string();
        let data = base64::engine::general_purpose::STANDARD.encode(&doc);
        let batch = json!({"documents": [{"name": "a.json", "data": data, "if_match": hash_of(A)}]});
        for (route, headers, body) in [
            (
                "/admin/v0/credentials?name=a.json",
                &[("if-match", tag.as_str())][..],
                doc,
            ),
            ("/admin/v0/credential-sources/batch", &[][..], batch.to_string()),
        ] {
            let (status, _, error) = send(&served, ("POST", route), headers, &body).await;
            assert_eq!(status, 400, "{route}: {error}");
            assert_eq!(error["errors"][0]["code"], "invalid_credential");
        }
    }
    assert_eq!(stored(&served), [Some(A.into()), Some(B.into())]);
}

/// The hash of one answer is the precondition of the next write.
#[tokio::test]
async fn the_hash_of_an_answer_carries_the_next_write() {
    let served = seeded(KEY);
    let (status, headers, shown) = send(&served, ("GET", ONE), &[], "").await;
    assert_eq!((status, &shown["document_hash"]), (200, &json!(hash_of(A))));
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(etag, format!("\"{}\"", hash_of(A)));
    let match_it = [("if-match", etag.as_str())];
    let (status, headers, shown) = send(&served, ("PATCH", ONE), &match_it, r#"{"note":"x"}"#).await;
    assert_eq!((status, &shown["note"]), (200, &json!("x")));
    let (status, _, _) = send(&served, ("DELETE", ONE), &match_it, "").await;
    assert_eq!(status, 412, "the edit made the first hash stale");
    let etag = headers[header::ETAG].to_str().unwrap();
    let (_, downloaded, _) = send(&served, ("GET", &format!("{ONE}/download")), &[], "").await;
    assert_eq!(downloaded[header::ETAG], etag);
    let (status, _, _) = send(&served, ("DELETE", ONE), &[("if-match", etag)], "").await;
    assert_eq!(status, 204);
    assert_eq!(stored(&served), [None, Some(B.into())]);
    assert_eq!(send(&served, ("GET", ONE), &[], "").await.0, 404);
}

/// An id is one percent-encoded segment. One that is not loaded is a file name of the
/// credential directory, so no request reaches another file.
#[tokio::test]
async fn an_id_names_a_file_of_the_directory_and_no_other() {
    let name = "账号 a+b%41&c=d#e.json";
    let served = with(KEY, &[(name, A)]);
    let dir = served.state.rt.store().credential_backend().auth_dir();
    std::fs::write(dir.join("../outside.json"), "{}").unwrap();
    let segment: String = name.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let path = format!("/admin/v0/credentials/{segment}");
    let (status, _, shown) = send(&served, ("GET", &path), &[], "").await;
    assert_eq!((status, &shown["id"]), (200, &json!(name)));
    let (status, headers, _) = send(&served, ("GET", &format!("{path}/download")), &[], "").await;
    assert_eq!(status, 200);
    let named = format!("attachment; filename=\"{name}\"");
    assert_eq!(headers[header::CONTENT_DISPOSITION].as_bytes(), named.as_bytes());
    let hash = format!("\"{}\"", hash_of("{}"));
    let absolute = dir.join("../outside.json").display().to_string().replace('/', "%2F");
    for id in [
        "..%2Foutside.json",
        "..%5Coutside.json",
        "%2e%2e%2foutside.json",
        &absolute,
    ] {
        let path = format!("/admin/v0/credentials/{id}");
        assert_eq!(send(&served, ("GET", &path), &[], "").await.0, 404, "{id}");
        let download = format!("{path}/download");
        assert_eq!(send(&served, ("GET", &download), &[], "").await.0, 404, "{id}");
        let (status, _, _) = send(&served, ("DELETE", &path), &[("if-match", &hash)], "").await;
        assert_eq!(status, 404, "{id}");
    }
    assert!(dir.join("../outside.json").exists());
}

#[tokio::test]
async fn a_list_is_cut_filtered_and_continued() {
    let served = with(KEY, &[("B.json", B), ("a.json", A), ("c&d.json", A)]);
    let ids = |page: &Value| -> Vec<String> {
        let rows = page["credentials"].as_array().unwrap().iter();
        rows.map(|row| row["id"].as_str().unwrap().to_owned()).collect()
    };
    let list = "/admin/v0/credentials";
    let (_, _, all) = send(&served, ("GET", list), &[], "").await;
    assert_eq!(
        (ids(&all), &all["links"]),
        (vec!["a.json".into(), "B.json".into(), "c&d.json".into()], &json!([]))
    );
    let (_, _, first) = send(&served, ("GET", &format!("{list}?limit=2")), &[], "").await;
    assert_eq!(ids(&first), ["a.json", "B.json"]);
    assert_eq!(
        first["links"],
        json!([{"rel": "next", "href": "?limit=2&marker=B.json"}])
    );
    let next = format!("{list}{}", first["links"][0]["href"].as_str().unwrap());
    let (_, _, second) = send(&served, ("GET", &next), &[], "").await;
    assert_eq!((ids(&second), &second["links"]), (vec!["c&d.json".into()], &json!([])));
    let (_, _, named) = send(&served, ("GET", &format!("{list}?name=c%26d.json")), &[], "").await;
    assert_eq!(ids(&named), ["c&d.json"]);
    for query in [
        "limit=0",
        "limit=1001",
        "limit=x",
        "page=1",
        "include_delete_version=true",
    ] {
        let (status, _, _) = send(&served, ("GET", &format!("{list}?{query}")), &[], "").await;
        assert_eq!(status, 400, "{query}");
    }
}

/// Only the download has the tokens, and no answer quotes a refused document.
#[tokio::test]
async fn only_the_download_holds_a_secret() {
    let served = seeded(KEY);
    let own = format!("\"{}\"", hash_of(A));
    let matching = [("if-match", own.as_str())];
    let new = [("if-none-match", "*")];
    let upload = "/admin/v0/credentials?name=new.json";
    let one = |tail: &str| format!("{ONE}{tail}");
    for (method, path, headers, body, want) in [
        ("GET", "/admin/v0/credentials".to_owned(), &[][..], "", 200),
        ("GET", one(""), &[], "", 200),
        ("GET", one("/models"), &[], "", 200),
        ("POST", upload.to_owned(), &new, r#""fake-refused""#, 400),
        (
            "POST",
            upload.to_owned(),
            &new,
            r#"{"type":"claude","weight":"fake-refused"}"#,
            400,
        ),
        ("PATCH", one(""), &matching, r#"{"weight":"fake-refused"}"#, 400),
        ("PATCH", one(""), &matching, r#"{"note":"x"} {}"#, 400),
        ("PATCH", one(""), &matching, r#"{"access_token":"fake-edited"}"#, 200),
        ("POST", one("/refresh"), &[], "", 200),
        ("POST", "/admin/v0/credentials/b.json/refresh".to_owned(), &[], "", 502),
    ] {
        let (status, _, answer) = send(&served, (method, &path), headers, body).await;
        assert_eq!(status, want, "{method} {path} {body}: {answer}");
        assert!(!answer.to_string().contains("fake-"), "{method} {path}: {answer}");
    }
    let (_, _, document) = send(&served, ("GET", &one("/download")), &[], "").await;
    assert_eq!(document["access_token"], "fake-edited");
}

fn disabled(served: &Served) -> Vec<(String, bool)> {
    let all = served.state.rt.store().snapshot();
    let mut all: Vec<_> = all.iter().map(|c| (c.id.clone(), c.disabled)).collect();
    all.sort();
    all
}

/// One stale hash leaves every credential of the batch as it is, with and without a document.
#[tokio::test]
async fn a_batch_switches_every_credential_or_none() {
    let served = seeded(KEY);
    let store = served.state.rt.store();
    assert!(store.add_runtime(ck_provider::credential::Credential::relay_session("relay")));
    let (_, _, relay) = send(&served, ("GET", "/admin/v0/credentials/relay"), &[], "").await;
    let item = |id: &str, hash: &str| json!({"id": id, "document_hash": hash, "disabled": true});
    let (a, b) = (item("a.json", &hash_of(A)), item("b.json", &hash_of(B)));
    let relay = item("relay", relay["document_hash"].as_str().unwrap());
    let zeros = "0".repeat(64);
    let before = disabled(&served);
    for (updates, expected) in [
        (json!([a, relay, item("b.json", &zeros)]), 412),
        (json!([a, b, item("relay", &zeros)]), 412),
        (json!([a, relay, item("gone.json", &zeros)]), 404),
        (json!([a, {"id": "b.json", "disabled": true}]), 428),
        (json!([a, a]), 400),
    ] {
        let body = json!({"updates": updates}).to_string();
        let (status, _, _) = send(&served, ("POST", "/admin/v0/credentials/batch"), &[], &body).await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(stored(&served), [Some(A.into()), Some(B.into())], "{body}");
        assert_eq!(disabled(&served), before, "{body}");
    }
    let mixed = json!({"updates": [a], "deletions": [{"id": "b.json", "document_hash": hash_of(B)}]});
    let batch = ("POST", "/admin/v0/credentials/batch");
    assert_eq!(send(&served, batch, &[], &mixed.to_string()).await.0, 400);
    let body = json!({"updates": [a, b, relay]}).to_string();
    let (status, _, answer) = send(&served, batch, &[], &body).await;
    assert_eq!((status, answer), (200, json!({"deleted": 0, "updated": 3})));
    assert!(disabled(&served).iter().all(|(_, disabled)| *disabled));
    let documents = stored(&served);
    for (document, before) in documents.iter().zip([A, B]) {
        let mut want: Value = serde_json::from_str(before).unwrap();
        want["disabled"] = json!(true);
        let document: Value = serde_json::from_slice(document.as_ref().unwrap()).unwrap();
        assert!(document == want, "the switch changes nothing but the flag");
    }
}

/// Two files of one name cannot both be stored, so neither is.
#[tokio::test]
async fn an_upload_names_each_file_once() {
    let served = seeded(KEY);
    let part = |token: &str| {
        format!(
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"new.json\"\r\n\r\n\
             {{\"type\":\"claude\",\"access_token\":\"{token}\"}}\r\n"
        )
    };
    let form = format!("{}{}--b--\r\n", part("fake-one"), part("fake-two"));
    let headers = [
        ("if-none-match", "*"),
        ("content-type", "multipart/form-data; boundary=b"),
    ];
    let (status, _, answer) = send(&served, ("POST", "/admin/v0/credentials"), &headers, &form).await;
    assert_eq!(
        (status, &answer["errors"][0]["code"]),
        (400, &json!("invalid_credential"))
    );
    assert_eq!(
        send(&served, ("GET", "/admin/v0/credentials/new.json"), &[], "")
            .await
            .0,
        404
    );
}

/// A disabled credential without its working copy is not listed; a refused deletion does not
/// bring the copy back.
#[tokio::test]
async fn a_refused_deletion_restores_no_working_copy() {
    let off = A.replace("false", "true");
    let served = with(KEY, &[("a.json", &off)]);
    let copy = served.state.rt.store().credential_backend().auth_dir().join("a.json");
    std::fs::remove_file(&copy).unwrap();
    let stale = format!("\"{}\"", "0".repeat(64));
    let (status, _, _) = send(&served, ("DELETE", ONE), &[("if-match", &stale)], "").await;
    assert_eq!(status, 412);
    assert!(!copy.exists());
    let (_, _, list) = send(&served, ("GET", "/admin/v0/credentials"), &[], "").await;
    assert_eq!(list["credentials"], json!([]));
    let own = format!("\"{}\"", hash_of(&off));
    assert_eq!(send(&served, ("DELETE", ONE), &[("if-match", &own)], "").await.0, 204);
}

/// Another writer edits the credential as soon as a write has published it, before that write
/// answers. The answer is still what the write itself stored.
#[tokio::test]
async fn a_write_answers_with_what_it_stored() {
    for (method, path, body) in [
        ("PATCH", ONE, r#"{"priority":3}"#),
        ("PATCH", ONE, r#"{"disabled":true}"#),
        ("POST", "/admin/v0/credentials/a.json/refresh", ""),
    ] {
        let served = seeded(KEY);
        let state = served.state.clone();
        let mut published = state.rt.store().subscribe();
        let later = tokio::spawn(async move {
            published.changed().await.unwrap();
            let store = state.rt.store();
            let current = store.get("a.json").unwrap();
            let db = store.credential_backend();
            let stored = db.read(&db.auth_dir().join("a.json")).unwrap().unwrap();
            let mut edit = ck_provider::credential::MetadataPatch::default();
            edit.set.insert("note".into(), "later".into());
            store.apply_patch("a.json", current.revision, &edit).unwrap();
            format!("{:x}", Sha256::digest(stored))
        });
        // A task of its own, so that it runs after the other writer, which wakes first.
        let request = tokio::spawn(async move {
            let own = format!("\"{}\"", hash_of(A));
            send(&served, (method, path), &[("if-match", &own)], body).await
        });
        let (status, headers, answer) = request.await.unwrap();
        let hash = later.await.unwrap();
        assert_eq!((status, &answer["note"]), (200, &Value::Null), "{method} {body}");
        assert_eq!(answer["document_hash"], json!(hash), "{method} {body}");
        assert_eq!(headers[header::ETAG], format!("\"{hash}\""), "{method} {body}");
    }
}

#[tokio::test]
async fn credential_times_distinguish_a_document_from_a_runtime_credential() {
    use std::time::{Duration, Instant, SystemTime};
    let served = seeded(KEY);
    let rt = &served.state.rt;
    let now = SystemTime::now();
    let record = ck_quota::upstream::Record {
        next_retry_after: Some(now + Duration::from_secs(600)),
        ..Default::default()
    };
    rt.control
        .selector()
        .upstream()
        .restore("a.json", &record, Instant::now(), now);
    let (_, _, file) = send(&served, ("GET", ONE), &[], "").await;
    assert_eq!(file["provider"], "claude");
    for field in ["type", "modtime", "created_at"] {
        assert!(file.get(field).is_none(), "{field}");
    }
    assert!(file["updated_at"].as_str().unwrap().ends_with('Z'));
    let retry = file["next_retry_after"].as_str().unwrap();
    assert!(retry.ends_with('Z'));
    assert_eq!(retry, file["cooldowns"][0]["retry_at"]);
    chrono::DateTime::parse_from_rfc3339(retry).unwrap();
    assert!(
        rt.store()
            .add_runtime(ck_provider::credential::Credential::relay_session("relay"))
    );
    let (_, _, relay) = send(&served, ("GET", "/admin/v0/credentials/relay"), &[], "").await;
    assert!(relay["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(relay["created_at"], relay["updated_at"]);
    assert!(relay.get("modtime").is_none());
}

#[tokio::test]
async fn credential_windows_have_consecutive_utc_starts() {
    let served = seeded(KEY);
    let (_, _, file) = send(&served, ("GET", ONE), &[], "").await;
    let recent = file["recent_requests"].as_array().unwrap();
    assert_eq!(recent.len(), 20);
    let mut previous = None;
    for window in recent {
        assert!(window.get("time").is_none());
        let start = window["start"].as_str().unwrap();
        assert!(start.ends_with('Z'));
        let seconds = chrono::DateTime::parse_from_rfc3339(start).unwrap().timestamp();
        assert_eq!(seconds % 600, 0);
        if let Some(before) = previous {
            assert_eq!(seconds - before, 600);
        }
        previous = Some(seconds);
    }
}

#[tokio::test]
async fn an_entirely_refused_form_answers_with_the_first_error() {
    let served = seeded(KEY);
    let form = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"bad.txt\"\r\n\r\n{}\r\n\
        --b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"bad.json\"\r\n\r\n[]\r\n--b--\r\n";
    let headers = [
        ("if-none-match", "*"),
        ("content-type", "multipart/form-data; boundary=b"),
    ];
    let (status, _, answer) = send(&served, ("POST", "/admin/v0/credentials"), &headers, form).await;
    assert_eq!(status, 400);
    let error = &answer["errors"][0];
    assert_eq!(error["code"], "invalid_credential");
    assert_eq!(error["detail"], "file must be .json");
    assert_eq!(
        served.state.rt.store().credential_backend().documents().unwrap().len(),
        2
    );
}

#[tokio::test]
async fn all_deletions_wait_for_refresh_and_recheck_every_hash() {
    enum Refresh {
        Unchanged,
        Changed,
        Shutdown,
    }

    let hash = hash_of(A);
    let tag = format!("\"{hash}\"");
    let batch = json!({"deletions": [
        {"id":"b.json", "document_hash":hash_of(B)}, {"id":"a.json", "document_hash":hash}
    ]})
    .to_string();
    let sources = json!({"deletions": [
        {"name":"b.json", "if_match":hash_of(B)}, {"name":"a.json", "if_match":hash}
    ]})
    .to_string();
    for (method, route, headers, data, success) in [
        ("DELETE", ONE, &[("if-match", tag.as_str())][..], "", 204),
        ("POST", "/admin/v0/credentials/batch", &[], batch.as_str(), 200),
        ("POST", "/admin/v0/credential-sources/batch", &[], sources.as_str(), 200),
    ] {
        for refresh in [Refresh::Unchanged, Refresh::Changed, Refresh::Shutdown] {
            let served = seeded(KEY);
            let db = served.state.rt.store().credential_backend();
            let path = db.auth_dir().join("a.json");
            let held = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
            let deletion = send(&served, (method, route), headers, data);
            tokio::pin!(deletion);
            tokio::select! {
                answer = &mut deletion => panic!("{route} answered without waiting: {answer:?}"),
                () = crate::runtime::credential_store::refresh::lock_waited(&path) => {}
            }
            assert!(served.state.disk.try_lock().is_ok());
            assert_eq!(stored(&served), [Some(A.into()), Some(B.into())]);
            let (expected_status, expected_docs, held_during_shutdown) = match refresh {
                Refresh::Unchanged => {
                    drop(held);
                    (success, [None, (method == "DELETE").then(|| B.into())], None)
                }
                Refresh::Changed => {
                    let refreshed = A.replace("fake-a", "fake-new").into_bytes();
                    db.save(&path, &refreshed).unwrap();
                    drop(held);
                    (412, [Some(refreshed), Some(B.into())], None)
                }
                Refresh::Shutdown => {
                    served.state.rt.begin_credential_shutdown();
                    (409, [Some(A.into()), Some(B.into())], Some(held))
                }
            };
            let (status, headers, body) = tokio::time::timeout(std::time::Duration::from_secs(5), deletion)
                .await
                .expect("the deletion finishes after the refresh releases the lock or shutdown starts");
            assert_eq!(status, expected_status, "{route}: {body}");
            if status == 409 {
                assert_eq!(body["errors"][0]["code"], "credential_busy");
                assert_eq!(
                    body["errors"][0]["request_id"],
                    headers["x-request-id"].to_str().unwrap()
                );
            }
            assert_eq!(stored(&served), expected_docs, "{route}");
            drop(held_during_shutdown);
        }
    }
}

#[tokio::test]
async fn multipart_limit_refuses_even_a_complete_form_prefix() {
    let form = concat!(
        "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"new.json\"\r\n\r\n",
        r#"{"type":"claude","access_token":"fake-new"}"#,
        "\r\n--b--\r\n"
    );
    let config = format!("server: {{max-request-body-bytes: {}}}\n", form.len());
    let served = served_with(
        &config,
        Options {
            management_password: Some(KEY.into()),
            ..Options::default()
        },
        |_| {},
    );
    let app = crate::routes::http_service(&served.state.rt, served.state.clone());
    for path in ["/admin/v0/credentials", "/admin/v0/credentials/imports"] {
        let request = Request::post(path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {KEY}"))
            .header("content-type", "multipart/form-data; boundary=b")
            .header("if-none-match", "*")
            .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))))
            .body(Body::from_stream(futures_util::stream::iter(
                [form, "overflow"].map(Ok::<_, std::io::Error>),
            )))
            .unwrap();
        let answer = app.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), 413, "{path}");
        let bytes = axum::body::to_bytes(answer.into_body(), 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], "body_too_large");
    }
    assert!(
        served
            .state
            .rt
            .store()
            .credential_backend()
            .documents()
            .unwrap()
            .is_empty()
    );
}
