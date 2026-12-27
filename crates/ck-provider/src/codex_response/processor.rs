//! Rules for one upstream Codex payload.

/// Go's 50 MB scanner line limit on the streaming path.
pub(crate) const SCANNER_MAX_LINE: usize = 52_428_800;

/// `RestoreCodexMultiAgentV2Response` on one upstream payload when the request was
/// optimized.
pub(crate) fn restore(payload: &str, optimized: bool) -> std::borrow::Cow<'_, str> {
    if !optimized {
        return std::borrow::Cow::Borrowed(payload);
    }
    match String::from_utf8(crate::wire_codex_client::restore_response(payload.as_bytes(), true)) {
        Ok(restored) => std::borrow::Cow::Owned(restored),
        Err(_) => std::borrow::Cow::Borrowed(payload),
    }
}
