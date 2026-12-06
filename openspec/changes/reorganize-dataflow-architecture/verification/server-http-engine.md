# 通道 server-http-engine

Base `ed43490`, Rust baseline `546ca49d`. Scope: one shared HTTP execution engine, Anthropic Messages generation; no route or accounting fallback. The fixed request-snapshot review candidate is not accepted by this work.

- [x] Red: `cargo test -p cooker --test slice_route --locked --offline anthropic_http_settles_the_reported_stream_once` (netless): compiled and exercised real HTTP; failed at expected `404 Not Found` (one failure, 41 filtered). Green criteria remain full reply, one attempt log for 17, and balance 83 after flush/restart with no secrets.
- [x] Use a protocol boundary for client codec, session interpretation, and error output while keeping one admission, selection/retry, send, finalizer and settlement gate. Pass the original Anthropic bytes for replay.
- [x] Exercise buffered and truncated Anthropic, forced aliases, snapshot/live credentials, and existing Chat; ablate route, protocol/target selection, and settlement invariants in scratch only.
- [x] Under `/var/tmp/netless`, run targeted suites, full locked workspace, fmt, clippy, dependency checks; record any unverified obligations. No generated assets tracked.

Sources: `inference/claude.rs::{messages,handle,alt,ClaudeSse}`, `inference/dispatch/{exchange,attempt}.rs`, EXP-1/2, P2Afix-1/2, L2ffix-1/2/3 and verification §1.4. The current `log::settled` is the only request-attempt sink on this tree; its proof does not close baseline request logging/RESP migration.

## Implementation and known differences

- `routes::api` adds `POST /v1/messages` to the existing authenticated API group. `inference::claude::{messages,resolve_dd,alt,peek}` reuses the 546ca49d boundary and its alt/peek fixtures. The decoder test uses the baseline's encoded catalog IDs directly; `ensure_dd` still belongs to the catalog projection. `flow::client::Protocol` picks ingress, egress, session format, buffered alt, and error framing; it cannot dispatch or settle. `respond::sse` is copied unchanged from 546ca49d for the baseline Anthropic stream headers. Chat's existing headers and peek are unchanged.
- `flow::{handle,serve,Run,Finalizer,Delivery}` shares early admission, one request snapshot, live credential validation, first deliverable byte, exact-once canonical usage settlement, and the terminal gate for both routes. Uses `Runtime::executors` (`ck_provider::executors::Executors`) instead of hardcoding OpenAI-compatible. `Runtime::new` now propagates executor construction errors rather than panicking, matching the baseline cooker assembly's fallibility. The Anthropic executor receives the original/expanded-model Messages bytes for replay and beta handling; no extra observer or token source was added. Chat egress state remains inline to avoid allocating a new heap object for each Chat attempt; only the substantially larger Anthropic egress is boxed.
- `candidate::Rules` derives configured names once per published view via the baseline `credentials::entry_names` helper (including native named entries); `ProviderCandidate` uses them for selector and logging. On the first run, the Claude attempt had the old OpenAI-only fallback label; fixing the shared mapping makes the captured old/new config order and `target=mock-claude/<upstream model>` correct. Login targets use the baseline `type/file` label. This did not change load-balancer matching semantics.
- HTTP test starts the real cooker subprocess with private mode-0700 disk data under `/var/tmp` and a loopback only. Observed native system instruction to the right upstream route/model, forced public model in client SSE and JSON, terminal `message_stop`, usage `17` and `charged=17` in one attempt log, no key values in the log, and disk/restart quota `100 → 83`. Complete `message_stop` without delta and truncated EOF both keep absent usage unreported; the latter has no success terminal or charge. The HTTP snapshot test pauses body bytes, publishes a change excluding the first Claude entry, then verifies the in-flight request still chooses it and a subsequent request chooses the second entry. Existing Chat snapshot, credential-rotation/failover and disconnect tests ran on the shared path.

## Isolated ablations

`CARGO_TARGET_DIR=/var/tmp/server-integ-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm /var/tmp/netless timeout 1800 python3 /var/tmp/server-integ-work/ablate.py`; each inner cargo test has a 200s timeout, `taskset -c 0-3`, `--locked --offline`. Scratch source `/var/tmp/server-integ-abl`; logs `/var/tmp/server-integ-work/abl-*.log`. Each row below reached a failing assertion (101), not a failed compile. S2 originally passed with generic text; adding a native system instruction made it distinguish the ingress paths.

| Mutation | Regression that failed |
| --- | --- |
| S1 remove Messages route | `anthropic_http_settles_the_reported_stream_once` (404) |
| S2 use Chat ingress | same test (native system instruction missing at upstream) |
| S3 use Chat egress | same test (missing Anthropic terminal) |
| S4 omit configured names | same test (wrong upstream target label) |
| S5 discard Anthropic usage | same test (balance never reached 83) |
| S6 omit forced displayed model | same test (SSE still displays upstream name) |
| S7 omit baseline SSE headers | same test (missing access-control origin) |
| S8 use live config after body | `anthropic_uses_the_routing_snapshot_taken_before_reading_the_body` (requests A/B 0/1 instead of 1/0) |
| D1a no streaming Done gate | `done_waits_for_the_settlement_gate` |
| D1b no buffered Done gate | `a_buffered_body_commits_only_after_the_settlement_gate` |
| D1c open gate before usage/debit | `the_client_finishes_only_after_the_in_memory_debit` |
| D1d send failed outcome before usage/debit | `a_failure_with_usage_answers_only_after_the_in_memory_debit` |
| D2 discard committed bytes after quick failure | `content_published_before_a_failure_still_commits` |
| D3a no Error/Cancelled gate | `a_failed_ending_waits_for_the_settlement_gate` |
| D3b no gate on abnormal EOF | `a_lost_producer_ends_the_body_only_after_the_settlement_gate` |

## Final checks and handoff

- `taskset -c 0-3 cargo fmt --all --check`, `sh tools/check-crate-deps.sh`, `git diff --check`: pass; unchanged Cargo.lock; no staged files.
- Same target/env as above, `/var/tmp/netless timeout 550 taskset -c 0-3 cargo clippy --workspace --all-targets --locked --offline -- -D warnings` and `cargo test --workspace --locked --offline` (same prefix): both exit 0. Full suite: 2,186 passed, 0 failed, 7 ignored. Included `slice_route` 43, `slice_chat` 28, `ck_quota` 41, `quota_cli` 7, `exec_anthropic` 49 (recorded thinking replay and original-wire scenarios), `anthropic_codec` 78. Full logs `clippy-final.log` and `workspace-final.log` in `/var/tmp/server-integ-work`.
- This is the bounded Messages generation checkpoint, not acceptance of EXP-1/2 (all other callers), P1-2 (bound `resolved_model`), SH-1/2 (count routes, catalog and full baseline HTTP matrix), or P2Afix-1/L3-7 (the restored usage-record/RESP/log sinks). The current `log::settled` is the one sink asserted; connect the final sink at the same canonical settlement seam, do not add a second charge or parse client bytes. Midstream error details and full baseline passthrough/usage matrix remain to be proved. Review of the c8a2eb3 parent and this high-risk diff remain required.
- 验收复跑：父代理在原目标目录直接运行定向用例时读到了 S7 的变异构建（警告 `protocol` 未使用、`respond::sse` 未使用），CORS 断言失败；没有改代码或断言。用 `/var/tmp/netless timeout 45 taskset -c 0-3 cargo clean -p ck-server -p ck-provider -p cooker --locked --offline` 清理这些 crate 的构建后，`/var/tmp/netless timeout 300 taskset -c 0-3 cargo test -p cooker --test slice_route --locked --offline anthropic` 重编译并通过 2 个用例（`parent-http-rebuild.log`）。后续消融须用独立 target 目录。
- Verified the real dashboard artifact remains available at `/var/tmp/ui-build-input-work/dist`; this server checkpoint does not yet copy the baseline embedding build script and does not require `ui/dist`. No placeholder/artifact tracked; Docker/release embedding and complete UI API checks remain UI-1/EXP-6 obligations.
