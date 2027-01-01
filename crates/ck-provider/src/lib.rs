//! Protocol codecs, upstream adapters and normalized usage: ck-provider owns the codec
//! boundary.

pub mod boundary;
pub mod cache;
pub mod candidate;
pub mod classify;
pub mod codec;
pub mod credential;
pub mod credentials;
#[cfg(test)]
mod debug_redaction_tests;
pub mod endpoint_url;
pub mod exec;
pub mod format;
pub mod gemini_schema;
pub mod gostr;
pub mod headers;
pub mod json;
#[cfg(test)]
mod json_go_vectors;
pub mod mime;
mod native_responses;
pub mod openai_compat;
pub mod openai_compat_exec;
mod openai_compat_headers;
mod openai_compat_http;
mod openai_compat_payload;
pub mod payload;
pub mod pipeline;
pub mod proxy;
pub mod quota_signals;
pub mod redact;
mod refresh_flight;
pub mod registry;
pub mod reported_error;
pub mod reported_quota;
pub(crate) mod responses_compaction;
pub(crate) mod schema;
pub mod session;
mod sign_in;
pub(crate) mod signature;
pub mod system_one;
pub mod thinking;
pub mod types;
mod upstream;
pub mod usage_snapshot;

/// Calls recorded from Go's own test suites at v8.0.27, where the recorded thinking
/// functions are unchanged since 6fecc6e, one JSON object per line.
#[cfg(test)]
pub(crate) fn go_calls() -> impl Iterator<Item = &'static str> {
    use std::io::Read;
    static CALLS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let gz = include_bytes!("../tests/fixtures/go_calls.jsonl.gz");
        let mut text = String::new();
        flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut text).unwrap();
        text
    });
    CALLS.lines()
}

/// A recorded Go string: plain JSON text, or `{"b64": ...}` for bytes that are not UTF-8.
#[cfg(test)]
pub(crate) fn recorded_bytes(v: &serde_json::Value) -> Vec<u8> {
    use base64::Engine;
    match v {
        serde_json::Value::String(s) => s.as_bytes().to_vec(),
        serde_json::Value::Object(m) if m.contains_key("b64") => base64::engine::general_purpose::STANDARD
            .decode(m["b64"].as_str().unwrap())
            .unwrap(),
        other => panic!("not a recorded string: {other}"),
    }
}

/// Encodes bytes the way the recorder does, for comparison with recorded outputs.
#[cfg(test)]
pub(crate) fn recorded_value(b: &[u8]) -> serde_json::Value {
    use base64::Engine;
    match std::str::from_utf8(b) {
        Ok(s) => serde_json::Value::String(s.into()),
        Err(_) => serde_json::json!({"b64": base64::engine::general_purpose::STANDARD.encode(b)}),
    }
}

pub mod aistudio;
pub(crate) mod aistudio_exec;
pub mod antigravity;
pub mod antigravity_auth;
pub mod antigravity_credits;
pub mod antigravity_exec;
pub(crate) mod antigravity_replay;
pub(crate) mod antigravity_request;
pub mod antigravity_version;
pub mod claude;
pub mod claude_login;
pub mod codex;
pub(crate) mod codex_alpha;
pub(crate) mod codex_capture;
pub(crate) mod codex_client;
pub(crate) mod codex_events;
pub mod codex_exec;
pub mod codex_images;
#[doc(hidden)]
pub mod codex_json;
pub mod codex_live;
pub(crate) mod codex_media;
pub mod codex_oauth;
pub mod codex_quota;
pub mod codex_refresh;
pub(crate) mod codex_replay;
pub(crate) mod codex_request;
pub(crate) mod codex_response;
pub(crate) mod codex_shape;
pub mod codex_siwc;
pub mod codex_siwc_bind;
pub(crate) mod codex_sse;
pub(crate) mod codex_tls;
pub(crate) mod codex_upload;
pub(crate) mod codex_ws;
pub mod copilot;
pub mod copilot_auth;
pub mod devin;
pub mod devin_auth;
pub(crate) mod devin_exec;
pub mod model_probes;
pub use devin_exec::DevinCapability;
pub(crate) mod devin_models;
pub(crate) mod devin_payload;
pub(crate) mod devin_request;
pub(crate) mod devin_wire;
pub mod exec_session;
pub mod executors;
pub mod gemini;
pub mod gemini_exec;
pub mod gemini_interactions_exec;
pub(crate) mod gemini_payload;
pub(crate) mod gemini_stream;
pub(crate) mod google_wire;
pub mod kimi;
pub mod kimi_auth;
pub(crate) mod kimi_edit;
pub(crate) mod kimi_exec;
pub(crate) mod kimi_http;
pub(crate) mod kimi_replay;
pub(crate) mod kimi_sse;
pub mod login_store;
pub(crate) mod media_exec;
pub mod meta;
pub mod meta_auth;
pub mod meta_exec;
pub(crate) mod meta_wire;
pub mod multipart;
pub mod oauth;
pub(crate) mod openai_compat_media;
pub(crate) mod payload_barrier;
pub(crate) mod payload_media;
pub(crate) mod quota;
pub(crate) mod rawjson;
// The cloak's kind checks use this namespace without needing a separate parser.
extern crate self as gjson;
use rawjson::Kind;
pub(crate) mod reasoning_recover;
pub(crate) mod replay;
pub(crate) mod tls;
pub(crate) mod tokens;
pub mod vertex;
pub mod vertex_auth;
pub(crate) mod vertex_exec;
pub(crate) mod vertex_openapi;
pub(crate) mod wire;
pub mod wire_codex_client;
pub mod wsrelay;
pub mod xai;
pub mod xai_auth;
pub(crate) mod xai_events;
pub mod xai_exec;
pub mod xai_media;
pub(crate) mod xai_replay;
pub(crate) mod xai_replay_items;
pub(crate) mod xai_replay_key;
pub(crate) mod xai_replay_store;
pub(crate) mod xai_request;
pub(crate) mod xai_response;
pub(crate) mod xai_shape;
pub(crate) mod xai_ws;
pub mod xlate;
pub use executors::{DeviceExecutors, Executors, GoogleExecutors, OpenAIExecutors};
pub use upstream::MAX_CONTENT_CODINGS;

// Test-only crate-root modules.
#[cfg(test)]
mod alloc_count;
#[cfg(test)]
mod codex_testkit;
#[cfg(test)]
mod kimi_fixture;
#[cfg(test)]
mod test_tls;
