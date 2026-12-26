//! The items of `openai_claude` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals).

/// common.ClaudeInputTokensJSON (Go's ClaudeTokenCount).
pub(crate) fn claude_input_tokens(count: i64) -> Vec<u8> {
    format!(r#"{{"input_tokens":{count}}}"#).into_bytes()
}
