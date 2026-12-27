//! The Claude token count the Antigravity translators answer with.

/// common.ClaudeInputTokensJSON (Go's ClaudeTokenCount).
pub(crate) fn claude_input_tokens(count: i64) -> Vec<u8> {
    format!(r#"{{"input_tokens":{count}}}"#).into_bytes()
}
