# Native endpoint discovery on the combined diagnostic build

Base `9a0c252c90c68c1b676d92726811a065acfb553d`. The source change from `3799d1f..b31a8ff` infers whether an OpenAI-compatible target accepts the Responses wire protocol. It does not implement native continuation bindings. Authority: `continuation-design.md` §4–5, `design.md` decisions and RHTTP-1. The original candidate red, loopback tests and 21 isolated mutations are documented at `b31a8ff` in `verification/native-http-wire.md`; no High-risk approval exists.

The Flow conflict combines the second-send live credential fence with the existing socket `start_turn` dispatch in the same finalizer. The test mock conflict keeps both truncated JSON and held audio. The first combined Responses run passed 21 and failed 2 (`native-shared-responses.log`): one fixture wrote a duplicate `management` section; the other answered a native Responses path with a Chat envelope. Reused the existing manager key and made the count test script the explicit endpoint-absence response before the original Chat fixture. The resulting test checks the complete two-path initial generation and proves neither count request causes another compatibility send. No production error handling was relaxed.

With `CARGO_TARGET_DIR=/var/tmp/cnx-diagnostic-next-target CARGO_BUILD_JOBS=1 TMPDIR=/dev/shm` and the ordinary-UID `/var/tmp/netless timeout … taskset -c 0-3` wrapper:

- `cargo test --locked --offline -p cooker --test slice_route responses:: -- --test-threads=1`: 23 passed, including the held live credential rotation and count history case (`native-shared-responses-v2.log`).
- `cargo test --locked --offline -p cooker --test slice_route --test slice_chat --test quota_cli -- --test-threads=2`: 109 route, 28 Chat and 7 quota CLI tests passed (`native-combined-tests.log`).
- `cargo test --locked --offline -p ck-translate --test exec_openai_compat --test exec_openai_compat_echo -- --test-threads=2`: 16 and 6 passed (`native-combined-provider.log`).
- `cargo fmt --all --check`, `tools/check-crate-deps.sh` and `git diff --cached --check` passed. Manifest and lockfile unchanged. Exact tested delta: `/var/tmp/cnx-diagnostic-next-evidence/native-combined.patch`, verified against its checksum and the index.

The shared tree is a reproducible diagnostic input only. Native storage policy, scoped binding and eviction, probe cooldown, targeted repair, xAI HTTP native references, strict lint of the combined delta and independent High-risk review remain open. Do not mark RHTTP-1 or tasks 8.2/8.3 complete.
