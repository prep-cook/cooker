use super::*;
use ck_provider::registry::ThinkingSupport;

#[test]
fn rfc3339_matches_go() {
    assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(rfc3339(1_759_276_800), "2025-10-01T00:00:00Z");
    assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(rfc3339(1_709_210_096), "2024-02-29T12:34:56Z");
}

#[test]
fn list_shapes_follow_go_marshal() {
    let spec = Spec {
        id: "gpt-x".into(),
        owned_by: "openai".into(),
        created: 5,
        display_name: "B".into(),
        thinking: Some(ThinkingSupport {
            levels: vec!["low".into(), "max".into()],
            ..ThinkingSupport::default()
        }),
        ..Spec::default()
    };
    let claude = Spec {
        id: "claude-a".into(),
        owned_by: "anthropic".into(),
        display_name: "A".into(),
        context_length: 10,
        ..Spec::default()
    };
    assert_eq!(
        gojson::sorted(&openai_list([&spec].into_iter(), None)),
        r#"{"data":[{"created":5,"id":"gpt-x","object":"model","owned_by":"openai","thinking":{"levels":["low","max"]}}],"object":"list"}"#
    );
    let config = Config::parse("metadata: {chain: []}").unwrap();
    let shown = ClaudeShown {
        config: &config,
        disable_cloaking: false,
        detail: None,
    };
    assert_eq!(
        claude_list([&spec, &claude].into_iter(), &shown, None),
        Ok(Some(r#"{"data":[{"created_at":"1970-01-01T00:00:00Z","display_name":"A","id":"claude-a","max_input_tokens":10,"max_tokens":64000,"object":"model","owned_by":"anthropic","type":"model"},{"created_at":"1970-01-01T00:00:05Z","display_name":"B","id":"claude-fable-5-dd-x-tpg","max_input_tokens":200000,"max_tokens":64000,"object":"model","owned_by":"openai","thinking":{"levels":["low","max"]},"type":"model"}],"first_id":"claude-a","has_more":false,"last_id":"claude-fable-5-dd-x-tpg"}"#.to_owned()))
    );
    // The operator's override replaces or clears the levels in both formats.
    for (names, thinking) in [("[high]", Some(json!({ "levels": ["high"] }))), ("null", None)] {
        let config = Config::parse(&format!(
            "metadata: {{models: [{{match: \"gpt-*\", overrides: {{supported_reasoning_levels: {names}}}}}]}}"
        ))
        .unwrap();
        let shown = ClaudeShown {
            config: &config,
            disable_cloaking: false,
            detail: None,
        };
        let page = claude_list([&spec].into_iter(), &shown, None).unwrap().unwrap();
        let page: Value = serde_json::from_str(&page).unwrap();
        let openai = openai_list([&spec].into_iter(), Some(&config));
        for list in [page, openai] {
            assert_eq!(list["data"][0].get("thinking"), thinking.as_ref(), "{names}");
        }
    }
}

#[test]
fn imagen_is_listed_with_the_action_that_is_served() {
    let listed = |id: &str, upstream: &str| {
        let spec = Spec {
            id: id.into(),
            metadata_model_id: upstream.into(),
            supported_generation_methods: vec!["predict".into()],
            ..Spec::default()
        };
        gemini_entry(&spec, false)["supportedGenerationMethods"].clone()
    };
    assert_eq!(listed("imagen-4.0-generate-001", ""), json!(["generateContent"]));
    assert_eq!(listed("painter", "imagen-4.0-generate-001"), json!(["generateContent"]));
    assert_eq!(listed("other-model", ""), json!(["predict"]));
}

async fn gemini_catalog(app: &axum::Router, path: &str, status: u16) -> Value {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    let response = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status, "{path}");
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

#[tokio::test]
async fn listed_served_gemini_uses_registered_names() {
    let rt = crate::testing::runtime(
        "routing: {force-model-prefix: true}\napi-keys: {gemini: [{prefix: team, keys: [{api-key: fixture}]}]}\n",
    )
    .await;
    let app = crate::routes::router(rt);
    let list = gemini_catalog(&app, "/v1beta/models", 200).await;
    let entries = list["models"].as_array().unwrap();
    let entry = entries
        .iter()
        .find(|row| row["name"] == "models/team/gemini-2.5-pro")
        .unwrap();
    assert_eq!(
        *entry,
        gemini_catalog(&app, "/v1beta/models/team/gemini-2.5-pro", 200).await
    );
    gemini_catalog(&app, "/v1beta/models/gemini-2.5-pro", 404).await;
}

#[tokio::test]
async fn listed_served_vertex_count_needs_a_serving_account() {
    for (other, count) in [("", false), ("      base-url: http://127.0.0.1:9\n", true)] {
        let custom = if other.is_empty() {
            String::new()
        } else {
            format!("    - name: custom\n{other}      keys: [{{api-key: fixture-custom}}]\n")
        };
        let config =
            format!("api-keys:\n  vertex:\n{custom}    - name: google\n      keys: [{{api-key: fixture-google}}]\n");
        let app = crate::routes::router(crate::testing::runtime(&config).await);
        let list = gemini_catalog(&app, "/v1beta/models", 200).await;
        let entry = list["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "models/gemini-2.5-pro")
            .unwrap();
        let methods = entry["supportedGenerationMethods"].as_array().unwrap();
        assert!(methods.iter().any(|method| method == "generateContent"));
        assert_eq!(methods.iter().any(|method| method == "countTokens"), count);
        assert_eq!(*entry, gemini_catalog(&app, "/v1beta/models/gemini-2.5-pro", 200).await);
    }
}

/// Ids, `first_id`, `last_id` and `has_more` of a page, or the error's message.
type Page = Result<(Vec<String>, Option<&'static str>, Option<&'static str>, bool), &'static str>;

/// The queries against the catalog `m-a`, `m-b`, `m-c`.
fn page_cases() -> Vec<(&'static str, Page)> {
    let ids = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    vec![
        // Default limit 20 covers the whole catalog.
        ("", Ok((ids(&["m-a", "m-b", "m-c"]), Some("m-a"), Some("m-c"), false))),
        (
            "limit=1000",
            Ok((ids(&["m-a", "m-b", "m-c"]), Some("m-a"), Some("m-c"), false)),
        ),
        (
            "limit=3",
            Ok((ids(&["m-a", "m-b", "m-c"]), Some("m-a"), Some("m-c"), false)),
        ),
        ("limit=2", Ok((ids(&["m-a", "m-b"]), Some("m-a"), Some("m-b"), true))),
        ("limit=1", Ok((ids(&["m-a"]), Some("m-a"), Some("m-a"), true))),
        // Forward pages start just after `after_id`.
        (
            "after_id=m-a&limit=1",
            Ok((ids(&["m-b"]), Some("m-b"), Some("m-b"), true)),
        ),
        ("after_id=m-c&limit=1", Ok((ids(&[]), None, None, false))),
        // Backward pages end just before `before_id`.
        (
            "before_id=m-c&limit=1",
            Ok((ids(&["m-b"]), Some("m-b"), Some("m-b"), true)),
        ),
        ("before_id=m-a&limit=1", Ok((ids(&[]), None, None, false))),
        ("before_id=m-a&limit=2", Ok((ids(&[]), None, None, false))),
        // Both cursors bound one page: only what lies between them, whatever the limit.
        (
            "after_id=m-a&before_id=m-c&limit=1",
            Ok((ids(&["m-b"]), Some("m-b"), Some("m-b"), false)),
        ),
        (
            "after_id=m-a&before_id=m-c&limit=10",
            Ok((ids(&["m-b"]), Some("m-b"), Some("m-b"), false)),
        ),
        ("after_id=m-c&before_id=m-a&limit=10", Ok((ids(&[]), None, None, false))),
        // An unknown cursor or limit is an invalid_request_error message.
        (
            "after_id=m-x",
            Err("after_id: Value not found for `after_id`: m-x. Input was 'm-x'."),
        ),
        (
            "before_id=m-x",
            Err("before_id: Value not found for `before_id`: m-x. Input was 'm-x'."),
        ),
        (
            "before_id=m-c&after_id=m-x&limit=2",
            Err("after_id: Value not found for `after_id`: m-x. Input was 'm-x'."),
        ),
        (
            "after_id=m-x&before_id=m-y",
            Err("after_id: Value not found for `after_id`: m-x. Input was 'm-x'."),
        ),
        (
            "limit=0",
            Err("limit: Input should be between 1 and 1000, e.g. `20`. Input was '0'."),
        ),
        (
            "limit=1001",
            Err("limit: Input should be between 1 and 1000, e.g. `20`. Input was '1001'."),
        ),
        (
            "limit=abc",
            Err("limit: Input should be a valid integer, e.g. `20`. Input was 'abc'."),
        ),
    ]
}

/// `GET /v1/models` in the Anthropic dialect pages the ordered catalog with
/// `after_id`/`before_id`/`limit`, reports `has_more` in the page direction, and
/// rejects an unknown cursor or an out-of-range limit.
#[test]
fn anthropic_pages_follow_the_catalog_order() {
    let specs: Vec<Spec> = ["a", "b", "c"]
        .into_iter()
        .map(|n| Spec {
            id: format!("m-{n}"),
            display_name: n.to_ascii_uppercase(),
            ..Spec::default()
        })
        .collect();
    let config = Config::default();
    let shown = ClaudeShown {
        config: &config,
        disable_cloaking: true,
        detail: None,
    };
    for (query, want) in page_cases() {
        let uri: axum::http::Uri = format!("http://local/v1/models?{query}").parse().unwrap();
        let got = ClaudePage::parse(&uri).and_then(|page| {
            claude_list(specs.iter(), &shown, Some(&page)).map(|body| {
                let v: Value = serde_json::from_str(&body.unwrap()).unwrap();
                (
                    v["data"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|e| e["id"].as_str().unwrap().to_owned())
                        .collect::<Vec<_>>(),
                    v["first_id"].as_str().map(str::to_owned),
                    v["last_id"].as_str().map(str::to_owned),
                    v["has_more"].as_bool().unwrap(),
                )
            })
        });
        let want = want.map(|(ids, first, last, more)| (ids, first.map(str::to_owned), last.map(str::to_owned), more));
        assert_eq!(got, want.map_err(str::to_owned), "{query}");
    }
}
