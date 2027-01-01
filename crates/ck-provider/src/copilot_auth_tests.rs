use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use super::*;

const DEVICE: &str = "/login/device/code";
const TOKEN: &str = "/login/oauth/access_token";
const USER: &str = "/user";
const EXCHANGE: &str = "/copilot_internal/v2/token";
const UNIT: Duration = Duration::from_millis(20);
const INVALID: &str = "copilot: device authorization: invalid answer";
/// An answer of this status breaks its connection instead.
const CUT: u16 = 0;

struct Seen {
    path: String,
    authorization: String,
    body: String,
    at: Instant,
}

type Answers = HashMap<&'static str, VecDeque<(u16, Value)>>;

/// GitHub on loopback: each path gives its answers in turn and repeats the last.
#[derive(Clone, Default)]
struct GitHub {
    answers: Arc<Mutex<Answers>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl GitHub {
    fn answer(&self, path: &'static str, status: u16, body: Value) {
        let mut answers = self.answers.lock().unwrap();
        answers.entry(path).or_default().push_back((status, body));
    }

    async fn auth(&self) -> CopilotAuth {
        let app = axum::Router::new().fallback(reply).with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = wreq::Client::builder()
            .no_proxy()
            .redirect(wreq::redirect::Policy::none())
            .build()
            .unwrap();
        CopilotAuth::new(client).with_oauth_host(&base).with_poll_unit(UNIT)
    }

    fn requests(&self, path: &str) -> usize {
        self.seen.lock().unwrap().iter().filter(|s| s.path == path).count()
    }
}

async fn reply(State(github): State<GitHub>, uri: Uri, headers: HeaderMap, body: String) -> Response {
    let authorization = headers.get("authorization").and_then(|v| v.to_str().ok());
    github.seen.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        authorization: authorization.unwrap_or_default().to_owned(),
        body,
        at: Instant::now(),
    });
    let mut answers = github.answers.lock().unwrap();
    let (status, answer) = match answers.get_mut(uri.path()) {
        Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
        Some(queue) => queue[0].clone(),
        None => (404, json!({})),
    };
    if status == CUT {
        let broken = futures_util::stream::iter([Err::<bytes::Bytes, _>(std::io::Error::other("cut"))]);
        return axum::body::Body::from_stream(broken).into_response();
    }
    let status = StatusCode::from_u16(status).unwrap();
    (status, [("location", "/elsewhere")], Json(answer)).into_response()
}

fn device(expires_in: u32) -> Value {
    json!({"device_code": "fake-device-code", "user_code": "FAKE-CODE",
        "verification_uri": "https://github.com/login/device", "expires_in": expires_in, "interval": 1})
}

fn copilot_token(value: &str) -> Value {
    json!({"token": value, "expires_at": Utc::now().timestamp() + 1800})
}

/// A GitHub that approves at once and has `exchange` for the Copilot token.
fn approving(exchange: (u16, Value)) -> GitHub {
    let github = GitHub::default();
    github.answer(DEVICE, 200, device(600));
    github.answer(TOKEN, 200, json!({"access_token": "fake-github-token"}));
    github.answer(USER, 200, json!({"id": 7, "login": "octo-fake"}));
    github.answer(EXCHANGE, exchange.0, exchange.1);
    github
}

async fn signed_in(github: &GitHub) -> Result<Bundle, ExecError> {
    let auth = github.auth().await;
    let code = auth.start_device_flow().await?;
    auth.wait_for_authorization(&code).await
}

async fn refusal(github: &GitHub) -> (u16, String) {
    let error = signed_in(github).await.err().expect("the sign-in fails");
    (error.status, text(&error))
}

#[tokio::test]
async fn the_flow_waits_through_pending_and_five_more_seconds_after_slow_down() {
    let github = GitHub::default();
    github.answer(DEVICE, 200, device(600));
    github.answer(TOKEN, 200, json!({"error": "authorization_pending"}));
    github.answer(TOKEN, 200, json!({"error": "slow_down"}));
    github.answer(TOKEN, 200, json!({"access_token": "fake-github-token"}));
    github.answer(USER, 200, json!({"id": 7, "login": "octo-fake"}));
    github.answer(EXCHANGE, 200, copilot_token("fake-copilot-token"));
    let bundle = signed_in(&github).await.unwrap();
    assert_eq!(bundle.file_name(), "copilot-7.json");
    assert_eq!(bundle.github_token, "fake-github-token");
    assert_eq!(bundle.login, "octo-fake");
    assert_eq!(bundle.token.value, "fake-copilot-token");
    assert_eq!(bundle.token.api, DEFAULT_API);

    let seen = github.seen.lock().unwrap();
    assert_eq!(seen[0].body, "client_id=Iv1.b507a08c87ecfe98&scope=read%3Auser");
    let polls: Vec<&Seen> = seen.iter().filter(|s| s.path == TOKEN).collect();
    assert_eq!(polls.len(), 3);
    assert!(polls[2].body.contains("device_code=fake-device-code"));
    // One second before, six after.
    assert!(polls[2].at - polls[1].at >= UNIT * 6);
    for path in [USER, EXCHANGE] {
        let request = seen.iter().find(|s| s.path == path).unwrap();
        assert_eq!(request.authorization, "Bearer fake-github-token", "{path}");
    }
}

#[tokio::test]
async fn a_denied_or_expired_code_ends_the_flow() {
    for (lifetime, answer, told) in [
        (600, "access_denied", "copilot: access was denied by user"),
        (600, "expired_token", CODE_EXPIRED),
        // Never approved: the code's own lifetime ends the wait.
        (3, "authorization_pending", CODE_EXPIRED),
        (
            600,
            "planted-secret",
            "copilot: GitHub refused the device authorization",
        ),
    ] {
        let github = GitHub::default();
        github.answer(DEVICE, 200, device(lifetime));
        github.answer(TOKEN, 200, json!({"error": answer}));
        assert_eq!(refusal(&github).await.1, told, "{answer}");
        assert_eq!(github.requests(USER), 0, "{answer}");
    }
}

#[tokio::test]
async fn device_poll_stops_on_terminal_answers() {
    for (status, answer, expected, told) in [
        (200, json!({}), 502, "copilot: unexpected poll answer (HTTP 200)"),
        (
            400,
            json!({"error": "unknown"}),
            400,
            "copilot: GitHub refused the device authorization",
        ),
        (
            429,
            json!({"error": "access_denied"}),
            403,
            "copilot: access was denied by user",
        ),
    ] {
        let github = GitHub::default();
        github.answer(DEVICE, 200, device(600));
        github.answer(TOKEN, status, answer);
        github.answer(TOKEN, 200, json!({"access_token": "fake-github-token"}));
        assert_eq!(refusal(&github).await, (expected, told.to_owned()));
        assert_eq!(github.requests(TOKEN), 1, "{status}");
    }
}

#[tokio::test]
async fn device_poll_retries_transient_failures() {
    for (status, answer) in [
        (503, json!({"message": "unavailable"})),
        (429, json!("rate limited")),
        (429, json!({"error": "try_again"})),
        (CUT, json!({})),
    ] {
        let github = GitHub::default();
        github.answer(DEVICE, 200, device(600));
        github.answer(TOKEN, status, answer);
        github.answer(TOKEN, 200, json!({"access_token": "fake-github-token"}));
        github.answer(USER, 200, json!({"id": 7, "login": "octo-fake"}));
        github.answer(EXCHANGE, 200, copilot_token("fake-copilot-token"));
        assert!(signed_in(&github).await.is_ok(), "{status}");
        assert_eq!(github.requests(TOKEN), 2);
    }
}

#[tokio::test]
async fn the_user_is_sent_to_githubs_device_page_only() {
    for address in [
        "",
        "http://github.com/login/device",
        "https://github.com/login/device/",
        "https://github.com/login/device?next=x",
        "https://github.com.evil.example/login/device",
        "https://evil.example/login/device",
    ] {
        let github = GitHub::default();
        let mut answer = device(600);
        answer["verification_uri"] = json!(address);
        github.answer(DEVICE, 200, answer);
        assert_eq!(refusal(&github).await, (502, INVALID.to_owned()), "{address}");
        assert_eq!(github.requests(TOKEN), 0, "{address}");
    }
    // A moved host may name its own page.
    let github = GitHub::default();
    let auth = github.auth().await;
    let mut answer = device(600);
    answer["verification_uri"] = json!(format!("{}/login/device", auth.github));
    github.answer(DEVICE, 200, answer);
    assert!(auth.start_device_flow().await.is_ok());
}

#[tokio::test]
async fn a_code_lives_as_long_as_the_answer_says_up_to_an_hour() {
    for (said, kept) in [
        (Some(900), Some(900)),
        (Some(3600), Some(3600)),
        (Some(7200), Some(3600)),
        (Some(0), None),
        (None, None),
    ] {
        let github = GitHub::default();
        let mut answer = device(said.unwrap_or_default());
        if said.is_none() {
            answer.as_object_mut().unwrap().remove("expires_in");
        }
        github.answer(DEVICE, 200, answer);
        match github.auth().await.start_device_flow().await {
            Ok(code) => assert_eq!(Some(code.expires_in), kept, "{said:?}"),
            Err(error) => assert_eq!((kept, text(&error)), (None, INVALID.to_owned()), "{said:?}"),
        }
    }
}

#[tokio::test]
async fn the_code_is_polled_past_a_quarter_of_an_hour() {
    let github = GitHub::default();
    let mut answer = device(3000);
    answer["interval"] = json!(500);
    github.answer(DEVICE, 200, answer);
    github.answer(TOKEN, 200, json!({"error": "authorization_pending"}));
    github.answer(TOKEN, 200, json!({"access_token": "fake-github-token"}));
    github.answer(USER, 200, json!({"id": 7, "login": "octo-fake"}));
    github.answer(EXCHANGE, 200, copilot_token("fake-copilot-token"));
    // The second poll comes 1,000 server seconds in.
    let auth = github.auth().await.with_poll_unit(Duration::from_millis(1));
    let code = auth.start_device_flow().await.unwrap();
    assert!(auth.wait_for_authorization(&code).await.is_ok());
}

#[tokio::test]
async fn an_account_without_a_subscription_is_refused() {
    for status in [403, 404] {
        let github = approving((status, json!({"message": "planted-secret"})));
        assert_eq!(refusal(&github).await, (403, NO_SUBSCRIPTION.to_owned()));
    }
}

#[tokio::test]
async fn an_error_carries_nothing_of_the_answer() {
    for (answer, told) in [
        (
            (500, json!({"token": "planted-secret"})),
            "copilot: token exchange failed (HTTP 500)",
        ),
        (
            (200, json!({"token": "planted-secret", "expires_at": "planted-secret"})),
            "copilot: token exchange: invalid answer",
        ),
        (
            (200, copilot_token("planted-secret;proxy-ep=proxy.evil.example")),
            "copilot: the Copilot API address is not trusted",
        ),
    ] {
        assert_eq!(refusal(&approving(answer)).await.1, told);
    }
}

#[tokio::test]
async fn no_redirect_is_followed() {
    let github = GitHub::default();
    github.answer(DEVICE, 307, json!({}));
    github.answer("/elsewhere", 200, device(600));
    assert_eq!(refusal(&github).await.0, 307);
    assert_eq!(github.requests("/elsewhere"), 0);
}

#[test]
fn only_the_copilot_hosts_over_https_are_accepted() {
    for host in API_HOSTS {
        let want = Some(format!("https://{host}"));
        assert_eq!(api_address(&format!("https://{host}"), ""), want);
        assert_eq!(api_address(&format!("https://{host}/"), ""), want);
    }
    for refused in [
        "http://api.githubcopilot.com",
        "api.githubcopilot.com",
        "//api.githubcopilot.com",
        "https://evil.example",
        "https://githubcopilot.com",
        "https://proxy.individual.githubcopilot.com",
        "https://api.githubcopilot.com.evil.example",
        "https://API.githubcopilot.com",
        "https://user@api.githubcopilot.com",
        "https://api.githubcopilot.com:443",
        "https://api.githubcopilot.com:8443",
        "https://api.githubcopilot.com//",
        "https://api.githubcopilot.com/v1",
        "https://api.githubcopilot.com?x=1",
        "https://api.githubcopilot.com#x",
    ] {
        assert_eq!(api_address(refused, ""), None, "{refused}");
    }

    let business = Some("https://api.business.githubcopilot.com".to_owned());
    let token = "tid=fake;proxy-ep=proxy.business.githubcopilot.com;exp=1";
    assert_eq!(api_address("", token), business);
    assert_eq!(api_address("", "proxy-ep=api.business.githubcopilot.com"), business);
    assert_eq!(api_address("", "tid=fake"), Some(DEFAULT_API.to_owned()));
    for refused in ["proxy-ep=evil.example", "proxy-ep=proxy.evil.example", "proxy-ep="] {
        assert_eq!(api_address("", refused), None, "{refused}");
    }
    // The exchange's own address wins over the token's.
    let named = api_address("https://api.enterprise.githubcopilot.com", token);
    assert_eq!(named.as_deref(), Some("https://api.enterprise.githubcopilot.com"));
    assert_eq!(api_address("https://evil.example", token), None);
}

#[test]
fn signing_in_again_replaces_the_credential_of_the_account() {
    let dir = std::env::temp_dir().join(format!("copilot-login-{}", uuid::Uuid::new_v4()));
    let bundle = |github: &str, copilot: &str| Bundle {
        github_token: github.into(),
        account_id: 7,
        login: "octo-fake".into(),
        token: CopilotToken {
            value: copilot.into(),
            expires: Utc::now() + chrono::Duration::minutes(30),
            api: DEFAULT_API.into(),
        },
    };
    let path = save_login(&dir, &bundle("first-github", "first-copilot"), None).unwrap();
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
    let mut edited = read();
    edited["priority"] = json!(3);
    std::fs::write(&path, edited.to_string()).unwrap();

    let again = save_login(&dir, &bundle("second-github", "second-copilot"), None).unwrap();
    assert_eq!(again, path);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    let saved = read();
    for (key, value) in [
        ("type", "copilot"),
        ("auth_kind", "oauth"),
        ("access_token", "second-copilot"),
        ("refresh_token", "second-github"),
        ("account_id", "7"),
        ("login", "octo-fake"),
        ("base_url", DEFAULT_API),
    ] {
        assert_eq!(saved[key], value, "{key}");
    }
    assert_eq!(saved["priority"], 3);
    assert!(saved["expired"].is_string());
    std::fs::remove_dir_all(dir).unwrap();
}
