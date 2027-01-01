//! Each login command run to its end against a provider on loopback: it exits zero and the
//! database holds the account's tokens. The command asks that provider through
//! `COOKER_TEST_LOGIN_BASE`, which only a debug build reads.
#![cfg(debug_assertions)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;
use serde_json::{Value, json};

#[path = "support/login_command.rs"]
mod login_command;
use login_command::{Running, browser_login_on_a_port, command, in_query};
#[path = "support/token_request.rs"]
mod token_request;
use token_request::{Proof, challenge_of, is_token_request};

/// An unsigned token for `sign-in@example.invalid`.
const ID_TOKEN: &str = "eyJhbGciOiJub25lIn0.eyJlbWFpbCI6InNpZ24taW5AZXhhbXBsZS5pbnZhbGlkIiwiaHR0cHM6Ly9hcGkub3BlbmFpLmNvbS9hdXRoIjp7ImNoYXRncHRfYWNjb3VudF9pZCI6ImZha2UtYWNjb3VudCJ9fQ.fake-signature";

type Answers = Vec<(&'static str, Value)>;

/// A provider on loopback that answers each path with its body, and its token path only to
/// the request of its sign-in. It is also the command's proxy, so a request meant for any
/// other host ends here and is refused.
#[derive(Clone)]
struct StandIn {
    base: String,
    provider: &'static str,
    token_path: &'static str,
    /// The authorization code the sign-in trades, where its answers name no device code.
    code: &'static str,
    answers: Arc<Answers>,
    /// The `code_challenge` of the sign-in page the command printed.
    challenge: Arc<Mutex<Option<String>>>,
}

impl StandIn {
    fn serve(provider: &'static str, token_path: &'static str, code: &'static str, answers: Answers) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stand_in = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            provider,
            token_path,
            code,
            answers: Arc::new(answers),
            challenge: Arc::default(),
        };
        let serving = stand_in.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let serving = serving.clone();
                std::thread::spawn(move || serving.answer(stream.unwrap()));
            }
        });
        stand_in
    }

    /// The command in `dir` that asks this provider.
    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = command(dir, args, &self.base);
        command.env("COOKER_TEST_LOGIN_BASE", &self.base);
        command
    }

    fn opened(&self, page: &url::Url) {
        *self.challenge.lock().unwrap() = in_query(page, "code_challenge");
    }

    /// Whether the request is not the one `path` grants something to.
    fn refuses(&self, path: &str, body: &[u8]) -> bool {
        if path == "/api/accounts/deviceauth/token" {
            let poll = json!({"device_auth_id": "loopback", "user_code": "FAKE-CODE"});
            return serde_json::from_slice::<Value>(body).ok() != Some(poll);
        }
        if path != self.token_path {
            return false;
        }
        let device = self.answers.iter().find_map(|(_, body)| body["device_code"].as_str());
        let challenge = self.challenge.lock().unwrap();
        let proof = match device {
            Some(device) => Proof::DeviceCode(device),
            None => Proof::Code(self.code, challenge.as_deref()),
        };
        !is_token_request(self.provider, proof, body)
    }

    fn answer(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut sent = Vec::new();
        reader.take(length).read_to_end(&mut sent).unwrap();
        let target = first.split_whitespace().nth(1).unwrap_or_default();
        // A request through a proxy names the whole address.
        let local = target
            .strip_prefix("http://")
            .and_then(|rest| rest.find('/').map(|at| &rest[at..]));
        let path = local.unwrap_or(target).split('?').next().unwrap_or_default();
        let (status, body) = match self.answers.iter().find(|(served, _)| *served == path) {
            _ if self.refuses(path, &sent) => ("400 Bad Request", json!({"error": "invalid_request"}).to_string()),
            Some((_, body)) => ("200 OK", body.to_string()),
            None => ("404 Not Found", String::new()),
        };
        let head = "Content-Type: application/json\r\nConnection: close\r\nContent-Length";
        let _ = write!(stream, "HTTP/1.1 {status}\r\n{head}: {}\r\n\r\n{body}", body.len());
    }
}

/// The recorded answers `fixture` lists, in their order.
fn recorded(fixture: &str) -> Vec<Value> {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let responses = fixture["responses"].as_array().unwrap();
    let body = |reply: &Value| serde_json::from_str(reply["body"].as_str().unwrap()).unwrap();
    responses.iter().map(body).collect()
}

/// A login that has succeeded: the database the command wrote, opened again after it has
/// ended, holds one account whose members are `tokens`.
fn signed_in(dir: &Path, running: Running, display: &str, tokens: &[(&str, &str)]) {
    let output = running.finish();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&format!("{display} authentication successful!")),
        "{stdout}"
    );
    let database = Arc::new(ConfigStore::open(&dir.join("cooker.db")).unwrap());
    let documents = CredentialDb::initialize(database).unwrap().documents().unwrap();
    let [(path, bytes)] = documents.as_slice() else {
        panic!("{display}: {} documents; {stdout}", documents.len());
    };
    let name = path.file_name().unwrap().to_str().unwrap();
    let said = |line: &str| line.starts_with("Authentication saved to ") && line.ends_with(name);
    assert!(stdout.lines().any(said), "{name}: {stdout}");
    let document: Value = serde_json::from_slice(bytes).unwrap();
    for (member, value) in tokens {
        assert_eq!(document[member], *value, "{display} {member}: {document}");
    }
}

/// A device login: the code is approved at the first poll.
fn device_login(flag: &str, stand_in: &StandIn, display: &str, tokens: &[(&str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let running = Running::start(stand_in.command(dir.path(), &[flag, "--no-browser"]));
    signed_in(dir.path(), running, display, tokens);
}

/// A browser login, whose redirect arrives at `path` of the command's listener.
fn browser_login(flag: &str, path: &str, stand_in: &StandIn, display: &str, tokens: &[(&str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let (mut running, port, page) = browser_login_on_a_port(|port| {
        let args = [flag, "--no-browser", "--oauth-callback-port", &port.to_string()];
        stand_in.command(dir.path(), &args)
    });
    stand_in.opened(&page);
    let state = in_query(&page, "state").unwrap();
    running.call_back(port, &format!("{path}?code=c&state={state}"));
    signed_in(dir.path(), running, display, tokens);
}

fn codex_answers() -> Answers {
    let code = json!({"device_auth_id": "loopback", "usercode": "FAKE-CODE", "interval": "1"});
    let approval = json!({"authorization_code": "loopback-code", "code_verifier": "loopback-verifier",
        "code_challenge": "loopback-challenge"});
    let granted = json!({"access_token": "fake-access-token", "refresh_token": "fake-refresh-token",
        "id_token": ID_TOKEN, "token_type": "Bearer", "expires_in": 3600});
    vec![
        ("/api/accounts/deviceauth/usercode", code),
        ("/api/accounts/deviceauth/token", approval),
        ("/oauth/token", granted),
    ]
}

const CODEX_STORED: [(&str, &str); 2] = [
    ("access_token", "fake-access-token"),
    ("refresh_token", "fake-refresh-token"),
];

#[test]
fn codex_login() {
    let stand_in = StandIn::serve("codex", "/oauth/token", "c", codex_answers());
    browser_login("--codex-login", "/auth/callback", &stand_in, "Codex", &CODEX_STORED);
}

#[test]
fn codex_device_login() {
    let stand_in = StandIn::serve("codex", "/oauth/token", "loopback-code", codex_answers());
    // There is no page: the approval brings the verifier itself.
    *stand_in.challenge.lock().unwrap() = Some(challenge_of("loopback-verifier"));
    device_login("--codex-device-login", &stand_in, "Codex", &CODEX_STORED);
}

#[test]
fn claude_login() {
    let account = json!({"uuid": "acct-1", "email_address": "a@example.invalid"});
    let organization = json!({"uuid": "org-1", "name": "Org"});
    let profile = json!({"account": {"uuid": "acct-1", "email": "a@example.invalid"}, "organization": organization});
    let granted = json!({"access_token": "sk-ant-oat-login-fake", "refresh_token": "fake-r",
        "expires_in": 3600, "account": account, "organization": organization});
    let answers = vec![
        ("/v1/oauth/token", granted),
        ("/api/oauth/profile", profile),
        ("/api/oauth/claude_cli/roles", json!({})),
    ];
    let stand_in = StandIn::serve("claude", "/v1/oauth/token", "c", answers);
    let tokens = [("access_token", "sk-ant-oat-login-fake"), ("refresh_token", "fake-r")];
    browser_login("--claude-login", "/callback", &stand_in, "Claude", &tokens);
}

#[test]
fn antigravity_login() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../ck-provider/tests/fixtures/antigravity_go.json")).unwrap();
    let mut cases = fixture["auth"].as_array().unwrap().iter();
    let case = cases.find(|case| case["name"] == "complete_basic").unwrap();
    let body = |i: usize| -> Value { serde_json::from_str(case["replies"][i]["body"].as_str().unwrap()).unwrap() };
    let answers = vec![
        ("/token", body(0)),
        ("/oauth2/v2/userinfo", body(1)),
        ("/v1internal:loadCodeAssist", body(2)),
    ];
    let stand_in = StandIn::serve("antigravity", "/token", "c", answers);
    let tokens = [("access_token", "ya29.fake-new"), ("project_id", "proj-1")];
    browser_login(
        "--antigravity-login",
        "/oauth-callback",
        &stand_in,
        "Antigravity",
        &tokens,
    );
}

/// Without a browser the person pastes the code.
#[test]
fn devin_login() {
    let [granted] = recorded(include_str!(
        "../../ck-provider/tests/device_fixtures/devin/exchange-ok.json"
    ))
    .try_into()
    .unwrap();
    let profile = json!({"user_name": "Profile Name", "user_id": "pid-1", "org_id": "porg"});
    let answers = vec![("/auth/cli/token", granted), ("/v3/self", profile)];
    let stand_in = StandIn::serve("devin", "/auth/cli/token", "code-1", answers);
    let dir = tempfile::tempdir().unwrap();
    let mut running = Running::start(stand_in.command(dir.path(), &["--devin-login", "--no-browser"]));
    stand_in.opened(&running.page().expect("a sign-in page"));
    running.say(b"code-1\n");
    let session = "devin-session-token$eyJexchanged";
    let tokens = [("api_key", session), ("user_id", "pid-1")];
    signed_in(dir.path(), running, "Devin", &tokens);
}

fn kimi_login(provider: &'static str, flag: &str, fixture: &str, display: &str, domain: &str) {
    let [mut device, _, granted] = recorded(fixture).try_into().unwrap();
    // The recorded second between polls would be waited out.
    device["interval"] = json!(0);
    let answers = vec![
        ("/api/oauth/device_authorization", device),
        ("/api/oauth/token", granted),
    ];
    let stand_in = StandIn::serve(provider, "/api/oauth/token", "", answers);
    let tokens = [("access_token", "login-access"), ("domain", domain)];
    device_login(flag, &stand_in, display, &tokens);
}

#[test]
fn kimi_com_login() {
    let fixture = include_str!("../../ck-provider/tests/device_fixtures/kimi/login-kimi.json");
    kimi_login("kimi", "--kimi-login", fixture, "Kimi", "kimi.com");
}

#[test]
fn kimi_ai_login() {
    let fixture = include_str!("../../ck-provider/tests/device_fixtures/kimi/login-kimi-ai.json");
    kimi_login("kimi-ai", "--kimi-ai-login", fixture, "Kimi.ai", "kimi.ai");
}

#[test]
fn xai_login() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../ck-provider/tests/fixtures/xai_auth_go.json")).unwrap();
    let mut cases = fixture["login"].as_array().unwrap().iter();
    let case = cases
        .find(|case| case["name"] == "subject_only_merges_existing_file")
        .unwrap();
    let body = |i: usize| -> Value { serde_json::from_str(case["script"][i]["body"].as_str().unwrap()).unwrap() };
    let answers = vec![
        ("/.well-known/openid-configuration", body(0)),
        ("/oauth2/device/code", body(1)),
        ("/oauth2/token", body(2)),
    ];
    let stand_in = StandIn::serve("xai", "/oauth2/token", "", answers);
    device_login("--xai-login", &stand_in, "xAI", &[("access_token", "at-2")]);
}

#[test]
fn meta_login() {
    let [device, _, granted, mint] = recorded(include_str!("../../ck-provider/tests/device_fixtures/meta/login.json"))
        .try_into()
        .unwrap();
    let answers = vec![
        ("/oidc/device/authorization/", device),
        ("/oidc/device/token/", granted),
        ("/muse-code/key", mint),
    ];
    let stand_in = StandIn::serve("meta", "/oidc/device/token/", "", answers);
    let tokens = [("access_token", "mk-login"), ("dca_token", "dca:login-token")];
    device_login("--meta-login", &stand_in, "Meta", &tokens);
}

#[test]
fn copilot_login() {
    let device = json!({"device_code": "fake-device-code", "user_code": "FAKE-CODE",
        "verification_uri": "https://github.com/login/device", "expires_in": 600, "interval": 1});
    let api = "fake-copilot-token;proxy-ep=proxy.business.githubcopilot.com";
    let expires = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 1800;
    let answers = vec![
        ("/login/device/code", device),
        (
            "/login/oauth/access_token",
            json!({"access_token": "fake-github-token"}),
        ),
        ("/user", json!({"id": 7, "login": "octo-fake"})),
        (
            "/copilot_internal/v2/token",
            json!({"token": api, "expires_at": expires}),
        ),
    ];
    let stand_in = StandIn::serve("copilot", "/login/oauth/access_token", "", answers);
    let tokens = [("access_token", api), ("refresh_token", "fake-github-token")];
    device_login("--copilot-login", &stand_in, "GitHub Copilot", &tokens);
}
