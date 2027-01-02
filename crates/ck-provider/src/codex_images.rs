//! Codex Images API (codex_openai_images.go) model routing, which `codex_media` serves on the
//! execution contract.
//!
//! API keys can use a direct Images endpoint. Sign-ins run an image tool through Responses.

use crate::exec::ExecError;
pub use crate::media_exec::requested_model;
use ck_config::gostr::GoStr;

use crate::codex_json::{delete, set_bool_if_different, set_str_if_different};
use crate::codex_request::{self as request, Settings};

/// Models known before an image is sent: the direct endpoint's model, or the main model and its tool.
pub fn priced_models(
    cfg: &ck_config::Config,
    credential: &crate::credential::Credential,
    requested: &str,
    execution: &str,
) -> (String, Option<String>) {
    let view = request::View::new(credential);
    let settings = Settings::scoped(cfg, &view);
    models(&settings, &view, requested, execution)
}

pub(crate) fn models(
    settings: &Settings,
    view: &request::View<'_>,
    requested: &str,
    execution: &str,
) -> (String, Option<String>) {
    if let Some(route) = Route::of(view, execution).direct(requested) {
        (resolve_direct(route, execution, settings), None)
    } else {
        (
            main_model(&settings.image_base_model).to_owned(),
            Some(tool_model(requested, execution)),
        )
    }
}

/// Sign-ins use the image tool even when the request names an Images endpoint model.
#[derive(Clone, Copy, Default)]
pub(crate) struct Route {
    direct_allowed: bool,
    execution: Option<&'static str>,
}

impl Route {
    pub(crate) fn of(view: &request::View<'_>, execution: &str) -> Self {
        let direct_allowed = view.api_key && !view.siwc;
        Self {
            direct_allowed,
            execution: direct_allowed.then(|| direct_model(execution)).flatten(),
        }
    }

    pub(crate) fn direct(self, requested: &str) -> Option<&'static str> {
        if self.direct_allowed {
            direct_model(requested).or(self.execution)
        } else {
            None
        }
    }
}

/// A free plan cannot serve the Codex image models.
pub fn free_plan(credential: &crate::credential::Credential) -> bool {
    credential.provider.trim().eq_ignore_ascii_case("codex")
        && credential
            .attributes
            .get("plan_type")
            .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free"))
}

/// `codexOpenAIImagesMainModel`. A ChatGPT sign-in must offer it, or every image request fails.
const MAIN_MODEL: &str = "gpt-5.6-luna";
/// `codexDefaultImageToolModel`.
const DEFAULT_TOOL_MODEL: &str = "gpt-image-2";
/// The image models the backend serves on its own Images endpoints
/// (`codexIsDirectOpenAIImageModel`), each with its display name, in the order catalogs and
/// messages name them.
pub const MODELS: [(&str, &str); 7] = [
    ("gpt-image-2", "GPT Image 2"),
    ("gpt-image-2.5-flare", "GPT Image 2.5 Flare"),
    ("gpt-image-2.5-sunburst", "GPT Image 2.5 Sunburst"),
    ("gpt-image-2.5", "GPT Image 2.5"),
    ("gpt-image-2.6-flare", "GPT Image 2.6 Flare"),
    ("gpt-image-2.6-sunburst", "GPT Image 2.6 Sunburst"),
    ("gpt-image-2.6", "GPT Image 2.6"),
];

/// Names what each of [`MODELS`] among `models` reads and writes, unless its row does.
pub(crate) fn name_types(models: &mut [crate::registry::dynamic::Spec]) {
    for model in models {
        if model.supported_output_modalities.is_empty() && is_model(&image_base_model(&model.id)) {
            model.supported_input_modalities = vec!["text".into(), "image".into()];
            model.supported_output_modalities = vec!["image".into()];
        }
    }
}

/// Whether `model`, a base model in lower case, is one of [`MODELS`].
pub fn is_model(model: &str) -> bool {
    MODELS.iter().any(|(id, _)| *id == model)
}

/// The Images API's source format name in payload rules and thinking.
pub(crate) const SOURCE: &str = "openai-image";

fn direct_model(model: &str) -> Option<&'static str> {
    let base = image_base_model(model);
    MODELS.iter().find_map(|(id, _)| (*id == base).then_some(*id))
}

/// `directOpenAIImageModel`: the upstream model of a direct route `route`, the gpt-image-* model
/// a route named, for the execution model `model`. A name the credential's config lists is sent
/// as it is; otherwise a gpt-image-* model loses its routing prefix and case (51bde0ff).
fn resolve_direct(route: &str, model: &str, settings: &Settings) -> String {
    let model = request::base_model(model).trim().to_owned();
    if model.is_empty() {
        return route.to_owned();
    }
    let configured = settings.key_models.iter().any(|m| {
        let field = |k: &str| m.get(k).and_then(serde_json::Value::as_str).unwrap_or_default().trim();
        let name = Some(field("name"))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| field("alias"));
        request::base_model(name).trim().go_eq_fold(&model)
    });
    if configured {
        return model;
    }
    let base = image_base_model(&model);
    if is_model(&base) { base } else { model }
}

/// `codexOpenAIImageBaseModel`: no thinking suffix, no `provider/` prefix, lower case.
fn image_base_model(model: &str) -> String {
    let base = request::base_model(model);
    let mut base = base.trim();
    if let Some(i) = base.rfind('/')
        && i < base.len() - 1
    {
        base = base[i + 1..].trim();
    }
    base.trim().go_lower()
}

/// `resolveGPTImage2BaseModel`.
pub(crate) fn main_model(configured: &str) -> &str {
    if !configured.is_empty() && configured.go_lower().starts_with("gpt-") {
        configured
    } else {
        MAIN_MODEL
    }
}

/// `codexOpenAIImageToolModel`.
fn tool_model(request_model: &str, route_model: &str) -> String {
    if let Some(target) = direct_model(route_model) {
        return target.to_owned();
    }
    [request_model.trim(), route_model.trim()]
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or(DEFAULT_TOOL_MODEL)
        .to_owned()
}

/// `prepareCodexOpenAIImageBody`: thinking, then the Codex request rules.
pub(crate) fn tool_body(body: &str, main_model: &str, siwc: bool) -> Result<String, ExecError> {
    let thought = crate::thinking::apply_thinking_with_source_payload(
        body.as_bytes(),
        body.as_bytes(),
        body.as_bytes(),
        main_model,
        SOURCE,
        "codex",
        "codex",
        false,
    )
    .map_err(|e| ExecError::local(e.status(), crate::exec::FailureScope::Request, e.message))?;
    let mut out = String::from_utf8_lossy(&thought).into_owned();
    out = set_str_if_different(out, "model", main_model);
    out = set_bool_if_different(out, "stream", true);
    for key in [
        "previous_response_id",
        "prompt_cache_retention",
        "safety_identifier",
        "stream_options",
    ] {
        out = delete(&out, key);
    }
    if siwc {
        return Ok(request::siwc_body(out, request::Call::Stream, false, false));
    }
    let mut bytes = out.into_bytes();
    crate::wire_codex_client::normalize_codex_instructions(&mut bytes);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_served_codex_sign_in_prices_the_configured_image_base() {
        let cfg = ck_config::Config::parse("multimedia: {gpt-image-2-base-model: gpt-5.4}").unwrap();
        let credential = crate::credentials::from_document(
            std::path::Path::new("/auth"),
            std::path::Path::new("/auth/codex.json"),
            serde_json::from_str(r#"{"type":"codex","access_token":"fixture"}"#).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            priced_models(&cfg, &credential, "gpt-image-2", "gpt-image-2"),
            ("gpt-5.4".into(), Some("gpt-image-2".into()))
        );
    }

    /// Go `TestCodexImagePayloadPreservesResolvedAlias` and the model column of
    /// `TestCodexImageResolvedModelOnWire` (its payload-rule rows need the media payload
    /// finalizer, 868e137): a configured upstream name is sent as it is, and only an
    /// unconfigured gpt-image-* route loses its prefix and case. The route comes from the
    /// client's model, else the execution model, as `codex_media` finds it.
    #[test]
    fn direct_images_keep_the_resolved_upstream_model() {
        let direct = |requested: &str, resolved: &str, settings: &Settings| {
            direct_model(requested)
                .or_else(|| direct_model(resolved))
                .map(|route| resolve_direct(route, resolved, settings))
        };
        assert_eq!(
            direct("gpt-image-2", "openai/gpt-image-2-cpr", &Settings::default()).as_deref(),
            Some("openai/gpt-image-2-cpr")
        );
        for (requested, resolved, configured, want) in [
            (
                "gpt-image-2",
                "openai/gpt-image-2-cpr",
                "openai/gpt-image-2-cpr",
                "openai/gpt-image-2-cpr",
            ),
            (
                "gpt-image-2",
                "openai/gpt-image-2",
                "openai/gpt-image-2",
                "openai/gpt-image-2",
            ),
            (
                "gpt-image-2",
                "OpenAI/GPT-Image-2",
                "OpenAI/GPT-Image-2",
                "OpenAI/GPT-Image-2",
            ),
            (
                "gpt-image-2",
                "gpt-image-2.6-flare",
                "gpt-image-2.6-flare",
                "gpt-image-2.6-flare",
            ),
            (
                "gpt-image-2",
                "codex/gpt-image-2",
                "codex/gpt-image-2",
                "codex/gpt-image-2",
            ),
            (
                "openai/gpt-image-2",
                "openai/gpt-image-2",
                "openai/gpt-image-2",
                "openai/gpt-image-2",
            ),
            (
                "tenant/gpt-image-2(high)",
                "OpenAI/GPT-Image-2(high)",
                "OpenAI/GPT-Image-2",
                "OpenAI/GPT-Image-2",
            ),
            (
                "codex/gpt-image-2.6-flare(high)",
                "codex/gpt-image-2.6-flare(high)",
                "",
                "gpt-image-2.6-flare",
            ),
            ("CODEX/GPT-Image-2(high)", "CODEX/GPT-Image-2(high)", "", "gpt-image-2"),
        ] {
            let settings = Settings {
                key_models: if configured.is_empty() {
                    Default::default()
                } else {
                    [serde_json::json!({"name": configured, "alias": "gpt-image-2"})].into()
                },
                ..Settings::default()
            };
            assert_eq!(
                direct(requested, resolved, &settings).as_deref(),
                Some(want),
                "{requested} -> {resolved}"
            );
        }
    }

    #[test]
    fn retired_image_model_is_not_a_builtin_or_a_direct_model() {
        assert!(!is_model("gpt-image-1.5"));
        assert!(direct_model("openai/GPT-IMAGE-1.5").is_none());
    }

    #[test]
    fn a_configured_image_model_with_a_provider_prefix_names_its_types() {
        let cfg = ck_config::Config::parse(
            "api-keys:\n  codex:\n  - base-url: http://127.0.0.1:9/v1\n    keys: [{api-key: mock}]\n    models: [{name: codex/gpt-image-2.6}, {name: codex/gpt-6.3-astra}]\n",
        )
        .unwrap();
        let creds: Vec<_> = crate::credentials::from_config(&cfg)
            .into_iter()
            .map(std::sync::Arc::new)
            .collect();
        let registry = crate::registry::dynamic::Registry::build(&cfg, &creds);
        for (model, image) in [("codex/gpt-image-2.6", true), ("codex/gpt-6.3-astra", false)] {
            let spec = registry.client_model(&creds[0].id, model).unwrap();
            assert_eq!(spec.supported_output_modalities == ["image"], image, "{model}");
        }
    }

    #[test]
    fn image_26_models_go_direct() {
        for model in ["gpt-image-2.6", "gpt-image-2.6-flare", "gpt-image-2.6-sunburst"] {
            let route = format!("openai/{}", model.to_ascii_uppercase());
            assert_eq!(direct_model(&route), Some(model));
        }
    }
}
