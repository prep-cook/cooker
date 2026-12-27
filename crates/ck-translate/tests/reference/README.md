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
`TestRSFixAntigravityClaudeCachedUsage` from `harvest/antigravity_claude_cached_usage_test.go.txt`,
stream and non-stream. `openai-antigravity`'s stream fixtures were re-recorded at `ae3ee3be`
for Go ab151f5d and dfe0a0ef (thoughts tokens in `completion_tokens`, no `"tool_calls":
null` in deltas), with those commits' Go tests appended and the removed
`TestConvertAntigravityResponseToOpenAIIncludesZeroCompletionTokensWhenMissing` dropped.
Their other fixtures
were not re-recorded, because their v8.0.35 response changes come from commits not ported
yet. Regenerate those files from a v8.0.35 checkout and the others
from `6fecc6e`, each with its own harvest: run the script below once per reference, with
`pairs` restricted to that reference's files (as written, it lists every pair file, which
would rewrite the other reference's files too). The generator builds against v8.0.35, whose
`...WithCompat` converters return an error; a `6fecc6e` file needs the generator as it was
before that change (`git log -- tests/reference`).

`tests/golden.rs` replays the four `*-antigravity` files byte for byte through the
translators the Antigravity executor runs. The codec tests (`anthropic/golden.rs`,
`gemini/golden.rs`, `responses/golden.rs`, `responses/recordings.rs`,
`interactions_codec.rs`, `semantic/reasoning.rs`) read the files by meaning, through the
ingress and egress of each protocol.

A request Go refuses (v8.0.35's `UserTurnDrops`: a user turn left empty because its
attachments cannot be sent) is recorded as `request_error`, and `golden.rs` requires the
same message. The generator calls only translator code through
`sdk/translator`'s registry, the same entry points executors use, and never contacts a
provider.

For each requested pair it reads the pair's `init.go` registration, mines converter calls
and JSON/SSE literals from that pair's Go tests, and adds the shared edge matrices in
`matrix.go`: model capabilities across every static catalog, conditional string escaping,
gjson number and array coercions, malformed bytes and JSON, Claude user-ID seeds, and tool
call/result states. Every case runs twice. JSON leaves that differ between the runs
(random IDs) or hold the current time are recorded as `dynamic`; the Rust test checks
their shape (the two runs' common prefix up to the first digit, cut back to the last `_` or
`-` when only hex letters follow it, as two random UUIDs can share leading letters;
timestamp window) and compares them as numbered
placeholders, so a repeated ID must stay consistent. `golden.rs` compares all other bytes
exactly, chunk by chunk for streams. Fixtures with invalid UTF-8 set `bytes` and store
each byte as the character with the same value.

Two Antigravity fixtures use the gateway's accounting rules. After regeneration, update
Claude stream usage from the counts reported through each event. Subtract cached tokens
from input, include thoughts in output and keep the reported total in `x_ck.total_tokens`.
For Responses, replace a missing total with the sum of input, tool-use prompt and output tokens.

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

`apply_patch_responses` (in place of the pair list) writes
`../fixtures/apply_patch_responses.json` from `apply_patch.go`: scenarios for
translator/common's `NormalizeApplyPatchResponsesRequest` and `ApplyPatchResponsesBridge`,
helps' `NormalizeApplyPatchResponsesRequest` and `ApplyPatchResponsesState`, and the
openai-response:codex pair with an executor-owned bridge. Scenarios ported from Go's tests
carry the Go test's name; the rest are edge cases. Every op's payloads and error text are
recorded, and `tests/apply_patch_responses.rs` replays them.

Regenerate with a temporary module whose import path sits inside the reference module's
internal-package boundary. The reference checkout stays unchanged:

```sh
reference=/absolute/path/to/CLIProxyAPI
crate=/absolute/path/to/cooker/crates/ck-translate
tmp=$(mktemp -d)
cp "$crate"/tests/reference/*.go "$tmp/"
(
  cd "$tmp"
  go mod init github.com/router-for-me/CLIProxyAPI/v8/fixture
  go mod edit -go=1.26.0 -require=github.com/router-for-me/CLIProxyAPI/v8@v8.0.0
  go mod edit -replace=github.com/router-for-me/CLIProxyAPI/v8="$reference"
  go mod tidy
  pairs=$(ls "$crate"/tests/fixtures/pairs | sed 's/\.json$//' | python3 -c 'import sys
names = ["openai-response", "openai", "claude", "gemini", "codex", "antigravity", "interactions"]
for line in sys.stdin:
    s = line.strip()
    c = next(n for n in names if s.startswith(n + "-"))
    print(c + ":" + s[len(c) + 1:])')
  go run . "$reference" "$crate/tests/fixtures/pairs" $pairs
  go run . "$reference" "$crate/tests/fixtures/pairs" apply_patch_responses
)
rm -rf "$tmp"
```

The pair list (`client:upstream`, Go format names) is every recorded pair file; the
generator panics on a pair Go does not register. The codec tests also read `recorded_anthropic_answers.json`,
`recorded_gemini_answers.json` and `recorded_responses_answers.json` in `../fixtures/`.
The Anthropic and Responses fixtures keep upstream response inputs only, including streams.
No script rewrites these files.

## Harvested inputs

Static mining cannot evaluate table-driven tests or inputs built by helpers, so
`harvest/main.go` records them at run time. It instruments a scratch copy of the reference
(never the checkout itself): every converter registered in `internal/translator/**/init.go`,
the unexported checked form of a registered request converter (`convertXRequestToY`), the
exported `...WithCompat` request converters, the exported byte-form request converters
of a pair registered as an envelope (`claude/openai/responses`), and sdk/translator's
`TranslateRequest`/`TranslateRequestEnvelope`/`TranslateStream`/`TranslateNonStream` get a
same-signature wrapper that
logs calls made directly from a `_test.go` file, with the enclosing Test function and call
line. With `HARVEST_JSONL` set, the generator appends one fixture per recorded request or
non-stream call, and one per stream (calls sharing a `param` pointer within a test), named
`Test:line` (an envelope call without `ModelInfo` becomes a `request` fixture), unless an existing fixture already has the same input and test name. Inputs
over 256 KiB are skipped, and a test contributes at most 24 fixtures per path. Outputs
still come from `run()` through the registry, so harvested fixtures differ from mined
ones only in where their input came from.

```sh
scratch=$(mktemp -d)
(cd "$reference" && tar --exclude=.git -cf - .) | tar -xf - -C "$scratch"
tool=$(mktemp -d)
cp "$crate"/tests/reference/harvest/main.go "$tool/"
(cd "$tool" && go mod init harvesttool && go run . "$scratch")
# Extra Go tests that exist only for this harness (v8.0.35 harvest only):
cp "$crate"/tests/reference/harvest/antigravity_claude_cached_usage_test.go.txt \
  "$scratch"/internal/translator/antigravity/claude/rsfix_cached_usage_test.go
(cd "$scratch" && go mod download && HARVEST_OUT="$scratch/calls.jsonl" \
  go test -count=1 ./internal/translator/... ./sdk/translator/... ./test/... \
    ./internal/util/... ./internal/client/codex/apply-patch/...)
# Then run the pair generation above with HARVEST_JSONL="$scratch/calls.jsonl".
```

The same run records helper calls with their results (value mode): the helpers listed in
`values` in `harvest/main.go` (apply-patch tool, translator/common and util helpers, and
package-private helpers of some pairs) log arguments before the call and results after,
when a test calls them directly. With `HARVEST_JSONL` set, run
`go run . "$reference" "$crate/../ck-provider/src/tests/fixtures/pairs" helpers`.
It writes `ck-provider/src/tests/fixtures/go_helpers.json`, one record per test and set
of arguments. `ck-provider/src/xlate/go_helper_tests.rs` replays every record.

Two allocation-bound Go tests (`...BoundsLargePayloadCopies`,
`...ReusesLargeNormalizedPayload`) fail in the instrumented copy because the recorder
copies their multi-MiB payloads; that is expected. Run the tests with external network
denied.

Known gaps: the extraction does not interpret registry mocks or assertions about Go slice
backing addresses, tests that call unlisted internal helpers rather than converters are not
harvested, and plugin hooks are not exercised.
The dynamic model registry is empty during generation, so capabilities come from the
static catalogs only.
