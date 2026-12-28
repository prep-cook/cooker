// These tests cover this registry directly (`auth_kind`, `available_by_provider`, the
// suspension listing rule), so they live beside it; the server's `Overlay` adapter keeps no
// tests. `server_go.json` is ck-server's fixture (shared with its other tests);
// `server_go_v8.0.35.json` is used only here and lives in this crate.
use super::{Registry, Spec, Suspension};
use crate::credential::Credential;
use ck_config::Config;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

fn golden() -> Value {
    serde_json::from_str(include_str!("../../../ck-server/tests/fixtures/server_go.json")).unwrap()
}

/// A boolean true flag classifies as OAuth before the other credential fields.
#[test]
fn auth_kind_uses_only_boolean_siwc_flags() {
    let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/server_go_v8.0.35.json")).unwrap();
    let cases = fixture["auth_kind"].as_array().unwrap();
    assert_eq!(cases.len(), 26);
    for case in cases {
        let c = Credential {
            id: "x.json".into(),
            provider: "x".into(),
            source: crate::credential::Source::Runtime,
            disabled: false,
            label: String::new(),
            attributes: case["attributes"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect(),
            metadata: case["metadata"].as_object().cloned().unwrap_or_default(),
            group_prices: None,
            revision: 0,
        };
        let want = if case["kind"] == "oauth"
            && case["metadata"]["use_siwc"] != true
            && (case["attributes"]["use_siwc"].is_string() || case["metadata"]["use_siwc"].is_number())
        {
            "apikey"
        } else {
            case["kind"].as_str().unwrap()
        };
        assert_eq!(super::auth_kind(&c).unwrap_or(""), want, "case {case}");
        assert_eq!(super::is_api_key(&c), want == "apikey");
    }
}

/// Go `GetAvailableModelsByProvider` and the `SupportsWebSearch` aggregation in
/// `GetModelInfo` (`byProvider`): only the provider's credentials count, the
/// listed info is the credential's own, lookups OR every registration's flag.
#[test]
fn available_by_provider_matches_go() {
    let fixture = golden();
    let cases = fixture["by_provider"].as_array().unwrap();
    assert_eq!(cases.len(), 9);
    for (i, case) in cases.iter().enumerate() {
        let clients = case["clients"].as_array().unwrap();
        let mut registry = Registry::default();
        for (j, cl) in clients.iter().enumerate() {
            let spec = Spec {
                id: format!("bp-model-{i}"),
                supports_web_search: cl["search"].as_bool().unwrap(),
                ..Spec::default()
            };
            registry.register(&format!("c{i}-{j}"), cl["provider"].as_str().unwrap(), vec![spec]);
        }
        let state = |client: &str, _: &str| {
            let j: usize = client.rsplit('-').next().unwrap().parse().unwrap();
            match clients[j]["state"].as_str().unwrap() {
                "none" => Suspension::None,
                "quota" => Suspension::Quota,
                "other" => Suspension::Other { quota_exceeded: false },
                "other_qe" => Suspension::Other { quota_exceeded: true },
                s => panic!("unknown state {s}"),
            }
        };
        let id = format!("bp-model-{i}");
        let listed = registry.available_by_provider(" GOLDEN-AG ", state);
        assert_eq!(listed.len(), usize::from(case["listed"].as_bool().unwrap()), "case {i}");
        if let (Some(spec), Some(want)) = (listed.first(), case["listed_search"].as_bool()) {
            assert_eq!(spec.supports_web_search, want, "case {i} listed flag");
        }
        let info = registry.info(&id, None).unwrap();
        assert_eq!(
            info.supports_web_search,
            case["info_search"].as_bool().unwrap(),
            "case {i}"
        );
        let ag = registry.info(&id, Some("golden-ag")).unwrap();
        assert_eq!(ag.supports_web_search, case["ag_search"].as_bool().unwrap(), "case {i}");
    }
}

/// Go `modelRegistrationAvailability` through the real registry: recorded from `ApplyClientModelProjections` and
/// `GetAvailableModels`.
#[test]
fn availability_matches_go_projections() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../ck-server/tests/fixtures/server_go.json")).unwrap();
    let cases = fixture["availability"].as_array().unwrap();
    assert_eq!(cases.len(), 15);
    let credentials: Vec<Arc<Credential>> = (0..3)
        .map(|i| {
            let metadata = serde_json::json!({"type": "claude"}).as_object().unwrap().clone();
            let path = format!("/auth/{i}.json");
            Arc::new(
                crate::credentials::from_document(Path::new("/auth"), Path::new(&path), metadata)
                    .unwrap()
                    .unwrap(),
            )
        })
        .collect();
    let model = "claude-sonnet-4-6";
    for case in cases {
        let states: Vec<Suspension> = case["states"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| match s.as_str().unwrap() {
                "none" => Suspension::None,
                "quota" => Suspension::Quota,
                "other" => Suspension::Other { quota_exceeded: false },
                "other_qe" => Suspension::Other { quota_exceeded: true },
                other => panic!("unknown state {other}"),
            })
            .collect();
        let registry = Registry::build(&Config::default(), &credentials[..states.len()]);
        let ids: Vec<String> = credentials[..states.len()].iter().map(|c| c.id.clone()).collect();
        let listed = registry
            .available_with(|client, m| match ids.iter().position(|id| id == client) {
                Some(i) if m == model => states[i],
                _ => Suspension::None,
            })
            .any(|spec| spec.id == model);
        assert_eq!(
            listed,
            case["available"].as_bool().unwrap(),
            "states {}",
            case["states"]
        );
    }
}
