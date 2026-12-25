//! Callbacks that are put together from the answers of two sign-ins.

use super::*;

impl Served {
    async fn waits(&self, started: &Started) -> bool {
        let (_, now) = self.keyed(Method::GET, &started.path, "").await;
        now["status"] == "pending"
    }
}

/// A field beside `redirect_url` that says something else than its query is refused as a state
/// nobody waits for, and neither sign-in is used up.
#[tokio::test]
async fn a_callback_does_not_combine_two_sign_ins() {
    let server = offline();
    server.store_codex();
    for (provider, redirect) in [
        ("antigravity", "http://localhost:51121/oauth-callback"),
        ("siwc", "http://127.0.0.1:1455/auth/callback"),
    ] {
        let one = match provider {
            "siwc" => server.bind().await,
            _ => server.start(provider).await,
        };
        let other = server.start("antigravity").await;
        let address = |state: &str| format!("{redirect}?state={state}&code=c&client_id=i");
        for body in [
            json!({"state": one.state, "redirect_url": address(&other.state)}),
            json!({"state": other.state, "redirect_url": address(&one.state)}),
            json!({"state": one.state, "code": "d", "redirect_url": address(&one.state)}),
            json!({"code": "d", "redirect_url": address(&one.state)}),
            json!({"error": "denied", "redirect_url": format!("{redirect}?state={}&error=other", one.state)}),
        ] {
            let answer = server.open(Method::POST, CALLBACK, &body.to_string()).await;
            assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE), "{provider}");
            assert!(server.waits(&one).await && server.waits(&other).await, "{provider}");
        }
        // Fields that agree are one answer.
        let body = json!({"state": one.state, "code": "c", "redirect_url": address(&one.state)});
        let answer = server.open(Method::POST, CALLBACK, &body.to_string()).await;
        assert_eq!(answer, (200, json!({"status": "ok"})), "{provider}");
    }
}
