//! The cases of `/admin/v0/config` and `/admin/v0/credential-sources`.

use super::*;
use crate::store::config_store::Op;
use crate::store::credential_store::CredentialDb;

const KINDS: &str = "/admin/v0/config/resources/client-key";
const ONE: &str = "/admin/v0/config/resources/client-key/one";
const APPLY: &str = "/admin/v0/config/apply";
const RESTORE: &str = "/admin/v0/config/revisions/2/restore";
/// To the revision before the client key, which therefore changes what is stored.
const RESTORE_FIRST: &str = "/admin/v0/config/revisions/1/restore";
const IMPORT: &str = "/admin/v0/config/import";
const BATCH: &str = "/admin/v0/credential-sources/batch";

const PUT_KEY: &str = r#"{"spec":{"key":"contract-client-key"}}"#;
const BAD_KEY: &str = r#"{"spec":{"key":""}}"#;
const OTHER_KEY: &str = r#"{"spec":{"key":"contract-client-key-two"}}"#;
const TWO: &str = "/admin/v0/config/resources/client-key/two";
const APPLY_TWICE: &str =
    r#"{"ops":[{"op":"put","kind":"client-key","id":"two","spec":{"key":"contract-client-key"}}]}"#;
const PATCH_TAKEN: &str = r#"{"key":"contract-client-key-two"}"#;
const FILE_TWICE: &str = "access:\n  api-keys: [contract-client-key-two, contract-client-key-two]\n";
const PATCH_KEY: &str = r#"{"key":"contract-client-key-two"}"#;
const EMPTY_PATCH: &str = r#"{"key":null}"#;
const NO_OPS: &str = r#"{"ops":[]}"#;
const APPLY_KEY: &str =
    r#"{"ops":[{"op":"put","kind":"client-key","id":"two","spec":{"key":"contract-client-key-two"}}]}"#;
const APPLY_BAD: &str = r#"{"ops":[{"op":"put","kind":"client-key","id":"two","spec":{"key":""}}]}"#;
const APPLY_UNKNOWN: &str = r#"{"ops":[{"op":"delete","kind":"client-key","id":"missing"}]}"#;
const CONFIG_FILE: &str = "config-version: 8\n";

macro_rules! eight {
    ($text:expr) => {
        concat!($text, $text, $text, $text, $text, $text, $text, $text)
    };
}
/// A delete whose note is one byte over the 4096 a revision keeps.
const LONG_NOTE: &str = concat!(
    "/admin/v0/config/resources/client-key/one?message=",
    eight!(eight!(eight!(eight!("a")))),
    "a"
);

const DOCUMENT: &[u8] = br#"{"type":"claude","access_token":"contract-fixture"}"#;
/// [`DOCUMENT`] in base64, written as new.
const WRITE: &str = r#"{"documents":[{"name":"claude-contract.json","data":"eyJ0eXBlIjoiY2xhdWRlIiwiYWNjZXNzX3Rva2VuIjoiY29udHJhY3QtZml4dHVyZSJ9","if_none_match":true}]}"#;
const DELETE_STALE: &str = r#"{"deletions":[{"name":"claude-contract.json","if_match":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#;
const DELETE_UNNAMED: &str = r#"{"deletions":[{"name":"claude-contract.json"}]}"#;

fn fresh() -> Served {
    served(KEY, "http://127.0.0.1:1/latest", true)
}

fn commit(server: &Served, op: Op) {
    (server.state)
        .commit_with(|store| store.commit_if(&[op], "test", "", false, None))
        .expect("the fixture commits");
}

/// A server whose client key `one` was stored as revision 2.
fn seeded() -> Served {
    keyed_one(fresh())
}

fn keyed_one(server: Served) -> Served {
    let put = Op::Put {
        kind: "client-key".into(),
        id: "one".into(),
        spec: json!({"key": "contract-client-key"}),
        ord: None,
        description: None,
        if_rev: None,
        if_absent: true,
    };
    commit(&server, put);
    server
}

/// `server` with `If-Match` naming its global revision less `behind`. The key of
/// [`seeded`] has that revision too.
fn matching(mut server: Served, behind: u64) -> Served {
    let (rev, _) = server.state.config.snapshot();
    server.headers.push((header::IF_MATCH, format!("\"{}\"", rev - behind)));
    server
}

/// [`seeded`] with a second client key, the request naming the first one's revision.
fn paired() -> BoxFuture<'static, Served> {
    async {
        let mut server = seeded();
        let put = Op::Put {
            kind: "client-key".into(),
            id: "two".into(),
            spec: json!({"key": "contract-client-key-two"}),
            ord: None,
            description: None,
            if_rev: None,
            if_absent: true,
        };
        commit(&server, put);
        server.headers.push((header::IF_MATCH, "\"2\"".to_owned()));
        server
    }
    .boxed()
}

/// `server` sending a body of `media`; the first `Content-Type` of a request counts.
fn typed(mut server: Served, media: &str) -> Served {
    server.headers.push((header::CONTENT_TYPE, media.to_owned()));
    server
}

fn keyed() -> BoxFuture<'static, Served> {
    async { seeded() }.boxed()
}

fn with_auto_quota_off() -> BoxFuture<'static, Served> {
    async {
        let server = seeded();
        commit(
            &server,
            Op::Put {
                kind: "setting".into(),
                id: "oauth".into(),
                spec: json!({"auto-quota": false}),
                ord: None,
                description: None,
                if_rev: None,
                if_absent: true,
            },
        );
        server
    }
    .boxed()
}

fn current() -> BoxFuture<'static, Served> {
    async { matching(seeded(), 0) }.boxed()
}

fn stale() -> BoxFuture<'static, Served> {
    async { matching(seeded(), 1) }.boxed()
}

fn as_new() -> BoxFuture<'static, Served> {
    async {
        let mut server = seeded();
        server.headers.push((header::IF_NONE_MATCH, "*".to_owned()));
        server
    }
    .boxed()
}

fn file() -> BoxFuture<'static, Served> {
    async { typed(seeded(), "application/yaml") }.boxed()
}

fn current_file() -> BoxFuture<'static, Served> {
    async { typed(matching(seeded(), 0), "application/yaml") }.boxed()
}

fn stale_file() -> BoxFuture<'static, Served> {
    async { typed(matching(seeded(), 1), "application/yaml") }.boxed()
}

fn current_image() -> BoxFuture<'static, Served> {
    async { typed(matching(seeded(), 0), "image/png") }.boxed()
}

/// The key of revision 2 deleted again, at revision 3: its secret is gone, so revision 2
/// cannot be restored.
fn unkeyed() -> BoxFuture<'static, Served> {
    async {
        let server = seeded();
        let delete = Op::Delete {
            kind: "client-key".into(),
            id: "one".into(),
            if_rev: None,
        };
        commit(&server, delete);
        matching(server, 0)
    }
    .boxed()
}

/// [`seeded`] on a database file that can no longer be written, so that every commit of
/// the configuration or of a credential fails.
fn unwritable() -> Served {
    let dir = Path::new("/var/tmp").join(format!("cooker-contract-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = Arc::new(crate::testing::config_store(&dir.join("test.db")).unwrap());
    store.import_yaml(CONFIG_FILE, "import", "").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(config, vec![], executors(), db);
    let mut server = keyed_one(served_on(rt, store, KEY, "http://127.0.0.1:1/latest", true));
    server.blocked = Some(crate::testing::block_checkpoint_install(server.state.config_store()));
    server
}

fn stuck() -> BoxFuture<'static, Served> {
    async { matching(unwritable(), 0) }.boxed()
}

fn stuck_file() -> BoxFuture<'static, Served> {
    async { typed(matching(unwritable(), 0), "application/yaml") }.boxed()
}

fn stuck_batch() -> BoxFuture<'static, Served> {
    async { unwritable() }.boxed()
}

/// A server that holds [`DOCUMENT`].
fn documented() -> BoxFuture<'static, Served> {
    async {
        let server = fresh();
        let db = server.state.rt.store().credential_backend();
        db.save(&db.auth_dir().join("claude-contract.json"), DOCUMENT).unwrap();
        server
    }
    .boxed()
}

fn busy_at_shutdown() -> BoxFuture<'static, Served> {
    async {
        let mut server = documented().await;
        let path = server
            .state
            .rt
            .store()
            .credential_backend()
            .auth_dir()
            .join("claude-contract.json");
        server.held = Some(ck_provider::codex_siwc_bind::lock_file(&path).unwrap());
        server.state.rt.begin_credential_shutdown();
        server
    }
    .boxed()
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

pub(super) const CONFIG: &[Case] = &[
    case("listConfigResources", 200, KINDS, "", keyed),
    case(
        "listConfigResources",
        400,
        "/admin/v0/config/resources/client-key?items=1",
        "",
        keyed,
    ),
    case(
        "listConfigResources",
        404,
        "/admin/v0/config/resources/nothing",
        "",
        keyed,
    ),
    case("getConfigResource", 200, ONE, "", keyed),
    case(
        "getConfigResource",
        400,
        "/admin/v0/config/resources/client-key/one?secrets=1",
        "",
        keyed,
    ),
    case(
        "getConfigResource",
        404,
        "/admin/v0/config/resources/client-key/missing",
        "",
        keyed,
    ),
    case("putConfigResource", 200, ONE, PUT_KEY, current),
    case("putConfigResource", 400, ONE, "{", current),
    case(
        "putConfigResource",
        404,
        "/admin/v0/config/resources/nothing/one",
        PUT_KEY,
        current,
    ),
    case("putConfigResource", 409, TWO, PUT_KEY, as_new),
    case("putConfigResource", 412, ONE, PUT_KEY, as_new),
    case("putConfigResource", 422, ONE, BAD_KEY, current),
    case("putConfigResource", 428, ONE, PUT_KEY, keyed),
    case("patchConfigResource", 200, ONE, PATCH_KEY, current),
    case("patchConfigResource", 400, ONE, "{", current),
    case(
        "patchConfigResource",
        404,
        "/admin/v0/config/resources/nothing/one",
        PATCH_KEY,
        current,
    ),
    case("patchConfigResource", 409, ONE, PATCH_TAKEN, paired),
    case("patchConfigResource", 412, ONE, PATCH_KEY, stale),
    case("patchConfigResource", 422, ONE, EMPTY_PATCH, current),
    case("patchConfigResource", 428, ONE, PATCH_KEY, keyed),
    case("deleteConfigResource", 200, ONE, "", current),
    case(
        "deleteConfigResource",
        400,
        "/admin/v0/config/resources/client-key/one?force=1",
        "",
        current,
    ),
    case(
        "deleteConfigResource",
        404,
        "/admin/v0/config/resources/nothing/one",
        "",
        current,
    ),
    case("deleteConfigResource", 412, ONE, "", stale),
    case("deleteConfigResource", 428, ONE, "", keyed),
    case("applyConfig", 200, APPLY, APPLY_KEY, current),
    case("applyConfig", 400, APPLY, "{", current),
    case("applyConfig", 400, APPLY, r#"{"ops":[],"dry_run":true}"#, current),
    case("applyConfig", 400, APPLY, r#"{"ops":[],"message":"draft"}"#, current),
    case("applyConfig", 404, APPLY, APPLY_UNKNOWN, current),
    case("applyConfig", 409, APPLY, APPLY_TWICE, current),
    case("applyConfig", 412, APPLY, NO_OPS, stale),
    case("applyConfig", 422, APPLY, APPLY_BAD, current),
    case("applyConfig", 428, APPLY, NO_OPS, keyed),
    case(
        "getEffectiveConfig",
        200,
        "/admin/v0/config/effective",
        "",
        with_auto_quota_off,
    ),
    case("exportConfig", 200, "/admin/v0/config/export", "", keyed),
    case("exportConfig", 400, "/admin/v0/config/export?secrets=1", "", keyed),
    case("importConfig", 200, IMPORT, CONFIG_FILE, current_file),
    case("importConfig", 400, IMPORT, "{", current),
    case("importConfig", 409, IMPORT, FILE_TWICE, current_file),
    case("importConfig", 412, IMPORT, CONFIG_FILE, stale_file),
    case("importConfig", 415, IMPORT, CONFIG_FILE, current_image),
    case("importConfig", 422, IMPORT, "[", current_file),
    case("importConfig", 428, IMPORT, CONFIG_FILE, file),
    case(
        "listConfigRevisions",
        200,
        "/admin/v0/config/revisions?limit=1",
        "",
        keyed,
    ),
    case(
        "listConfigRevisions",
        400,
        "/admin/v0/config/revisions?before=2",
        "",
        keyed,
    ),
    case("getConfigRevision", 200, "/admin/v0/config/revisions/2", "", keyed),
    case("getConfigRevision", 400, "/admin/v0/config/revisions/first", "", keyed),
    case("getConfigRevision", 404, "/admin/v0/config/revisions/999", "", keyed),
    case("restoreConfigRevision", 200, RESTORE, "", current),
    case(
        "restoreConfigRevision",
        400,
        "/admin/v0/config/revisions/first/restore",
        "",
        current,
    ),
    case(
        "restoreConfigRevision",
        404,
        "/admin/v0/config/revisions/999/restore",
        "",
        current,
    ),
    case("restoreConfigRevision", 412, RESTORE, "", stale),
    case("restoreConfigRevision", 422, RESTORE, "", unkeyed),
    case("restoreConfigRevision", 428, RESTORE, "", keyed),
    case(
        "listCredentialSources",
        200,
        "/admin/v0/credential-sources?include_secrets=true",
        "",
        documented,
    ),
    case(
        "listCredentialSources",
        400,
        "/admin/v0/credential-sources?name=1",
        "",
        keyed,
    ),
    case("batchCredentialSources", 200, BATCH, WRITE, keyed),
    case("batchCredentialSources", 400, BATCH, NO_OPS, keyed),
    case("batchCredentialSources", 409, BATCH, DELETE_STALE, busy_at_shutdown),
    case("batchCredentialSources", 412, BATCH, DELETE_STALE, documented),
    case("batchCredentialSources", 428, BATCH, DELETE_UNNAMED, keyed),
    case("deleteConfigResource", 422, LONG_NOTE, "", current),
    case("putConfigResource", 500, ONE, OTHER_KEY, stuck),
    case("patchConfigResource", 500, ONE, PATCH_KEY, stuck),
    case("deleteConfigResource", 500, ONE, "", stuck),
    case("applyConfig", 500, APPLY, APPLY_KEY, stuck),
    case("importConfig", 500, IMPORT, CONFIG_FILE, stuck_file),
    case("restoreConfigRevision", 500, RESTORE_FIRST, "", stuck),
    case("batchCredentialSources", 500, BATCH, WRITE, stuck_batch),
];

#[tokio::test]
async fn apply_dry_run_and_message_are_query_parameters() {
    let case = case(
        "applyConfig",
        200,
        "/admin/v0/config/apply?dry_run=true&message=draft",
        APPLY_KEY,
        current,
    );
    let got = answer(current().await, "post", &case, Some(KEY), 200).await;
    assert_eq!(got.status, 200, "{}", got.body);
    let receipt: Value = serde_json::from_str(&got.body).unwrap();
    assert_eq!(receipt["dry_run"], true);
    assert_eq!(receipt["written"], false);
}

#[tokio::test]
async fn a_limit_of_zero_is_refused_and_documented() {
    let server = seeded();
    let logs = super::logs_usage::kept().await;
    for (path, parameter, method) in [
        (KINDS, "limit", Method::GET),
        ("/admin/v0/config/revisions", "limit", Method::GET),
        ("/admin/v0/credential-sources", "limit", Method::GET),
        ("/admin/v0/logs", "limit", Method::GET),
        ("/admin/v0/logs/errors", "limit", Method::GET),
        ("/admin/v0/usage/client-keys", "limit", Method::GET),
        ("/admin/v0/usage/upstream-keys", "limit", Method::GET),
        ("/admin/v0/usage/queue/drain", "count", Method::POST),
    ] {
        let server = if path == "/admin/v0/logs" { &logs } else { &server };
        let (status, _, body) = server
            .call(method.clone(), &format!("{path}?{parameter}=0"), Some(KEY))
            .await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains(r#""code":"invalid_query""#), "{path}: {body}");
        let listed = if path == KINDS {
            "/admin/v0/config/resources/{kind}"
        } else {
            path
        };
        let parameters = committed()["paths"][listed][method.as_str().to_ascii_lowercase()]["parameters"].clone();
        let limit = (parameters.as_array().unwrap().iter()).find(|it| it["name"] == parameter);
        assert_eq!(limit.unwrap()["schema"]["minimum"], 1, "{path}");
    }
}

/// The largest page asks the store for one revision more than it answers.
#[tokio::test]
async fn the_largest_page_of_revisions_links_the_older_ones() {
    let server = seeded();
    for retry in 3..=501 {
        let patch = Op::Patch {
            kind: "client-key".into(),
            id: "one".into(),
            patch: json!({"key": format!("contract-client-key-{retry}")}),
            if_rev: None,
        };
        commit(&server, patch);
    }
    let read = async |query: &str| {
        let path = format!("/admin/v0/config/revisions?{query}");
        let (status, _, body) = server.call(Method::GET, &path, Some(KEY)).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let page = read("limit=500").await;
    assert_eq!(page["revisions"].as_array().unwrap().len(), 500);
    assert_eq!(page["revisions"][499]["rev"], 2);
    assert_eq!(
        page["links"],
        json!([{"rel": "next", "href": "revisions?limit=500&marker=2"}])
    );
    let older = read("limit=500&marker=2").await;
    assert_eq!(older["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(older["revisions"][0]["rev"], 1);
}

/// The first client key opens a listener without a written host, at the next start only.
#[tokio::test]
async fn a_changed_listen_address_needs_a_restart() {
    let server = fresh();
    for (text, want) in [
        ("access: {api-keys: [first]}\n", true),
        ("access: {api-keys: [first]}\nserver: {host: 127.0.0.1}\n", false),
        ("server: {host: ''}\n", true),
        (CONFIG_FILE, false),
    ] {
        let (_, restart) = (server.state)
            .commit_with(|store| store.import_yaml(text, "test", ""))
            .expect("the fixture commits");
        assert_eq!(restart, want, "{text}");
    }
}
