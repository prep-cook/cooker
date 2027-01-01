//! Dynamic model registry: which credential serves which public model ID, derived from
//! the credential set and config (sdk/cliproxy/service_models.go,
//! internal/registry/model_registry.go). The server builds it on demand and publishes
//! it through [`super::install_overlay`].
//!
//! The static catalog is `crate::registry::pinned()`. Each enabled credential
//! registers its provider's channel (or its configured `models`), minus exclusions, plus
//! OAuth aliases and forks, plus `prefix/` copies. Selection admits a credential only
//! when it registered the route model, and route-time provider lookup uses
//! the registered providers, so a model nobody serves is refused as `unknown provider`.
//!
//! Execution-model resolution (aliases back to upstream names, force mapping) lives
//! here too, so listing and routing read one definition.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{ModelInfo, ThinkingSupport, pinned};
use crate::credential::{Credential, Source};
use crate::gostr::GoStr;
use ck_config::Config;

mod spec;
use spec::*;
pub use spec::{Spec, account_info, auth_kind, credential_prefix, is_api_key, provider_key, thinking_value};
mod config;
use config::*;
pub use config::{ConfigModel, config_models, normalize_thinking};
mod aliases;
use aliases::*;
pub use aliases::{OAuthAlias, excluded, global_aliases};
mod definitions;
pub use definitions::static_definitions;
use definitions::*;
mod key_models;
mod models;
pub use models::{
    ProbedModels, account_model_listing, account_models, capabilities_generation, for_each_model_name, models_for,
    set_probed_models,
};
mod clients;
pub use clients::{Registry, Suspension};
mod resolve;
pub(crate) use resolve::preserve_suffix;
pub use resolve::{AliasResult, execution_model_rows, execution_models, selection_model, state_model, strip_prefix};
use resolve::{candidates, suffix_of};

/// Go `responsesWebSearchProviderPathSupport`.
fn provider_web_search_path(provider: &str) -> Option<bool> {
    match provider.trim().go_lower().as_str() {
        "codex" | "xai" | "claude" | "antigravity" => Some(true),
        "openai"
        | "openai-compatibility"
        | "gemini"
        | "aistudio"
        | "vertex"
        | "kimi"
        | "kimi-ai"
        | "kimi.ai"
        | "kimi.com"
        | "copilot"
        | "interactions"
        | "gemini-interactions" => Some(false),
        p if p.starts_with("openai-compatible-") => Some(false),
        _ => None,
    }
}

/// Go `canonicalModelKey`: the model without its terminal `(thinking)` suffix; one definition,
/// in ck-quota, whose upstream state keys by it and which depends on no workspace crate.
pub use ck_quota::upstream::canonical_model;

mod configured;
use configured::configured_wires;

mod listing;
use listing::listing_presence;

/// Go `matchWildcard` (lowercased inputs); one definition, in ck-config, which reads it for
/// `responses.native-continuation-exclude`.
pub use ck_config::wildcard::wildcard;

#[cfg(test)]
#[path = "availability_tests.rs"]
mod availability_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn file(id: &str, meta: Value, attrs: &[(&str, &str)]) -> Arc<Credential> {
        let mut c = crate::credentials::from_document(
            Path::new("/a"),
            &Path::new("/a").join(id),
            meta.as_object().unwrap().clone(),
        )
        .unwrap()
        .unwrap();
        for (k, v) in attrs {
            c.attributes.insert((*k).into(), (*v).into());
        }
        Arc::new(c)
    }

    #[test]
    fn model_entries_read_only_kebab_case_fields() {
        let entries = serde_json::json!([
            {"name":"old","display_name":"ignored","force_mapping":true,"input_modalities":["image"]},
            {"name":"current","display-name":"shown","force-mapping":true,"input-modalities":["image"]}
        ]);
        let aliases = r#"[{"name":"old","alias":"a","display_name":"ignored","force_mapping":true},{"name":"current","alias":"b","display-name":"shown","force-mapping":true}]"#;
        let c = file(
            "c.json",
            serde_json::json!({"type":"codex", "models":entries}),
            &[("model_aliases", aliases)],
        );
        let aliases = attribute_aliases(&c);
        assert_eq!(aliases.len(), 2);
        assert!(aliases[0].display_name.is_empty() && !aliases[0].force_mapping);
        assert_eq!(aliases[1].display_name, "shown");
        assert!(aliases[1].force_mapping);
        let mut c = (*c).clone();
        c.source = Source::Config {
            section: "codex".into(),
            index: 0,
        };
        let models = config_models(&c);
        assert_eq!(models.len(), 2);
        assert!(models[0].display_name.is_empty() && !models[0].force_mapping && models[0].input_modalities.is_empty());
        assert_eq!(models[1].display_name, "shown");
        assert!(models[1].force_mapping);
        assert_eq!(models[1].input_modalities, ["image"]);
    }

    /// Go `GetStaticModelDefinitionsByChannel` and `LookupStaticModelInfoByChannel`: Go's
    /// channel names (folded with Unicode case rules), its getters' built-ins, trimmed
    /// IDs and Claude family entries; raw catalog sections are not channels.
    #[test]
    fn static_channel_lookup_matches_go() {
        let ids = |name: &str| static_channel(name).into_iter().map(|m| m.id).collect::<Vec<_>>();
        for (name, same_as) in [
            (" Claude ", "claude"),
            (" Copilot ", "copilot"),
            ("gemini-interactions", "gemini"),
            ("x-ai", "xai"),
            ("GROK", "xai"),
            ("muse", "meta"),
            ("kimi.com", "kimi"),
            // KELVIN SIGN folds to `k` in Go's strings.ToLower too.
            ("\u{212A}imi", "kimi"),
        ] {
            assert!(!ids(same_as).is_empty(), "{same_as}");
            assert_eq!(ids(name), ids(same_as), "{name}");
            let definitions = static_definitions(name).unwrap();
            assert_eq!(
                definitions.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
                ids(same_as)
            );
        }
        for raw in [
            "codex-pro",
            "codex-team",
            "codex-free",
            "codex-plus",
            "gemini-cli",
            "unknown",
        ] {
            assert!(static_channel(raw).is_empty(), "{raw} is not a Go channel");
        }
        assert!(
            ids("codex").iter().any(|id| id == "gpt-image-2"),
            "codex keeps its built-ins"
        );
        assert_eq!(
            ids("devin"),
            super::super::devin::models()
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        );
        let claude = static_channel("Claude");
        let found =
            |channel: &str, models: &[Spec], id: &str| lookup_by_channel(models, channel, id).map(|m| m.id.clone());
        assert_eq!(
            found(" Claude ", &claude, " claude-opus-5-5[1m] ").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            found("claude", &claude, "claude-sonnet-5-5-20261001").as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(found("claude", &claude, "  "), None);
        // The family fallback is Claude's alone.
        let gemini = static_channel("gemini");
        let mut renamed = claude.clone();
        renamed.retain(|m| m.id == "claude-opus-5-5");
        assert_eq!(found("gemini", &renamed, "claude-opus-5-5[1m]"), None);
        assert!(found("gemini", &gemini, "claude-opus-5-5").is_none());
    }

    /// Go `Auth.AccountInfo` (sdk/cliproxy/auth/types.go): kind first, then the
    /// trimmed email or API key; a non-string email or an unclassified auth is empty.
    #[test]
    fn account_info_matches_go() {
        let account = |meta: Value, attrs: &[(&str, &str)]| Credential {
            id: "account".into(),
            provider: "claude".into(),
            source: Source::Runtime,
            disabled: false,
            label: String::new(),
            attributes: attrs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            metadata: meta.as_object().unwrap().clone(),
            group_prices: None,
            revision: 0,
        };
        let oauth = account(
            serde_json::json!({"type":"claude","email":" a@b.test ","access_token":"t"}),
            &[],
        );
        assert_eq!(account_info(&oauth), ("oauth", "a@b.test".into()));
        let odd = account(serde_json::json!({"type":"claude","email":7,"access_token":"t"}), &[]);
        assert_eq!(account_info(&odd), ("oauth", String::new()));
        let key = account(
            serde_json::json!({"type":"claude","email":"ignored@b.test"}),
            &[("api_key", " sk-1 ")],
        );
        assert_eq!(account_info(&key), ("api_key", "sk-1".into()));
        let declared = account(serde_json::json!({"type":"claude"}), &[("auth_kind", "API-KEY")]);
        assert_eq!(account_info(&declared), ("api_key", String::new()));
        let bare = account(serde_json::json!({"type":"claude"}), &[]);
        assert_eq!(account_info(&bare), ("", String::new()));
    }

    fn config(provider: &str, id: &str, meta: Value, attrs: &[(&str, &str)]) -> Arc<Credential> {
        let mut c = Credential {
            id: id.into(),
            provider: provider.into(),
            source: Source::Config {
                section: format!("{provider}-api-key"),
                index: 0,
            },
            disabled: false,
            label: String::new(),
            attributes: attrs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            metadata: meta.as_object().unwrap().clone(),
            group_prices: None,
            revision: 0,
        };
        c.attributes.insert("auth_kind".into(), "apikey".into());
        Arc::new(c)
    }

    #[test]
    fn oauth_claude_registers_go_catalog_minus_disabled() {
        let cfg = Config::default();
        let live = file("a.json", serde_json::json!({"type":"claude"}), &[]);
        let off = file("b.json", serde_json::json!({"type":"claude","disabled":true}), &[]);
        let r = Registry::build(&cfg, &[live, off]);
        assert_eq!(r.available().count(), 22, "the 22-model Claude catalog");
        assert_eq!(r.providers("claude-sonnet-4-6"), ["claude"]);
        assert!(r.has_client("a.json") && !r.has_client("b.json"));
        assert!(r.providers("gpt-5.5").is_empty());
        let only_off = Registry::build(
            &cfg,
            &[file(
                "b.json",
                serde_json::json!({"type":"claude","disabled":true}),
                &[],
            )],
        );
        assert!(
            only_off.providers("claude-sonnet-4-6").is_empty(),
            "disabled credentials register nothing"
        );
    }

    #[test]
    fn exclusions_aliases_forks_and_prefixes_follow_go() {
        let cfg = Config::parse(
            "oauth:\n  model-alias:\n    claude:\n      - {name: claude-opus-5, alias: big, fork: true}\n      - {name: claude-sonnet-5, alias: mid, display-name: Mid}\n",
        )
        .unwrap();
        let c = file(
            "a.json",
            serde_json::json!({"type":"claude"}),
            &[("excluded_models", "*haiku*,*-2025*"), ("prefix", "team")],
        );
        let r = Registry::build(&cfg, std::slice::from_ref(&c));
        let ids: Vec<&str> = r.ids().collect();
        assert!(
            !ids.iter().any(|id| id.contains("haiku") || id.contains("-2025")),
            "{ids:?}"
        );
        // Fork keeps the source model; a plain alias replaces it.
        assert!(ids.contains(&"claude-opus-5") && ids.contains(&"big"));
        assert!(!ids.contains(&"claude-sonnet-5") && ids.contains(&"mid"));
        assert_eq!(r.info("mid", None).unwrap().display_name, "Mid");
        assert!(ids.contains(&"team/mid") && ids.contains(&"team/claude-opus-5"));
        assert!(r.client_supports("a.json", "TEAM/MID"));
        // Forced prefixes drop the bare IDs.
        let forced = Config::parse("routing:\n  force-model-prefix: true\n").unwrap();
        let r = Registry::build(&forced, std::slice::from_ref(&c));
        assert!(r.ids().all(|id| id.starts_with("team/")));
        // Execution resolves the alias back to its upstream name and keeps the suffix.
        let aliases = global_aliases(&cfg);
        let (models, alias) = execution_models(&aliases, &c, "team/mid(high)");
        assert_eq!(models, ["claude-sonnet-5(high)"]);
        assert!(!alias.force_mapping);
        assert_eq!(
            state_model(
                &selection_model(&aliases, &c, "team/mid"),
                "team/mid",
                "claude-sonnet-5",
                false
            ),
            "claude-sonnet-5"
        );
    }

    /// Exclusions match the way Go lowercases both sides (`strings.ToLower`, where U+0130
    /// becomes a plain `i`): a configured `MİNİ` excluded as `MİNİ` or `mini` is not
    /// registered.
    #[test]
    fn exclusions_match_with_go_lowercasing() {
        for excluded in ["MİNİ", "mini"] {
            let cfg = Config::parse(&format!(
                "api-keys:\n  claude:\n  - name: claude-1\n    models: [{{name: MİNİ}}, {{name: keep}}]\n    excluded-models: [{excluded}]\n    keys:\n      - api-key: k\n"
            ))
            .unwrap();
            let creds: Vec<_> = crate::credentials::from_config(&cfg)
                .into_iter()
                .map(Arc::new)
                .collect();
            let r = Registry::build(&cfg, &creds);
            assert_eq!(r.ids().collect::<Vec<_>>(), ["keep"], "excluded: {excluded}");
        }
    }

    /// Go `registerModelsForAuth`: the key an
    /// OpenAI-compatible credential that config synthesis did not build (a Home-dispatched
    /// auth) registers under. Without a `provider_key`, the compat name or else
    /// the label gets Go's `openai-compatible-` prefix.
    #[test]
    fn compat_provider_key_follows_go() {
        // Go registers these under the `provider_key`, cooker under the provider.
        const OTHER_PROVIDER: [&str; 2] = ["unnamed-provider-provider-key", "unmatched-provider-provider-key"];
        let go: Value = serde_json::from_str(include_str!("../../tests/fixtures/provider_key_go.json")).unwrap();
        for case in go["cases"].as_array().unwrap() {
            let attrs: Vec<(&str, &str)> = case["attributes"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str().unwrap()))
                .collect();
            let mut c = (*config(case["provider"].as_str().unwrap(), "zz", serde_json::json!({}), &attrs)).clone();
            c.label = case["label"].as_str().unwrap().into();
            if OTHER_PROVIDER.contains(&case["name"].as_str().unwrap()) {
                assert_eq!(provider_key(&c), case["provider"].as_str().unwrap().go_lower());
                continue;
            }
            assert_eq!(
                Value::from(vec![provider_key(&c)]),
                case["registered"],
                "{}",
                case["name"]
            );
        }
    }

    /// An openai-compatibility group named `HİGH` registers under Go's lowercased key,
    /// and asking for it by its configured name finds its models (Go
    /// `GetAvailableModelsByProvider` lowercases with `strings.ToLower`).
    #[test]
    fn compat_provider_lookup_lowercases_like_go() {
        let cfg = Config::parse(
            "api-keys:\n  openai-compatibility:\n  - name: HİGH\n    base-url: http://127.0.0.1:9\n    models: [{name: m1}]\n    keys: [{api-key: k}]\n",
        )
        .unwrap();
        let creds: Vec<_> = crate::credentials::from_config(&cfg)
            .into_iter()
            .map(Arc::new)
            .collect();
        assert_eq!(provider_key(&creds[0]), "openai-compatible-high");
        let r = Registry::build(&cfg, &creds);
        for asked in ["openai-compatible-HİGH", "openai-compatible-high"] {
            let ids: Vec<String> = r
                .available_by_provider(asked, |_, _| Suspension::None)
                .iter()
                .map(|m| m.id.clone())
                .collect();
            assert_eq!(ids, ["m1"], "{asked}");
        }
    }

    /// Go `applyAPIKeyModelAliasWithRouting`: an API key resolves through its
    /// `strings.ToLower`-keyed alias table before the `EqualFold` scan, so aliases σ and ς
    /// stay distinct; `Σ` lowercases to σ.
    #[test]
    fn api_key_aliases_use_lowercase_keys_before_fold() {
        let cfg = Config::parse(
            "api-keys:\n  claude:\n  - name: claude-1\n    models: [{name: one, alias: σ}, {name: two, alias: ς}]\n    keys:\n      - api-key: k\n",
        )
        .unwrap();
        let c = crate::credentials::from_config(&cfg).remove(0);
        let upstream = |model: &str| execution_models(&HashMap::new(), &c, model).0;
        assert_eq!(upstream("ς"), ["two"]);
        assert_eq!(upstream("σ"), ["one"]);
        assert_eq!(upstream("Σ(high)"), ["one(high)"]);

        // go_lower("İ") is i, which EqualFold("i", "İ") does not match.
        let cfg = Config::parse("api-keys:\n  claude:\n  - name: claude-1\n    models: [{name: one, alias: i}]\n    keys:\n      - api-key: k\n").unwrap();
        let c = crate::credentials::from_config(&cfg).remove(0);
        assert_eq!(execution_models(&HashMap::new(), &c, "İ(high)").0, ["one(high)"]);

        // An OpenAI-compatible API key falls back to the table when the EqualFold pool is
        // empty.
        let cfg = Config::parse(
            "api-keys:\n  openai-compatibility:\n  - name: g\n    base-url: http://127.0.0.1:9\n    models: [{name: one, alias: i}]\n    keys: [{api-key: k}]\n",
        )
        .unwrap();
        let c = crate::credentials::from_config(&cfg).remove(0);
        assert!(is_api_key(&c));
        assert_eq!(execution_models(&HashMap::new(), &c, "İ(high)").0, ["one(high)"]);
        // A single-entry EqualFold pool still wins over the table, which maps σ to the
        // name σ here.
        let cfg = Config::parse(
            "api-keys:\n  openai-compatibility:\n  - name: g\n    base-url: http://127.0.0.1:9\n    models: [{name: σ, alias: x}, {name: one, alias: ς}]\n    keys: [{api-key: k}]\n",
        )
        .unwrap();
        let c = crate::credentials::from_config(&cfg).remove(0);
        assert_eq!(execution_models(&HashMap::new(), &c, "σ").0, ["one"]);
        // A keyless compatible credential has no API-key table.
        let cfg = Config::parse(
            "api-keys:\n  openai-compatibility:\n  - name: g\n    base-url: http://127.0.0.1:9\n    models: [{name: one, alias: i}]\n    keys: []\n",
        )
        .unwrap();
        let c = crate::credentials::from_config(&cfg).remove(0);
        assert!(!is_api_key(&c));
        assert_eq!(execution_models(&HashMap::new(), &c, "İ(high)").0, ["İ(high)"]);
    }

    /// Go `resolveOAuthModelAliasWithResult`: the credential's own aliases match with
    /// `EqualFold`, the global table by `strings.ToLower` key only.
    #[test]
    fn oauth_aliases_fold_per_credential_and_key_globally() {
        let cfg = Config::parse(
            "oauth:\n  model-alias:\n    claude:\n      - {name: one, alias: σ}\n      - {name: two, alias: ς}\n      - {name: four, alias: i}\n",
        )
        .unwrap();
        let aliases = global_aliases(&cfg);
        let global = file("a.json", serde_json::json!({"type":"claude"}), &[]);
        assert_eq!(execution_models(&aliases, &global, "ς").0, ["two"]);
        assert_eq!(selection_model(&aliases, &global, "ς"), "two");
        assert_eq!(execution_models(&aliases, &global, "σ").0, ["one"]);
        let own = file(
            "b.json",
            serde_json::json!({"type":"claude"}),
            &[("model_aliases", r#"[{"name":"three","alias":"σ"}]"#)],
        );
        assert_eq!(
            execution_models(&aliases, &own, "ς").0,
            ["three"],
            "EqualFold on its own aliases"
        );
        // go_lower("İ") is i, so the global key matches; EqualFold("i", "İ") is false, so
        // the credential's own alias i does not, and resolution falls through to the
        // global table.
        assert_eq!(execution_models(&aliases, &global, "İ").0, ["four"]);
        let own_i = file(
            "c.json",
            serde_json::json!({"type":"claude"}),
            &[("model_aliases", r#"[{"name":"five","alias":"i"}]"#)],
        );
        assert_eq!(execution_models(&aliases, &own_i, "İ").0, ["four"]);
        assert!(Arc::ptr_eq(&aliases, &global_aliases(&cfg)), "one parse per snapshot");
        // A global lowercase miss does not fall back to EqualFold.
        let only_sigma = global_aliases(
            &Config::parse("oauth:\n  model-alias:\n    claude:\n      - {name: one, alias: σ}\n").unwrap(),
        );
        assert_eq!(execution_models(&only_sigma, &global, "ς").0, ["ς"]);
    }

    /// Config YAML spells thinking support in kebab case; the catalog spelling is not a
    /// second config spelling (the strict write check rejects it as an unknown setting).
    #[test]
    fn config_thinking_reads_the_kebab_spelling_only() {
        let thinking = |yaml: &str| serde_yaml_ng::from_str::<ConfigModel>(yaml).unwrap().thinking.unwrap();
        let t = thinking(
            "{name: m, thinking: {min: 1, zero-allowed: true, dynamic-allowed: true, disable-type: between_tools}}",
        );
        assert!(t.zero_allowed && t.dynamic_allowed && t.min == 1);
        assert_eq!(t.disable_type, "between_tools");
        let t = thinking("{name: m, thinking: {zero_allowed: true, dynamic_allowed: true, disable_type: x}}");
        assert_eq!(t, ThinkingSupport::default());
    }

    #[test]
    fn config_models_and_force_mapping() {
        let cfg = Config::default();
        let c = config(
            "claude",
            "claude:apikey:1",
            serde_json::json!({"models":[
                {"name":"claude-opus-5","alias":"opus","force-mapping":true,"is-compat":true},
                {"name":"claude-sonnet-5","alias":"opus"}]}),
            &[],
        );
        let r = Registry::build(&cfg, std::slice::from_ref(&c));
        assert_eq!(
            r.ids().collect::<Vec<_>>(),
            ["opus"],
            "first alias wins, duplicates dropped"
        );
        let spec = r.client_model("claude:apikey:1", "opus").unwrap();
        assert!(spec.is_compat && spec.user_defined);
        assert_eq!(spec.owned_by, "anthropic");
        assert_eq!(
            spec.thinking,
            pinned().lookup("claude-opus-5").unwrap().thinking,
            "static thinking inherited"
        );
        let (models, alias) = execution_models(&HashMap::new(), &c, "opus");
        assert_eq!(models, ["claude-opus-5"], "non-compat API keys never pool");
        assert_eq!(
            alias,
            AliasResult {
                upstream: "claude-opus-5".into(),
                force_mapping: true,
                original_alias: "opus".into()
            }
        );
        // Unknown models pass through unchanged.
        assert_eq!(execution_models(&HashMap::new(), &c, "other").0, ["other"]);
    }

    #[test]
    fn compat_pools_rotate_through_every_name() {
        let c = config(
            "openai-compatible-pool",
            "openai-compatibility:pool:1",
            serde_json::json!({"model_aliases":[{"name":"a-1","alias":"fast"},{"name":"a-2","alias":"fast"}]}),
            &[("compat_name", "pool"), ("provider_key", "openai-compatible-pool")],
        );
        let r = Registry::build(&Config::default(), std::slice::from_ref(&c));
        assert_eq!(r.providers("fast"), ["openai-compatible-pool"]);
        assert_eq!(
            r.info("fast", None).unwrap().thinking.as_ref().unwrap().levels,
            ["low", "medium", "high"]
        );
        assert_eq!(execution_models(&HashMap::new(), &c, "fast").0, ["a-1", "a-2"]);
    }

    #[test]
    fn listed_served_account_can_clear_global_exclusions() {
        let cfg = Config::parse("oauth: {excluded-models: {codex: [gpt-6.2-sol]}}").unwrap();
        for (fields, listed) in [
            ("", false),
            (r#", "excluded_models": null"#, false),
            (r#", "excluded_models": []"#, true),
            (r#", "excluded_models": ["gpt-6.2-astra"]"#, true),
        ] {
            let meta = serde_json::from_str(&format!(r#"{{"type":"codex"{fields}}}"#)).unwrap();
            let codex = file("x.json", meta, &[("plan_type", "plus")]);
            let r = Registry::build(&cfg, std::slice::from_ref(&codex));
            assert_eq!(r.client_supports(&codex.id, "gpt-6.2-sol"), listed, "{fields}");
        }
    }

    #[test]
    fn listed_served_codex_catalog_matches_plan() {
        let cfg = Config::default();
        let claude = file("c.json", serde_json::json!({"type":"claude"}), &[]);
        let r = Registry::build(&cfg, &[claude]);
        for id in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            assert_eq!(r.providers(id), ["claude"], "{id}");
        }
        assert!(r.providers("gpt-6.2-sol").is_empty());
        for (plan, gpt62) in [("plus", true), ("team", true), ("pro", true), ("free", false)] {
            let codex = file("x.json", serde_json::json!({"type":"codex"}), &[("plan_type", plan)]);
            let r = Registry::build(&cfg, &[codex]);
            for id in ["gpt-6.2-astra", "gpt-6.2-sol"] {
                assert_eq!(!r.providers(id).is_empty(), gpt62, "{plan} {id}");
            }
            for (id, _) in crate::codex_images::MODELS {
                assert_eq!(!r.providers(id).is_empty(), plan != "free", "{plan} {id}");
            }
        }
    }
}
