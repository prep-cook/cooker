// The run loop is in `crate::flow`.
//! The provider-neutral attempt loop every inference route runs (Go
//! `BaseAPIHandler.Execute*WithAuthManager` plus `Manager.Execute*`).
//!
//! Model to providers through the registry, credential selection across all of them,
//! per-credential alias pools, request-scoped rules, retry rounds and stream bootstrap
//! (the first event before committing).
//! Routes only parse their request and render the [`Done`] or [`Failure`].

use std::time::Duration;

use ck_config::gostr::GoStr;
use ck_provider::classify;
use ck_provider::exec::ExecError;
use ck_provider::{codex_images, xai_media};
use ck_quota::upstream::HoldReason;

use crate::http::gojson;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    /// Image-only models are allowed (`ExecuteImageWithAuthManager`).
    Images,
    Videos,
    /// Speech-only models are allowed.
    Speech,
    Transcription,
    /// A deferred xAI Chat create or poll; an empty success body denotes pending
    /// (202), and no non-stream keep-alive runs: its newlines would prefix an empty body.
    DeferredChat,
}

#[derive(Debug, Clone)]
pub enum Failure {
    /// An executor or upstream error, rendered by the route's error shape.
    Exec(ExecError),
    /// No provider registered the model (Go `getRequestDetails`).
    UnknownModel(String),
    /// Every eligible candidate is held for the same refusal.
    Held {
        reason: HoldReason,
        cause: String,
    },
    /// An image-only model on a non-image route.
    ImageOnly(String),
    /// A speech-only model on a non-speech route (Go `validateSpeechOnlyModel`).
    SpeechOnly(String),
    TranscriptionOnly(String),
    /// `auth_not_found` / `auth_unavailable`, enriched like Go.
    Unavailable {
        code: &'static str,
        providers: Vec<String>,
        model: String,
        cause: Option<String>,
        retry_after: Option<Duration>,
    },
    /// Every candidate is cooling down for this model.
    Cooldown {
        model: String,
        provider: String,
        wait: Duration,
        cause: Option<String>,
    },
}

impl Failure {
    pub fn status(&self) -> u16 {
        match self {
            Failure::Exec(e) => classify::response_status(e),
            // A request that names no model is malformed rather than a miss.
            Failure::UnknownModel(model) if !gojson::trim(model).is_empty() => 404,
            Failure::UnknownModel(_)
            | Failure::ImageOnly(_)
            | Failure::SpeechOnly(_)
            | Failure::TranscriptionOnly(_) => 400,
            Failure::Held { reason, .. } => match reason {
                HoldReason::ModelNotFound => 404,
                HoldReason::Billing => 402,
            },
            Failure::Unavailable { .. } => 503,
            Failure::Cooldown { .. } => 429,
        }
    }

    /// Go `err.Error()`: what route error writers render.
    pub fn text(&self) -> String {
        match self {
            Failure::Exec(e) => classify::error_text(e),
            Failure::Held { reason, cause } => held_error_text(*reason, cause),
            Failure::UnknownModel(model) => {
                let message = gojson::sjson_string(&format!("unknown provider for model {model}"));
                // No `type`: each client's envelope names it after the status.
                format!(r#"{{"error":{{"message":{message},"code":"model_not_found","param":null}}}}"#)
            }
            Failure::ImageOnly(model) => format!(
                "model {} is only supported on /v1/images/generations and /v1/images/edits",
                route_base_name(model)
            ),
            Failure::SpeechOnly(model) => format!(
                "model {} is only supported on /v1/audio/speech and /v1/tts",
                route_base_name(model)
            ),
            Failure::TranscriptionOnly(model) => format!(
                "model {} is only supported on /v1/audio/transcriptions",
                route_base_name(model)
            ),
            Failure::Unavailable {
                code,
                providers,
                model,
                cause,
                ..
            } => unavailable_text(code, "no auth available", providers, model, cause.as_deref()),
            Failure::Cooldown {
                model,
                provider,
                wait,
                cause,
            } => {
                let shown = if model.is_empty() { "requested model" } else { model };
                let mut message = format!("All credentials for model {shown} are cooling down");
                if !provider.is_empty() {
                    message.push_str(&format!(" via provider {provider}"));
                }
                let display = if !wait.is_zero() && *wait < Duration::from_secs(1) {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs((wait.as_secs_f64()).round() as u64)
                };
                let mut body = serde_json::Map::new();
                body.insert("code".into(), "model_cooldown".into());
                body.insert("model".into(), model.clone().into());
                body.insert("reset_time".into(), ck_config::format_duration(display).into());
                body.insert("reset_seconds".into(), ceil_seconds(*wait).into());
                if !provider.is_empty() {
                    body.insert("provider".into(), provider.clone().into());
                }
                if let Some(summary) = cause.as_deref().map(upstream_summary).filter(|s| !s.is_empty()) {
                    message.push_str(&format!(" (last error: {summary})"));
                    body.insert("last_upstream_error".into(), summary.into());
                }
                body.insert("message".into(), message.into());
                gojson::sorted(&serde_json::json!({ "error": body }))
            }
        }
    }

    /// `Retry-After` from Go's `SafeResponseHeaders` (scheduler errors only).
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Failure::Cooldown { wait, .. } => Some(ceil_seconds(*wait)),
            Failure::Unavailable {
                retry_after: Some(wait),
                ..
            } if !wait.is_zero() => Some(ceil_seconds(*wait).max(1)),
            _ => None,
        }
    }

    /// A fast-mode error (claude_executor_fast_error.go): the route keeps its status and
    /// filtered headers, and renders the body in the client's error shape.
    pub fn direct(&self) -> Option<&ExecError> {
        match self {
            Failure::Exec(e) if e.direct => Some(e),
            _ => None,
        }
    }
}

fn held_error_text(reason: HoldReason, text: &str) -> String {
    use serde_json::{Value, json};

    let mut body: Value = serde_json::from_str(text).unwrap_or_default();
    if reason == HoldReason::ModelNotFound
        && let Some(error) = body.get_mut("error").and_then(Value::as_object_mut)
        && error.get("message").is_some_and(Value::is_string)
    {
        if error.get("code").is_none_or(Value::is_null) {
            error.insert("code".into(), "model_not_found".into());
        }
        return body.to_string();
    }
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("message")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
        })
        .unwrap_or(text);
    match reason {
        HoldReason::ModelNotFound => json!({"error": {"message": message, "code": "model_not_found"}}),
        // Only the cleaned message crosses credential and client boundaries.
        HoldReason::Billing => json!({"error": {"message": super::sanitize::summary(message)}}),
    }
    .to_string()
}

/// Go `enrichAuthSelectionError`: a selection error's `code: message` text with the
/// providers, the model and the last upstream error.
fn unavailable_text(code: &str, base: &str, providers: &[String], model: &str, cause: Option<&str>) -> String {
    let providers = if providers.is_empty() {
        "unknown".into()
    } else {
        providers.join(",")
    };
    let model = if gojson::trim(model).is_empty() {
        "unknown"
    } else {
        gojson::trim(model)
    };
    let mut detail = match cause
        .map(upstream_summary)
        .filter(|s| !s.is_empty() && !base.contains(s.as_str()))
    {
        Some(summary) => format!("{base} (providers={providers}, model={model}; last upstream error: {summary})"),
        None => format!("{base} (providers={providers}, model={model})"),
    };
    if format!(",{providers},").contains(",claude,") {
        detail.push_str("; check Claude auth/key session and cooldown state via /admin/v0/credentials");
    }
    format!("{code}: {detail}")
}

fn ceil_seconds(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// Go `ExtractUpstreamErrorSummary`: the upstream error's code and message, sanitized.
pub fn upstream_summary(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let json_part = match raw.find(": {") {
        Some(i) if i < 50 => raw[i + 2..].trim(),
        _ => raw,
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(json_part) {
        let s = |v: Option<&serde_json::Value>| gojson::trim(&gojson::gjson_string(v)).to_owned();
        let (mut code, mut message) = (String::new(), String::new());
        match v.get("error") {
            Some(e @ serde_json::Value::Object(_)) => {
                code = s(e.get("code"));
                if code.is_empty() {
                    code = s(e.get("type"));
                }
                message = s(e.get("message"));
            }
            Some(serde_json::Value::String(m)) => message = m.trim().to_owned(),
            _ => {}
        }
        if code.is_empty() && message.is_empty() {
            code = s(v.get("code"));
            if code.is_empty() {
                code = s(v.get("type"));
            }
            message = s(v.get("message"));
        }
        let summary = match (code.is_empty(), message.is_empty()) {
            (false, false) if code.go_eq_fold(&message) || message.go_lower().contains(&code.go_lower()) => message,
            (false, false) => format!("{code}: {message}"),
            (true, false) => message,
            (false, true) => code,
            (true, true) => String::new(),
        };
        if !summary.is_empty() {
            return crate::inference::sanitize::summary(&summary);
        }
    }
    crate::inference::sanitize::summary(raw)
}

/// Go `routeModelBaseName`: the part after the last `/`, unless that is empty.
fn route_base_name(model: &str) -> &str {
    let model = model.trim();
    model
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(model)
        .trim()
}

/// Go `validateImageOnlyModel` and `validateSpeechOnlyModel` on a suffix-free model:
/// image-only models serve only the image routes, speech-only models only the speech
/// routes.
pub(crate) fn check_route_only(base: &str, kind: Option<MediaKind>) -> Result<(), Failure> {
    let name = route_base_name(base).go_lower();
    let image = codex_images::is_model(&name) || xai_media::IMAGE_MODELS.contains(&name.as_str());
    if image && kind != Some(MediaKind::Images) {
        return Err(Failure::ImageOnly(base.to_owned()));
    }
    if SPEECH_ONLY.contains(&name.as_str()) && kind != Some(MediaKind::Speech) {
        return Err(Failure::SpeechOnly(base.to_owned()));
    }
    if name == xai_media::TRANSCRIPTION_MODEL && kind != Some(MediaKind::Transcription) {
        return Err(Failure::TranscriptionOnly(base.to_owned()));
    }
    Ok(())
}

/// Go `isXAISpeechOnlyModel`.
const SPEECH_ONLY: [&str; 2] = ["grok-tts", "grok-voice-tts-1.0"];

/// `thinking.ParseSuffix(model).ModelName` without trimming.
pub(crate) fn canonical_model_raw(model: &str) -> &str {
    match model.rfind('(') {
        Some(i) if model.ends_with(')') => &model[..i],
        _ => model,
    }
}

/// Go `jitteredCooldownWait`: up to a quarter of the wait (at most 2s) extra, never past
/// the configured maximum, so synchronized clients spread out.
pub fn jitter(wait: Duration, max: Duration) -> Duration {
    let mut range = (wait / 4).min(Duration::from_secs(2));
    if !max.is_zero() {
        range = range.min(max.saturating_sub(wait));
    }
    if range.is_zero() {
        return wait;
    }
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    wait + Duration::from_nanos(hasher.finish() % range.as_nanos().max(1) as u64)
}

/// A UUIDv7 request ID (Go `logging.GenerateRequestID`).
pub fn request_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let random = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.finish()
    };
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let (a, b) = (random(), random());
    let hi = (millis << 16) | 0x7000 | (a & 0x0fff);
    let lo = (b & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        hi >> 32,
        (hi >> 16) & 0xffff,
        hi & 0xffff,
        lo >> 48,
        lo & 0xffff_ffff_ffff
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go `logging.GenerateRequestID`: a fresh UUIDv7 (RFC 9562 variant) per request.
    #[test]
    fn request_ids_are_fresh_uuid_v7() {
        let (a, b) = (request_id(), request_id());
        assert_ne!(a, b);
        for id in [a, b] {
            let parsed = uuid::Uuid::parse_str(&id).unwrap();
            assert_eq!(parsed.get_version_num(), 7, "{id}");
            assert_eq!(parsed.get_variant(), uuid::Variant::RFC4122, "{id}");
            assert_eq!(parsed.hyphenated().to_string(), id);
        }
    }

    #[test]
    fn failure_texts_preserve_error_details() {
        assert_eq!(
            Failure::UnknownModel("claude-sonnet-4-6".into()).text(),
            r#"{"error":{"message":"unknown provider for model claude-sonnet-4-6","code":"model_not_found","param":null}}"#
        );
        let cooldown = Failure::Cooldown {
            model: "m".into(),
            provider: "claude".into(),
            wait: Duration::from_millis(59_400),
            cause: Some(r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#.into()),
        };
        assert_eq!(
            cooldown.text(),
            r#"{"error":{"code":"model_cooldown","last_upstream_error":"rate_limit_error: slow down","message":"All credentials for model m are cooling down via provider claude (last error: rate_limit_error: slow down)","model":"m","provider":"claude","reset_seconds":60,"reset_time":"59s"}}"#
        );
        assert_eq!(cooldown.retry_after(), Some(60));
        assert_eq!(cooldown.status(), 429);
        for (model, status) in [("nope", 404), ("", 400), (" ", 400)] {
            assert_eq!(Failure::UnknownModel(model.into()).status(), status, "{model:?}");
        }
        let none = Failure::Unavailable {
            code: "auth_not_found",
            providers: vec!["claude".into()],
            model: " m ".into(),
            cause: None,
            retry_after: None,
        };
        assert_eq!(
            none.text(),
            "auth_not_found: no auth available (providers=claude, model=m); check Claude auth/key session and cooldown state via /admin/v0/credentials"
        );
        assert_eq!((none.status(), none.retry_after()), (503, None));
    }

    #[test]
    fn jitter_stays_within_go_bounds() {
        for _ in 0..50 {
            let w = jitter(Duration::from_secs(4), Duration::ZERO);
            assert!(w >= Duration::from_secs(4) && w < Duration::from_secs(5));
            let capped = jitter(Duration::from_secs(20), Duration::from_secs(21));
            assert!(capped >= Duration::from_secs(20) && capped < Duration::from_secs(21));
        }
        assert_eq!(
            jitter(Duration::from_secs(5), Duration::from_secs(5)),
            Duration::from_secs(5)
        );
        assert_eq!(jitter(Duration::ZERO, Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn summaries_follow_go_extract() {
        assert_eq!(
            upstream_summary(r#"{"error":{"code":"x","message":"boom"}}"#),
            "x: boom"
        );
        assert_eq!(
            upstream_summary(r#"{"error":{"type":"overloaded","message":"overloaded now"}}"#),
            "overloaded now"
        );
        assert_eq!(upstream_summary(r#"{"error":"flat"}"#), "flat");
        assert_eq!(upstream_summary("plain text"), "plain text");
        assert_eq!(upstream_summary("status 500: {\"message\":\"m\"}"), "m");
    }

    #[test]
    fn built_in_image_models_route_as_images_only() {
        let codex = codex_images::MODELS.iter().map(|(id, _)| *id);
        for id in codex.chain(xai_media::IMAGE_MODELS) {
            for model in [id.to_owned(), format!("team/{id}")] {
                assert!(check_route_only(&model, None).is_err(), "{model}");
                assert!(check_route_only(&model, Some(MediaKind::Images)).is_ok(), "{model}");
            }
        }
    }
}
