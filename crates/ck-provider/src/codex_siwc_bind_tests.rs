use super::*;
use crate::codex_testkit::{Mock, json};
use serde_json::Value;

fn golden() -> Value {
    serde_json::from_str(include_str!("../tests/fixtures/codex_siwc_bind_go.json")).unwrap()
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("cooker-siwc-bind-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("auth")).unwrap();
    std::fs::create_dir_all(root.join("out")).unwrap();
    plain_path(std::fs::canonicalize(root).unwrap())
}

/// The Go recorder's file layout: `->target` is a symlink, `/` a directory. `false`
/// when the case needs symlinks this platform cannot make.
fn write_files(base: &Path, files: &Value, expand: &dyn Fn(&str) -> String) -> bool {
    for (name, content) in files.as_object().into_iter().flatten() {
        let (path, content) = (base.join(name), content.as_str().unwrap());
        if let Some(target) = content.strip_prefix("->") {
            #[cfg(unix)]
            std::os::unix::fs::symlink(expand(target), &path).unwrap();
            #[cfg(not(unix))]
            {
                let _ = (target, expand);
                return false;
            }
        } else if content == "/" {
            std::fs::create_dir_all(&path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        }
    }
    true
}

/// Go's message, with a wrapped cause's OS text cut (`cause`), against ours.
fn assert_error(case: &Value, got: &str, expand: &dyn Fn(&str) -> String) {
    let want = expand(
        case["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{case}: unexpected error {got}")),
    );
    if case["cause"] == Value::Bool(true) {
        assert!(
            got.starts_with(&format!("{want}: ")),
            "{}: {got} vs {want}",
            case["name"]
        );
    } else {
        assert_eq!(got, want, "{}", case["name"]);
    }
}

#[test]
fn siwc_bind_matches_go() {
    let go = golden();
    for case in go["resolve"].as_array().unwrap() {
        let root = temp_root();
        let (dir, out) = (root.join("auth"), root.join("out"));
        // The golden's `/` is Go's separator on Linux; Windows paths use `\`.
        let expand = |s: &str| {
            let s = s
                .replace("$DIR", &dir.to_string_lossy())
                .replace("$OUT", &out.to_string_lossy());
            if cfg!(windows) { s.replace('/', "\\") } else { s }
        };
        if write_files(&out, &case["outside"], &expand) && write_files(&dir, &case["files"], &expand) {
            let auth_dir = expand(case["auth_dir"].as_str().unwrap());
            match resolve(Path::new(&auth_dir), &expand(case["target"].as_str().unwrap())) {
                Ok(path) => assert_eq!(
                    path,
                    PathBuf::from(expand(
                        case["result"].as_str().unwrap_or_else(|| panic!("{case}: {path:?}"))
                    )),
                    "{}",
                    case["name"]
                ),
                Err(e) => assert_error(case, &e, &expand),
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    for case in go["device"].as_array().unwrap() {
        let root = temp_root();
        let dir = root.join("auth");
        write_files(&dir, &case["files"], &|s| s.to_owned());
        match device_id(&dir.join("c.json")) {
            Ok(id) if case["device"] == "generated" => {
                assert!(
                    crate::codex_siwc::is_valid_uuid(&id) && id == id.go_lower(),
                    "{case}: {id}"
                );
                assert!(!case["files"]["c.json"].as_str().unwrap().go_lower().contains(&id));
            }
            Ok(id) => assert_eq!(id, case["device"].as_str().unwrap(), "{}", case["name"]),
            Err(e) => assert_error(case, &e, &|s| s.to_owned()),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    for case in go["callback"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let s = |k: &str| case[k].as_str().unwrap_or_default().to_owned();
        match parse_callback_input(input) {
            Ok(Some(c)) => assert_eq!(
                (c.code, c.state, c.client_id, c.error, c.description),
                (s("code"), s("state"), s("client_id"), s("error"), s("desc")),
                "{input}"
            ),
            Ok(None) => panic!("{input}: nothing parsed"),
            Err(message) => assert_eq!(message, s("err"), "{input}"),
        }
    }
}

fn account_token(account: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let claims = serde_json::json!({"https://api.openai.com/auth": {"chatgpt_account_id": account}});
    format!("x.{}.x", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

#[test]
fn siwc_bind_refuses_another_account_without_touching_the_file() {
    let root = temp_root();
    let path = root.join("auth/c.json");
    let disk = br#"{"type":"codex","access_token":"a","refresh_token":"r","account_id":"own"}"#;
    std::fs::write(&path, disk).unwrap();
    let tokens = Tokens {
        id_token: account_token("other"),
        access_token: account_token("own"),
        ..Tokens::default()
    };
    assert_eq!(
        save(&path, &tokens).unwrap_err(),
        "the signed-in account is not the credential's"
    );
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn siwc_bind_fills_missing_account_and_preserves_large_integers() {
    let root = temp_root();
    let path = root.join("auth/c.json");
    std::fs::write(
        &path,
        br#"{"type":"codex","access_token":"a","refresh_token":"r","big":9007199254740993}"#,
    )
    .unwrap();
    let tokens = Tokens {
        access_token: account_token("own"),
        ..Tokens::default()
    };
    save(&path, &tokens).unwrap();
    assert!(path.with_extension("json.lock").is_file());
    let current: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(current["account_id"], "own");
    assert_eq!(current["big"], 9_007_199_254_740_993_u64);
    assert_eq!(current["use_siwc"], true);
    assert_eq!(current["siwc"]["access_token"], tokens.access_token);
    let no_claim = Tokens {
        access_token: "opaque".into(),
        ..Tokens::default()
    };
    save(&path, &no_claim).unwrap();
    let current: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(current["account_id"], "own");
    assert_eq!(current["siwc"]["access_token"], "opaque");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn siwc_save_revalidates_the_credential_type() {
    let root = temp_root();
    let path = root.join("auth/c.json");
    let disk = br#"{"type":"gemini","access_token":"a","refresh_token":"r"}"#;
    std::fs::write(&path, disk).unwrap();
    assert_eq!(
        save(&path, &Tokens::default()).unwrap_err(),
        "siwc-bind: credential type must be codex"
    );
    assert_eq!(std::fs::read(&path).unwrap(), disk);
    std::fs::remove_dir_all(root).unwrap();
}

/// The whole command against a loopback token endpoint: the stored device ID reaches
/// the authorization URL, the callback's issued client ID the exchange, and the file
/// keeps its outer tokens beside the new `siwc` partition. A callback with another
/// state is refused and the command keeps waiting.
#[tokio::test]
async fn bind_saves_the_issued_client_tokens() {
    let mock = Mock::start().await;
    let token_path = "/api/accounts/oauth/token";
    let grant = r#"{"access_token":"siwc-at","refresh_token":"siwc-rt","id_token":"it","scope":"openid chatgpt.tokens.use.direct","expires_in":3600}"#;
    mock.script(token_path, vec![json(200, grant)]);
    let root = temp_root();
    let dir = root.join("auth");
    let original = r#"{"type":"codex","access_token":"at","refresh_token":"rt","siwc":{"device_id":"E61BBE28-07EF-466D-8E5D-A344F94AB305"}}"#;
    std::fs::write(dir.join("c.json"), original).unwrap();
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = dir.clone();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let interaction = Interaction {
        manual_delay: Duration::from_secs(3600),
        prompt: None,
        show_url: Box::new(move |url| {
            let _ = tx.send(url.to_owned());
        }),
    };
    let token_url = format!("{}{token_path}", mock.url);
    let oauth = CodexOAuth::new(wreq::Client::new()).with_siwc_token_url(&token_url);
    let task = tokio::spawn(async move { bind_with(&cfg, " c.json ", port, oauth, interaction, None).await });
    let auth_url = url::Url::parse(&rx.await.unwrap()).unwrap();
    let query = |k: &str| {
        auth_url
            .query_pairs()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned())
            .unwrap()
    };
    assert_eq!(
        query("ext_agent_host_id"),
        "urn:uuid:e61bbe28-07ef-466d-8e5d-a344f94ab305"
    );
    assert_eq!(query("redirect_uri"), format!("http://127.0.0.1:{port}/auth/callback"));
    let get = |state: &str| {
        let target = format!("code=the-code&state={state}&client_id=%20oaiapp_issued%20");
        wreq::Client::new()
            .get(format!("http://127.0.0.1:{port}/auth/callback?{target}"))
            .send()
    };
    assert_eq!(get("other").await.unwrap().status().as_u16(), 400);
    assert!(mock.take().is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("c.json")).unwrap(), original);
    let _ = get(&query("state")).await.unwrap();
    let bound = task.await.unwrap();
    let real = plain_path(std::fs::canonicalize(dir.join("c.json")).unwrap());
    assert_eq!(bound, Ok(real.clone()));
    let sent = mock.take();
    assert_eq!(sent.len(), 1);
    let form: BTreeMap<String, String> = url::form_urlencoded::parse(&sent[0].body).into_owned().collect();
    assert_eq!(form["client_id"], "oaiapp_issued");
    assert_eq!(form["code"], "the-code");
    assert_eq!(form["redirect_uri"], format!("http://127.0.0.1:{port}/auth/callback"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&real).unwrap()).unwrap();
    assert_eq!(
        (&saved["access_token"], &saved["refresh_token"]),
        (&serde_json::json!("at"), &serde_json::json!("rt"))
    );
    assert_eq!(saved["use_siwc"], serde_json::json!(true));
    assert_eq!(saved["siwc"]["access_token"], "siwc-at");
    assert_eq!(saved["siwc"]["client_id"], "oaiapp_issued");
    assert_eq!(saved["siwc"]["device_id"], "e61bbe28-07ef-466d-8e5d-a344f94ab305");
    let _ = std::fs::remove_dir_all(root);
}

/// Windows spells canonical paths the way Go's `EvalSymlinks` does.
#[cfg(windows)]
#[test]
fn verbatim_paths_lose_their_prefix() {
    for (path, want) in [
        (r"\\?\C:\Users\a\c.json", r"C:\Users\a\c.json"),
        (r"\\?\UNC\server\share\auth\c.json", r"\\server\share\auth\c.json"),
        (r"\\?\GLOBALROOT\Device\x", r"\\?\GLOBALROOT\Device\x"),
        (r"C:\Users\a\c.json", r"C:\Users\a\c.json"),
    ] {
        assert_eq!(plain_path(PathBuf::from(path)), PathBuf::from(want), "{path}");
    }
    // The temporary root is canonical and plain, so resolve() answers without the prefix.
    let root = temp_root();
    assert!(!root.to_string_lossy().starts_with(r"\\?\"), "{root:?}");
    let _ = std::fs::remove_dir_all(root);
}
