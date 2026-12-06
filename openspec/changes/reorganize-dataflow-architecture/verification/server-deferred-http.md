# xAI deferred Chat HTTP verification (PA-1 / P2C-5)

Candidate in `/var/tmp/cnx-deferred-http` based on `3799d1f4eda873a33dcab5061ed1953a0ae78169`; compatible behavior sourced from `546ca49d`. This record is for the candidate, not independent review or final-tree acceptance.

## Implementation and source deltas

- `routes::api` mounts the `546ca49d crates/ck-server/src/routes.rs` GET path under the existing client-key route layer. `flow::deferred_chat_poll` is the small adaptation of `546ca49d crates/ck-server/src/inference/xai_deferred.rs::retrieve`: same trimmed path ID, same authenticated `Executors::chat_binding` lookup and miss envelope, now calls shared `handle` rather than constructing a legacy dispatch request.
- `flow::handle` retains early request-ID/quota admission and request-body decoding. It detects literal `deferred:true` only on decoded Chat POSTs; the selected branch keeps original input for the executor's payload rules. GET passes only the synthetic canonical poll input from the trimmed path ID and ledger binding. As in the baseline, an authenticated lookup miss is answered before inference admission.
- `flow::dispatch`, `Run::current`, `Run::attempts`, `Run::models` and `build_candidates` adapt the baseline `dispatch.rs` forced provider, pinned selection and no-retry behavior: deferred create resolves only xAI, independent of ordinary Chat's load-balancer route. Poll candidates use the stored credential ID and upstream model, not the latest alias table. The existing live store/selector checks still gate the actual send. Re-selection on a stale, **unsent** pick remains allowed; a provider/producer error stops deferred execution rather than being retried or failed over, even when a configured error action says `continue`.
- `flow::client::Protocol` selects the existing `Operation::Media` create/retrieve contract operations, `chat::request::deferred::Ingress` and `chat::deferred_response`. `Finalizer::run` passes the already validated `Started.status` beside its existing headers. `Delivery::first` retains only deferred egress chunks until validated `Done` and the existing settlement gate; this also allows a successful empty body. `Run::attempt` preserves baseline 202/200 selection and does not pass through upstream headers on deferred responses; `Delivery::respond` uses an empty HTTP body for the validated pending terminal. No raw response bypass, new executor loop, new accounting sink or provider/translate source changes. Existing job-ledger and Finalizer logic remain the sole usage publishers/settlers. Deferred buffering keeps validated egress chunks, with the existing provider response cap (50 MiB), and does not join or reparse them in the HTTP handler.
- HTTP tests use the cooker binary through the existing listener harness, private on-disk `cooker.db` and `quota.json`, and simulated xAI and ordinary upstreams. The accepted, completed and unreported bodies are reused verbatim from `crates/ck-translate/tests/exec_xai_deferred.rs` (fixtures for `546ca49d` behavior). The only shared test reader change recognizes a lengthless HTTP/1.1 GET as having no request body, so the mock can answer without waiting for EOF. No credentials or default provider hosts are contacted.

## Fail-first and behavioral proof

The fail-first command was `TMPDIR=/dev/shm CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/deferred-http-target /var/tmp/netless timeout 540 taskset -c 0-3 cargo test -p cooker --test slice_route --locked --offline deferred_chat_http` on base code with the initial two real HTTP regressions. Built and ran them; **0 passed, 2 failed** (`/var/tmp/deferred-http-work/red.log`). Both received ordinary Chat 200; the expected acceptance entity and sent-create error were absent. The first wired run found a test harness wait on lengthless GET, fixed only in the shared test reader. A later body-check fixture had incorrectly expected valid JSON mislabeled zstd to fail; changed to malformed input to respect the baseline valid-JSON fallback. An intermediate `Delivery::first(bool)` broke existing server-test calls; the final code keeps the original signature and reads the deferred mode from the egress. A load-balancer probe using a raw model name not exposed by the provider failed config import; the final fixture uses the documented `ordinary/*` target. These intermediate failures are not counted as behavior mutations.

Final HTTP coverage (four deferred tests): exact 200 create entity including whitespace and its nonbillable usage; authenticated miss and cross-caller 404 with the identical legacy body and no call; invalid client key rejected; exact empty 202 with JSON content type; unreported completed 200 with unchanged body and no debit; two overlapping completed GETs plus another sequential GET each return unchanged bytes containing usage while charging 5 tokens once (quota 100 → 95). Requests use the same xAI bearer and encoded job ID. A SQLite-backed management publish remaps the stored model as an alias, then deletes the bound credential: the former still polls the original model, the latter does not send or fall back to the spare xAI account. Shared body decode and in-memory quota refusal are exercised with malformed zstd and a balance exhausted by the completed poll. `false` and string `"true"` use ordinary Chat via its overlapping load-balancer, with ordinary usage debits (95 → 81). A sent HTTP 500 and a malformed success entity do not send to the alternate account or charge, including with `request-scoped-errors: continue` for the 500. Explicit shutdown checks the durable final balances.

## Quality commands and isolated mutations

Each command below uses `TMPDIR=/dev/shm CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/deferred-http-target /var/tmp/netless timeout 420 taskset -c 0-3` as the prefix. Genuine ignored dashboard assets were copied from `/var/tmp/cnx-product/ui/dist`; no tracked assets or dependency versions changed. Exact logs are in `/var/tmp/deferred-http-work/`.

| Command after prefix | Outcome |
| --- | --- |
| `cargo test -p cooker --test slice_route --test slice_chat --test quota_cli --locked --offline` | pass: 63 route + 28 Chat + 7 quota CLI, 0 failed/ignored (`check-http.log`) |
| `cargo test -p ck-server --lib --locked --offline` | pass: 325, 0 failed/ignored (`check-server.log`) |
| `cargo test -p ck-translate --test exec_xai_deferred --locked --offline` | pass: 5, 0 failed/ignored (`check-provider.log`) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | pass (`check-clippy.log`) |
| `cargo fmt --all -- --check` | pass (`check-fmt.log`) |
| `sh tools/check-crate-deps.sh` | pass: `crate dependency directions hold` (`check-deps.log`) |

Mutation reproduction: `python3 /var/tmp/deferred-http-work/mutate.py` from a restored scratch tree with an independent `/var/tmp/deferred-http-abl` source and `/var/tmp/deferred-http-abl-target` cache. The script runs controls and one source mutation at a time, restores the file in `finally`, and executes `TMPDIR=/dev/shm CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/deferred-http-abl-target /var/tmp/netless timeout 480 taskset -c 0-3 cargo test -p cooker --test slice_route --locked --offline <test filter>` for each. See `abl-summary.txt` and `abl-<id>.log`. The initial A4 and A9 mutations were behaviorally masked by the provider's pre-send fence and default stop policy; the final fixtures deliberately use the competing load-balancer and scoped `continue` rule respectively.

The unmodified and restored controls each passed all four deferred HTTP tests. All 12 mutations below compiled and failed one real HTTP/SQLite/quota test with exit 101 (no compile-only kills). Before and after, the isolated controls matched all six changed Rust paths byte-for-byte. The A11 mutation changes the reused provider ledger only in the scratch copy.

| ID | Isolated source mutation | Failure on the public route |
| --- | --- | --- |
| A1 | Move the GET route | Bare 404 rather than the exact deferred miss envelope |
| A2 | Use truthy `.bool()` instead of literal JSON `true` | String `"true"` produced deferred refusal (400), not ordinary Chat (200) |
| A3 | Discard the caller principal in the ledger scope | Foreign authenticated caller received 202 instead of 404 |
| A4 | Dispatch deferred create through ordinary registry/LB | Ordinary destination refused the create with 400 instead of xAI acceptance |
| A5 | Re-resolve a poll's stored model as a live alias | After management publication the bound poll returned 404 rather than 200 |
| A6 | Pick the other xAI credential instead of the pinned ID | Executor refused the wrong credential with 404, rather than completing the poll |
| A7 | Rewrite the pending status to 200 | Pending body remained empty, but its status was wrong |
| A8 | Refuse a successful terminal without bytes | Pending 202 became 500 `empty_stream` |
| A9 | Let a sent error follow normal retry/failover policy | Configured `continue` replaced the first xAI 500 with a 502 from the alternate path |
| A10 | Route poll through `ChatDeferredCreate` | Poll was refused as the wrong schema (400) instead of pending 202 |
| A11 | Never mark the job's reported usage charged | Concurrent completion failed to reach the expected durable 95-token balance |
| A12 | Use open rather than scoped admission on GET | Completed GET no longer debited the control key, so a later exhausted-key request decoded its malformed body (400) instead of early 429 |

The three targeted test logs contain no "network is unreachable"/name-resolution failure. `git diff --check` passed and the staging index is unchanged.

## Shared-file handoff and limits

Parent owns the merge of `flow.rs`, `flow/client.rs`, `routes.rs` and the shared HTTP test registration. Preserve the admitted snapshot, live credential recheck, existing response publication and ordinary streaming branches, and the settlement gate when reconciling concurrent work. Preserve both proof links in `integration-obligations.md` (PA-1 and P2C-5); do not mark full OpenSpec tasks complete from this candidate. Re-run the focused HTTP/codec and shared Flow checks after integration, with independent review. Full workspace/baseline differential, Docker/UI/performance gates and other route/continuation work are outside this proof. The fixture tests published credential replacement/removal between requests, not a forced race in the shared selection-to-dispatch window; that live guard is unchanged. No staging, commit, release or deployment.
