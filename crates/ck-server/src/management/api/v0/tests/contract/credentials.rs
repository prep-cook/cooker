//! The cases of the credential operations.

use super::super::credentials::account_test::{GOOGLE_OK, MODEL, TEST, google};
use super::super::credentials::refresh::renewal_example;
use super::super::credentials::{A, B, hash_of, seeded, with};
use super::*;

const ALL: &str = "/admin/v0/credentials";
const ONE: &str = "/admin/v0/credentials/a.json";
const NEW: &str = "/admin/v0/credentials?name=new.json";
const NONE: &str = "/admin/v0/credentials/none.json";
const BATCH: &str = "/admin/v0/credentials/batch";
const DEFINITIONS: &str = "/admin/v0/models/definitions?channel=example";
const DOCUMENT: &str = r#"{"type":"claude","access_token":"fake-new"}"#;
/// No stored document has this hash.
const STALE: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The two seeded credentials.
fn plain() -> BoxFuture<'static, Served> {
    async { seeded(KEY) }.boxed()
}

/// [`plain`], for a request with one more header.
fn sending(name: header::HeaderName, value: &str) -> BoxFuture<'static, Served> {
    let value = value.to_owned();
    async move {
        let mut served = seeded(KEY);
        served.headers.push((name, value));
        served
    }
    .boxed()
}

/// [`plain`], for a request that names the document stored as `a.json`.
fn matching() -> BoxFuture<'static, Served> {
    sending(header::IF_MATCH, &format!("\"{}\"", hash_of(A)))
}

fn stale() -> BoxFuture<'static, Served> {
    sending(header::IF_MATCH, &format!("\"{STALE}\""))
}

fn new() -> BoxFuture<'static, Served> {
    sending(header::IF_NONE_MATCH, "*")
}

/// `served` with a directory where the working copy of `file` belongs, so the store cannot
/// write or remove it.
pub(super) async fn blocked(served: BoxFuture<'static, Served>, file: &str) -> Served {
    let served = served.await;
    let path = served.state.rt.store().credential_backend().auth_dir().join(file);
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(path.join("held")).unwrap();
    served
}

/// Shutdown ends the wait while a refresh still holds the document.
async fn locked() -> Served {
    let mut served = matching().await;
    let path = served.state.rt.store().credential_backend().auth_dir().join("a.json");
    served.held = Some(ck_provider::codex_siwc_bind::lock_file(&path).unwrap());
    served.state.rt.begin_credential_shutdown();
    served
}

const fn case(
    operation: &'static str,
    status: u16,
    path: &'static str,
    body: &'static str,
    setup: fn() -> BoxFuture<'static, Served>,
) -> Case {
    Case {
        operation,
        status,
        path,
        body,
        setup,
    }
}

const FORM: &str = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"new.json\"\r\n\r\n\
    {\"type\":\"claude\",\"access_token\":\"fake-new\"}\r\n\
    --b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"new.txt\"\r\n\r\n{}\r\n--b--\r\n";

fn form() -> BoxFuture<'static, Served> {
    async {
        let mut served = new().await;
        let form = "multipart/form-data; boundary=b".to_owned();
        served.headers.push((header::CONTENT_TYPE, form));
        served
    }
    .boxed()
}

async fn answering() -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(|| async { ([(header::CONTENT_TYPE, "application/json")], GOOGLE_OK) });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    google(&base, false)
}

/// One deletion, whose hash is that of `a.json` ([`A`]).
const DELETION: &str = r#"{"deletions":[{"id":"a.json","document_hash":"8a3c9dfab6450ecbb19f0c2708f9b2602c2fa310b7a7e836bb9caeccdb753e9b"}]}"#;

pub(super) const CREDENTIALS: &[Case] = &[
    case("testCredential", 200, TEST, MODEL, || answering().boxed()),
    case("testCredential", 400, TEST, r#"{"model":"not-served"}"#, plain),
    case("testCredential", 404, "/admin/v0/credentials/none.json/test", "", plain),
    case("testCredential", 409, TEST, "", || {
        async { google("http://127.0.0.1:1", true) }.boxed()
    }),
    case("listCredentials", 200, ALL, "", plain),
    case("listCredentials", 400, "/admin/v0/credentials?limit=0", "", plain),
    case("uploadCredentials", 200, NEW, DOCUMENT, new),
    case("uploadCredentials", 207, ALL, FORM, form),
    case("uploadCredentials", 400, NEW, "[]", new),
    case(
        "uploadCredentials",
        412,
        "/admin/v0/credentials?name=a.json",
        DOCUMENT,
        new,
    ),
    case("uploadCredentials", 428, NEW, DOCUMENT, plain),
    case("uploadCredentials", 500, NEW, DOCUMENT, || {
        blocked(new(), "new.json").boxed()
    }),
    case("getCredential", 200, ONE, "", plain),
    case("getCredential", 404, NONE, "", plain),
    case(
        "updateCredential",
        200,
        ONE,
        r#"{"note":"spare","priority":3,"prefix":"team","proxy_url":"http://team%40work:fake-pass@localhost:9011","excluded_models":["small*"],"headers":{"X-Team":"example"}}"#,
        matching,
    ),
    case("updateCredential", 400, ONE, r#"{"excluded_models":[1]}"#, matching),
    case("updateCredential", 404, NONE, r#"{"note":"spare"}"#, matching),
    case("updateCredential", 412, ONE, r#"{"note":"spare"}"#, stale),
    case("updateCredential", 428, ONE, r#"{"note":"spare"}"#, plain),
    case("updateCredential", 500, ONE, r#"{"note":"spare"}"#, || {
        blocked(matching(), "a.json").boxed()
    }),
    case("deleteCredential", 204, ONE, "", matching),
    case("deleteCredential", 400, ONE, "", || sending(header::IF_MATCH, "a.json")),
    case("deleteCredential", 404, NONE, "", matching),
    case("deleteCredential", 409, ONE, "", || locked().boxed()),
    case("deleteCredential", 412, ONE, "", stale),
    case("deleteCredential", 428, ONE, "", plain),
    case("deleteCredential", 500, ONE, "", || {
        blocked(matching(), "a.json").boxed()
    }),
    case(
        "listCredentialModels",
        200,
        "/admin/v0/credentials/a.json/models?limit=2",
        "",
        || {
            async {
                let login = r#"{"type":"claude","access_token":"fake-a","excluded_models":["*haiku*"]}"#;
                with(KEY, &[("a.json", login)])
            }
            .boxed()
        },
    ),
    case(
        "listCredentialModels",
        400,
        "/admin/v0/credentials/a.json/models?page=1",
        "",
        plain,
    ),
    case(
        "listCredentialModels",
        404,
        "/admin/v0/credentials/none.json/models",
        "",
        plain,
    ),
    case(
        "downloadCredential",
        200,
        "/admin/v0/credentials/a.json/download",
        "",
        plain,
    ),
    case(
        "downloadCredential",
        404,
        "/admin/v0/credentials/none.json/download",
        "",
        plain,
    ),
    case(
        "refreshCredential",
        200,
        "/admin/v0/credentials/a.json/refresh",
        "",
        || renewal_example(true).boxed(),
    ),
    case(
        "refreshCredential",
        404,
        "/admin/v0/credentials/none.json/refresh",
        "",
        plain,
    ),
    case(
        "refreshCredential",
        409,
        "/admin/v0/credentials/a.json/refresh",
        "",
        plain,
    ),
    case(
        "refreshCredential",
        502,
        "/admin/v0/credentials/a.json/refresh",
        "",
        || renewal_example(false).boxed(),
    ),
    case(
        "resetCredentialCooldown",
        200,
        "/admin/v0/credentials/b.json/cooldown/reset",
        "",
        plain,
    ),
    case(
        "resetCredentialCooldown",
        404,
        "/admin/v0/credentials/none.json/cooldown/reset",
        "",
        plain,
    ),
    case("batchCredentials", 200, BATCH, DELETION, plain),
    case("batchCredentials", 400, BATCH, r#"{"deletions":[]}"#, plain),
    case(
        "batchCredentials",
        404,
        BATCH,
        r#"{"deletions":[{"id":"../a.json","document_hash":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
        plain,
    ),
    case("batchCredentials", 409, BATCH, DELETION, || locked().boxed()),
    case(
        "batchCredentials",
        412,
        BATCH,
        r#"{"deletions":[{"id":"a.json","document_hash":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
        plain,
    ),
    case(
        "batchCredentials",
        428,
        BATCH,
        r#"{"deletions":[{"id":"a.json"}]}"#,
        plain,
    ),
    case("batchCredentials", 500, BATCH, DELETION, || {
        blocked(plain(), "a.json").boxed()
    }),
    case(
        "listModelDefinitions",
        200,
        "/admin/v0/models/definitions?channel=kimi&limit=1",
        "",
        plain,
    ),
    case("listModelDefinitions", 400, DEFINITIONS, "", plain),
];

/// Listed statuses that no case produces.
pub(super) const EXEMPT: &[Exemption] = &[
    (
        "updateCredential",
        409,
        "needs a credential that changes sixteen times during one edit",
    ),
    ("downloadCredential", 500, "needs a store that cannot be read"),
];

/// The hash in [`DELETION`] is that of the seeded document.
#[test]
fn the_deletion_names_the_seeded_document() {
    assert!(DELETION.contains(&hash_of(A)), "{}", hash_of(A));
    assert_ne!(A, B);
}
