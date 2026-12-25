//! The capability stubs (capabilities.go).

use axum::extract::OriginalUri;
use axum::response::Response;

use super::super::realtime_error;

/// `writeCapabilityNotSupported`.
fn not_supported(capability: &str) -> Response {
    realtime_error(
        501,
        &format!("{capability} are not supported by the ChatGPT/Codex OAuth upstream"),
        "not_supported_error",
        "realtime_capability_not_supported",
    )
}

pub(in crate::realtime::api) async fn translation() -> Response {
    not_supported("Realtime translation sessions")
}

pub(in crate::realtime::api) async fn transcription() -> Response {
    not_supported("Realtime transcription-only sessions")
}

/// `HandleSIPControl`: the action is the last path segment.
pub(in crate::realtime::api) async fn sip(OriginalUri(uri): OriginalUri) -> Response {
    let action = uri
        .path()
        .trim_matches('/')
        .rsplit('/')
        .next()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("control");
    not_supported(&format!("Realtime SIP {action}"))
}
