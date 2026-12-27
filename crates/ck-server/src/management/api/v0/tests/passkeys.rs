//! Passkeys through the served router: adding, using and deleting one with the answers of a
//! small [`authenticator`], and in [`threats`] what must not work. Loopback only. A failed
//! assertion prints no cookie and no key.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;

use axum::http::HeaderMap;

use super::*;
use crate::store::config_store::{MAX_PASSKEYS, NewPasskey};
use crate::store::credential_store::CredentialDb;

pub(super) mod authenticator;
mod threats;

use authenticator::Authenticator;

const ORIGIN: &str = "https://router.example";
const SESSION: &str = "/admin/v0/session";
const PASSKEYS: &str = "/admin/v0/passkeys";
const ENROL_OPTIONS: &str = "/admin/v0/passkeys/register/options";
const ENROL_FINISH: &str = "/admin/v0/passkeys/register/finish";
const SIGN_IN_OPTIONS: &str = "/admin/v0/session/passkey/options";
const SIGN_IN_FINISH: &str = "/admin/v0/session/passkey/finish";

const CONFIG: &str = "config-version: 8\n\
    server: {trusted-proxies: [10.9.0.0/16]}\n\
    management: {allowed-hosts: [router.example, sibling.example], passkey-origin: 'https://router.example'}\n";

fn configured(config: &str) -> Served {
    let options = Options {
        management_password: Some(KEY.to_owned()),
        update_check_disabled: Some(true),
        ..Options::default()
    };
    served_with(config, options, |_| {})
}

fn server() -> Served {
    configured(CONFIG)
}

/// [`server`] with a database file, whose writes a test can interrupt.
struct OnDisk {
    server: Served,
    dir: PathBuf,
}

impl Drop for OnDisk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn server_on_disk() -> OnDisk {
    let dir = Path::new("/var/tmp").join(format!("cooker-passkeys-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = Arc::new(crate::testing::config_store(&dir.join("test.db")).unwrap());
    store.import_yaml(CONFIG, "import", "").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(config, vec![], executors(), db);
    let server = served_on(rt, store, KEY, "http://127.0.0.1:1/latest", true);
    OnDisk { server, dir }
}

/// A stored passkey that no authenticator holds.
pub(super) fn row(rp_id: &str, credential: u8) -> NewPasskey {
    NewPasskey {
        rp_id: rp_id.into(),
        credential_id: vec![credential; 16],
        user_handle: vec![7; 16],
        label: format!("row {credential}"),
        record_version: 1,
        record: r#"{"counter":0}"#.into(),
    }
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    /// The status and the code of the first error.
    fn refusal(&self) -> (u16, &str) {
        (self.status, self.body["errors"][0]["code"].as_str().unwrap_or_default())
    }
}

/// The dashboard's page at [`ORIGIN`], over the server's own HTTPS.
struct Browser<'a> {
    server: &'a Served,
    address: IpAddr,
    cookies: BTreeMap<String, String>,
    /// What the page has in `localStorage`: the secret of its last sign-in, before one any value.
    token: String,
    /// The management key, while the owner has typed it.
    key: Option<&'static str>,
}

impl<'a> Browser<'a> {
    fn new(server: &'a Served) -> Self {
        Self {
            server,
            address: IpAddr::from([192, 0, 2, 1]),
            cookies: BTreeMap::new(),
            token: "1".into(),
            key: None,
        }
    }

    /// A browser that signed in with the key, and still has it for the next request.
    async fn signed_in(server: &'a Served) -> Self {
        let mut browser = Self::new(server);
        browser.key = Some(KEY);
        assert_eq!(browser.post(SESSION, json!({})).await.status, 200);
        browser
    }

    fn request(&self, method: Method, path: &str, body: &Value) -> Request {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "router.example")
            .header("origin", ORIGIN)
            .header("x-ck-dashboard", &self.token)
            .extension(crate::net::tls::Tls)
            .extension(ConnectInfo(SocketAddr::from((self.address, 1))));
        if let Some(key) = self.key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        for (name, value) in &self.cookies {
            request = request.header(header::COOKIE, format!("{name}={value}"));
        }
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        request.body(Body::from(body)).unwrap()
    }

    async fn send(&mut self, request: Request) -> Reply {
        let of_passkeys = request.uri().path().contains("passkey");
        let response = self.server.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status().as_u16(), response.headers().clone());
        for cookie in headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (name, value) = cookie.split(';').next().unwrap().split_once('=').unwrap();
            if cookie.contains("; Max-Age=0;") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        if of_passkeys {
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        }
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(token) = body["dashboard_token"].as_str() {
            self.token = token.to_owned();
        }
        Reply { status, headers, body }
    }

    async fn post(&mut self, path: &str, body: Value) -> Reply {
        self.send(self.request(Method::POST, path, &body)).await
    }

    async fn get(&mut self, path: &str) -> Reply {
        self.send(self.request(Method::GET, path, &Value::Null)).await
    }

    async fn delete(&mut self, id: &str, revision: &str) -> Reply {
        let mut request = self.request(Method::DELETE, &format!("{PASSKEYS}/{id}"), &Value::Null);
        request
            .headers_mut()
            .insert(header::IF_MATCH, revision.parse().unwrap());
        self.send(request).await
    }

    /// The body that finishes the enrolment that this begins.
    async fn created(&mut self, device: &mut Authenticator) -> Value {
        let begun = self.post(ENROL_OPTIONS, json!({"label": "Laptop"})).await;
        assert_eq!(begun.status, 200, "{}", begun.body);
        let credential = device.create(&begun.body["public_key"], ORIGIN);
        json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential})
    }

    async fn enrol(&mut self, device: &mut Authenticator) -> Reply {
        let body = self.created(device).await;
        self.post(ENROL_FINISH, body).await
    }

    /// The body that finishes the sign-in that this begins.
    async fn asserted(&mut self, device: &mut Authenticator) -> Value {
        let begun = self.post(SIGN_IN_OPTIONS, Value::Null).await;
        assert_eq!(begun.status, 200, "{}", begun.body);
        let credential = device.get(&begun.body["public_key"], ORIGIN);
        json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential})
    }

    async fn sign_in(&mut self, device: &mut Authenticator) -> Reply {
        let body = self.asserted(device).await;
        self.post(SIGN_IN_FINISH, body).await
    }

    /// The status of the dashboard's session.
    async fn session(&mut self) -> u16 {
        self.get(SESSION).await.status
    }
}

const REFUSED: (u16, &str) = (401, "passkey_refused");

#[tokio::test]
async fn an_added_passkey_signs_in_without_the_key() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    let mut device = Authenticator::new(1);
    let added = owner.enrol(&mut device).await;
    assert_eq!(added.status, 201, "{}", added.body);
    let id = added.body["id"].as_str().unwrap();
    assert_eq!(added.headers[header::LOCATION], format!("../{id}"));
    assert_eq!(added.body["label"], "Laptop");
    assert_eq!(added.body["rp_id"], "router.example");
    let mut shown: Vec<&String> = added.body.as_object().unwrap().keys().collect();
    shown.sort_unstable();
    assert_eq!(shown, ["created_at", "id", "label", "rev", "rp_id"]);

    let mut browser = Browser::new(&server);
    let begun = browser
        .post(SIGN_IN_OPTIONS, json!({"remember": true, "path": "/router/"}))
        .await;
    let cookie = begun.headers[header::SET_COOKIE].to_str().unwrap().to_owned();
    let attributes = "; Path=/router/admin/v0; Max-Age=300; HttpOnly; SameSite=Strict; Secure";
    assert!(cookie.starts_with("cooker_passkey=") && cookie.ends_with(attributes));
    let credential = device.get(&begun.body["public_key"], ORIGIN);
    let answer = json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential});
    let opened = browser.post(SIGN_IN_FINISH, answer).await;
    assert_eq!(opened.status, 200, "{}", opened.body["errors"]);
    let mut cookies = opened.headers.get_all(header::SET_COOKIE).iter();
    let cookie = cookies.next().unwrap().to_str().unwrap();
    let attributes = "; Path=/router/admin/v0; Max-Age=2592000; HttpOnly; SameSite=Strict; Secure";
    assert!(cookie.starts_with("cooker_session=") && cookie.ends_with(attributes));
    assert_eq!(browser.cookies.len(), 1, "the cookie of the attempt is cleared");
    assert_eq!(browser.session().await, 204);
    // The cookie is of no use without the secret that came in the body, or with another's.
    let token = std::mem::replace(&mut browser.token, owner.token.clone());
    assert_eq!(browser.session().await, 401);
    assert_eq!(browser.get(PASSKEYS).await.refusal(), (401, "unauthorized"));
    browser.token = token;
    assert_eq!(browser.session().await, 204);

    // The session it held ends with the next sign-in, and the row's revision stays.
    let first = (browser.cookies.clone(), browser.token.clone());
    assert_eq!(browser.sign_in(&mut device).await.status, 200);
    assert_eq!(browser.session().await, 204);
    (browser.cookies, browser.token) = first;
    assert_eq!(browser.session().await, 401);
    let listed = owner.get(PASSKEYS).await;
    assert_eq!(listed.body["passkeys"], json!([added.body]));
}

#[tokio::test]
async fn two_passkeys_begun_together_have_one_user() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    let (mut one, mut two) = (Authenticator::new(1), Authenticator::new(2));
    let (first, second) = (owner.created(&mut one).await, owner.created(&mut two).await);
    for creation in [first, second] {
        assert_eq!(owner.post(ENROL_FINISH, creation).await.status, 201);
    }
    let held = server.state.config.passkeys();
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|held| held.user_handle == one.user));
    assert_eq!(owner.sign_in(&mut two).await.status, 200);
}

#[tokio::test]
async fn two_tabs_of_a_browser_both_sign_in() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    let mut device = Authenticator::new(1);
    assert_eq!(owner.enrol(&mut device).await.status, 201);

    let mut browser = Browser::new(&server);
    // Only a value that the server gave out and still waits for is used again.
    browser.cookies.insert("cooker_passkey".into(), "planted".into());
    let first = browser.asserted(&mut device).await;
    assert_ne!(browser.cookies["cooker_passkey"], "planted");
    let second = browser.asserted(&mut device).await;
    assert_eq!(browser.post(SIGN_IN_FINISH, first.clone()).await.status, 200);
    assert_eq!(browser.post(SIGN_IN_FINISH, first).await.refusal(), REFUSED);
    assert_eq!(browser.post(SIGN_IN_FINISH, second).await.status, 200);
    assert!(
        !browser.cookies.contains_key("cooker_passkey"),
        "nothing waits any more"
    );
    assert_eq!(browser.session().await, 204);
}

#[tokio::test]
async fn the_options_ask_for_a_verified_user_and_a_passkey_that_names_them() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    let mut device = Authenticator::new(1);
    assert_eq!(owner.enrol(&mut device).await.status, 201);
    let begun = owner.post(ENROL_OPTIONS, json!({"label": "Phone"})).await;
    let options = &begun.body["public_key"];
    let selection = &options["authenticatorSelection"];
    assert_eq!(selection["residentKey"], "required");
    assert_eq!(selection["requireResidentKey"], true);
    assert_eq!(selection["userVerification"], "required");
    assert_eq!(options["attestation"], "none");
    assert_eq!(options["rp"]["id"], "router.example");
    let algorithms = options["pubKeyCredParams"].as_array().unwrap().iter();
    let algorithms: BTreeSet<i64> = algorithms.map(|it| it["alg"].as_i64().unwrap()).collect();
    assert_eq!(algorithms, BTreeSet::from([-7, -35, -257]));
    // The one user keeps the handle, and the device that has a passkey makes no second one.
    let mut second = Authenticator::new(2);
    second.create(options, ORIGIN);
    assert!(second.user == device.user && device.user.len() == 16);
    assert_eq!(options["excludeCredentials"].as_array().unwrap().len(), 1);

    // A sign-in needs the finger or the PIN too, whatever the browser says.
    device.verifies = false;
    assert_eq!(owner.sign_in(&mut device).await.refusal(), REFUSED);
    device.verifies = true;
    assert_eq!(owner.sign_in(&mut device).await.status, 200);
}

#[tokio::test]
async fn a_deletion_ends_every_session_and_the_passkey() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    let (mut lost, mut kept) = (Authenticator::new(1), Authenticator::new(2));
    let id = owner.enrol(&mut lost).await.body["id"].as_str().unwrap().to_owned();
    assert_eq!(owner.enrol(&mut kept).await.status, 201);
    let mut thief = Browser::new(&server);
    assert_eq!(thief.sign_in(&mut lost).await.status, 200);

    for (id, revision, want) in [
        (id.as_str(), "\"2\"", (412, "precondition_failed")),
        (id.as_str(), "*", (428, "precondition_required")),
        (id.as_str(), "1", (400, "invalid_if_match")),
        ("none", "\"1\"", (404, "not_found")),
    ] {
        assert_eq!(owner.delete(id, revision).await.refusal(), want);
    }
    assert_eq!((owner.session().await, thief.session().await), (204, 204));

    assert_eq!(owner.delete(&id, "\"1\"").await.status, 204);
    assert_eq!((owner.session().await, thief.session().await), (401, 401));
    assert_eq!(thief.sign_in(&mut lost).await.refusal(), REFUSED);
    assert_eq!(owner.sign_in(&mut kept).await.status, 200);
}

#[tokio::test]
async fn the_list_has_pages() {
    let server = server();
    for credential in 0..3 {
        server
            .state
            .config
            .add_passkey(row("router.example", credential))
            .unwrap();
    }
    let mut owner = Browser::signed_in(&server).await;
    let all = owner.get(PASSKEYS).await.body;
    assert_eq!(
        (all["passkeys"].as_array().unwrap().len(), &all["links"]),
        (3, &json!([]))
    );
    let first = owner.get(&format!("{PASSKEYS}?limit=2")).await.body;
    let link = &first["links"][0];
    assert_eq!(link["rel"], "next");
    let last = owner
        .get(&format!("/admin/v0/{}", link["href"].as_str().unwrap()))
        .await
        .body;
    assert_eq!(last["links"], json!([]));
    let pages = [&first, &last].map(|page| page["passkeys"].as_array().unwrap().clone());
    assert_eq!(json!(pages.concat()), all["passkeys"]);
    for query in ["marker=none", "limit=0", "label=x"] {
        let refused = owner.get(&format!("{PASSKEYS}?{query}")).await;
        assert_eq!(refused.refusal(), (400, "invalid_query"), "{query}");
    }
}

#[tokio::test]
async fn an_enrolment_is_refused_for_its_label_or_a_full_store() {
    let server = server();
    let mut owner = Browser::signed_in(&server).await;
    // Assembled so that no source file holds one.
    let secret = format!("sk-{}", "0a1b2c3d".repeat(4));
    for (label, code) in [
        (" ", "invalid_value"),
        ("a\nb", "invalid_value"),
        ("x".repeat(65).as_str(), "invalid_value"),
        (secret.as_str(), "sensitive_value"),
    ] {
        let refused = owner.post(ENROL_OPTIONS, json!({ "label": label })).await;
        assert_eq!(refused.refusal(), (400, code));
        assert_eq!(refused.body["errors"][0]["pointer"], "/label");
        assert!(!refused.body.to_string().contains(&secret));
    }
    let mut device = Authenticator::new(200);
    let begun = owner.created(&mut device).await;
    let last = u8::try_from(MAX_PASSKEYS).unwrap();
    for credential in 0..last {
        server
            .state
            .config
            .add_passkey(row("router.example", credential))
            .unwrap();
    }
    // Full before the options are asked for, and since.
    let refused = owner.post(ENROL_OPTIONS, json!({"label": "Laptop"})).await;
    assert_eq!(refused.refusal(), (409, "passkey_limit"));
    assert_eq!(owner.post(ENROL_FINISH, begun).await.refusal(), (409, "passkey_limit"));
}

#[tokio::test]
async fn the_sign_in_page_learns_where_passkeys_work() {
    let on = server();
    let mut browser = Browser::new(&on);
    assert_eq!(browser.get("/admin").await.body["passkeys"], true);
    let mut elsewhere = browser.request(Method::GET, "/admin", &Value::Null);
    elsewhere
        .headers_mut()
        .insert(header::HOST, "192.0.2.9".parse().unwrap());
    assert_eq!(browser.send(elsewhere).await.body["passkeys"], false);

    let off = served(KEY, "http://127.0.0.1:1/latest", true);
    let mut browser = Browser::new(&off);
    let mut local = browser.request(Method::GET, "/admin", &Value::Null);
    local.headers_mut().insert(header::HOST, "localhost".parse().unwrap());
    assert_eq!(browser.send(local).await.body["passkeys"], false);
}
