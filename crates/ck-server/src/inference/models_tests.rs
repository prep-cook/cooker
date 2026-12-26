use super::*;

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
        r#"{"data":[{"created":5,"id":"gpt-x","object":"model","owned_by":"openai"}],"object":"list"}"#
    );
    assert_eq!(
        claude_list([&spec, &claude].into_iter(), false, None),
        Ok(r#"{"data":[{"created_at":"1970-01-01T00:00:00Z","display_name":"A","id":"claude-a","max_input_tokens":10,"max_tokens":64000,"object":"model","owned_by":"anthropic","type":"model"},{"created_at":"1970-01-01T00:00:05Z","display_name":"B","id":"claude-fable-5-dd-x-tpg","max_input_tokens":200000,"max_tokens":64000,"object":"model","owned_by":"openai","type":"model"}],"first_id":"claude-a","has_more":false,"last_id":"claude-fable-5-dd-x-tpg"}"#.to_owned())
    );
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
        gemini_entry(&spec)["supportedGenerationMethods"].clone()
    };
    assert_eq!(listed("imagen-4.0-generate-001", ""), json!(["generateContent"]));
    assert_eq!(listed("painter", "imagen-4.0-generate-001"), json!(["generateContent"]));
    assert_eq!(listed("other-model", ""), json!(["predict"]));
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
    for (query, want) in page_cases() {
        let uri: axum::http::Uri = format!("http://local/v1/models?{query}").parse().unwrap();
        let got = ClaudePage::parse(&uri).and_then(|page| {
            claude_list(specs.iter(), true, Some(&page)).map(|body| {
                let v: Value = serde_json::from_str(&body).unwrap();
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

/// A detail lookup answers the entry, a 404 for a missing model and a 502 for a
/// catalog Go cannot decode; a failed list passes through untouched.
#[tokio::test]
async fn detail_answers_follow_the_final_catalog() {
    let respond = |status: u16, body: &'static str, detail: Option<&'static str>| async move {
        let response = Response::builder()
            .status(status)
            .header(axum::http::header::CONTENT_LENGTH, body.len())
            .body(axum::body::Body::from(body))
            .unwrap();
        let response = answer(response, detail).await;
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    };
    let catalog = r#"{"data":[{"id":"a","n":1}]}"#;
    assert_eq!(
        respond(200, catalog, Some("a")).await,
        (200, r#"{"id":"a","n":1}"#.into())
    );
    let (status, body) = respond(200, catalog, Some("b")).await;
    assert_eq!((status, body.contains("model_not_found")), (404, true), "{body}");
    let (status, body) = respond(200, r#"{"data":"x"}"#, Some("a")).await;
    assert_eq!((status, body.contains("Invalid model catalog")), (502, true), "{body}");
    assert_eq!(respond(500, "down", Some("a")).await, (500, "down".into()));
    assert_eq!(respond(200, catalog, None).await, (200, catalog.into()));
}

/// Go `WriteModelListResponse`'s detail selection, recorded with encoding/json (Go
/// 1.26): keys fold, the last match wins, a mistyped field fails its whole decode.
#[test]
fn detail_selection_decodes_the_catalog_like_go() {
    for (body, id, want) in [
        (
            r#"{"Data":[{"id":"a" , "n":1.50}]}"#,
            "a",
            Ok(Some(r#"{"id":"a" , "n":1.50}"#)),
        ),
        (r#"{"data":[{"id":"a"}],"DATA":null}"#, "a", Ok(None)),
        (r#"{"data":"x","models":[{"id":"a"}]}"#, "a", Err(())),
        (
            r#"{"data":[{"id":1},{"ID":"a","id":null}]}"#,
            "a",
            Ok(Some(r#"{"ID":"a","id":null}"#)),
        ),
        (
            r#"{"models":[{"id":"","slug":"s"}],"data":[{"slug":"s","id":"t"}]}"#,
            "s",
            Ok(Some(r#"{"id":"","slug":"s"}"#)),
        ),
        (r#"{"data":[{"id":"a","slug":7}]}"#, "a", Ok(None)),
        ("[]", "a", Err(())),
        ("null", "a", Ok(None)),
        (r#"{"data":[{"id":"\u0061"}]}"#, "a", Ok(Some(r#"{"id":"\u0061"}"#))),
        (r#"{"data":[{"id":"k"}]}"#, "\u{212a}", Ok(None)),
        (r#"{"dat\u0061":[{"id":"a"}]}"#, "a", Ok(Some(r#"{"id":"a"}"#))),
    ] {
        let got = select_detail(body.as_bytes(), id).map(|e| e.map(|e| std::str::from_utf8(e).unwrap()));
        assert_eq!(got, want, "{body}");
    }
}
