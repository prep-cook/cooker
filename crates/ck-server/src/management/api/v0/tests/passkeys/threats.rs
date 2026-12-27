//! What must not work with passkeys, one part for each threat: flooding, enumeration, another
//! site, a stolen session, replay, and a passkey as a way around the management key.

use std::time::Instant;

use ck_utils::config_db::installation::{self, Stage};

use super::*;
use crate::management::api::passkeys::ceremonies::LIFETIME;
use crate::store::config_store::Op;

/// `reply` without the id of its request.
fn told(mut reply: Reply) -> (u16, Value) {
    if let Some(error) = reply.body.pointer_mut("/errors/0/request_id") {
        *error = Value::Null;
    }
    (reply.status, reply.body)
}

/// A server and its owner with one passkey.
async fn enrolled(server: &Served) -> (Browser<'_>, Authenticator, String) {
    let mut owner = Browser::signed_in(server).await;
    let mut device = Authenticator::new(1);
    let added = owner.enrol(&mut device).await;
    assert_eq!(added.status, 201, "{}", added.body);
    let id = added.body["id"].as_str().unwrap().to_owned();
    (owner, device, id)
}

fn is_busy(reply: &Reply) -> bool {
    let wait = reply.headers.get(header::RETRY_AFTER);
    let wait = wait.and_then(|wait| wait.to_str().ok()?.parse::<u64>().ok());
    reply.refusal() == (429, "rate_limited") && wait.is_some_and(|wait| (1..=301).contains(&wait))
}

#[tokio::test]
async fn a_flood_is_refused_and_leaves_the_key_usable() {
    let server = server();
    let mut flood = Browser::new(&server);
    for sent in 0..30 {
        let reply = flood.post(SIGN_IN_OPTIONS, Value::Null).await;
        // Eight wait for their answer; the others are refused and nothing is kept of them.
        assert!(if sent < 8 { reply.status == 200 } else { is_busy(&reply) }, "{sent}");
    }
    assert_eq!(server.state.passkeys.ceremonies.len(), 8);
    // The address has used up its minute, for the answers too.
    assert!(is_busy(&flood.post(SIGN_IN_FINISH, json!({})).await));

    for address in 0..280_u16 {
        let [high, low] = address.to_be_bytes();
        let mut other = Browser::new(&server);
        other.address = IpAddr::from([198, 51, high, low]);
        let reply = other.post(SIGN_IN_OPTIONS, Value::Null).await;
        assert!(
            // The 300 requests of a minute are the limit: a full pool still takes a new address.
            if address < 270 {
                reply.status == 200
            } else {
                is_busy(&reply)
            },
            "{address}"
        );
    }
    assert_eq!(server.state.passkeys.ceremonies.len(), 256);

    flood.key = Some(KEY);
    assert_eq!(flood.post(SESSION, json!({})).await.status, 200);
    // Nor do the sign-ins that wait, of this address and of all, keep the owner from enrolling.
    let begun = flood.post(ENROL_OPTIONS, json!({"label": "Laptop"})).await;
    assert_eq!(begun.status, 200, "{}", begun.body);
}

#[tokio::test]
async fn nobody_learns_whether_a_passkey_exists() {
    let (none, many) = (server(), server());
    for credential in 100..110 {
        many.state
            .config
            .add_passkey(row("router.example", credential))
            .unwrap();
    }
    let mut asked = Vec::new();
    for server in [&none, &many] {
        let mut reply = Browser::new(server).post(SIGN_IN_OPTIONS, Value::Null).await;
        assert_eq!(reply.status, 200);
        for random in ["/ceremony_id", "/public_key/challenge"] {
            let random = reply.body.pointer_mut(random).unwrap();
            *random = random.as_str().unwrap().len().into();
        }
        let names: BTreeSet<String> = reply.headers.keys().map(|name| name.to_string()).collect();
        asked.push((reply.body, names));
    }
    assert_eq!(asked[0], asked[1]);

    let (_, mut device, _) = enrolled(&many).await;
    let mut unknown = Authenticator::new(2);
    unknown.user = device.user.clone();
    // The id and the user of the passkey, signed with another key.
    let mut forged = Authenticator::new(1);
    forged.user = device.user.clone();
    forged.counter = 50;
    let mut refusals = Vec::new();
    for device in [&mut unknown, &mut forged] {
        refusals.push(told(Browser::new(&many).sign_in(device).await));
    }
    // The passkey itself, with a good signature, for another user.
    let user = std::mem::replace(&mut device.user, vec![9; 16]);
    refusals.push(told(Browser::new(&many).sign_in(&mut device).await));
    device.user = user;
    let mut elsewhere = Browser::new(&many);
    let mut answer = elsewhere.asserted(&mut device).await;
    answer["ceremony_id"] = "none".into();
    refusals.push(told(elsewhere.post(SIGN_IN_FINISH, answer).await));
    assert_eq!(refusals[0].0, 401);
    assert_eq!(refusals[0].1["errors"][0]["code"], "passkey_refused");
    assert!(refusals.iter().all(|refusal| *refusal == refusals[0]), "{refusals:?}");
    assert_eq!(Browser::new(&many).sign_in(&mut device).await.status, 200);
}

/// What replaces the headers of the dashboard's page; an empty value leaves one out.
type Changed = &'static [(&'static str, &'static str)];

#[tokio::test]
async fn only_the_page_of_the_passkey_origin_may_ask() {
    let server = server();
    let (direct, proxy) = ([192, 0, 2, 1], [10, 9, 0, 1]);
    let forwarded: Changed = &[
        ("host", "127.0.0.1:8317"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "router.example"),
        ("x-forwarded-for", "192.0.2.7"),
    ];
    let sibling: Changed = &[("host", "sibling.example"), ("origin", "https://sibling.example")];
    let port: Changed = &[
        ("host", "router.example:8443"),
        ("origin", "https://router.example:8443"),
    ];
    // The peer, whether it came by the server's own TLS, the headers, and whether it may.
    let cases: [(&str, [u8; 4], bool, Changed, bool); 11] = [
        ("the page itself", direct, true, &[], true),
        (
            "a page of an allowed site",
            direct,
            true,
            &[("origin", "https://sibling.example")],
            false,
        ),
        ("another allowed name of the server", direct, true, sibling, false),
        ("another port", direct, true, port, false),
        ("no HTTPS", direct, false, &[("origin", "http://router.example")], false),
        ("HTTPS that only the page claims", direct, false, &[], false),
        ("the same site", direct, true, &[("sec-fetch-site", "same-site")], false),
        ("no origin", direct, true, &[("origin", "")], false),
        (
            "no script of the dashboard",
            direct,
            true,
            &[("x-ck-dashboard", "")],
            false,
        ),
        ("forwarding headers of a stranger", direct, false, forwarded, false),
        ("the trusted proxy", proxy, false, forwarded, true),
    ];
    for (name, address, tls, changed, allowed) in cases {
        let mut browser = Browser::new(&server);
        browser.address = IpAddr::from(address);
        let mut request = browser.request(Method::POST, SIGN_IN_OPTIONS, &Value::Null);
        if !tls {
            request.extensions_mut().remove::<crate::net::tls::Tls>();
        }
        for (header, value) in changed {
            if value.is_empty() {
                request.headers_mut().remove(*header);
            } else {
                request.headers_mut().insert(*header, value.parse().unwrap());
            }
        }
        let reply = browser.send(request).await;
        if allowed {
            assert_eq!(reply.status, 200, "{name}: {}", reply.body);
        } else {
            assert_eq!(reply.refusal(), (403, "forbidden"), "{name}");
        }
    }
}

#[tokio::test]
async fn a_proxy_may_name_the_default_port_of_the_scheme() {
    let server = server();
    for (scheme, host, status) in [
        ("https", "router.example:443", 200),
        ("https", "router.example:80", 403),
        ("http", "router.example:443", 403),
    ] {
        let mut browser = Browser::new(&server);
        browser.address = IpAddr::from([10, 9, 0, 1]);
        let mut request = browser.request(Method::POST, SIGN_IN_OPTIONS, &Value::Null);
        request.extensions_mut().remove::<crate::net::tls::Tls>();
        let headers = request.headers_mut();
        headers.insert(header::HOST, "127.0.0.1:8317".parse().unwrap());
        headers.insert("x-forwarded-proto", scheme.parse().unwrap());
        headers.insert("x-forwarded-host", host.parse().unwrap());
        let reply = browser.send(request).await;
        assert_eq!(reply.status, status, "{scheme} {host}: {}", reply.body);
    }
}

#[tokio::test]
async fn an_answer_made_on_another_site_is_refused() {
    let server = server();
    let (mut owner, mut device, _) = enrolled(&server).await;
    for origin in [
        "https://sibling.example",
        "http://router.example",
        "https://router.example:8443",
    ] {
        let begun = owner.post(SIGN_IN_OPTIONS, Value::Null).await;
        let credential = device.get(&begun.body["public_key"], origin);
        let answer = json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential});
        assert_eq!(owner.post(SIGN_IN_FINISH, answer).await.refusal(), REFUSED, "{origin}");
        let begun = owner.post(ENROL_OPTIONS, json!({"label": "Phone"})).await;
        let credential = Authenticator::new(2).create(&begun.body["public_key"], origin);
        let answer = json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential});
        assert_eq!(owner.post(ENROL_FINISH, answer).await.refusal(), REFUSED, "{origin}");
    }
    assert_eq!(server.state.config.passkeys().len(), 1);
}

#[tokio::test]
async fn a_stolen_session_neither_adds_nor_deletes_a_passkey() {
    let server = server();
    let (mut owner, _, id) = enrolled(&server).await;
    let mut thief = Browser::new(&server);
    thief.address = IpAddr::from([192, 0, 2, 66]);
    thief.cookies = owner.cookies.clone();
    // The cookie alone is not enough beside the right key either.
    thief.key = Some(KEY);
    let refused = thief.post(ENROL_OPTIONS, json!({"label": "Thief"})).await;
    assert_eq!(refused.refusal(), (401, "unauthorized"));
    assert_eq!(thief.delete(&id, "\"1\"").await.refusal(), (401, "unauthorized"));
    thief.token = owner.token.clone();
    for key in [None, Some("wrong")] {
        thief.key = key;
        let refused = thief.post(ENROL_OPTIONS, json!({"label": "Thief"})).await;
        assert_eq!(refused.refusal(), (401, "unauthorized"));
        assert_eq!(thief.delete(&id, "\"1\"").await.refusal(), (401, "unauthorized"));
    }
    assert_eq!(server.state.config.passkeys().len(), 1);
    assert_eq!(owner.session().await, 204);

    // An enrolment that the owner began belongs to the owner's session, and is spent by a try.
    let answer = owner.created(&mut Authenticator::new(2)).await;
    (thief.key, thief.token) = (None, "1".into());
    let refused = thief.post(ENROL_FINISH, answer.clone()).await;
    assert_eq!(refused.refusal(), (401, "unauthorized"), "the cookie alone");
    let mut other = Browser::signed_in(&server).await;
    assert_eq!(other.post(ENROL_FINISH, answer.clone()).await.refusal(), REFUSED);
    assert_eq!(owner.post(ENROL_FINISH, answer).await.refusal(), REFUSED);

    // The key alone is not enough either.
    let mut keyed = Browser::new(&server);
    keyed.key = Some(KEY);
    let refused = keyed.post(ENROL_OPTIONS, json!({"label": "Key"})).await;
    assert_eq!(refused.refusal(), (401, "unauthorized"));
    assert_eq!(keyed.delete(&id, "\"1\"").await.refusal(), (401, "unauthorized"));
    assert_eq!(server.state.config.passkeys().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_equal_answers_one_is_accepted() {
    let server = server();
    let (mut owner, mut device, _) = enrolled(&server).await;
    for _ in 0..5 {
        let mut browser = Browser::new(&server);
        let answer = browser.asserted(&mut device).await;
        let creation = owner.created(&mut Authenticator::new(2)).await;
        for (sender, path, body, accepted) in [
            (&browser, SIGN_IN_FINISH, &answer, 200),
            (&owner, ENROL_FINISH, &creation, 201),
        ] {
            let send = || {
                let request = sender.request(Method::POST, path, body);
                tokio::spawn(server.app.clone().oneshot(request))
            };
            let (one, two) = tokio::join!(send(), send());
            let mut statuses = [one, two].map(|sent| sent.unwrap().unwrap().status().as_u16());
            statuses.sort_unstable();
            assert_eq!(statuses, [accepted, 401], "{path}");
        }
        // The next round adds the same credential again.
        let mut passkeys = server.state.config.passkeys().into_iter();
        let added = passkeys.find(|held| held.credential_id == [2; 16]).unwrap();
        server.state.config.delete_passkey(&added.id, added.rev).unwrap();
    }
}

#[tokio::test]
async fn an_answer_counts_once_in_time_in_its_browser_and_for_its_purpose() {
    let server = server();
    let (mut owner, mut device, _) = enrolled(&server).await;
    let ceremonies = &server.state.passkeys.ceremonies;

    let mut browser = Browser::new(&server);
    let mut answer = browser.asserted(&mut device).await;
    // The same ceremony, begun as long ago as one may last.
    let ceremony = ceremonies.take(answer["ceremony_id"].as_str().unwrap(), Instant::now());
    let begun = Instant::now().checked_sub(LIFETIME).unwrap();
    let late = ceremonies.begin("192.0.2.1", ceremony.unwrap(), begun);
    answer["ceremony_id"] = late.unwrap().into();
    assert_eq!(browser.post(SIGN_IN_FINISH, answer).await.refusal(), REFUSED, "late");

    let answer = browser.asserted(&mut device).await;
    let mut other = Browser::new(&server);
    assert_eq!(other.post(SIGN_IN_FINISH, answer.clone()).await.refusal(), REFUSED);
    assert_eq!(browser.post(SIGN_IN_FINISH, answer).await.refusal(), REFUSED, "spent");

    let mut new = Authenticator::new(2);
    let mut creation = owner.created(&mut new).await;
    let mut assertion = owner.asserted(&mut device).await;
    let (enrolment, sign_in) = (creation["ceremony_id"].take(), assertion["ceremony_id"].take());
    creation["ceremony_id"] = sign_in;
    assertion["ceremony_id"] = enrolment;
    assert_eq!(owner.post(ENROL_FINISH, creation).await.refusal(), REFUSED);
    assert_eq!(owner.post(SIGN_IN_FINISH, assertion).await.refusal(), REFUSED);

    // A copy of the authenticator that is behind the original.
    let behind = device.counter;
    assert_eq!(browser.sign_in(&mut device).await.status, 200);
    device.counter = behind;
    assert_eq!(browser.sign_in(&mut device).await.refusal(), REFUSED);
    assert_eq!(browser.sign_in(&mut device).await.status, 200);
    assert_eq!(server.state.config.passkeys().len(), 1);
}

#[tokio::test]
async fn an_answer_that_a_revocation_overtakes_is_refused() {
    let server = server();
    let (mut owner, mut device, id) = enrolled(&server).await;
    let mut kept = Authenticator::new(2);
    assert_eq!(owner.enrol(&mut kept).await.status, 201);

    let creation = owner.created(&mut Authenticator::new(3)).await;
    assert_eq!(
        owner
            .send(owner.request(Method::DELETE, SESSION, &Value::Null))
            .await
            .status,
        204
    );
    let refused = owner.post(ENROL_FINISH, creation).await;
    assert_eq!(refused.refusal(), (401, "unauthorized"), "signed out");

    // A deletion ends the sign-ins under way, of every passkey.
    let mut owner = Browser::signed_in(&server).await;
    let (mut one, mut two) = (Browser::new(&server), Browser::new(&server));
    let deleted = one.asserted(&mut device).await;
    let other = two.asserted(&mut kept).await;
    assert_eq!(owner.delete(&id, "\"1\"").await.status, 204);
    assert_eq!(one.post(SIGN_IN_FINISH, deleted).await.refusal(), REFUSED);
    assert_eq!(two.post(SIGN_IN_FINISH, other).await.refusal(), REFUSED);

    let answer = two.asserted(&mut kept).await;
    let mut cfg = ck_config::Config::clone(&server.state.rt.config());
    cfg.management.secret_key = "another key".into();
    server.state.access.sessions.config_published(&cfg);
    assert_eq!(two.post(SIGN_IN_FINISH, answer).await.refusal(), REFUSED, "another key");
}

/// Begins sign-ins until the address may begin no more.
async fn fill(browser: &mut Browser<'_>) {
    while browser.server.state.passkeys.ceremonies.len() < 8 {
        assert_eq!(browser.post(SIGN_IN_OPTIONS, Value::Null).await.status, 200);
    }
    assert!(is_busy(&browser.post(SIGN_IN_OPTIONS, Value::Null).await));
}

#[tokio::test]
async fn what_ends_every_session_frees_the_places_of_the_ceremonies() {
    let server = server();
    let (mut owner, _, id) = enrolled(&server).await;
    let mut browser = Browser::new(&server);
    fill(&mut browser).await;
    assert_eq!(owner.delete(&id, "\"1\"").await.status, 204);
    assert_eq!(server.state.passkeys.ceremonies.len(), 0, "a deletion");

    fill(&mut browser).await;
    let another_key = Op::Patch {
        kind: "setting".into(),
        id: "management".into(),
        patch: json!({"secret-key": "another key"}),
        if_rev: None,
    };
    let commit = |store: &ConfigStore| store.commit_if(&[another_key], "test", "", false, None);
    assert!(server.state.commit_with(commit).is_ok());
    assert_eq!(server.state.passkeys.ceremonies.len(), 0, "another key");
    assert_eq!(browser.post(SIGN_IN_OPTIONS, Value::Null).await.status, 200);
}

/// The request for `path` whose body arrives only after every session has ended.
fn slow(browser: &Browser<'_>, path: &str, body: &Value) -> Request {
    let (state, bytes) = (browser.server.state.clone(), body.to_string());
    let arrives = async move {
        state.access.sessions.end_all();
        state.passkeys.ceremonies.end_all();
        Ok::<_, std::io::Error>(bytes)
    };
    let (parts, _) = browser.request(Method::POST, path, body).into_parts();
    Request::from_parts(parts, Body::from_stream(futures_util::stream::once(arrives)))
}

#[tokio::test]
async fn a_slow_request_keeps_no_place_for_an_ended_session() {
    let server = server();
    let (mut owner, mut device, _) = enrolled(&server).await;
    let request = slow(&owner, ENROL_OPTIONS, &json!({"label": "Laptop"}));
    assert_eq!(owner.send(request).await.refusal(), REFUSED);
    assert_eq!(server.state.passkeys.ceremonies.len(), 0);

    // A sign-in needs no session: the attempt begins after the end and works.
    let mut browser = Browser::new(&server);
    let begun = browser.send(slow(&browser, SIGN_IN_OPTIONS, &json!({}))).await;
    assert_eq!(begun.status, 200, "{}", begun.body);
    let credential = device.get(&begun.body["public_key"], ORIGIN);
    let answer = json!({"ceremony_id": begun.body["ceremony_id"], "credential": credential});
    assert_eq!(browser.post(SIGN_IN_FINISH, answer).await.status, 200);
}

#[tokio::test]
async fn a_revocation_during_the_write_wins() {
    let disk = server_on_disk();
    let server = &disk.server;
    let (mut owner, mut device, _) = enrolled(server).await;
    let path = server.state.config.path().unwrap().to_owned();
    let mut browser = Browser::new(server);
    let answer = browser.asserted(&mut device).await;
    let state = server.state.clone();
    let during = installation::once(&path, Stage::BeforeReplace, move || {
        state.access.sessions.end_all();
        Ok(())
    });
    let refused = browser.post(SIGN_IN_FINISH, answer).await;
    drop(during);
    assert_eq!(refused.refusal(), REFUSED);
    assert!(!refused.headers.contains_key(header::SET_COOKIE));

    assert_eq!(owner.post(SESSION, json!({})).await.status, 200);
    let creation = owner.created(&mut Authenticator::new(2)).await;
    // Stands for a session that the new passkey opens before it is taken back.
    let (state, (opened, session)) = (server.state.clone(), std::sync::mpsc::channel());
    let during = installation::once(&path, Stage::BeforeReplace, move || {
        let sessions = &state.access.sessions;
        sessions.end_all();
        let session = sessions.issue(&state.rt.config(), LIFETIME, "/".into(), Instant::now());
        opened.send(session.unwrap()).unwrap();
        Ok(())
    });
    let refused = owner.post(ENROL_FINISH, creation).await;
    drop(during);
    assert_eq!(refused.refusal(), REFUSED);
    assert_eq!(server.state.config.passkeys().len(), 1, "the new passkey is gone again");
    let session = session.recv().unwrap();
    owner.cookies.insert("cooker_session".into(), session.id);
    owner.token = session.token;
    assert_eq!(owner.session().await, 401, "its session too");
}

#[tokio::test]
async fn a_passkey_that_cannot_be_taken_back_stays_and_its_sessions_end() {
    let disk = server_on_disk();
    let server = &disk.server;
    let (mut owner, _, _) = enrolled(server).await;
    let path = server.state.config.path().unwrap().to_owned();
    let creation = owner.created(&mut Authenticator::new(2)).await;
    let (state, destination) = (server.state.clone(), path.clone());
    let (opened, left) = std::sync::mpsc::channel();
    let during = installation::once(&path, Stage::BeforeReplace, move || {
        let sessions = &state.access.sessions;
        sessions.end_all();
        // Stands for a session that the new passkey opens.
        let session = sessions.issue(&state.rt.config(), LIFETIME, "/".into(), Instant::now());
        // The next write is the one that takes the passkey back.
        let fault = installation::once(&destination, Stage::BeforeReplace, || {
            Err(std::io::Error::other("fixture storage fault"))
        });
        opened.send((session.unwrap(), fault)).unwrap();
        Ok(())
    });
    let refused = owner.post(ENROL_FINISH, creation).await;
    drop(during);
    let (session, _fault) = left.recv().unwrap();
    assert_eq!(refused.refusal(), (503, "store_failed"));
    assert_eq!(server.state.config.passkeys().len(), 2, "the new passkey stays");
    owner.cookies.insert("cooker_session".into(), session.id);
    owner.token = session.token;
    assert_eq!(owner.session().await, 401, "its session ended");
}

#[tokio::test]
async fn a_store_that_cannot_write_opens_no_session() {
    let disk = server_on_disk();
    let server = &disk.server;
    let (mut owner, mut device, id) = enrolled(server).await;
    let mut browser = Browser::new(server);
    let answer = browser.asserted(&mut device).await;
    let creation = owner.created(&mut Authenticator::new(2)).await;
    let blocked = crate::testing::block_checkpoint_install(server.state.config_store());
    let failed = (503, "store_failed");
    let refused = browser.post(SIGN_IN_FINISH, answer).await;
    assert_eq!(refused.refusal(), failed);
    assert!(!refused.headers.contains_key(header::SET_COOKIE));
    assert_eq!(owner.post(ENROL_FINISH, creation).await.refusal(), failed);
    // The key is as good as before, and a deletion that may yet happen ends the sessions.
    assert_eq!(owner.post(SESSION, json!({})).await.status, 200);
    assert_eq!(owner.delete(&id, "\"1\"").await.refusal(), failed);
    assert_eq!(owner.session().await, 401);
    drop(blocked);
}

#[tokio::test]
async fn a_passkey_never_stands_in_the_way_of_the_key_nor_for_it() {
    let on = server();
    let (_, device, _) = enrolled(&on).await;
    let mut forged = Authenticator::new(1);
    forged.user = device.user.clone();
    let mut browser = Browser::new(&on);
    // The right key beside a wrong passkey opens nothing, and six refusals ban nobody.
    browser.key = Some(KEY);
    for _ in 0..6 {
        assert_eq!(browser.sign_in(&mut forged).await.refusal(), REFUSED);
        assert_eq!(browser.session().await, 401);
    }
    assert_eq!(browser.post(SESSION, json!({})).await.status, 200);
    assert_eq!(browser.session().await, 204);

    let off = configured("config-version: 8\nmanagement: {allowed-hosts: [router.example]}\n");
    let mut browser = Browser::signed_in(&off).await;
    let disabled = (404, "passkeys_disabled");
    let begun = browser.post(SIGN_IN_OPTIONS, Value::Null).await;
    assert_eq!(begun.refusal(), disabled);
    assert_eq!(browser.post(SIGN_IN_FINISH, json!({})).await.refusal(), disabled);
    let begun = browser.post(ENROL_OPTIONS, json!({"label": "Laptop"})).await;
    assert_eq!(begun.refusal(), disabled);
    assert_eq!(browser.session().await, 204);
}
