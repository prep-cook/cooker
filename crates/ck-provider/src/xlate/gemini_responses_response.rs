// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_responses_response.rs
//! Gemini -> OpenAI Responses responses
//! (internal/translator/gemini/openai/responses/gemini_openai-responses_response.go).
//!
//! Gemini sends complete parts; the stream state turns them into Responses output items
//! (reasoning, message, function/custom tool call, web search call) and keeps thought
//! signatures as `encrypted_content`, detached carriers, or cached trailing signatures
//! (see `gemini_responses`). Calls to a declared `apply_patch` custom tool go through the
//! patch input decoder; an invalid or conflicting call ends the response with
//! `response.failed` (Go's ToolInputError contract).

pub(crate) use crate::xlate::antigravity_support::gemini_responses_response::*;

pub static PAIR: crate::xlate::Registered = registered!(
    OpenAIResponse -> Gemini,
    request: |ctx, body| crate::xlate::gemini_responses::convert(ctx.model, body),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

// ---------------------------------------------------------------------------------------
// Function call evidence (geminiRecordFunctionEvidence)

// ---------------------------------------------------------------------------------------
// Stream (ConvertGeminiResponseToOpenAIResponses)

// ---------------------------------------------------------------------------------------
// Non-stream (ConvertGeminiResponseToOpenAIResponsesNonStream)

// The flush macros mirror Go's closures, which reset state their last call never reads.
