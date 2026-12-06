// Source: moved from crates/ck-provider/src/xlate/openai_claude.rs (prep-cook/cooker 546ca49d crates/ck-translate/src/openai_claude.rs)
//! The items of `openai_claude` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals; the other pair files go in step 2b).

/// common.ClaudeInputTokensJSON (Go's ClaudeTokenCount).
pub(crate) fn claude_input_tokens(count: i64) -> Vec<u8> {
    format!(r#"{{"input_tokens":{count}}}"#).into_bytes()
}
