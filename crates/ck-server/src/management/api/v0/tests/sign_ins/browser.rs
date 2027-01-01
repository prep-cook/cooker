//! Each browser-callback sign-in from its start to its end.

use super::whole::{Account, Idp, Script, Token, assert_failed, cancel, ends, recorded};
use super::*;

struct Browser {
    account: Account,
    script: Script,
    /// Where the provider's redirect arrives on this server.
    redirect: &'static str,
    /// What that address answers to a state nobody waits for.
    wrong_state: u16,
    /// Absent where `a_sign_in_goes_from_its_start_to_its_end` proves the refusal.
    refused: Option<&'static str>,
    timed_out: &'static str,
    failed_exchange: &'static str,
    /// Absent where `a_cancelled_sign_in_is_gone` proves the cancellation.
    cancels: bool,
    request: (&'static str, &'static str),
}

fn claude() -> Browser {
    let account = json!({"uuid": "acct-1", "email_address": "a@example.invalid"});
    let organization = json!({"uuid": "org-1", "name": "Org"});
    let profile = json!({"account": {"uuid": "acct-1", "email": "a@example.invalid"}, "organization": organization});
    let granted = json!({"access_token": "sk-ant-oat-login-fake", "refresh_token": "fake-r",
        "expires_in": 3600, "account": account, "organization": organization});
    Browser {
        account: Account {
            provider: "claude",
            listed: ("label", "a@example.invalid"),
            tokens: vec![("access_token", "sk-ant-oat-login-fake"), ("refresh_token", "fake-r")],
        },
        script: Script {
            token_path: "/v1/oauth/token",
            answers: vec![
                ("/api/oauth/profile", profile),
                ("/api/oauth/claude_cli/roles", json!({})),
            ],
            pending: None,
            granted,
        },
        redirect: "/anthropic/callback",
        wrong_state: 200,
        refused: None,
        timed_out: "Timeout waiting for OAuth callback",
        failed_exchange: "Failed to exchange authorization code for tokens: HTTP 500",
        cancels: true,
        request: ("claude-sonnet-4-5-20250929", "sk-ant-oat-login-fake"),
    }
}

fn codex() -> Browser {
    let granted = json!({"access_token": "fake-access-token", "refresh_token": "fake-refresh-token",
        "id_token": ID_TOKEN, "token_type": "Bearer", "expires_in": 3600});
    Browser {
        account: Account {
            provider: "codex",
            listed: ("label", "sign-in@example.invalid"),
            tokens: vec![
                ("access_token", "fake-access-token"),
                ("refresh_token", "fake-refresh-token"),
            ],
        },
        script: Script {
            token_path: "/oauth/token",
            answers: Vec::new(),
            pending: None,
            granted,
        },
        redirect: "/codex/callback",
        wrong_state: 200,
        refused: Some("Bad Request"),
        timed_out: "Timeout waiting for OAuth callback",
        failed_exchange: "Failed to exchange authorization code for tokens: token exchange failed with status 500",
        cancels: false,
        request: ("gpt-5.5", "fake-access-token"),
    }
}

fn antigravity() -> Browser {
    let fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/fixtures/antigravity_go.json"
    )))
    .unwrap();
    let mut cases = fixture["auth"].as_array().unwrap().iter();
    let case = cases.find(|c| c["name"] == "complete_basic").unwrap();
    let body = |i: usize| -> Value { serde_json::from_str(case["replies"][i]["body"].as_str().unwrap()).unwrap() };
    Browser {
        account: Account {
            provider: "antigravity",
            listed: ("label", "user@example.com"),
            tokens: vec![
                ("access_token", "ya29.fake-new"),
                ("refresh_token", "1//fake-refresh-new"),
                ("project_id", "proj-1"),
            ],
        },
        script: Script {
            token_path: "/token",
            answers: vec![
                ("/oauth2/v2/userinfo", body(1)),
                ("/v1internal:loadCodeAssist", body(2)),
            ],
            pending: None,
            granted: body(0),
        },
        redirect: "/antigravity/callback",
        wrong_state: 200,
        refused: Some("Authentication failed"),
        timed_out: "OAuth flow timed out",
        failed_exchange: "Failed to exchange token: HTTP 500",
        cancels: true,
        request: ("gemini-3-flash", "ya29.fake-new"),
    }
}

fn devin() -> Browser {
    let [granted] = recorded(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ck-provider/tests/device_fixtures/devin/exchange-ok.json"
    )))
    .try_into()
    .unwrap();
    let profile = json!({"user_name": "Profile Name", "user_id": "pid-1", "org_id": "porg"});
    let session = "devin-session-token$eyJexchanged";
    Browser {
        account: Account {
            provider: "devin",
            listed: ("label", "devin"),
            tokens: vec![("api_key", session), ("session_token", session), ("user_id", "pid-1")],
        },
        script: Script {
            token_path: "/auth/cli/token",
            answers: vec![("/v3/self", profile)],
            pending: None,
            granted,
        },
        redirect: "/callback",
        wrong_state: 400,
        refused: Some("Devin authorization denied"),
        timed_out: "Timeout waiting for OAuth callback",
        failed_exchange: "Failed to exchange authorization code for tokens: HTTP 500",
        cancels: true,
        request: ("devin/swe-1-6-slow", "eyJexchanged"),
    }
}

fn browsers() -> [Browser; 4] {
    [claude(), codex(), antigravity(), devin()]
}

impl Browser {
    async fn provider(&self, token: Token) -> (Idp, Served, impl Future<Output = std::io::Result<()>> + use<>) {
        let idp = Idp::serve(self.account.provider, self.script.clone(), token).await;
        let server = with_provider(&idp.base);
        // Devin's redirect names the port of the running listener.
        let (_, listener) = super::address::listen(&server).await;
        (idp, server, listener)
    }

    /// The provider's redirect with `query`.
    async fn answer(&self, server: &Served, query: &str) -> u16 {
        server
            .open(Method::GET, &format!("{}?{query}", self.redirect), "")
            .await
            .0
    }

    /// A started sign-in whose page the browser has opened.
    async fn start(&self, server: &Served, idp: &Idp) -> Started {
        let started = server.start(self.account.provider).await;
        idp.opened(&started.address);
        started
    }

    /// A sign-in that the person approves, once it has ended.
    async fn approved(&self, server: &Served, idp: &Idp) -> Value {
        let started = self.start(server, idp).await;
        assert_eq!(
            self.answer(server, &format!("state={}&code=c", started.state)).await,
            200
        );
        ends(server, &started.path).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_browser_sign_in_stores_the_account_and_sends_its_token() {
    for browser in browsers() {
        let (idp, server, _listener) = browser.provider(Token::Grants).await;
        let started = browser.start(&server, &idp).await;
        let wrong = browser.answer(&server, "state=nobody-waits-for-this&code=c").await;
        assert_eq!(wrong, browser.wrong_state, "{}", browser.account.provider);
        let (_, now) = server.keyed(Method::GET, &started.path, "").await;
        assert_eq!(now["status"], "pending", "{now}");
        assert_eq!(idp.asked(), 0);
        let approved = format!("state={}&code=c", started.state);
        assert_eq!(browser.answer(&server, &approved).await, 200);
        let ended = ends(&server, &started.path).await;
        browser.account.assert_signed_in(&server, &ended).await;
        let (model, token) = browser.request;
        browser.account.assert_answers(&server, &idp, model, token).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_browser_sign_in_stores_nothing() {
    for browser in browsers() {
        let Some(error) = browser.refused else {
            continue;
        };
        let (idp, server, _listener) = browser.provider(Token::Grants).await;
        let started = server.start(browser.account.provider).await;
        let denied = format!("state={}&error=access_denied", started.state);
        assert_eq!(browser.answer(&server, &denied).await, 200);
        let ended = ends(&server, &started.path).await;
        assert_failed(&server, &ended, error);
        assert_eq!(idp.asked(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_browser_sign_in_nobody_finishes_expires() {
    for browser in browsers() {
        let (idp, server, _listener) = browser.provider(Token::Grants).await;
        let started = server.start(browser.account.provider).await;
        let ended = ends(&server, &started.path).await;
        assert_failed(&server, &ended, browser.timed_out);
        browser
            .answer(&server, &format!("state={}&code=late", started.state))
            .await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(idp.asked(), 0, "{}: a late code is exchanged", browser.account.provider);
        assert!(server.stored().is_empty());
    }
}

/// A code is exchanged once: a failed exchange ends its sign-in, and the next one works.
#[tokio::test(start_paused = true)]
async fn a_failed_code_exchange_is_named_and_a_new_sign_in_works() {
    for browser in browsers() {
        let (idp, server, _listener) = browser.provider(Token::FailsOnce).await;
        let ended = browser.approved(&server, &idp).await;
        assert_failed(&server, &ended, browser.failed_exchange);
        let ended = browser.approved(&server, &idp).await;
        browser.account.assert_signed_in(&server, &ended).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_browser_sign_in_cancelled_while_it_waits_stores_nothing() {
    for browser in browsers().into_iter().filter(|browser| browser.cancels) {
        let (idp, server, _listener) = browser.provider(Token::Grants).await;
        let started = server.start(browser.account.provider).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancel(&server, &started.path).await;
        browser
            .answer(&server, &format!("state={}&code=late", started.state))
            .await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(idp.asked(), 0, "{}", browser.account.provider);
        assert!(server.stored().is_empty());
    }
}
