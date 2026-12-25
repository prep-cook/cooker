//! Codex Alpha Search through the built CLI: control keys, the credential policy and one
//! settlement.
use super::*;

const PATHS: [&str; 2] = ["/v1/alpha/search", "/backend-api/codex/alpha/search"];
const RESULT: &str = r#"{"results":[{"title":"Rust","uri":"https://e.x/rust","text":"t"}]}"#;
const SEARCH: &str = r#"{"id":"s-1","model":"searcher","query":"rust","prompt_cache_key":"k"}"#;

/// `plain` comes first in the order but did not opt in to Alpha Search.
fn start(plain: &Mock, admitted: &Mock) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            r#"server: {{host: 127.0.0.1, port: {port}}}
quota: {{directory: {}}}
access: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}
routing:
  strategy: round-robin
  providers: {{order: [plain, admitted]}}
api-keys:
  codex:
    - name: plain
      base-url: {}
      keys: [{{api-key: {KEY_A}}}]
      models: [{{name: gpt-5.5, alias: searcher}}]
    - name: admitted
      base-url: {}
      keys: [{{api-key: {KEY_B}, alpha-search: true}}]
      models: [{{name: gpt-5.5, alias: searcher}}]
"#,
            data.display(),
            plain.base_url(),
            admitted.base_url(),
        )
    });
    service.quota_init(100);
    service.start();
    service
}

#[test]
fn a_search_needs_a_control_key_and_is_sent_and_settled_once() {
    for path in PATHS {
        let plain = Mock::start(vec![]);
        let admitted = Mock::start(vec![Reply::Json(200, RESULT.into())]);
        let mut s = start(&plain, &admitted);
        let denied = http::post_to(s.port, path, None, &[], SEARCH);
        assert_eq!(denied.status, 401, "{path}: {}", denied.body);
        assert!(admitted.seen().is_empty());

        let found = http::post_to(s.port, path, Some(CLIENT_KEY), &[], SEARCH);
        assert_eq!(found.status, 200, "{path}: {}", found.body);
        assert_eq!(found.json(), serde_json::from_str::<serde_json::Value>(RESULT).unwrap());
        assert!(
            plain.seen().is_empty(),
            "{path}: a refused credential was sent the search"
        );
        let seen = admitted.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/alpha/search");
        assert_eq!(seen[0].auth.as_deref(), Some(&*format!("Bearer {KEY_B}")));
        assert_eq!(
            upstream_body(&seen[0]),
            json!({"id":"s-1","model":"gpt-5.5","query":"rust"})
        );
        assert!(s.terminate().success());
        let log = s.log.lock().unwrap().clone();
        let settled: Vec<_> = log.lines().filter(|line| line.contains(" route=searcher ")).collect();
        assert_eq!(settled.len(), 1, "{path}: {log}");
        assert!(settled[0].contains("usage=unreported charged=0"), "{path}: {settled:?}");
        // The search reports no usage, so the grant is untouched.
        assert_eq!(s.remaining(), 100);
    }
}
