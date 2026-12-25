//! Public model catalogs on a real cooker listener with a private configuration database.

use super::*;

const MANAGEMENT_KEY: &str = "dummy-model-management";
const MODEL: &str = "claude-haiku-4-5-20251001";

fn get(s: &Service, path: &str, extra: &[(&str, &str)]) -> Response {
    let auth = format!("Bearer {LEGACY_KEY}");
    let mut headers = vec![("Authorization", auth.as_str())];
    headers.extend_from_slice(extra);
    management_http::request(s.port, "GET", path, "localhost", &headers)
}

fn start(metadata: &str, model_fields: &str) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, _| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\naccess: {{api-keys: [{LEGACY_KEY}]}}\napi-keys:\n  openai-compatibility:\n    - name: test\n      base-url: http://127.0.0.1:9/v1\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: {MODEL}\n{model_fields}\n{metadata}\n"
        )
    });
    service.start();
    service
}

#[test]
fn openai_list_and_detail_keep_baseline_output_when_metadata_is_empty() {
    let service = start("metadata: {chain: []}", "");
    let reply = get(&service, "/v1/models", &[]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let list: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(list["object"], "list");
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    let detail = get(&service, &format!("/v1/models/{MODEL}"), &[]);
    assert_eq!(detail.status, 200, "{}", detail.body);
    let mut detail: serde_json::Value = serde_json::from_str(&detail.body).unwrap();
    // `created` is when the model registry was built, and startup can rebuild it between the
    // requests: the detail's value lies between those of the lists read before and after it.
    let created = |row: &serde_json::Value| row["created"].as_u64().unwrap();
    let after = row(&service, "/v1/models");
    let built = created(&list["data"][0])..=created(&after["data"][0]);
    assert!(built.contains(&created(&detail)), "{detail} outside {built:?}");
    detail["created"] = list["data"][0]["created"].clone();
    assert_eq!(detail, list["data"][0]);
    assert_eq!(list["data"][0]["id"], MODEL);
    assert!(list["data"][0].get("context_length").is_none());
    assert_eq!(get(&service, "/v1/models/", &[]).status, 404);
    assert_eq!(
        management_http::request(service.port, "GET", "/v1/models", "localhost", &[]).status,
        401
    );
}

fn row(s: &Service, path: &str) -> serde_json::Value {
    let reply = get(s, path, &[]);
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

#[test]
fn catalog_metadata_fills_only_missing_fields_and_never_adds_membership() {
    let service = start("", "");
    let list = row(&service, "/v1/models");
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    let entry = &list["data"][0];
    assert_eq!(entry["id"], MODEL);
    assert_eq!(entry["context_length"], 200000);
    assert_eq!(entry["max_completion_tokens"], 64000);
    assert_eq!(entry["supportedInputModalities"], json!(["text", "image", "pdf"]));
    assert_eq!(entry["supportedOutputModalities"], json!(["text"]));
    // Same model, stable Codex template shape and existing context fields. A missing
    // advertised output cap is filled without overriding the context window template.
    let codex = row(&service, "/v1/models?client_version=0.150.0");
    let old = start("metadata: {chain: []}", "");
    let old = row(&old, "/v1/models?client_version=0.150.0");
    assert_eq!(codex["models"].as_array().unwrap().len(), 1);
    assert_eq!(codex["models"][0]["slug"], MODEL);
    assert_eq!(codex["models"][0]["max_tokens"], 64000);
    for (key, value) in old["models"][0].as_object().unwrap() {
        assert_eq!(codex["models"][0][key], *value, "changed existing field {key}");
    }
}

#[test]
fn explicit_zero_and_empty_are_not_filled_and_model_overrides_win() {
    const FIELDS: &str = "          max-context-length: 0\n          input-modalities: []";
    let service = start("", FIELDS);
    let list = row(&service, "/v1/models");
    let entry = &list["data"][0];
    assert!(entry.get("context_length").is_none(), "{entry}");
    assert!(entry.get("supportedInputModalities").is_none(), "{entry}");
    assert_eq!(entry["max_completion_tokens"], 64000);
    let service = start(
        &format!(
            "metadata:\n  models:\n    - match: {MODEL}\n      overrides: {{context_window: 42, max_output_tokens: 73, input_modalities: []}}"
        ),
        FIELDS,
    );
    let list = row(&service, "/v1/models");
    assert_eq!(list["data"][0]["context_length"], 42);
    assert_eq!(list["data"][0]["max_completion_tokens"], 73);
    assert_eq!(list["data"][0]["supportedInputModalities"], json!([]));
    let codex = row(&service, "/v1/models?client_version=0.150.0");
    assert_eq!(codex["models"][0]["context_window"], 42);
    assert_eq!(codex["models"][0]["max_tokens"], 73);
    assert_eq!(codex["models"][0]["input_modalities"], json!([]));
}

#[test]
fn dialects_keep_negotiation_and_gemini_get_shares_the_existing_post_path() {
    let service = start("metadata: {chain: []}", "");
    let decode = |path, request_headers: &[(&str, &str)]| -> serde_json::Value {
        let reply = get(&service, path, request_headers);
        assert_eq!(reply.status, 200, "{}", reply.body);
        serde_json::from_str(&reply.body).unwrap()
    };
    let claude = decode("/v1/models?limit=1", &[("Anthropic-Version", "2023-06-01")]);
    assert_eq!(claude["first_id"], MODEL);
    assert_eq!(claude["has_more"], false);
    assert_eq!(claude["data"][0]["max_tokens"], 64000);
    let grok = decode(
        "/v1/models?client_version=cpa",
        &[("User-Agent", "Grok-Shell"), ("Anthropic-Version", "2023-06-01")],
    );
    assert_eq!(grok["data"][0]["api_backend"], "responses");
    assert_eq!(grok["data"][0]["model"], MODEL);
    let gemini = decode("/v1beta/models", &[]);
    assert_eq!(
        gemini["models"][0]["supportedGenerationMethods"],
        json!(["generateContent"])
    );
    let detail = decode(&format!("/v1beta/models/{MODEL}"), &[]);
    assert_eq!(detail["name"], format!("models/{MODEL}"));
    assert_eq!(get(&service, "/v1beta/models/absent", &[]).status, 404);
}

#[test]
fn a_published_config_replaces_the_listing_projection_without_restart() {
    let service = start("metadata: {chain: []}", "");
    let before = row(&service, "/v1/models");
    assert!(before["data"][0].get("max_completion_tokens").is_none());
    let auth = format!("Bearer {MANAGEMENT_KEY}");
    let exported = management_http::request(
        service.port,
        "GET",
        "/admin/v0/config/export",
        "localhost",
        &[("Authorization", &auth)],
    );
    assert_eq!(exported.status, 200, "{}", exported.body);
    let tag = header(&exported.head, "ETag").unwrap();
    let cfg = std::fs::read_to_string(&service.config)
        .unwrap()
        .replace("metadata: {chain: []}", "metadata: {}")
        .replace(MODEL, "gemini-2.5-pro");
    let result = http::post_to(
        service.port,
        "/admin/v0/config/import",
        Some(MANAGEMENT_KEY),
        &[("If-Match", &tag), ("Content-Type", "application/yaml")],
        &cfg,
    );
    assert_eq!(result.status, 200, "{}", result.body);
    let after = row(&service, "/v1/models");
    assert_eq!(after["data"].as_array().unwrap().len(), 1);
    assert_eq!(after["data"][0]["id"], "gemini-2.5-pro");
    assert_eq!(after["data"][0]["max_completion_tokens"], 65536);
}
