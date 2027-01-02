/// Compare generation requests with the recording after checking the one field it omitted.
pub fn recorded_limit(name: &str) -> Option<i64> {
    Some(match name {
        "gemini_execute_basic" => 65_536,
        "openai_execute_tools_schema" => 200_000,
        "responses_execute_reasoning" => 64,
        "gpt_oss_execute" => 32_768,
        "claude_client_gemini_model_signatures" | "replay_claude_turn1" | "replay_claude_turn2_provenance" => 512,
        "claude_stream_gemini_model" => 1024,
        "stream_client_drop_after_terminal_claude"
        | "go_stream_claude_read_error"
        | "stream_backend_error_claude"
        | "stream_backend_error_quota"
        | "stream_split_payload_claude" => 256,
        _ => return None,
    })
}
