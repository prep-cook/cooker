//! The callback of a Sign in with ChatGPT binding.

use super::*;

impl Served {
    /// Stores the Codex credential that [`Self::bind`] binds.
    pub(super) fn store_codex(&self) {
        let db = self.state.rt.store().credential_backend();
        let document =
            br#"{"type":"codex","account_id":"fake-account","access_token":"fake-at","refresh_token":"fake-rt"}"#;
        db.save(&db.auth_dir().join("codex.json"), document).unwrap();
        self.state.publish((*self.state.rt.config()).clone(), None);
    }

    pub(super) async fn bind(&self) -> Started {
        let siwc = format!("{START}/siwc");
        self.started(&siwc, json!({"name": "codex.json"})).await
    }

    /// Asserts that every callback, whole or not, gets the answer with the state of `ended`
    /// that it gets with a state that was never issued.
    async fn answers_as_unknown(&self, ended: &Started) {
        let callbacks = [
            "",
            "&code=c",
            "&client_id=i",
            "&code=c&client_id=i",
            "&error=denied",
            "&code=c&provider=claude",
            "&code=c&provider=bad_name",
            "&code=c&code=d",
        ];
        for (i, rest) in callbacks.iter().enumerate() {
            // An address may send 30 a minute.
            let ip = format!("192.0.2.{i}");
            let mut answers = Vec::new();
            for state in ["never-issued", &ended.state] {
                let query = format!("state={state}{rest}");
                let address = format!("{CALLBACK}?{query}");
                let get = self.send(&ip, Method::GET, &address, None, "").await;
                let body = json!({"redirect_url": format!("http://h.example.invalid/cb?{query}")}).to_string();
                let post = self.send(&ip, Method::POST, CALLBACK, None, &body).await;
                let told = |answer| {
                    let (status, code, detail) = said(answer);
                    (status, code.to_owned(), detail.to_owned())
                };
                answers.push((told(&get), told(&post)));
            }
            assert_eq!(answers[0], answers[1], "{rest}");
        }
    }
}

/// A binding takes one callback, and from then on its state is one that nobody waits for.
#[tokio::test]
async fn a_binding_takes_one_callback() {
    let mut provider = Provider::new().await;
    let server = with_provider(&provider.base);
    server.store_codex();
    let started = server.bind().await;
    let callback = format!("{CALLBACK}?state={}&code=c&client_id=oaiapp_issued", started.state);
    let answer = server.open(Method::GET, &format!("{callback}&code=d"), "").await;
    assert_eq!(
        said(&answer),
        (400, "invalid_callback", "conflicting callback parameters")
    );
    let answer = server.open(Method::GET, &callback, "").await;
    assert_eq!(answer, (200, json!({"status": "ok"})));
    provider.asked().await;
    let answer = server.open(Method::GET, &callback, "").await;
    assert_eq!(said(&answer), (404, "not_found", WAITS_FOR_NONE));
    server.answers_as_unknown(&started).await;
    let paste = format!("{}/callback", started.path);
    let again = pasted(&started.state, "code=c&client_id=oaiapp_issued");
    let answer = server.keyed(Method::POST, &paste, &again).await;
    assert_eq!((said(&answer).0, said(&answer).1), (409, "sign_in_not_pending"));

    provider.release.add_permits(2);
    let ended = server.ended(&started.path).await;
    assert_eq!(ended["status"], "completed", "{ended}");
    assert!(provider.asked.try_recv().is_err(), "the code is exchanged once");
    let document: Value = serde_json::from_slice(&server.stored()[0].1).unwrap();
    assert_eq!(document["siwc"]["access_token"], "fake-access-token");
    assert_eq!(document["access_token"], "fake-at");
    server.answers_as_unknown(&started).await;
}

#[tokio::test]
async fn a_failed_binding_answers_as_an_unknown_state() {
    let server = offline();
    server.store_codex();
    let started = server.bind().await;
    let denied = format!("{CALLBACK}?state={}&error=access_denied", started.state);
    assert_eq!(server.open(Method::GET, &denied, "").await.0, 200);
    assert_eq!(server.ended(&started.path).await["status"], "failed");
    server.answers_as_unknown(&started).await;
}
