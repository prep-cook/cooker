//! The row of a passkey's label. The write needs a page and its session beside the key.

use super::*;

#[test]
fn a_planted_passkey_label_and_the_secrets_of_a_session_leave_no_trace() {
    let mut session = Vec::new();
    let log = logged(async {
        let f = Fixture::new("sensitive-passkey", false).await;
        let setting = f
            .write(Method::PATCH, "/admin/v0/config/resources/setting/management")
            .await
            .json(&json!({"passkey-origin": "http://localhost"}));
        assert_eq!(setting.send().await.unwrap().status(), 200);
        let from_page = |path: &str| {
            f.request(Method::POST, path)
                .header("host", "localhost")
                .header("origin", "http://localhost")
        };
        let opened = from_page("/admin/v0/session").send().await.unwrap();
        assert_eq!(opened.status(), 200);
        let cookie = opened.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let body: Value = opened.json().await.unwrap();
        let token = body["dashboard_token"].as_str().unwrap().to_owned();
        session.extend([cookie.split_once('=').unwrap().1.to_owned(), token.clone()]);
        let enrol = |label: &str| {
            from_page("/admin/v0/passkeys/register/options")
                .header("cookie", cookie.as_str())
                .header("x-ck-dashboard", token.as_str())
                .json(&json!({ "label": label }))
        };
        // The same request with honest text passes, so a refusal means something.
        assert_eq!(enrol("Laptop").send().await.unwrap().status(), 200);
        for planted in planted() {
            let body = refused("passkey label", enrol(&planted.text), &planted).await;
            assert_eq!(body["errors"][0]["code"], "sensitive_value", "{body}");
            assert_eq!(body["errors"][0]["pointer"], "/label", "{body}");
        }
        let bytes = files(&f.dir);
        for planted in planted() {
            assert!(!holds(&bytes, &planted.trace), "a file holds {}", planted.text);
        }
        assert!(
            !session.iter().any(|secret| holds(&bytes, secret)),
            "a file holds a session"
        );
    });
    assert!(log.contains("/admin/v0/passkeys/register/options"), "{log}");
    for planted in planted() {
        let line = log.lines().find(|line| line.contains(&planted.trace));
        assert_eq!(line, None, "the log holds a refused text");
    }
    assert!(
        !session.iter().any(|secret| log.contains(secret)),
        "the log holds a session"
    );
}
