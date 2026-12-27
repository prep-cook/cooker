# Translator goldens

`../fixtures/pairs/<client>-<upstream>.json` holds outputs produced by CLIProxyAPI at
`6fecc6e`, built with Go 1.26 (the toolchain upstream releases use; Go 1.27 changes how
encoding/json writes invalid UTF-8). A file with a `reference` field was generated from
that commit instead: the pairs translating to and from Claude
(`openai-claude`, `openai-response-claude`, `gemini-claude`,
`claude-openai`, `claude-codex`, `claude-gemini`, `claude-interactions`) follow v8.0.35
(`ae3ee3be`) and say so, as do `openai-gemini`, re-recorded for the v8.0.35 schema cleaner,
`openai-response-gemini`, `openai-response-antigravity` and
`openai-response-interactions`, re-recorded for the v8.0.35 Gemini Responses translator,
and `gemini-interactions`, `openai-interactions` and `openai-response-openai`,
re-recorded for the v8.0.35 refusal of emptied user turns.
`claude-antigravity` and `openai-antigravity` are `6fecc6e` files with fixtures recorded at
`ae3ee3be` appended: the request fixtures of v8.0.35's new f51624aa tests, plus three
`TestConvertAntigravityResponseToClaude_StripsExecutorInjectedUnderscore` fixtures (Go
202b8b8c) the same harvest picked up. `claude-antigravity` also has 30 fixtures for Go
912a038b (cached-token usage): Go's
`TestConvertAntigravityResponseToClaudeStream_ZeroCandidatesDoesNotCountCachedAsOutput` and
`TestRSFixAntigravityClaudeCachedUsage`,
stream and non-stream. `openai-antigravity`'s stream fixtures were re-recorded at `ae3ee3be`
for Go ab151f5d and dfe0a0ef (thoughts tokens in `completion_tokens`, no `"tool_calls":
null` in deltas), with those commits' Go tests appended and the removed
`TestConvertAntigravityResponseToOpenAIIncludesZeroCompletionTokensWhenMissing` dropped.
`tests/golden.rs` replays the four `*-antigravity` files byte for byte through the
translators the Antigravity executor runs. The codec tests (`anthropic/golden.rs`,
`gemini/golden.rs`, `responses/golden.rs`, `responses/recordings.rs`,
`interactions_codec.rs`, `semantic/reasoning.rs`) read the files by meaning, through the
ingress and egress of each protocol.

The Antigravity fixtures include corrections to the recorded outputs: Chat finish reasons
and native reason metadata, stop sequences in Chat and Messages requests, and Responses
content-filter status. Keep these protocol expectations when recording again.

A request Go refuses (v8.0.35's `UserTurnDrops`: a user turn left empty because its
attachments cannot be sent) is recorded as `request_error`, and `golden.rs` requires the
same message. Recordings used the translator registry without contacting a provider. The inputs come from converter calls, JSON and SSE literals in the Go tests, and shared edge cases for model capabilities, string escaping, numeric coercions, malformed bytes and tool state.

Each case was recorded twice. JSON leaves that differ between the runs
(random IDs) or hold the current time are recorded as `dynamic`; the Rust test checks
their shape (the two runs' common prefix up to the first digit, cut back to the last `_` or
`-` when only hex letters follow it, as two random UUIDs can share leading letters;
timestamp window) and compares them as numbered
placeholders, so a repeated ID must stay consistent. `golden.rs` compares all other bytes
exactly, chunk by chunk for streams. Fixtures with invalid UTF-8 set `bytes` and store
each byte as the character with the same value.

Two Antigravity fixtures use the gateway's accounting rules. Claude usage subtracts cached tokens from input, includes thinking tokens in output and keeps the reported total in `x_ck.total_tokens`. For Responses, a missing total is the sum of input, tool-use prompt and output tokens.

Paths:

- `request`: `sdk/translator.TranslateRequest` (pair plus summary pipeline), compared
  with `ck_provider::xlate::translate_request`.
- `request_compat`: the `...WithCompat` request converters (OpenAI -> Claude, Claude ->
  OpenAI, Gemini, Codex and Interactions), which only the codec tests read.
- `request_envelope`: `TranslateRequestEnvelope` with a `ModelInfo` whose native web
  search is on, compared with `ck_provider::xlate::translate_request_envelope`.
- `non_stream`, `token_count`: `TranslateNonStream`, `TranslateTokenCount`. A non-stream
  fixture with `tool_error` and empty output is Go's nil apply_patch result.
- `stream`: `TranslateStream` per input line, compared with the pair's `go_stream`
  (`finalize` adds `FinalizeToolInput` at transport end).

`../fixtures/apply_patch_responses.json` contains scenarios for
translator/common's `NormalizeApplyPatchResponsesRequest` and `ApplyPatchResponsesBridge`,
helps' `NormalizeApplyPatchResponsesRequest` and `ApplyPatchResponsesState`, and the
openai-response:codex pair with an executor-owned bridge. Scenarios ported from Go's tests
carry the Go test's name; the rest are edge cases. Every op's payloads and error text are
recorded, and `tests/apply_patch_responses.rs` replays them.

The codec tests also read `recorded_anthropic_answers.json`, `recorded_gemini_answers.json` and `recorded_responses_answers.json` in `../fixtures/`. The Anthropic and Responses fixtures keep upstream inputs only, including streams.

## Harvested inputs

Cases named `Test:line` came from runtime calls made directly by Go tests. The recorder grouped streaming calls by state and kept inputs up to 256 KiB. The helper recordings in `crates/ck-provider/src/tests/fixtures/go_helpers.json` contain the arguments and return values replayed by `crates/ck-provider/src/xlate/go_helper_tests.rs`. The registry held only the static catalogs when these cases were recorded.
