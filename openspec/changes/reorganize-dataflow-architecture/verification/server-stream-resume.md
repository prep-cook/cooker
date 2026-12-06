# 通道 server-stream-resume

Risk: High. Candidate `f55f005eee0d73e7c9b26ff8005ee703410609ad`; Rust behavior source `546ca49d`. Scope: task 7.4 transport resume / RHTTP-2; Responses history, WS, Realtime and not-yet-mounted media are separate.

- [x] Fail first through the actual cooker listener with a local synthetic upstream: a committed Chat SSE exchange must carry the baseline stream and cursor headers and replay its exact suffix. The untouched product failed at `committed response must expose its stream ID` (exit 101, 0/1, `/var/tmp/stream-resume-evidence/red.log`).
- [x] Reuse baseline `inference/streams/{cursor,resume}.rs` and `StreamId` parsing/encoding. Register only a committed delivery, outside failed attempts and non-resumable operations. Reopen the same canonical response with the same client egress arguments and use baseline unit counts and cursor validation. Bounded metadata and existing ck-stream expiry; no stored rendered body, quota admission, dispatch or second settlement. Keep the existing terminal/debit/publication gate for both live and replay readers.
- [x] HTTP proofs: completed and live SSE, JSON byte cursor, Gemini array where applicable, invalid/mismatched and out-of-range cursors, auth and resource scope precede cursor validation, disconnect and one settlement. Verify Responses lifecycle and deferred routes unchanged. Port production-relevant baseline cases and add deterministic retention/eviction and settlement-gate coverage where the integration seam requires it.
- [x] Run HTTP/Flow/stream tests, fmt, strict Clippy and dependency checks. Isolate behavior mutations with distinct source and target: mount/header, commit, scope/liveness ordering, cursor handling, unit encoding, live reader, and debit gate. Record function body changes, known limits, and exact results before handoff.

Tests: `CARGO_TARGET_DIR=/var/tmp/stream-resume-integ-target CARGO_BUILD_JOBS=1 TMPDIR=/dev/shm /var/tmp/netless timeout … taskset -c 0-3 cargo test --locked --offline …`. Independent scratch source and target for ablation; no live upstreams.

## Implementation and changed function bodies

- `routes::api` mounts baseline `GET /v1/streams` in the same client-key route layer; handler takes the already authenticated caller. `flow::handle` passes the same technical scope to both resource consumers instead of computing it only for Responses; `serve` explicitly selects Responses history by protocol, so the storage and background rules do not change.
- `Run::attempt` registers one delivery only after `Delivery::first` has committed on that attempt, using the original response identity, protocol/framing, model projection, usage opt-in, retained canonical stream handles and settlement receiver. Deferred Chat remains non-resumable (`546ca49d inference/xai_deferred.rs::serve` used buffered dispatch, not `exchange`). No successful request or finalizer is added by replay. The existing finalizer and all debit/publication logic are unchanged.
- `flow::resume` reuses the baseline StreamId grammar, header/status/error/cursor rules, registry liveness lookup and catch-up logic. Authentication and scope are checked before cursor parsing; any unusable identity, including a Responses ID, is indistinguishable as `410 stream.gone`. The bounded index stores no documents or output bytes; it prunes stale handles and uses the store's live slots and liveness as the actual retention authority. No new runtime settings. `Runtime::new` installs the index; existing listener, finalizer drain, and store shutdown remain unchanged. Already attached readers hold their own share of the original stream.
- `Protocol::framing` selects the same framing for both egress readers, and `Protocol::egress` takes the resolved framing directly. `Committed::open` opens a fresh reader and reconstructs the Responses echo from the original canonical upload only where needed. `Delivery::advance`, `next`, and `respond` share the moved baseline cursor units with live and replay delivery: exact SSE event IDs and byte suffixes, and both catch-up and body endings honor the original terminal wait. Retained Responses GET uses the same buffered render without transport headers. Removed the superseded `http::respond::sse` helper; resumable contract output has baseline `Cache-Control: no-store`, not the old forwarder's `no-cache` (the passthrough test now asserts the baseline header; Imagen's SSE assertion keeps the exact data line and asserts the new baseline-style id field).
- `store:false` Responses have transient transport resume only, never a retained Responses resource or a source of history. The two ID namespaces and endpoints have separate lookup semantics. Legacy scopes retain the existing digest plus header/source distinction, while control scopes are by ref even when the presenting header changes.

## Verified evidence

All tests compiled and executed through netless with ordinary UID, CPU 0–3, locked offline Cargo, private scratch, jobs 1, and the real ignored dashboard assets. Logs: `/var/tmp/stream-resume-evidence/`.

| Log | Verification | Result |
| --- | --- | --- |
| `red.log` | Actual listener baseline for `finished_sse_resumes_with_the_exact_suffix_after_every_cursor` before implementation | Expected 0/1, initial Chat response missing stream identity |
| `green1.log` | Same focused test after wiring | 1 passed; every complete SSE event carries its cursor and every resumed suffix is exact |
| `http-final.log` | `cargo test --no-fail-fast -p cooker --test slice_route --test slice_chat --test quota_cli --locked --offline` | 68 routes, 28 Chat, 7 quota CLI; 0 failures. Includes live resume after disconnect, in-memory exhaustion visible at replay terminal, exactly one 7-token authenticated usage record/debit, no extra upstream call, fresh JSON/array byte suffix, scope/cursor ordering, stored and unstored Responses, and deferred pending without transport headers |
| `server-final.log` | `cargo test -p ck-server --lib --locked --offline` | 329 passed, 0 failures, including injected-clock expiry/attached reader retention, under-slot-pressure eviction and catch-up blocked by original settlement |
| `clippy-post-ttl.log` | `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` after the final test change | Passed |
| `request-id-expiry-final.log` | `cargo test -p cooker --lib --locked --offline a_client_disconnect_releases_its_request_id_and_pool_expiry_reclaims_the_streams` | Passed: through the listener, request ID is released while frames remain retained; TTL reclaims all frames, and the expired ID gives 410 before malformed cursor parsing |
| `workspace-final.log` | `cargo test --workspace --tests --lib --no-fail-fast --locked --offline` | 85 suites, 2,595 passed, 0 failed, 8 ignored |
| `workspace-doc.log` | `cargo test --workspace --doc --locked --offline`, private executable TMPDIR in `/var/tmp` | 10 doc suites, 0 failed, 1 ignored |
| `baseline-wire.log` | Same private loopback buffered Chat fixture against exact `546ca49d` release and candidate debug listener | Both returned `no-store`, `v1.b.0`, and 257 body bytes; all four requested byte offsets returned the exact per-response suffix. This is not a performance comparison |

`cargo fmt --all --check`, `tools/check-crate-deps.sh` and `git diff --check` pass. No lockfile change. Earlier `http1.log` selected the pre-resume `no-cache` test expectation; `http2.log` used the wrong assertion helper for `stream.gone` (the baseline puts it in `error.type`, not `code`). Both regressions then assert the baseline outputs. The cold full runtime run timed out, and the warm run exposed a superseded assertion that disconnect immediately frees committed frames (request IDs already released, 3 frames retained). The strengthened real-router test uses `ManualClock` and checks retained frames before TTL, exactly zero net frames after the dependent expires and the next tick visits the request, plus the real scoped 410 reply. No store policy was changed. Intermediate test-only compile/lint issues (`Framing::Raw` not yet mounted, unavailable `tempfile` as a server dev-dependency, a private type in the test seam, unused old SSE header helper) were resolved without adding dependencies or weakening behavior.

## Remaining

RHTTP-2 remains open for Responses WS, Codex/xAI upstream WS, Realtime/Live/browser relay, socket scope, and raw media resume and explicit transport cancellation/closing paths not reached by these HTTP proofs. No additional OpenSpec task checkbox is marked. Independent review, final full-tree compatibility and same-host performance remain separate requirements.

## Independent-source ablations

Scratch `/var/tmp/stream-resume-ablation/source`, separate `CARGO_TARGET_DIR=/var/tmp/stream-resume-ablation/target`. `/var/tmp/stream-resume-ablation/mutate.py` runs `cargo test --locked --offline` with a single actual HTTP or server test per mutation, under netless, CPU 0–3, jobs 1, `TMPDIR=/dev/shm`. Each file is restored in `finally`. Pre-change scratch control and restored scratch each pass all four `stream_resume::` public tests. The cold eviction mutation timed out while compiling (not counted); the identical warmed mutation reached its test and failed as intended. All 12 counted cases compiled and failed exactly one runtime assertion (exit 101).

| Mutation | Caught by |
| --- | --- |
| Move the public GET off `/v1/streams` | `finished_sse_resumes_with_the_exact_suffix_after_every_cursor` |
| Skip retained registration at commitment | same (initial ID absent) |
| Ignore owner | `every_unusable_identity_gets_the_same_410` |
| Read cursor before scoped lookup | same (foreign malformed cursor not a 410) |
| Drop SSE event IDs | `finished_sse_resumes_with_the_exact_suffix_after_every_cursor` |
| Ignore byte offset | `finished_json_resumes_with_the_exact_byte_suffix` |
| Ignore SSE `Last-Event-ID` | `finished_sse_resumes_with_the_exact_suffix_after_every_cursor` |
| Drop Chat usage opt-in on replay | same (suffix changes) |
| Ignore storage liveness under slot pressure | `the_pool_evicts_a_committed_handle_under_slot_pressure` |
| Ignore storage liveness under TTL | `the_pool_expires_idle_handles_and_keeps_an_attached_reader` |
| Omit original settlement gate from the reopened stream | `resume_catch_up_waits_for_the_original_settlement` |
| Treat deferred operations as resumable | `deferred_chat_http_pins_job_and_charges_concurrent_completions_once` |

Logs: `abl-{control,summary,restored,eviction-cold,eviction-warm-summary}.log` and `abl-<mutation>.log` in `/var/tmp/stream-resume-evidence/`. No mutation touched the candidate worktree or shared its build target.
