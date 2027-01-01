//! `GET /v1/models?client_version=` through the real router. The catalog builder itself
//! replays Go vectors in ck-model-catalog; this checks the route switch and that config model
//! fields reach it. Fake keys only; nothing is sent upstream.

use super::{Service, header, management_http};
use serde_json::{Value, json};

fn get(path: &str, cfg: &str) -> (u16, String, Value) {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!("server: {{host: 127.0.0.1, port: {port}}}\n{cfg}\nmetadata: {{chain: []}}\n")
    });
    service.start();
    let response = management_http::request(service.port, "GET", path, "localhost", &[]);
    let content_type = header(&response.head, "Content-Type").unwrap_or_default();
    let body =
        serde_json::from_str(&response.body).unwrap_or_else(|_| panic!("{}: {}", response.status, response.body));
    (response.status, content_type, body)
}

const CONFIG: &str = "api-keys:\n  codex:\n  - name: codex-1\n    base-url: http://127.0.0.1:1\n    models:\n      - name: gpt-5.5\n    keys:\n      - api-key: sk-FAKE-codex\n  claude:\n  - name: claude-1\n    models:\n      - name: claude-sonnet-4-6\n        alias: sonnet-long\n        max-context-length: 150000\n    keys:\n      - api-key: sk-FAKE-claude\nclient:\n  codex:\n    optimize-multi-agent-v2: true\n";

#[test]
fn client_version_selects_the_codex_catalog() {
    let (status, content_type, body) = get("/v1/models?client_version=0.150.0", CONFIG);
    assert_eq!(status, 200);
    assert_eq!(content_type, "application/json; charset=utf-8");
    let models = body["models"].as_array().expect("Codex catalog shape");
    let slug = |s: &str| {
        models
            .iter()
            .find(|m| m["slug"] == s)
            .unwrap_or_else(|| panic!("no {s}"))
    };
    // gpt-5.5 keeps its catalog template (only Codex serves it); multi-agent v2 is on.
    let gpt = slug("gpt-5.5");
    assert_eq!(gpt["multi_agent_version"], "v2");
    assert!(gpt["base_instructions"].as_str().unwrap().len() > 1000);
    // The Claude key's max-context-length is the advertised window of the
    // synthesized entry, which carries compact instructions.
    let sonnet = slug("sonnet-long");
    assert_eq!(sonnet["context_window"], 150000);
    assert_eq!(sonnet["max_context_window"], 150000);
    assert_eq!(
        sonnet["base_instructions"],
        "You are Codex, a coding agent. You and the user share one workspace."
    );
    assert_eq!(sonnet["prefer_websockets"], false);
    assert!(sonnet["apply_patch_tool_type"].is_null());
    // Templates sort before synthesized entries.
    let position = |s: &str| models.iter().position(|m| m["slug"] == s).unwrap();
    assert!(position("gpt-5.5") < position("sonnet-long"));

    // An empty value still selects it; without the key the OpenAI list answers.
    let (_, _, body) = get("/v1/models?client_version", CONFIG);
    assert!(body["models"].is_array());
    let (_, _, body) = get("/v1/models", CONFIG);
    assert_eq!(body["object"], "list");
}

/// The same config through Go's synthesis, registration and handler
/// (tests/reference/codex_models): every client version's catalog must match byte for
/// byte, including what config models declare (explicit thinking and input modalities)
/// and the native web-search capability CPA clients see.
#[test]
fn catalog_matches_go_for_config_models() {
    let fixture: Value = serde_json::from_str(include_str!("catalog_fixtures/codex_models_go.json")).unwrap();
    let cfg = fixture["config"].as_str().unwrap();
    for version in ["0.150.0", "cpa", "0.143.0"] {
        let (status, _, body) = get(&format!("/v1/models?client_version={version}"), cfg);
        assert_eq!(status, 200);
        let want = without_verbosity(serde_json::from_str(fixture[version].as_str().unwrap()).unwrap());
        let (got, want) = (body["models"].as_array().unwrap(), want["models"].as_array().unwrap());
        let slugs = |m: &[Value]| {
            m.iter()
                .map(|e| e["slug"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(slugs(got), slugs(want), "{version}: models and order");
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g, w, "{version}: {}", w["slug"]);
        }
    }
}

/// Go's catalog, whose entries keep the template's verbosity, as it is for models that are not
/// served by Codex alone: they have none.
fn without_verbosity(mut catalog: Value) -> Value {
    for model in catalog["models"].as_array_mut().unwrap() {
        model["support_verbosity"] = false.into();
        model["default_verbosity"] = Value::Null;
    }
    catalog
}

/// upstream.claude.tool-search on (tests/reference/codex_models `TestRSFixCodexToolSearch`):
/// a Claude model advertises the search tool only when every credential serving it has
/// native tool search for its execution model (Anthropic's origin, a trusted key, not a
/// legacy model).
#[test]
fn tool_search_catalog_matches_go() {
    let fixture: Value = serde_json::from_str(include_str!("catalog_fixtures/codex_tool_search_go.json")).unwrap();
    let (status, _, body) = get("/v1/models?client_version=0.150.0", fixture["config"].as_str().unwrap());
    assert_eq!(status, 200);
    let want = without_verbosity(serde_json::from_str(fixture["0.150.0"].as_str().unwrap()).unwrap());
    let (got, want) = (body["models"].as_array().unwrap(), want["models"].as_array().unwrap());
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(want) {
        assert_eq!(g, w, "{}", w["slug"]);
    }
}

/// A Codex API key without configured models serves the Pro catalog plus the gpt-image-*
/// built-ins (Go `WithCodexBuiltins`), as Go's `/v1/models` lists them
/// (tests/reference/codex_models `TestRSFixCodexBuiltins`). Compared as a set: list order
/// is the registry's concern.
#[test]
fn codex_builtins_match_go_models_list() {
    let fixture: Value = serde_json::from_str(include_str!("catalog_fixtures/codex_builtins_go.json")).unwrap();
    let (status, _, body) = get("/v1/models", fixture["config"].as_str().unwrap());
    assert_eq!(status, 200);
    let want: Value = serde_json::from_str(fixture["models"].as_str().unwrap()).unwrap();
    let sorted = |list: &Value| {
        let mut entries = list["data"].as_array().unwrap().clone();
        entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        entries
    };
    let (mut got, want) = (sorted(&body), sorted(&want));
    // The Go list predates these catalog entries and built-ins.
    const LATER: [&str; 8] = [
        "gpt-6-chat-thinking",
        "gpt-6.1-terra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.3-astra",
        "gpt-image-2.6",
        "gpt-image-2.6-flare",
        "gpt-image-2.6-sunburst",
    ];
    let later: Vec<Value> = got
        .extract_if(.., |m| LATER.contains(&m["id"].as_str().unwrap()))
        .collect();
    assert_eq!(
        later.iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(),
        LATER
    );
    assert!(want.iter().any(|m| m["id"] == "gpt-image-2"), "Go lists the built-ins");
    let gpt = got.iter().find(|m| m["id"] == "gpt-5.5").unwrap();
    assert_eq!(gpt["context_length"], 272000);
    assert_eq!(gpt["thinking"], json!({"levels": ["low", "medium", "high", "xhigh"]}));
    let image = got.iter().find(|m| m["id"] == "gpt-image-2").unwrap();
    assert_eq!(image.get("thinking"), None, "no reasoning, no key");
    // The Go list shows none of the registry's limits, modalities and reasoning levels.
    for entry in &mut got {
        entry.as_object_mut().unwrap().retain(|key, _| {
            !matches!(
                key.as_str(),
                "context_length"
                    | "max_completion_tokens"
                    | "supportedInputModalities"
                    | "supportedOutputModalities"
                    | "thinking"
            )
        });
    }
    assert_eq!(got, want);

    // The Codex client's own catalog hides the image models.
    let (_, _, body) = get("/v1/models?client_version=0.166.0", fixture["config"].as_str().unwrap());
    let models = body["models"].as_array().unwrap();
    assert!(!models.iter().any(|m| m["slug"] == "gpt-image-1.5"));
    for id in &LATER[5..] {
        let entry = models.iter().find(|m| m["slug"] == *id);
        assert_eq!(entry.unwrap_or_else(|| panic!("no {id}"))["visibility"], "hide", "{id}");
    }
}

/// `GET /v1/models/*model`: the entry from the catalog this client would list,
/// and an OpenAI error for an unknown or empty ID.
#[test]
fn model_detail_comes_from_the_clients_catalog() {
    let (_, _, codex) = get("/v1/models?client_version=0.150.0", CONFIG);
    let (status, content_type, body) = get("/v1/models/sonnet-long?client_version=0.150.0", CONFIG);
    assert_eq!(
        (status, content_type.as_str()),
        (200, "application/json; charset=utf-8")
    );
    let listed = codex["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["slug"] == "sonnet-long");
    assert_eq!(Some(&body), listed);
    let unix = || std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    let before = unix();
    let (_, _, openai) = get("/v1/models", CONFIG);
    let between = unix();
    let (status, _, mut body) = get("/v1/models/sonnet-long", CONFIG);
    let after = unix();
    assert_eq!(status, 200);
    let mut listed = openai["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "sonnet-long")
        .unwrap()
        .clone();
    // A config model is `created` at the request's second.
    let (got, want) = (body["created"].take(), listed["created"].take());
    let (got, want) = (got.as_i64().unwrap(), want.as_i64().unwrap());
    assert!((before..=between).contains(&want), "{before} {want} {between}");
    assert!((between..=after).contains(&got), "{between} {got} {after}");
    assert_eq!(body, listed);
    assert!(body.get("slug").is_none(), "the OpenAI entry, not the Codex one");
    let missing = serde_json::json!({"error": {
        "code": "model_not_found", "message": "Model not found", "type": "invalid_request_error"
    }});
    for path in ["/v1/models/nope", "/v1/models/", "/v1/models/sonnet-long/extra"] {
        let (status, content_type, body) = get(path, CONFIG);
        assert_eq!(
            (status, content_type.as_str(), &body),
            (404, "application/json; charset=utf-8", &missing),
            "{path}"
        );
    }
}
