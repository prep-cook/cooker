// The harness below rebuilds the old `Policy`, `Outcome` and `Scheduler` stand-ins over
// `Rules`, `classify` and ck-quota's `Upstream`. The Go fixture is
// tests/fixtures/server_go_cooldown.json.

use std::time::{Duration, Instant};

use ck_quota::upstream::{CoolingRules, Strategy, Upstream, admits};
use serde_json::Value;

use super::*;
use crate::exec::FailureScope;

#[path = "candidate_fingerprint_tests.rs"]
mod fingerprint;

#[derive(Clone)]
struct Policy {
    disable_cooling: bool,
    compat_disable_cooling: Vec<(String, Option<bool>)>,
    oauth_request_scoped_errors: HashMap<String, Vec<ErrorRule>>,
    transient_error_cooldown_seconds: i64,
    max_trusted_cooldown: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            disable_cooling: false,
            compat_disable_cooling: Vec::new(),
            oauth_request_scoped_errors: HashMap::new(),
            transient_error_cooldown_seconds: 0,
            max_trusted_cooldown: CoolingRules::default().max_trusted_cooldown,
        }
    }
}

impl Policy {
    fn rules(&self) -> Rules {
        Rules {
            disable_cooling: self.disable_cooling,
            compat_disable_cooling: self.compat_disable_cooling.clone(),
            oauth_request_scoped_errors: self.oauth_request_scoped_errors.clone(),
            entry_names: Default::default(),
        }
    }
    fn cooling(&self) -> CoolingRules {
        CoolingRules {
            transient_error_cooldown_seconds: self.transient_error_cooldown_seconds,
            max_trusted_cooldown: self.max_trusted_cooldown,
        }
    }
    fn cooling_disabled(&self, c: &Credential) -> bool {
        self.rules().cooling_disabled(c)
    }
    fn provider_cooling(&self, c: &Credential) -> Option<bool> {
        self.rules().provider_cooling(c)
    }
    fn error_action(&self, c: &Credential, e: &ExecError) -> Action {
        self.rules().error_action(c, e)
    }
}

enum Outcome {
    Failure(ExecError),
}

/// Old `Scheduler` for these tests: `record` is classify, then the cooldown transition with
/// the account's switch (what `Selector::record` does), at the current generation.
#[derive(Default)]
struct Scheduler(Option<Upstream>);

impl Scheduler {
    fn record(&mut self, c: &Credential, model: &str, outcome: &Outcome, p: &Policy, now: Instant) {
        let up = self
            .0
            .get_or_insert_with(|| Upstream::new(p.cooling(), fastrand::Rng::with_seed(0)));
        let Outcome::Failure(e) = outcome;
        let rules = p.rules();
        let observed = ck_data_control::select::observed(
            &ck_data_control::select::Outcome::Failure(classify(e, c, &rules)),
            rules.cooling_disabled(c),
        );
        up.apply(&c.id, model, &observed, &p.cooling(), up.generation(), 0, now);
    }
    fn wait(&self, c: &Credential, model: &str, now: Instant) -> Option<Duration> {
        self.0.as_ref().and_then(|u| u.wait(&c.id, model, now))
    }
    fn quota_cooling(&self, c: &Credential, model: &str, now: Instant) -> bool {
        self.0.as_ref().is_some_and(|u| u.quota_cooling(&c.id, model, now))
    }
}

/// Old `management::api::policy(&cfg)` for a config without `routing`/`oauth` settings.
fn config_policy() -> Policy {
    Policy::default()
}

fn cred(id: &str, extra: Value) -> Credential {
    let mut metadata = extra.as_object().unwrap().clone();
    metadata.insert("type".into(), "claude".into());
    Credential {
        id: id.to_owned(),
        provider: "claude".into(),
        source: crate::credential::Source::Runtime,
        disabled: false,
        label: "claude".into(),
        attributes: Default::default(),
        metadata,
        group_prices: None,
        revision: 0,
    }
}

fn candidate(c: Credential) -> ProviderCandidate {
    ProviderCandidate::new(Arc::new(c), &Rules::default(), "m", "m".into(), Windows::default())
}

// The half of weight admission that reads credential metadata (the rotation half is
// in ck-quota). `s.admits(c, p)` with `p.strategy = WeightedRoundRobin` is ck-quota's
// `admits` over the candidate's `Member::weight`.
#[test]
fn weight_parsing_and_admission_match_baseline() {
    for v in [
        serde_json::json!(0),
        serde_json::json!(-3),
        serde_json::json!(1_000_001),
        serde_json::json!(1.5),
        serde_json::json!("bad"),
    ] {
        assert!(!admits(
            &candidate(cred("off", serde_json::json!({"weight":v}))),
            Strategy::WeightedRoundRobin
        ));
    }
    assert_eq!(weight(&cred("max", serde_json::json!({"weight":1_000_000}))), 1_000_000);
    assert_eq!(weight(&cred("float", serde_json::json!({"weight":2.0}))), 2);
    // Weight 0 is excluded only under weighted round-robin.
    assert!(admits(
        &candidate(cred("off", serde_json::json!({"weight":0}))),
        Strategy::Random
    ));
}

/// Go matches openai-compatibility groups by `EqualFold` against the credential's
/// compat name, provider key and provider (`resolveOpenAICompatConfig`), where σ and ς
/// are equal. Group `ΟΣ` now registers `openai-compatible-οσ` (Go `strings.ToLower`),
/// and the earlier group `openai-compatible-ος` still supplies its proxy and its
/// disable-cooling setting.
#[test]
fn compat_groups_match_with_go_equal_fold() {
    // Only the disable-cooling half is checked here.
    let text = "api-keys:\n  openai-compatibility:\n  - name: openai-compatible-ος\n    base-url: http://127.0.0.1:9\n    disable-cooling: true\n    keys: [{api-key: k}]\n  - name: ΟΣ\n    base-url: http://127.0.0.1:9\n    keys: [{api-key: k}]\n";
    let cfg = ck_config::Config::parse(text).unwrap();
    let creds = crate::credentials::from_config(&ck_config::Config::parse(text).unwrap());
    let c = creds
        .iter()
        .find(|c| c.attributes.get("compat_name").is_some_and(|n| n == "ΟΣ"))
        .unwrap();
    assert_eq!(crate::registry::dynamic::provider_key(c), "openai-compatible-οσ");
    let mut policy = config_policy();
    policy.compat_disable_cooling = compat_cooling(&cfg);
    assert_eq!(policy.provider_cooling(c), Some(true));
}

/// OAuth request-scoped-error channels and the credential provider they are looked up
/// by are both Go `strings.ToLower` (U+0130 becomes a plain `i`): rules keyed `HİGH`
/// apply to a `"type":"HİGH"` file credential.
#[test]
fn oauth_rule_channels_lowercase_like_go() {
    // The channel map is built by hand, its keys through Go `strings.ToLower`.
    let mut policy = Policy::default();
    policy.oauth_request_scoped_errors.insert(
        "HİGH".go_lower(),
        vec![ErrorRule {
            status: 503,
            r#match: vec!["boom".into()],
            match_regex: Vec::new(),
            action: "stop".into(),
        }],
    );
    let metadata = serde_json::json!({"type":"HİGH","access_token":"t"});
    let c = crate::credentials::from_document(
        std::path::Path::new("/auth"),
        std::path::Path::new("/auth/a.json"),
        metadata.as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap();
    let action = policy.error_action(&c, &ExecError::local(503, FailureScope::Request, "boom"));
    assert!(action.matched && action.stop);
}

/// Go matches rules against a local missing-thread error's structured body, which
/// names `not_found_error`; its message does not.
#[test]
fn rules_match_the_structured_body_of_a_missing_thread() {
    let c = cred(
        "a",
        serde_json::json!({"request_scoped_errors":[{"status":404,"match":["not_found_error"],"action":"continue"}]}),
    );
    let e = ExecError::local(404, FailureScope::Request, crate::classify::THREAD_NOT_FOUND);
    let action = Policy::default().error_action(&c, &e);
    assert!(action.matched && !action.stop);
    // Any other 404 is matched by its text, including an upstream answer with the
    // same words.
    let other = ExecError::local(404, FailureScope::Request, "not found");
    assert!(!Policy::default().error_action(&c, &other).matched);
    let mut upstream = e.clone();
    upstream
        .headers
        .insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
    assert!(!Policy::default().error_action(&c, &upstream).matched);
}

#[test]
fn match_regex_imports_and_matches_for_api_keys_and_oauth() {
    let yaml = r#"
api-keys:
  openai-compatibility:
    - name: local
      base-url: http://127.0.0.1:18081/v1
      keys: [{api-key: test-key}]
      request-scoped-errors: [{status: 429, match-regex: ['limit [0-9]+'], action: stop}]
oauth:
  request-scoped-errors:
    codex: [{status: 429, match-regex: ['limit [0-9]+'], action: stop}]
"#;
    let cfg = ck_config::Config::parse(yaml).unwrap();
    ck_config::resources::import_yaml(yaml, &[]).unwrap();
    let old = yaml.replace("match-regex", "match-regexr");
    assert!(
        ck_config::resources::import_yaml(&old, &[])
            .unwrap_err()
            .to_string()
            .contains("unknown setting")
    );
    let rules = Rules::new(&ck_config::routing::Routing::default(), &cfg);
    let api_key = &crate::credentials::from_config(&cfg)[0];
    let mut oauth = cred("oauth", serde_json::json!({}));
    oauth.provider = "codex".into();
    let error = ExecError::local(429, FailureScope::Request, "limit 12");
    for credential in [api_key, &oauth] {
        let action = rules.error_action(credential, &error);
        assert!(action.matched && action.stop);
    }
}

#[test]
fn rules_are_ordered_status_and_body_matches_with_canonical_precedence() {
    let c = cred(
        "a",
        serde_json::json!({"disable_cooling":true, "request_scoped_errors":[
            {"status":429,"match":[],"action":"stop"},
            {"status":500,"match":["quota"],"action":"stop"},
            {"status":429,"match-regex":["[", "quota [0-9]+"],"action":" CONTINUE-AND-COOLDOWN "},
            {"status":429,"match":["quota"],"action":"stop"}]}),
    );
    let p = Policy::default();
    let e = ExecError::local(429, FailureScope::Request, "quota 12");
    let action = p.error_action(&c, &e);
    assert!(!action.stop);
    assert!(action.cooldown && action.force_cooldown);
    let now = Instant::now();
    let mut s = Scheduler::default();
    s.record(&c, "m", &Outcome::Failure(e), &p, now);
    assert!(
        s.wait(&c, "m", now).is_some(),
        "force cooling bypasses disabled cooling"
    );
    let c = cred(
        "a",
        serde_json::json!({"request_retry":0, "request-retry":5,
            "disable_cooling":false,"disable-cooling":true}),
    );
    assert_underscore_keys_precede_hyphenated(&p, &c);
    let p = compat_entry_policy();
    for scope in [FailureScope::Request, FailureScope::Transport] {
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(502, scope, "fault")),
            &p,
            now,
        );
        assert_eq!(s.wait(&c, "m", now), None);
    }
}

/// The file loader canonicalizes import spellings before the candidate reads overrides.
fn assert_underscore_keys_precede_hyphenated(p: &Policy, c: &Credential) {
    let load = |metadata| {
        crate::credentials::from_document(
            std::path::Path::new("/mock"),
            std::path::Path::new("/mock/c.json"),
            metadata,
        )
        .unwrap()
        .unwrap()
    };
    let both = load(c.metadata.clone());
    assert_eq!(candidate(both.clone()).retry_limit(), Some(0));
    assert!(!p.cooling_disabled(&both));
    for (extra, retry, cool) in [
        (
            serde_json::json!({"request-retry":2,"disable-cooling":1}),
            Some(2),
            true,
        ),
        (
            serde_json::json!({"request_retry":null,"request-retry":2,"disable_cooling":"TrUe","disable-cooling":1}),
            None,
            false,
        ),
        (
            serde_json::json!({"request_retry":"-1","disable_cooling":0}),
            None,
            false,
        ),
    ] {
        let file = load(cred("unused", extra).metadata);
        assert_eq!(candidate(file.clone()).retry_limit(), retry);
        assert_eq!(p.cooling_disabled(&file), cool);
    }
}

/// Checks how compat entries override cooling and returns the policy with global cooling on.
fn compat_entry_policy() -> Policy {
    // Go `providerCoolingOverrideForAuth`: the first enabled compat entry named by
    // compat_name, provider_key or provider; credential metadata still wins.
    let cfg = ck_config::Config::parse(
            "api-keys:\n  openai-compatibility:\n  - name: skipped\n    base-url: ''\n    disable-cooling: false\n    keys: []\n  - name: Router\n    base-url: http://r.invalid\n    disable-cooling: true\n    keys: []\n  - name: plain\n    base-url: http://p.invalid\n    keys: []\n",
        )
        .unwrap();
    let mut p = Policy {
        compat_disable_cooling: compat_cooling(&cfg),
        ..Default::default()
    };
    assert_eq!(
        p.compat_disable_cooling,
        [("Router".to_owned(), Some(true)), ("plain".to_owned(), None)],
        "legacy openai-compatibility is read through the v8 document"
    );
    let compat = |attrs: &[(&str, &str)], meta: Value| {
        let mut c = cred("compat", meta);
        c.provider = "openai-compatibility".into();
        for (k, v) in attrs {
            c.attributes.insert((*k).into(), (*v).into());
        }
        c
    };
    assert!(p.cooling_disabled(&compat(&[("compat_name", "router")], serde_json::json!({}))));
    assert!(p.cooling_disabled(&compat(&[("provider_key", "ROUTER")], serde_json::json!({}))));
    assert!(!p.cooling_disabled(&compat(
        &[("compat_name", "router")],
        serde_json::json!({"disable_cooling": false})
    )));
    p.disable_cooling = true;
    assert!(
        p.cooling_disabled(&compat(&[("compat_name", "plain")], serde_json::json!({}))),
        "an entry without disable-cooling defers to global"
    );
    p.disable_cooling = false;
    assert!(
        !p.cooling_disabled(&cred("claude-file", serde_json::json!({}))),
        "credentials outside OpenAI compatibility ignore entries"
    );
    p
}

/// Go `Manager.MarkResult` cooldowns: replayed with upstream headers and executor scopes.
#[test]
fn cooldowns_match_go_mark_result() {
    let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/server_go_cooldown.json")).unwrap();
    let cases = fixture["cooldown"].as_array().unwrap();
    assert_eq!(cases.len(), 25);
    // Go trusts every stated reset.
    let policy = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let c = cred(&format!("{name}.json"), serde_json::json!({}));
        let mut s = Scheduler::default();
        let now = Instant::now();
        for step in case["steps"].as_array().unwrap() {
            let status = step["status"].as_u64().unwrap() as u16;
            let scope = if step["credential_scope"].as_bool().unwrap() {
                FailureScope::Credential
            } else {
                match status {
                    429 => FailureScope::Model,
                    401..=403 | 408 | 500.. => FailureScope::Credential,
                    _ => FailureScope::Request,
                }
            };
            let mut error = ExecError::local(status, scope, step["message"].as_str().unwrap());
            error
                .headers
                .insert("content-type", "application/json".parse().unwrap());
            let hint = step["retry_after_ms"].as_i64().unwrap();
            error.retry_after = (hint >= 0).then(|| Duration::from_millis(hint as u64));
            s.record(
                &c,
                step["model"].as_str().unwrap(),
                &Outcome::Failure(error),
                &policy,
                now,
            );
        }
        for (model, seconds) in case["seconds"].as_object().unwrap() {
            let wait = s.wait(&c, model, now).unwrap_or_default();
            assert_eq!(
                wait.as_secs_f64().round() as u64,
                seconds.as_u64().unwrap(),
                "{name} {model} wait"
            );
            let quota = case["quota"][model].as_bool().unwrap();
            // Go keeps `Quota.Exceeded` on an expired state; only a live one matters.
            assert_eq!(
                s.quota_cooling(&c, model, now),
                quota && wait > Duration::ZERO,
                "{name} {model} quota"
            );
        }
    }
}

#[test]
fn forced_cooling_uses_fallback_and_quota_does_not_reuse_transient_state() {
    let now = Instant::now();
    // Go: a forced cooldown re-enables the normal policy despite disable_cooling
    // (conductor_cooldown.go MarkResult), so the status decides the duration.
    for (status, seconds) in [(401, 1800), (404, 43200), (429, 1), (503, 60)] {
        let c = cred(
            "a",
            serde_json::json!({"disable_cooling":true,
                "request_scoped_errors":[{"status":status,"match":["forced"],"action":"stop-and-cooldown"}]}),
        );
        let mut s = Scheduler::default();
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(status, FailureScope::Credential, "forced")),
            &Policy::default(),
            now,
        );
        assert_eq!(
            s.wait(&c, "m", now),
            Some(Duration::from_secs(seconds)),
            "status {status}"
        );
    }
    // With transient cooldowns disabled, the forced cooldown falls back to one minute.
    let c = cred(
        "a",
        serde_json::json!({"request_scoped_errors":[{"status":503,"match":["forced"],"action":"continue-and-cooldown"}]}),
    );
    let no_transient = Policy {
        transient_error_cooldown_seconds: -1,
        ..Policy::default()
    };
    let mut s = Scheduler::default();
    let forced = Outcome::Failure(ExecError::local(503, FailureScope::Credential, "forced"));
    s.record(&c, "m", &forced, &no_transient, now);
    assert_eq!(s.wait(&c, "m", now), Some(Duration::from_secs(60)));
    let plain = Outcome::Failure(ExecError::local(503, FailureScope::Credential, "plain"));
    let mut s = Scheduler::default();
    s.record(&c, "m", &plain, &no_transient, now);
    assert_eq!(
        s.wait(&c, "m", now),
        None,
        "negative transient seconds disable 503 cooldowns"
    );
    let c = cred("a", serde_json::json!({}));
    let p = Policy::default();
    let mut s = Scheduler::default();
    s.record(
        &c,
        "m",
        &Outcome::Failure(ExecError::local(503, FailureScope::Model, "transient")),
        &p,
        now,
    );
    s.record(
        &c,
        "m",
        &Outcome::Failure(ExecError::local(429, FailureScope::Model, "quota")),
        &p,
        now,
    );
    assert!(
        s.quota_cooling(&c, "m", now),
        "quota must replace transient classification"
    );
    assert_eq!(
        s.wait(&c, "m", now),
        Some(Duration::from_secs(60)),
        "live deadline never shortened"
    );
    let mut hint = ExecError::local(418, FailureScope::Model, "other status");
    hint.retry_after = Some(Duration::from_secs(900));
    s.record(&c, "other", &Outcome::Failure(hint), &p, now);
    assert_eq!(
        s.wait(&c, "other", now),
        Some(Duration::from_secs(60)),
        "unlisted statuses ignore hint"
    );
}

// The Member/Candidate values come from the credential.
#[test]
fn member_and_candidate_values_come_from_the_credential() {
    let text = "api-keys:\n  openai-compatibility:\n  - name: Up-A\n    prefix: team\n    priority: 3\n    base-url: http://a\n    request-retry: 2\n    disable-cooling: true\n    keys: [{api-key: k1, weight: 4}]\n    models: [{name: m}]\n  - name: up-b\n    base-url: http://b\n    keys: [{api-key: k2}]\n    models: [{name: m}]\n";
    let entries = ck_config::Config::parse(text).unwrap();
    let creds: Vec<Arc<Credential>> = crate::credentials::from_config(&ck_config::Config::parse(text).unwrap())
        .into_iter()
        .map(Arc::new)
        .collect();
    let rules = Rules::new(&ck_config::routing::Routing::default(), &entries);
    let a = ProviderCandidate::new(creds[0].clone(), &rules, "team/m", "m".into(), Windows::default());
    let b = ProviderCandidate::new(creds[1].clone(), &rules, "m", "m".into(), Windows::default());
    assert_eq!(
        (Member::provider(&a), Member::weight(&a)),
        ("openai-compatible-up-a", 4)
    );
    assert_eq!(
        (Member::provider(&b), Member::weight(&b)),
        ("openai-compatible-up-b", 1)
    );
    assert_eq!(
        (a.priority(), a.retry_limit(), a.cooling_disabled(), a.prefix()),
        (3, Some(2), true, "team")
    );
    assert_eq!(
        (b.priority(), b.retry_limit(), b.cooling_disabled(), b.prefix()),
        (0, None, false, "")
    );
    assert_eq!(
        (a.selector_names(), b.selector_names()),
        (&["Up-A".to_owned()][..], &["up-b".to_owned()][..])
    );
    assert_ne!(a.tokens(), b.tokens());
}

// `force-model-prefix` hides a prefixed entry's bare
// model name, but a `load-balancers` target that names it still reaches the entry, through
// its prefixed name; the cooldown key stays the account's own model.
#[test]
fn a_load_balancer_target_reaches_a_prefixed_entry_under_force_model_prefix() {
    let text = "routing: {force-model-prefix: true}\nload-balancers:\n  - name: fast\n    targets: [up-a/*, up-b/fast]\napi-keys:\n  openai-compatibility:\n  - name: up-a\n    base-url: http://a\n    keys: [{api-key: ka}]\n    models: [{name: model-a, alias: fast}]\n  - name: up-b\n    prefix: team-b\n    base-url: http://b\n    keys: [{api-key: kb}]\n    models: [{name: model-b, alias: fast}]\n";
    let cfg = ck_config::Config::parse(text).unwrap();
    let creds: Vec<Arc<Credential>> = crate::credentials::from_config(&cfg)
        .into_iter()
        .map(Arc::new)
        .collect();
    let registry = Registry::build(&cfg, &creds);
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    assert!(
        !registry.client_supports(&creds[1].id, "fast"),
        "the bare name is hidden"
    );
    let (route, targets) = route_match(&registry, &creds, "fast", &cfg.load_balancers);
    let rules = Rules::new(&cfg.routing, &cfg);
    let got = candidates(&registry, &aliases, &creds, &route, targets.as_deref(), &rules, &|_| {
        Windows::default()
    });
    let seen: Vec<(&str, &str, &str)> = got
        .iter()
        .map(|c| (c.selector_names[0].as_str(), c.route_model.as_str(), c.model.as_str()))
        .collect();
    assert_eq!(seen, [("up-a", "fast", "fast"), ("up-b", "team-b/fast", "fast")]);
}

// Old `Providers::problems`
// knows every `api-keys` family's entry names and every login file, reports a disabled
// entry like an absent one, reads every `model-routers` block, and reports a selector an
// `order` lists twice.
#[test]
fn problems_know_native_entries_logins_and_router_blocks() {
    let text = "api-keys:\n  claude:\n    - {name: claude-main, keys: [{api-key: sk-c}]}\n  openai-compatibility:\n    - {name: live, base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: sk-l}], models: [{name: m}]}\n    - {name: parked, disabled: true, base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: sk-p}], models: [{name: m}]}\nrouting:\n  providers:\n    exclude: [parked]\n    order: [[claude-main, live], [claude/me, nobody], LIVE]\nmodel-routers:\n  - name: r\n    providers: {order: [kimi, claude]}\n";
    let cfg = ck_config::Config::parse(text).unwrap();
    let mut creds: Vec<Arc<Credential>> = crate::credentials::from_config(&cfg)
        .into_iter()
        .map(Arc::new)
        .collect();
    creds.push(Arc::new(cred("me.json", serde_json::json!({}))));
    assert_eq!(
        problems(&cfg, &creds),
        [
            "routing.providers: \"LIVE\" is listed twice in order; its first tier applies",
            "routing.providers: \"parked\" matches no credential",
            "routing.providers: \"nobody\" matches no credential",
            "model-routers \"r\" providers: \"kimi\" matches no credential",
        ]
    );
}
