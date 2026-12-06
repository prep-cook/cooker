# 通道 server-observability

High risk; fixed base `fd873cfe`, behavior source `546ca49d`, reviewed `/var/tmp/brief-server-observability.md`. OpenSpec obligations L3-7 and P2Afix-1/2. This checkpoint does not replace independent review or accept final product behavior.

- [x] Fail first: extend existing disk-backed Anthropic HTTP quota regression to read the real authenticated baseline usage queue and find exactly one record with 17 tokens.
- [x] Recover the canonical/detail and queue wire port; the shared finalizer passes the same snapshot to quota and the existing queue. The focused HTTP test passes. Edge proofs and full baseline observability compatibility are separate below.
- [x] Exercise reported failure/failover and authorized vs refused access, omission vs explicit zero, and re-run shutdown/snapshot/shared gate tests. Plant isolated mutations for the changed HTTP behavior.
- [x] Record what remains of baseline log/capture, RESP, later route metadata and independent review before handoff. Targeted test, fmt, strict scope Clippy, crate dependency and diff checks only.

Commands: `CARGO_TARGET_DIR=/var/tmp/observability-integ-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm /var/tmp/netless timeout … taskset -c 0-3 cargo test -p cooker --test slice_route --locked --offline …`; relevant library tests via same prefix, then fmt/Clippy/dep gate. Ablations use a distinct scratch source and target. Use only genuine ignored dashboard assets; no test sends beyond loopback.

## Recovered fail-first and green evidence

Base remains `fd873cfe43b2fffebb6d01de5f2f3e254e6f189e`. Verified the retained files below directly after worker transport recovery. Commands use the command environment above.

| Log in `/var/tmp/observability-integ-work` | Test command suffix | Observed result |
| --- | --- | --- |
| `red.log` | `timeout 570 … cargo test -p cooker --test slice_route --locked --offline anthropic_http_settles_the_reported_stream_once` | Exit 101; direct Bearer cross-origin assertion expected 403 but got 200. Not evidence of a missing feed; the baseline origin guard applies to dashboard session cookies, not CLI Bearer auth. |
| `red-feed.log` | Same command with `timeout 70`, after switching the cross-origin test to a real dashboard cookie | Exit 101, 0 passed/1 failed; assertion `expected one usage record: []` (0 vs 1). |
| `green1.log` | Same command with `timeout 200`, with retained finalizer publication | Exit 0, 1 passed/0 failed/52 filtered out in 0.80s. The test asserts complete Anthropic stream, one 17-token usage record (input uncached/cache-read/cache-write 5/3/2, output 7), shared public route/target/attempt/request ID, no ordinary-log secrets, queue drain, balance 100 → 83 and balance 83 after restart. |

Shared hook retained in `crates/ck-server/src/flow.rs`: capture start response headers only when the existing queue accepts; after producer completion read canonical usage once, call control completion once, publish that usage and outcome, and keep the existing settled log and completion gate. `observability/mod.rs` registers `usage_record`; `slice_route/management_http.rs` exposes sibling-only test helpers. No independent approval inferred.

## Bounded HTTP and gate validation

Run from `/var/tmp/cnx-observability` with `CARGO_TARGET_DIR=/var/tmp/observability-integ-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm`. Each row below gives the command after `/var/tmp/netless timeout <seconds> taskset -c 0-3`, with logs in `/var/tmp/observability-integ-work`.

| Log | Timeout | Command | Result |
| --- | ---: | --- | --- |
| `edges3.log` | 420 | `cargo test -p cooker --test slice_route --locked --offline anthropic::` | 3 passed. Same-origin dashboard-cookie consumption succeeds; absent/bad Bearer gets 401, and cookie without dashboard header or from another origin gets 403 without draining. CLI Bearer reads the edge records and later sees the already drained queue. Control callers export `demo`, not the raw key. |
| `slice-route.log` | 365 | `cargo test -p cooker --test slice_route --locked --offline` | 54 passed. Chat reset before commitment retains 3 tokens for the failed attempt; fallback publishes 7 with an independent execution ID under the same request ID; quota is 90. The fallback's audio dimension is 2, outside the 7-token total. Complete and truncated unreported Anthropic streams omit counts; the explicitly reported zero stream shows zero fields, with no debit. The truncated attempt runs last because the existing cooldown can refuse a later request. Baseline transport failures with no upstream status export `fail.status_code: 500`. |
| `d1-d3.log` | 365 | `cargo test -p cooker --test slice_chat --locked --offline only_after_the_in_memory_debit` | 3 passed: successful completion, reported precommit failure and committed truncation all wait for the in-memory debit. |
| `shutdown.log` | 365 | `cargo test -p cooker --test slice_chat --locked --offline shutdown_waits` | 2 passed: waits for running save and in-flight settlement. |
| `flow.log` | 365 | `cargo test -p ck-server --lib --locked --offline flow::tests::` | 16 passed, 1 failed at `flow_tests.rs:669` draining no body and reading store stats early: `(1, 0)` instead of `(1, 1)`. Same failure reproduced on the untouched fixed-base Flow hook. |
| `flow-serial.log` | 365 | `cargo test -p ck-server --lib --locked --offline flow::tests:: -- --test-threads=1` | 17 passed, including routing snapshots, live credential changes and D1–D3 delivery gates. |
| `queue.log` | 365 | `cargo test -p ck-server --lib --locked --offline observability::usage::` | 3 passed: enable gates, retention and internal subscriber behavior. These are not RESP wire tests. |
| `snapshot.log` | 365 | `cargo test -p ck-provider --lib --locked --offline usage_snapshot` | 0 selected; not counted as test evidence. Canonical snapshot behavior above is covered through real HTTP. |
| `fmt-check.log` | 420 | `cargo fmt --all --check` | Exit 0. |
| `deps.log` | 420 | `tools/check-crate-deps.sh` | Exit 0, `crate dependency directions hold`. |
| `clippy.log` | 420 | `cargo clippy -p ck-server -p cooker --all-targets --locked --offline -- -D warnings` | Exit 0. |

The Flow assertion reads store statistics after the HTTP status head, but the finalizer calls `lease.complete` after opening the settlement gate. Isolated check: restored only `flow.rs` and `observability/mod.rs` from `fd873cf` in the scratch source; ran `/var/tmp/netless timeout 450 taskset -c 0-3 bash /var/tmp/observability-integ-work/run-flow-base.sh`, which repeats `timeout 280 cargo test -p ck-server --lib --locked --offline flow::tests::`. Base runs 1–3 passed (17 each), run 4 hit the exact same assertion and values; the script restored both files. No production gate or race workaround in this checkpoint.

`git diff --check` and `git diff --cached --quiet` passed; nothing staged. The candidate `Cargo.lock` is unchanged; parsing the lockfiles found all 256 external `(package, version, source)` entries already in `546ca49d` (178 baseline external entries absent in the smaller tree).

## Independent-source ablations

Scratch source `/var/tmp/observability-integ-work/abl-source` copied tracked and in-scope untracked source plus actual ignored `ui/dist`; `CARGO_TARGET_DIR=/var/tmp/observability-abl-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm`, no candidate build output shared. Clean scratch control: `/var/tmp/netless timeout 1100 taskset -c 0-3 cargo test -p cooker --test slice_route --locked --offline anthropic::` → 3 passed (`abl-control.log`). `/var/tmp/netless timeout 600 taskset -c 0-3 bash /var/tmp/observability-integ-work/run-abl.sh` made one replacement per case, ran `timeout 240 cargo test -p cooker --test slice_route --locked --offline <one relevant test>` and restored each file before the next case. Every mutation compiled then failed exactly one test (exit 101). Restored scratch re-run of `anthropic::` passed all 3 (`abl-restored.log`).

| Log suffix `abl-*.log` | Mutated behavior | Failing proof |
| --- | --- | --- |
| `publish` | Skip ordinary successful attempt enqueue | 0 records instead of 1 |
| `charge` | Settle 16 rather than the canonical debit | Balance never reaches 83 |
| `headers` | Discard the successful upstream headers before queue serialization | No response `Content-Type` |
| `failed` | Skip failed attempt enqueue | 1 record instead of 2 |
| `unreported` | Serialize an omitted total as zero | Unreported `total_tokens` present |
| `zero` | Omit an explicitly reported zero total | Reported `total_tokens` missing |
| `breakdown` | Treat inclusive input as entirely uncached | 10 uncached instead of 5 |
| `dimension` | Drop dimensions on success | Audio dimension missing |
| `target` | Export public alias as actual target | `fast` instead of `up-a/model-a` |
| `control-key` | Export the raw caller key rather than its ref | Wrong `api_key` value |
| `origin` | Bypass the existing cookie origin guard | 200 instead of 403 |

## Remaining integration and review

`OBS-1`–`OBS-3` in `integration-obligations.md` track the single final request log, baseline capture/spool and error-event behavior, RESP wired on the listener with the same queue, legacy privileged export/golden wire and remaining route metadata. In particular, no wire proof here for named scopes on later routes, cache/TTFT metadata, or native continuation/WS references. No full-workspace, performance, or release gate run; independent High-risk review and replay on the eventual combined tree remain required.
