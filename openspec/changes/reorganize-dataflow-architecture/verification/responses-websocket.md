# Responses WebSocket verification on the combined diagnostic input

Base `200d3c98d60d85871526901ab9858b2a71544f7c`, the frozen v4 diagnostic assembly. Authority: `546ca49d` `crates/ck-server/src/realtime/{websocket,websocket_requests,websocket_tests}.rs`, task 7.5 and RHTTP-2. This worktree is not the product.

The exact Sol resumption `fbae3fbf-8ef7-45fb-898f-19aef4f75fa8` timed out at 1,800 s with the adapter written but only compile progress saved. The parent completed a locked offline build using the retained target; `parent-build.log` records success. `/var/tmp/cnx-verification/ws-history-witness.py` then passed against this binary (`parent-history.log`) after returning 404 on the earlier product and passing on the fixed Rust baseline.

The parent extended the same real binary witness for both public and Codex aliases, with a private persisted quota. Two completed `store:false` turns had distinct IDs. The second upstream request contained the complete first turn plus new input. A foreign socket failed without sending upstream and neither resource was available through HTTP. There were exactly two actual 8-token generations. After shutdown the balance was 30 → 14, not a second debit from replay or the refused reference. Logs under `/var/tmp/ws-v4-evidence`: `parent-public-quota.log`, `parent-codex-quota.log`, `parent-artifacts.sha256`. The Codex alias test uses a compatible HTTP upstream; it does not cover Codex upstream WebSocket or a native increment.

Commands ran as the ordinary UID under `/var/tmp/netless timeout … taskset -c 0-3`, with `CARGO_TARGET_DIR=/var/tmp/ws-v4-target CARGO_BUILD_JOBS=1 TMPDIR=/dev/shm`, `cargo build --locked --offline -p cooker`, then `python3 -I …/ws-history-witness.py …/debug/cooker --quota` and the same with `--codex`. Only local fixture traffic was used.

The held-output probe passed on both fixed binaries (`baseline-held-close.log` and `candidate-held-close.log`): once a committed token reached the WebSocket, client close caused the HTTP upstream to observe cancellation, with only one send. `pin-close.log` proves the index only keeps the last unstored turn, rejects both a foreign socket and a foreign owner, hides it from HTTP resource operations, and drops a late publication after close. It is an index test, not a provider-network cancel trace.

`parent-shared-tests-v2.log`: 39 data-control library (before the added pin regression), 344 server library, 15 cooker library, 9 configuration CLI, 7 quota CLI and 97 HTTP tests passed. Scoped strict Clippy, formatting and dependency directions passed. The first suite invocation supplied Cargo's `--lib` selector twice and did not run any tests.

Still required: bounded waiting and exact frame/malformed/error/telemetry cases, scope and settlement ablations, Codex/xAI upstream turns and 426 fallback, High-risk review, and final whole-product verification. Do not mark task 7.5 complete from these binary cases.
