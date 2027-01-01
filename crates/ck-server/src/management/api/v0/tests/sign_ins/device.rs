//! Each device-code sign-in from its start to its end.

use super::whole::{Account, Idp, Script, Token, assert_failed, cancel, ends, recorded};
use super::*;

struct Device {
    account: Account,
    script: Script,
    refused: &'static str,
    expired: &'static str,
    /// A model to ask for and the token that request carries.
    request: (&'static str, &'static str),
}

fn pending(status: u16) -> Option<(u16, Value)> {
    Some((status, json!({"error": "authorization_pending"})))
}

fn xai() -> Device {
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/fixtures/xai_auth_go.json"
    )))
    .unwrap();
    let mut cases = fixture["login"].as_array().unwrap().iter();
    let case = cases
        .find(|c| c["name"] == "subject_only_merges_existing_file")
        .unwrap();
    let body = |i: usize| -> Value { serde_json::from_str(case["script"][i]["body"].as_str().unwrap()).unwrap() };
    Device {
        account: Account {
            provider: "xai",
            listed: ("name", "xai-acct-7.json"),
            tokens: vec![("access_token", "at-2")],
        },
        script: Script {
            token_path: "/oauth2/token",
            answers: vec![
                ("/.well-known/openid-configuration", body(0)),
                ("/oauth2/device/code", body(1)),
            ],
            pending: pending(400),
            granted: body(2),
        },
        refused: "Authentication failed: xai device authorization denied",
        expired: "Authentication failed: xai device code expired",
        request: ("grok-4.5", "at-2"),
    }
}

fn meta() -> Device {
    let [device, _, granted, mint] = recorded(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/device_fixtures/meta/login.json"
    )))
    .try_into()
    .unwrap();
    Device {
        account: Account {
            provider: "meta",
            listed: ("label", "Some.User+tag@Example.com"),
            tokens: vec![("access_token", "mk-login"), ("dca_token", "dca:login-token")],
        },
        script: Script {
            token_path: "/oidc/device/token/",
            answers: vec![("/oidc/device/authorization/", device), ("/muse-code/key", mint)],
            pending: pending(400),
            granted,
        },
        refused: "Authentication failed: meta auth: access was denied by user",
        expired: "Authentication failed: meta auth: device code has expired",
        request: ("muse-spark-1.3", "mk-login"),
    }
}

fn kimi(provider: &'static str, domain: &'static str, fixture: &str) -> Device {
    let [device, waits, granted] = recorded(fixture).try_into().unwrap();
    Device {
        account: Account {
            provider,
            listed: ("label", provider),
            tokens: vec![
                ("access_token", "login-access"),
                ("refresh_token", "login-refresh"),
                ("domain", domain),
            ],
        },
        script: Script {
            token_path: "/api/oauth/token",
            answers: vec![("/api/oauth/device_authorization", device)],
            pending: Some((200, waits)),
            granted,
        },
        refused: "Authentication failed: kimi: access denied by user",
        expired: "Authentication failed: kimi: device code expired",
        request: ("kimi-k2", "login-access"),
    }
}

fn copilot() -> Device {
    let device = json!({"device_code": "fake-device-code", "user_code": "FAKE-CODE",
        "verification_uri": "https://github.com/login/device", "expires_in": 600, "interval": 1});
    let api = "fake-copilot-token;proxy-ep=proxy.business.githubcopilot.com";
    let exchange = json!({"token": api, "expires_at": chrono::Utc::now().timestamp() + 1800});
    Device {
        account: Account {
            provider: "copilot",
            listed: ("label", "octo-fake"),
            tokens: vec![("access_token", api), ("refresh_token", "fake-github-token")],
        },
        script: Script {
            token_path: "/login/oauth/access_token",
            answers: vec![
                ("/login/device/code", device),
                ("/user", json!({"id": 7, "login": "octo-fake"})),
                ("/copilot_internal/v2/token", exchange),
            ],
            pending: pending(200),
            granted: json!({"access_token": "fake-github-token"}),
        },
        refused: "Authentication failed: copilot: access was denied by user",
        expired: "Authentication failed: copilot: the device code has expired",
        request: ("copilot/gemini-4-argon", api),
    }
}

fn devices() -> [Device; 5] {
    let kimi_com = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/device_fixtures/kimi/login-kimi.json"
    ));
    let kimi_ai = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/device_fixtures/kimi/login-kimi-ai.json"
    ));
    let (com, ai) = (kimi("kimi", "kimi.com", kimi_com), kimi("kimi-ai", "kimi.ai", kimi_ai));
    [xai(), meta(), com, ai, copilot()]
}

impl Device {
    async fn provider(&self, token: Token) -> (Idp, Served) {
        let idp = Idp::serve(self.account.provider, self.script.clone(), token).await;
        let server = with_provider(&idp.base);
        (idp, server)
    }

    /// The path of a sign-in that `server` has started.
    async fn start(&self, server: &Served) -> String {
        let body = json!({"provider": self.account.provider}).to_string();
        let (status, started) = server.keyed(Method::POST, START, &body).await;
        assert_eq!(status, 202, "{started}");
        assert_eq!(started["flow"], "device", "{started}");
        format!("{START}/{}", started["id"].as_str().unwrap())
    }

    async fn sign_in(&self, server: &Served) -> Value {
        let path = self.start(server).await;
        ends(server, &path).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_device_sign_in_stores_the_account_and_sends_its_token() {
    for device in devices() {
        let (idp, server) = device.provider(Token::Grants).await;
        let ended = device.sign_in(&server).await;
        device.account.assert_signed_in(&server, &ended).await;
        assert_eq!(idp.asked(), 2, "{}: one pending poll", device.account.provider);
        let (model, token) = device.request;
        device.account.assert_answers(&server, &idp, model, token).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_or_expired_device_code_stores_nothing() {
    for device in devices() {
        for (token, error) in [(Token::Refuses, device.refused), (Token::Expires, device.expired)] {
            let (_, server) = device.provider(token).await;
            let ended = device.sign_in(&server).await;
            assert_failed(&server, &ended, error);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn one_failed_poll_is_ridden_out() {
    for device in devices() {
        let (_, server) = device.provider(Token::FailsOnce).await;
        let ended = device.sign_in(&server).await;
        device.account.assert_signed_in(&server, &ended).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_token_endpoint_that_stays_broken_ends_with_the_code() {
    let device = meta();
    let (idp, server) = device.provider(Token::Broken).await;
    let ended = device.sign_in(&server).await;
    let error = "Authentication failed: meta auth: authorization timed out or canceled: context deadline exceeded";
    assert_failed(&server, &ended, error);
    assert!(
        idp.asked() > 100,
        "it polled on until the code expired: {}",
        idp.asked()
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_device_sign_in_stops_polling() {
    for device in devices() {
        let (idp, server) = device.provider(Token::Pends).await;
        let path = device.start(&server).await;
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert!(idp.asked() > 0, "{}", device.account.provider);
        cancel(&server, &path).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        let asked = idp.asked();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(idp.asked(), asked, "{}: it polls on", device.account.provider);
        assert!(server.stored().is_empty());
    }
}
