## Review

**APPROVE PLAN** — `plan-v2.md` resolves findings 1–3 for candidate `7147b9579cde3466be97fd693d9de8f802f00a55`. Isolated implementation can start.

1. **Placement and shutdown (§1).** The scanner starts once in shared local `serve`, after credential provenance is installed and bind, TLS setup and `local_addr()` succeed, but before listening is announced (`crates/cooker/src/lib.rs:289–322`). Listener stop closes admission and stops the scanner without aborting admitted work; final shutdown waits for tracked refreshes before closing persistence (`crates/ck-server/src/runtime/state.rs:194–225`).
2. **Queued versus admitted grants (§2).** A queued job carries its frozen `(id, revision, registration, credential_version)`. The plan requires revalidation under the preparation lock and after document recovery, **before** exchange. A stale job releases only its own reservation; it cannot spend a replacement’s grant or clear its 401. Due and qualifying 401 work remain distinct, neither management-forced. Once a grant is obtained, the existing save-before-admission and partition checks remain in force (`runtime/credential_store/refresh.rs:39–110,145–195,459–520`; `runtime/credential_store.rs:1117–1152,1253–1276`).
3. **Proof (§3).** The planned tests distinguish a deadline crossed without an event from a 401 on a not-due credential, and a prevented stale exchange from a rejected commit. The successful loopback test requires one exchange for the revision, no new admission after stop, shutdown blocked at persistence, and a fresh process able to use the rotated credential from the published private SQLite alone. The idle `perf` gate is explicit.

`observations.jsonl:1–2` records **three refused CONNECT attempts**: baseline/candidate idle `1/0`, explicit refresh `1/1`. That evidence establishes an attempted refresh, not successful rotation or persistence.

No issues found. No commands or tests were run. This is a pre-code plan decision only, not implementation or adoption approval.
