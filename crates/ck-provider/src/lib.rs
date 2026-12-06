//! Protocol codecs, upstream adapters and normalized usage (design §4: ck-provider owns the
//! codec boundary). Slice 1 carries the Chat codec from ck-translate 546ca49d, the
//! OpenAI-compatible Chat adapter and its Go-semantics HTTP send from ck-exec, the attempt
//! producer (`pipeline`) and the canonical usage snapshot (`usage_snapshot`).

pub mod boundary;
pub mod cache;
pub mod candidate;
pub mod classify;
pub mod codec;
pub mod credential;
pub mod credentials;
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
mod openai_compat_go;
mod openai_compat_headers;
mod openai_compat_http;
mod openai_compat_payload;
pub mod payload;
pub mod pipeline;
pub mod proxy;
pub mod quota_signals;
pub mod redact;
pub mod registry;
pub mod schema;
pub mod session;
pub mod signature;
pub mod system_one;
pub mod thinking;
pub mod types;
mod upstream;
pub mod usage_snapshot;
pub mod xai_url;

// From 546ca49d crates/ck-wire/src/lib.rs (`go_calls`, `recorded_bytes`, `recorded_value`).
/// Calls recorded from Go's own test suites at v8.0.27, where the recorded thinking
/// functions are unchanged since 6fecc6e, one JSON object per line
/// (tests/reference/record/README.md).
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
pub mod aistudio_exec;
pub mod antigravity;
pub mod antigravity_auth;
pub mod antigravity_compaction;
pub mod antigravity_credits;
pub mod antigravity_exec;
pub mod antigravity_models;
pub mod antigravity_replay;
pub mod antigravity_request;
pub mod antigravity_version;
pub mod claude;
pub mod claude_login;
pub mod codex;
pub mod codex_alpha;
pub mod codex_capture;
pub mod codex_client;
pub mod codex_events;
pub mod codex_exec;
pub mod codex_images;
pub mod codex_json;
pub mod codex_live;
pub mod codex_media;
pub mod codex_oauth;
pub mod codex_quota;
pub mod codex_refresh;
pub mod codex_replay;
pub mod codex_request;
pub mod codex_response;
pub mod codex_shape;
pub mod codex_siwc;
pub mod codex_siwc_bind;
pub mod codex_sse;
pub mod codex_tls;
pub mod codex_upload;
pub mod codex_ws;
pub mod devin;
pub mod devin_auth;
pub mod devin_exec;
pub mod devin_models;
pub mod devin_payload;
pub mod devin_request;
pub mod devin_wire;
pub mod exec_session;
pub mod executors;
pub mod gemini;
pub mod gemini_exec;
pub mod gemini_interactions_exec;
pub mod gemini_payload;
pub mod gemini_stream;
pub mod google_wire;
pub mod kimi;
pub mod kimi_auth;
pub mod kimi_edit;
pub mod kimi_exec;
pub mod kimi_http;
pub mod kimi_replay;
pub mod kimi_sse;
pub mod login_store;
pub mod media_exec;
pub mod meta;
pub mod meta_auth;
pub mod meta_codex;
pub mod meta_exec;
pub mod meta_wire;
pub mod multipart;
pub mod oauth;
pub mod openai_compat_media;
pub mod payload_barrier;
pub mod payload_media;
pub mod quota;
pub mod rawjson;
pub mod replay;
pub mod tls;
pub mod tokens;
pub mod translate;
pub mod vertex;
pub mod vertex_auth;
pub mod vertex_exec;
pub mod vertex_openapi;
pub mod wire;
pub mod wire_codex_client;
pub mod wsrelay;
pub mod xai;
pub mod xai_auth;
pub mod xai_deferred;
pub mod xai_events;
pub mod xai_exec;
pub mod xai_media;
pub mod xai_replay;
pub mod xai_replay_items;
pub mod xai_replay_key;
pub mod xai_replay_store;
pub mod xai_request;
pub mod xai_response;
pub mod xai_shape;
pub mod xai_ws;
pub mod xlate;
pub use executors::*;

// Test-only crate-root modules of 546ca49d crates/ck-exec/src/lib.rs.
#[cfg(test)]
mod alloc_count;
#[cfg(test)]
mod codex_testkit;
#[cfg(test)]
mod kimi_fixture;
#[cfg(test)]
mod openai_compat_usage;
#[cfg(test)]
mod test_tls;
