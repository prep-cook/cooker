//! Request settings are editable without downloading a credential document.
use super::*;

fn settings(answer: &Value) -> Value {
    let mut result = json!({});
    for key in ["prefix", "proxy_url", "headers", "excluded_models"] {
        result[key] = answer.get(key).unwrap_or_else(|| panic!("missing {key}")).clone();
    }
    result
}

async fn view(server: &Served, path: &str, edit: Option<(&Value, Value)>) -> Value {
    let (status, headers, answer) = match edit {
        None => send(server, ("GET", path), &[], "").await,
        Some((before, body)) => {
            let tag = format!("\"{}\"", before["document_hash"].as_str().unwrap());
            send(server, ("PATCH", path), &[("if-match", &tag)], &body.to_string()).await
        }
    };
    assert!(!answer.to_string().contains("fake-"));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(headers[header::ETAG], answer["document_hash"].to_string());
    answer
}

#[tokio::test]
async fn detail_round_trips_masks_and_clears_settings() {
    let server = seeded(KEY);
    let initial = view(&server, ONE, None).await;
    let empty = json!({"prefix":null,"proxy_url":null,"headers":{},"excluded_models":[]});
    assert_eq!(settings(&initial), empty);
    let patch = json!({
        "prefix":"team", "excluded_models":["Model-B", "a*"],
        "proxy_url":"socks5h://team%40work:fake-pass@localhost:1080",
        "headers":{"Authorization":"fake-bearer","X-Custom":"Équipe"}
    });
    let edited = view(&server, ONE, Some((&initial, patch.clone()))).await;
    let read = view(&server, ONE, None).await;
    let masked = json!({
        "prefix":"team", "excluded_models":["Model-B", "a*"],
        "proxy_url":"socks5h://team%40work:$secret@localhost:1080", "headers":{"Authorization":"$secret","X-Custom":"$secret"}
    });
    let written: Value = serde_json::from_slice(stored(&server)[0].as_ref().unwrap()).unwrap();
    assert_eq!(written["headers"]["X-Custom"], "Équipe");
    assert_eq!(settings(&edited), masked);
    assert_eq!(settings(&read), masked);
    let (_, _, list) = send(&server, ("GET", "/admin/v0/credentials"), &[], "").await;
    assert!(!list.to_string().contains("fake-"));
    for key in masked.as_object().unwrap().keys() {
        assert!(list["credentials"][0].get(key).is_none());
    }
    let mut update = settings(&read);
    update["prefix"] = "other".into();
    update["headers"]["X-Custom"] = "".into();
    let kept = view(&server, ONE, Some((&read, update))).await;
    assert_eq!(kept["headers"], json!({"Authorization":"$secret"}));
    assert_eq!(kept["prefix"], "other");
    let saved: Value = serde_json::from_slice(stored(&server)[0].as_ref().unwrap()).unwrap();
    assert_eq!(saved["proxy_url"], patch["proxy_url"]);
    assert_eq!(saved["headers"], json!({"Authorization":"fake-bearer"}));
    let clear = json!({"prefix":null,"proxy_url":null,"headers":null,"excluded_models":null});
    let cleared = view(&server, ONE, Some((&kept, clear))).await;
    assert_eq!(settings(&cleared), empty);
    assert_eq!(settings(&view(&server, ONE, None).await), empty);
}

#[tokio::test]
async fn editable_settings_keep_key_like_names() {
    let server = seeded(KEY);
    let initial = view(&server, ONE, None).await;
    let name = "sk-abcdefghijklmnop1";
    let patch = json!({"prefix":name, "excluded_models":[name], "proxy_url":format!("http://{name}@localhost")});
    let edited = view(&server, ONE, Some((&initial, patch.clone()))).await;
    let read = view(&server, ONE, None).await;
    assert_eq!(settings(&edited), settings(&read));
    view(&server, ONE, Some((&read, settings(&read)))).await;
    let saved: Value = serde_json::from_slice(stored(&server)[0].as_ref().unwrap()).unwrap();
    for key in ["proxy_url", "prefix", "excluded_models"] {
        assert_eq!(saved[key], patch[key]);
    }
}

#[tokio::test]
async fn a_configured_key_shows_inherited_settings_and_its_override() {
    let config = "config-version: 8
api-keys:
  claude:
  - prefix: group
    proxy-url: http://team%40work:fake-pass@localhost:9011
    excluded-models: [small]
    headers: {X-Key: fake-key}
    keys: [{api-key: fake-account, prefix: team}]
";
    let options = Options {
        management_password: Some(KEY.into()),
        ..Default::default()
    };
    let server = served_with(config, options, |_| {});
    let path = format!("/admin/v0/credentials/{}", server.state.rt.store().snapshot()[0].id);
    let read = view(&server, &path, None).await;
    let expected = json!({"prefix":"team","proxy_url":"http://team%40work:$secret@localhost:9011","headers":{"X-Key":"$secret"},"excluded_models":["small"]});
    assert_eq!(settings(&read), expected);
}

#[tokio::test]
async fn proxy_visibility_and_runtime_clearing() {
    let server = seeded(KEY);
    assert!(
        server
            .state
            .rt
            .store()
            .add_runtime(ck_provider::credential::Credential::relay_session("relay"))
    );
    let path = "/admin/v0/credentials/relay";
    let mut read = view(&server, path, None).await;
    for (url, expected) in [
        ("http://localhost:9011", "http://localhost:9011"),
        ("http://team%40work@localhost", "http://team%40work@localhost"),
        ("http://localhost/?key=fake-query", "$secret"),
        ("http://localhost/#fake-fragment", "$secret"),
        ("direct", "direct"),
    ] {
        read = view(&server, path, Some((&read, json!({"proxy_url":url,"prefix":"team"})))).await;
        assert_eq!(read["proxy_url"], expected);
    }
    let cleared = view(&server, path, Some((&read, json!({"proxy_url":null,"prefix":null})))).await;
    assert_eq!(
        settings(&cleared),
        json!({"prefix":null,"proxy_url":null,"headers":{},"excluded_models":[]})
    );
}

#[tokio::test]
async fn invalid_settings_point_to_the_member_and_leave_the_document_alone() {
    let server = seeded(KEY);
    let tag = format!("\"{}\"", hash_of(A));
    for (body, pointer) in [
        (json!({"proxy_url":"bad://fake-pass"}), "/proxy_url"),
        (
            json!({"proxy_url":"http://bob:1234/fake-pass@proxy:8080"}),
            "/proxy_url",
        ),
        (json!({"proxy_url":r"http://bob:12\34@proxy"}), "/proxy_url"),
        (json!({"proxy_url":"$secret"}), "/proxy_url"),
        (json!({"proxy_url":"http://team:$secret@localhost:9011"}), "/proxy_url"),
        (json!({"headers":{"X-New":"$secret"}}), "/headers/X-New"),
        (json!({"headers":{"X~Bad/Name":"fake-value"}}), "/headers/X~0Bad~1Name"),
        (
            json!({"headers":{"X-Key":"fake-value\r\nX-Other: bad"}}),
            "/headers/X-Key",
        ),
        (json!({"headers":{"X-Key":42}}), "/headers/X-Key"),
        (json!({"headers.X-Key":42}), "/headers/X-Key"),
        (json!({"headers":[]}), "/headers"),
        (json!({"excluded_models":[false]}), "/excluded_models/0"),
        (json!({"excluded_models":["valid",{}]}), "/excluded_models/1"),
        (json!({"excluded_models":"fake-value"}), "/excluded_models"),
        (json!({"prefix":true}), "/prefix"),
        (json!({"prefix":"invalid/prefix"}), "/prefix"),
        (json!({"prefix.nested":"fake-value"}), "/prefix"),
    ] {
        let (status, _, answer) = send(&server, ("PATCH", ONE), &[("if-match", &tag)], &body.to_string()).await;
        assert_eq!(status, 400, "{pointer}");
        assert!(!answer.to_string().contains("fake-"));
        assert_eq!(answer["errors"][0]["pointer"], pointer);
        assert_eq!(stored(&server)[0].as_deref(), Some(A.as_bytes()));
    }
}

#[tokio::test]
async fn masked_password_stays_with_its_proxy() {
    let server = seeded(KEY);
    let initial = view(&server, ONE, None).await;
    let patch = |url: &str| json!({"proxy_url":url});
    let url = "http://team:fake-pass@localhost:9011";
    let read = view(&server, ONE, Some((&initial, patch(url)))).await;
    let kept = view(&server, ONE, Some((&read, patch("$secret")))).await;
    assert_eq!(kept["proxy_url"], "http://team:$secret@localhost:9011");
    let before = stored(&server);
    let tag = kept["document_hash"].to_string();
    for changed in [
        "http://team:$secret@other.invalid:9011",
        "http://team:%24secret@other.invalid:9011",
        "http://team:$secret@localhost:9012",
        "https://team:$secret@localhost:9011",
        "http://other:$secret@localhost:9011",
    ] {
        let (status, _, body) = send(
            &server,
            ("PATCH", ONE),
            &[("if-match", &tag)],
            &patch(changed).to_string(),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["errors"][0]["pointer"], "/proxy_url");
        assert!(body["errors"][0]["detail"].as_str().unwrap().contains("password again"));
        assert!(!body.to_string().contains("fake-pass"));
        assert_eq!(stored(&server), before);
    }
    let replacement = "http://team:fake-new@localhost:9011";
    let updated = view(&server, ONE, Some((&kept, patch(replacement)))).await;
    assert_eq!(updated["proxy_url"], kept["proxy_url"]);
    let saved: Value = serde_json::from_slice(stored(&server)[0].as_ref().unwrap()).unwrap();
    assert_eq!(saved["proxy_url"], replacement);
}

const MODELS: &str = "/admin/v0/credentials/a.json/models";

async fn models(server: &Served, query: &str) -> Value {
    let (status, _, page) = send(server, ("GET", &format!("{MODELS}{query}")), &[], "").await;
    assert_eq!(status, 200, "{page}");
    page
}

#[tokio::test]
async fn wildcard_keeps_plan_order_and_paging_but_not_routing_or_reset() {
    let login = r#"{"type":"codex","access_token":"fake-free","plan_type":"free","base_url":"http://127.0.0.1:1"}"#;
    let server = with(KEY, &[("a.json", login)]);
    let mut expected = models(&server, "").await;
    let rows = expected["models"].as_array_mut().unwrap();
    assert!(
        !rows
            .iter()
            .any(|m| m["id"] == "gpt-6.2-sol" || m["id"] == "gpt-image-2")
    );
    let reset = "/admin/v0/credentials/a.json/cooldown/reset";
    let all = send(&server, ("POST", reset), &[], "").await.2;
    let ids: Vec<_> = rows.iter().map(|m| m["id"].clone()).collect();
    assert_eq!(all["models"], json!(ids));
    let mut served = Vec::new();
    for m in rows {
        assert_eq!(m["excluded"], false);
        if m["id"].as_str().unwrap().starts_with("gpt-6") {
            assert_eq!(m["testable"], true);
            m["excluded"] = true.into();
            m["testable"] = false.into();
        } else {
            served.push(m["id"].clone());
        }
    }
    let original = view(&server, ONE, None).await;
    view(&server, ONE, Some((&original, json!({"excluded_models":["gpt-6*"]})))).await;
    assert_eq!(models(&server, "").await, expected);
    let first = models(&server, "?limit=1").await;
    assert_eq!(first["models"], json!([expected["models"][0]]));
    assert_eq!(first["models"][0]["excluded"], true);
    let next = models(&server, first["links"][0]["href"].as_str().unwrap()).await;
    assert_eq!(next["models"], json!([expected["models"][1]]));
    assert!(!server.state.rt.registry().client_supports("a.json", "gpt-6-luna"));
    let (status, _, public) = send(&server, ("GET", "/v1/models"), &[], "").await;
    assert_eq!(status, 200, "{public}");
    let public = public["data"].as_array().unwrap();
    assert!(public.iter().any(|m| m["id"] == "gpt-5.5"));
    assert!(!public.iter().any(|m| m["id"] == "gpt-6-luna"));
    assert_eq!(send(&server, ("POST", reset), &[], "").await.2["models"], json!(served));
    let body = r#"{"model":"gpt-6-luna"}"#;
    assert_eq!(send(&server, ("POST", account_test::TEST), &[], body).await.0, 400);
}

#[tokio::test]
async fn provider_exclusions_follow_aliases_and_prefixed_copies() {
    let config = "config-version: 8
oauth:
  excluded-models: {claude: [claude-sonnet-5]}
  model-alias: {claude: [{name: claude-sonnet-5, alias: mid}]}
";
    let options = Options {
        management_password: Some(KEY.into()),
        ..Default::default()
    };
    let server = served_with(config, options, |_| {});
    let login = r#"{"type":"claude","access_token":"fake-a","prefix":"team"}"#;
    let upload = ("POST", "/admin/v0/credentials?name=a.json");
    assert_eq!(send(&server, upload, &[("if-none-match", "*")], login).await.0, 200);
    for excluded in [true, false] {
        let page = models(&server, "").await;
        let rows = page["models"].as_array().unwrap();
        assert!(!rows.iter().any(|m| m["id"] == "claude-sonnet-5"));
        for id in ["mid", "team/mid"] {
            let row = rows.iter().find(|m| m["id"] == id).unwrap();
            assert_eq!(row["excluded"], excluded);
            assert_eq!(row["testable"], !excluded);
        }
        if excluded {
            let original = view(&server, ONE, None).await;
            view(&server, ONE, Some((&original, json!({"excluded_models":[]})))).await;
        }
    }
}

#[tokio::test]
async fn live_models_reach_every_listing_and_only_the_serving_login() {
    use crate::flow::{Reply, StreamUpstream};
    use std::time::Duration;

    let _catalogs = crate::testing::CATALOGS.lock().await;
    let codex = StreamUpstream::start([Reply::json(
        r#"{"models":[
        {"slug":"gpt-next","display_name":"Next","context_window":45000,"max_context_window":90000,"visibility":"list",
         "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
        {"slug":"private","visibility":"hide"}]}"#,
    )])
    .await;
    let first = StreamUpstream::start([Reply::json(r#"{"data":[{"id":"grok-4.3"}]}"#)]).await;
    let second = StreamUpstream::start([
        Reply::json(r#"{"data":[{"model":"grok-4.7"}]}"#),
        Reply::sse("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_test\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"grok-4.7\",\"output\":[]}}\n\n"),
    ]).await;
    let login = |provider: &str, up: &StreamUpstream| {
        json!({"type":provider, "auth_kind":"oauth",
        "access_token":"fake-access", "expired":"2099-01-01T00:00:00Z", "plan_type":"free", "base_url":up.url()})
        .to_string()
    };
    let server = with(
        KEY,
        &[
            ("live-codex.json", &login("codex", &codex)),
            ("live-first.json", &login("xai", &first)),
            ("live-second.json", &login("xai", &second)),
        ],
    );
    let rt = &server.state.rt;
    assert!(rt.registry().client_supports("live-first.json", "grok-4.7"));
    rt.start_capability_probes();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let r = rt.registry();
            if r.client_supports("live-codex.json", "gpt-next")
                && !r.client_supports("live-first.json", "grok-4.7")
                && !r.client_supports("live-second.json", "grok-4.3")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    check_live_listings(&server).await;
    let (status, _, body) = send(
        &server,
        ("POST", "/v1/responses"),
        &[("content-type", "application/json")],
        r#"{"model":"grok-4.7","input":"hello"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!((first.requests(), second.requests()), (1, 2));
    rt.clone().finish_shutdown().await.unwrap();
}

async fn check_live_listings(server: &Served) {
    for (path, group, field, id) in [
        (
            "/admin/v0/credentials/live-codex.json/models",
            "models",
            "id",
            "gpt-next",
        ),
        ("/v1/models", "data", "id", "gpt-next"),
        ("/v1beta/models", "models", "name", "models/gpt-next"),
        ("/v1/models?client_version=0.180.0", "models", "slug", "gpt-next"),
    ] {
        let (status, _, page) = send(server, ("GET", path), &[], "").await;
        assert_eq!(status, 200, "{path}");
        let rows = page[group].as_array().unwrap();
        // A hidden model, and built-in ones that neither account's list names.
        for gone in ["private", "gpt-6.2-sol", "grok-4.5"] {
            let gone = id.replace("gpt-next", gone);
            assert!(rows.iter().all(|m| m[field] != gone), "{path}: {gone}");
        }
        let row = rows.iter().find(|m| m[field] == id).unwrap();
        if field == "slug" {
            assert_eq!(row["display_name"], "Next");
            assert_eq!(row["context_window"], 45000);
            assert_eq!(row["supported_reasoning_levels"][0]["effort"], "low");
            assert_eq!(row["supported_reasoning_levels"][1]["effort"], "high");
        }
    }
}
