# REQUIREMENTS.md: numbers, gates and exceptions

This file decides cooker's commands, numbers, gates and exceptions. Rules live in `AGENTS.md`, `.github/AGENTS.md` and `crates/AGENTS.md`. The dashboard's are in its own repository, `prep-cook/gnocchi`.
The checker reads files and runs no gates. Write commands in backticks and escape cell-internal pipes as `\|`.

## Rule files

List every project `AGENTS.md`. Checked files supply `###` groups and tagged rules; unchecked files need a reason. The checker skips `.git`, `node_modules`, `vendor`, `third_party` and hidden directories other than `.github`.

| File | Checked | Note |
| --- | --- | --- |
| AGENTS.md | yes | Repository-wide rules; CLAUDE.md imports this file |
| .github/AGENTS.md | yes | CI rules; .github/CLAUDE.md imports this file |
| crates/AGENTS.md | yes | Backend rules; crates/CLAUDE.md imports this file |

## Commands

One row per tier. Run commands with the setup and isolation defined in the named workflows. Set PR_TITLE to the proposed PR title before the title check. The requirements check and its self-tests are the `requirements` stage, which the `requirements` job builds on every run and the `check` stage includes, so their failure fails `ci-ok`.
Measure three runs on the build host with date and load before setting a whole-tier limit with margin. Existing workflow timeouts remain in force.

| Tier | Command | Runs (where, when) | Wall-time limit | Baseline (date, host, load) |
| --- | --- | --- | --- | --- |
| Pre-commit | | No tier exists yet | | |
| Merge gate | `docker buildx build --target check .`; `docker buildx build --target test-report --build-arg SHARD=1 --build-arg SHARDS=2 --output type=local,dest=out1 .` and the same with `SHARD=2`, then `python3 .github/scripts/test-counts.py total out1/counts-1.json out2/counts-2.json`; `docker buildx build --target runtime --load -t cooker:ci .`; `docker run --rm cooker:ci --version`; `python3 -I .github/scripts/pr-title.py "$PR_TITLE"`; `python3 -m unittest discover -s .github/scripts -p 'test_ci_lanes*.py'`; `docker buildx build --target requirements .` | ci.yml selects lanes on PRs; all lanes on pushes to master, manual runs and ci:full reruns. The stage contents are in `Dockerfile`. Changes workflow runs fragments/title. The requirements stage (the check and its self-tests) runs on every run, including rule-only and documentation-only changes, and contributes to the `ci-ok` result. | | |
| Release | `git push origin vX.Y.Z`; after approval, `gh workflow run release.yml -f tag=vX.Y.Z` | The tag runs every CI lane, builds `runtime` natively for amd64 and arm64, checks the tag against `--version`, reports the image size, pushes the `candidate-X.Y.Z-<commit>` images and creates a draft release recording the candidate's digest. The manual run checks that the tag still points at that commit and that the image reports `X.Y.Z`, tags that digest `X.Y.Z` and `latest` and publishes the draft. Publishing follows root Rule priority. | | |

Before opening a PR, run on the final tree:

- `docker buildx build --target check .`
- `docker buildx build --target test .`
- `docker buildx build --target requirements .` when only rule or documentation files changed; the `check` stage includes it otherwise.
- After changes to anything running while the server is idle: there is no `perf` stage (see "Not yet enforced").

Stage commands and isolation are defined in `Dockerfile`; lanes and coverage in `.github/workflows/ci.yml` and `.github/AGENTS.md`.

## Numbers

Keep authoritative datasets in their existing source files. Blank baselines await build-host measurement.

| Item | Limit | Baseline (date, host, load) | Enforced by |
| --- | --- | --- | --- |
| Slowest test package | | cooker: 397.8 s of summed test time over 518 to 519 tests, median of CI runs on 2026-12-23 and 2026-12-24 (387.3, 397.8, 515.4 s); GitHub ubuntu-24.04 runners, both nextest shards, runner load not recorded; not a build-host figure | CI test logs; review |
| Source file size, p90 of this repository (pass bar) | Review pass bar, not a gate: a change that moves a file above the measured p90 explains why it stays whole (REVIEW.md, Pass bar); Rust files also have the 600-line cap below | 534 lines, nearest rank over 1287 Rust files; 2 files excluded as generated (2026-12-25; a line count, so host and load do not apply). The earlier code base measured 1467 lines on 2026-11-14 | Measure physical lines in crates/*/src/**/*.rs; exclude tests/, testdata/, fixtures/ and generated files; include inline Rust tests; review |
| Rust file length | 600 physical lines per *.rs file outside vendor/, including tests; files marked `@generated` are exempt. Files over the cap on 2026-11-14 are held at their size in tools/rust-size-ratchet.txt and may only shrink (Exceptions) | 168 files over the cap; largest crates/ck-server/src/runtime/state.rs, 9215 lines (2026-11-14; a line count, so host and load do not apply) | tools/check-rust-size.py in the Dockerfile rust-size stage |
| Rust function length | 80 lines from the `fn` line through its closing brace, test functions included; closures count toward their function. Functions over the cap on 2026-11-14 are held in tools/rust-size-ratchet.txt and may only shrink (Exceptions) | 459 functions over the cap; largest crates/cooker/src/main.rs::tests::online_builtin_flows_wait_for_durable_save_and_preserve_source_fences, 722 lines (2026-11-14; a line count, so host and load do not apply); that test is now `online_builtin_flows_wait_for_durable_save_and_preserve_source_fences` in crates/cooker/src/main_tests/mod.rs | tools/check-rust-size.py in the Dockerfile rust-size stage |
| Wait timeout before a stuck step is recorded and left | | | Agent; decision 13 |
| Context handoff limit (share of the model's window) | | | Orchestrator; decision 13 |
| Status check interval while several jobs run | | | Orchestrator; decision 13 |
| Commit subject length | 72 characters; source: CONTRIBUTING.md, Commits and pull request titles | A setting, not measured | .github/scripts/pr-title.py checks PR titles; commit hook absent |
| Linux release sizes | Binary 52000000 B; text 35000000 B; rodata 11000000 B; zero tolerance; source: bench/budgets.txt size.x86_64-unknown-linux-gnu | | bench/gate.sh size |
| Duplicate linked crate versions | 12 crates, zero tolerance; source: bench/budgets.txt deps.x86_64-unknown-linux-gnu.duplicate_crates | | bench/gate.sh size |
| Linux idle | With 1 and 2000 credentials: 3 wakeups, 1 CPU tick, 6 threads; RSS 33500 and 85800 KB with 10% tolerance, measured in the Dockerfile perf stage; source: bench/budgets.txt idle.linux | | bench/gate.sh idle |
| Field-mix soak peak | 173072 KB with 20% tolerance; source: bench/budgets.txt soak.field.peak_hwm_kb | | bench/soak.sh |
| Request heap budgets | Per-route peak bytes, allocations and held bytes with keyed tolerances in bench/budgets.txt alloc.* | | crates/ck-server/tests/alloc_budget.rs, ignored in CI: `CARGO_PROFILE_TEST_OPT_LEVEL=1 tools/netless.sh cargo test -p ck-server --test alloc_budget -- --ignored` by hand |
| Upstream stream deadlines per attempt | Before headers 600 s; idle between upstream chunks 300 s; total 3600 s; integers > 0; before output the attempt fails over without cooling the credential, after output the client gets the protocol error event; old execute arm and live sessions excluded | Owner ruling 2026-11-15 (adopt 2, bifrost reference); defaults chosen in the implementing change | `requests.upstream-timeouts` in crates/ck-config/src; the timeout cases in crates/ck-translate/tests/exec_xai_deferred.rs, crates/ck-translate/tests/exec_aistudio/relay_usage.rs and crates/cooker/tests/par_stream/media.rs |
| Dashboard session lifetime | Default session 7 days; remember-this-device 30 days | Owner setting, 2026-11-13 | The values are `SHORT` and `LONG` in crates/ck-server/src/management/api/session.rs, checked by review; the tests in that file cover only that a session ends when its time is over |

Historical source evidence: `bench/budgets.txt` records dated compiler/runner measurements and tolerances. Dates, hosts and load are stated only where recorded.

## Deploy-only stream settings

`ck_stream::Config` implements this configuration contract, and `cooker` opens the store with it. All seven values are read and validated at startup. Every change requires a restart. Configured overrides remain supported within the validation and owner ceilings. Schema declarations must mark these values deploy-only; runtime configuration publication must not hot-apply them.

| Setting | Classification | Contract reference |
| --- | --- | --- |
| `stream.pool_directory` | Deploy-only; restart required | Private directory and file lifecycle |
| `stream.pool_bytes` | Deploy-only; restart required | Startup tmpfs/cgroup caps and total ceiling |
| `stream.startup_reserve_bytes` | Deploy-only; restart required | Prebacked warm frames within the pool cap, preserved by decay |
| `stream.max_frames` | Deploy-only; restart required | Derived capped-pool default and combined exchange quota |
| `stream.max_event_bytes` | Deploy-only; restart required | Provisional event limit and startup validation |
| `stream.max_metadata_bytes` | Deploy-only; restart required | Metadata limit (8 MiB default, owner number) and checked capacity validation |
| `stream.cache_ttl` | Deploy-only; restart required | Last-read expiry |

These values need no live-editable admin page or page exception under `crates/AGENTS.md`, Admin panel. Later hot-change support must include its admin page in the same change. Owner-approved codec/pipeline tolerances allow at most 5% regression per pipeline metric and 0% for memory/storage (2026-11-14 morning, option B); codec CPU and allocation-count rows are reported against absolute per-event budgets instead (2026-11-15). They do not change the existing budgets above or the storage gate in `bench/stream/`.

## Deploy-only realtime settings

Read and validated at startup; every change requires a restart. Defaults come from established gateways and libraries (Settled 58).

| Setting | Default | Classification | Source of the default |
| --- | --- | --- | --- |
| `realtime.ping-interval-seconds` | 30 | Deploy-only; restart required | Half the read deadline, following SignalR's recommended 2:1 timeout-to-keepalive ratio; below the 60 s idle timeouts of nginx and AWS ALB |
| `realtime.read-timeout-seconds` | 60 | Deploy-only; restart required | gorilla/websocket pongWait 60 s; nginx WebSocket proxying 60 s (proxy_read_timeout); AWS ALB idle timeout 60 s |
| `realtime.write-timeout-seconds` | 10 | Deploy-only; restart required | gorilla/websocket writeWait 10 s |
| `realtime.max-sockets-per-key` | 0 (no limit) | Deploy-only; restart required | nginx limit_conn applies only when configured; same convention as codex.live-media-relay.max-sessions |

## Enforcement

Names exactly match `###` headings and tags. Gate commands cover existing mechanical checks; Review criterion names the exact `REVIEW.md` section for judgment. Missing required gates remain blank and dated under "Not yet enforced".

| Rule group | Gate command | Review criterion | Does not apply because |
| --- | --- | --- | --- |
| AGENTS.md: Change risk | | `REVIEW.md`, "Scope" | |
| AGENTS.md: Workflow | | `REVIEW.md`, "Scope", "Pass bar" and "Report" | |
| AGENTS.md: When unsure | | `REVIEW.md`, "Rule priority" and "Scope" | |
| AGENTS.md: Waiting | | `REVIEW.md`, "Every finding has evidence"; check execution records against the configured settings | |
| AGENTS.md: Reporting | | `REVIEW.md`, "Every finding has evidence" and "Report" | |
| AGENTS.md: Code quality | `cargo fmt --all --check`; `cargo clippy --workspace --all-targets --locked -- -D warnings`; `python3 -I tools/check-rust-size.py` | `REVIEW.md`, Pass bar; checks cover formatting, lints and Rust file and function length, not all design judgment | |
| AGENTS.md: Impact and edge cases | | `REVIEW.md`, "Scope" and "Checking against the rules" | |
| AGENTS.md: Secrets | | `REVIEW.md`, "Checking against the rules" and "Review guidelines" | |
| AGENTS.md: Performance baseline | | `REVIEW.md`, "Every finding has evidence"; compare same-host measurements | |
| AGENTS.md: Tests (if present) | `cargo nextest run --workspace --locked` | `REVIEW.md`, Every finding has evidence; failing-without-fix and ablation proof remain manual | |
| AGENTS.md: Merging | | `REVIEW.md`, "Before you start" and "CI, docs and commits"; check required statuses, review and approvals | |
| AGENTS.md: Model usage | | `REVIEW.md`, "Before you start" | |
| AGENTS.md: Documentation | `python3 -I tools/changelog.py check`; `python3 -I tools/third-party-notices.py --check` | `REVIEW.md`, CI, docs and commits; prose and all generated files need review | |
| AGENTS.md: Writing (docs, comments, reports, PR and issue text) | | `REVIEW.md`, "Pass bar" and "CI, docs and commits" | |
| AGENTS.md: Commits and pull requests | `python3 -I .github/scripts/pr-title.py "$PR_TITLE"` | `REVIEW.md`, CI, docs and commits; signing/body/scope remain review | |
| AGENTS.md: Frontend–backend mapping (when both exist) | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules; `the_server_has_every_route_the_dashboard_calls` in crates/ck-server/src/dashboard_tests.rs asks the server for every route in the embedded dashboard's table; error notification mapping and origin boundary are reviewed in the dashboard's repository | |
| .github/AGENTS.md: Tiers, jobs and gates | `python3 -m unittest discover -s .github/scripts -p 'test_ci_lanes*.py'`; `actionlint` | `REVIEW.md`, "CI, docs and commits" | |
| crates/AGENTS.md: APIs and modularity | `cargo clippy --workspace --all-targets --locked -- -D warnings` | `REVIEW.md`, Review guidelines; Go case-method bans gated, passthrough and boundaries reviewed | |
| crates/AGENTS.md: Compatibility | | `REVIEW.md`, "Checking against the rules" and "Review guidelines" | |
| crates/AGENTS.md: Logging | | `REVIEW.md`, "Review guidelines" | |
| crates/AGENTS.md: Security (if present) | | `REVIEW.md`, "Checking against the rules" | |
| crates/AGENTS.md#authz | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules; `every_route_checks_authorization_or_is_marked_public` in crates/ck-server/src/authz_tests.rs asks every served route without a credential; whether a `public` reason holds remains review | |
| crates/AGENTS.md#sensitive-values | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules, Sensitive data; `management::tests::sensitive_values` plants each format in each covered write path; a new free-text field or path needs a row there | |
| crates/AGENTS.md#management-cross-site | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules; crates/ck-server/src/management/tests/cross_site.rs sends every origin and host through the served router and counts failures; the real-browser proof, cross-site-check.mjs in the dashboard's repository, is run by hand | |
| crates/AGENTS.md: Money and state (if present) | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules; the two tagged money rules have their own rows | |
| crates/AGENTS.md#money-idempotent | `cargo nextest run --workspace --locked` | `REVIEW.md`, Checking against the rules; quota debits are the only charge (owner, 2026-12-24: 「額度扣除算扣費，用現有測試當依據」): `a_scope_settles_once`, `each_attempt_scope_settles_once`, `cumulative_snapshots_charge_only_the_last` and `concurrent_settlement_loses_no_update_and_never_underflows` in crates/ck-quota/tests/quota.rs; a new caller of `Quota::settle` remains review | |
| crates/AGENTS.md#ledger | | | Not applicable: cooker keeps token balances and no ledger (owner, 2026-12-24: 「帳本標成不適用」) |
| crates/AGENTS.md: Background work (if present) | | `REVIEW.md`, Review guidelines; lifecycle/shutdown proof remains review | |
| crates/AGENTS.md: Operations (if present) | | `REVIEW.md`, "Checking against the rules" and "CI, docs and commits"; inspect approval and restore evidence | |
| crates/AGENTS.md: Admin panel (if present) | | | |
| crates/AGENTS.md: Performance | `cargo nextest run --workspace --locked` | `REVIEW.md`, Review guidelines; linear preparation and prompt-cache live proof remain review | |
| crates/AGENTS.md: Verification | `cargo nextest run --workspace --locked` | `REVIEW.md`, Every finding has evidence and Review guidelines; isolation follows ci.yml setup | |
| crates/AGENTS.md: Cargo workspace layout | `python3 -I tools/check-crate-deps.py` | `REVIEW.md`, Review guidelines; naming, test placement and `lib.rs` headers reviewed | |
| crates/AGENTS.md: Management API contract | | `REVIEW.md`, "Checking against the rules"; mechanical coverage under Management response schemas | |
| crates/AGENTS.md: OpenAPI drift | `cargo nextest run --workspace --locked` | `REVIEW.md`, "Checking against the rules" | |
| crates/AGENTS.md: Management response schemas | `cargo nextest run --workspace --locked` | `REVIEW.md`, "Checking against the rules"; crates/ck-server/src/management/api/v0/tests/contract.rs holds every operation of api/openapi.json and api/examples.json to real answers | |
| crates/AGENTS.md: Management API version | `cargo nextest run --workspace --locked`; `python3 -I tools/dashboard.py`; `python3 -I tools/changelog.py check` | `REVIEW.md`, "Checking against the rules"; crates/ck-server/src/management/api/v0/version_tests.rs proves the headers, the 406 before a change and `GET /admin`; with a pull request's two revisions, tools/changelog.py requires a higher N and a fragment when `api/openapi.json` changes; tools/dashboard.py refuses a dashboard built for another N | |
| crates/AGENTS.md: Management error catalog | `cargo nextest run --workspace --locked` | `REVIEW.md`, "Checking against the rules"; admin/codes.rs tests keep the codes registered and their names stable, and crates/ck-server/src/management/tests/admin_errors.rs requires the `errors` array through the router on an answer of every code but `invalid_credential_target`; crates/ck-server/src/management/api/v0/tests.rs does it for the codes of `/admin/v0` | |
| crates/AGENTS.md: Dashboard artifact integrity | `python3 -I tools/dashboard.py`; `python3 -I -m unittest discover -s tools -p 'test_*.py'` | `REVIEW.md`, "CI, docs and commits"; every Dockerfile stage that builds with the dashboard takes it from the `dashboard` stage and sets CK_DASHBOARD_REQUIRED=1 | |

## Exceptions

Backend endpoints with no frontend caller:

| Endpoint | Caller | Reason |
| --- | --- | --- |
| Rows in `tools/api-allowlist.json` of `prep-cook/gnocchi` | Per-row CLI, provider callback, other admin client or equivalent dashboard operation | The authoritative method/path/reason list consumed by check-api; migrate its entries with their routes. |

Intentional designs that look like defects:

| What | Why | Owner ruling (date, quote) |
| --- | --- | --- |
| Compatibility: cooker keeps no backward compatibility in any surface (config, database, CLI, environment, routes, responses, paths, crate names); the management API starts at EXPERIMENTAL `/admin/v0` | It is a full rewrite of an existing project. Valid until an owner sets a compatibility policy, for example at v1. | An owner, 2026-11-13: 「API 要不直接从 v0 开始计，不要向后兼容」; 「完全不需要考虑任何向后兼容性，我们是基于一个现有项目的完整重写」 |
| An Anthropic request the Claude OAuth cloak or Claude Code identity shapes goes upstream as prepared from the client's own bytes | The cloak's detection reads the client's member order and `cch` signs the body built from those bytes; re-encoding would change the identity, session and fingerprint | An owner, 2026-11-16: 「別的按建議」, adopting option (a): 「在契約加一條 G5：把客戶端的原始位元組傳進執行器，只有 cloak 原樣送出，作為唯一的直通例外」 |
| Antigravity answers `/responses/compact` from a local summary turn, and its executor runs CLIProxyAPI's translators on the client protocol's own encoding | The owners use CLIProxyAPI's Antigravity behaviour as the reference; the gateway otherwise runs only a native compact (Settled 68-70) | An owner, 2026-11-15 23:30: 「可以参考 CPA gemini的」「我不用gemini」「你抄一下把」 |
| Live-session messages (Realtime, Live, WebRTC), media and control alike, are forwarded as received; only a metadata projection enters the internal stream, and client-to-upstream messages are validated before forwarding | No gateway component consumes media bytes, and the sessions are provider-locked and same-protocol, so conversion would add latency, copies and storage for nothing; resume is meaningless because session state depends on what the user heard | An owner (xz-dev), 2026-11-15: 「如果是实时传输优化（比如 Realtime 或者 WebRTC 这种根本不存在需要保存数据进行断线重连而是每次都发送的新的数据）那么我们不需要 SSE 保存数据，只需要借用 SSE 数据管线传输元数据而非还有数据本身，避免破坏延迟和增加无意义的数据转换和传输」 |
| Anthropic Messages and token counting accept bodies up to 128 MB while other client routes keep 64 MiB | Anthropic's documented request ceiling is 128 MB; a smaller `server.max-request-body-bytes` still applies | 2026-11-16, 「F14 提高 TUI 不遮蔽 按建議」 (`docs/OPEN-QUESTIONS.md`, Settled 66) |
| The Claude relay collects the body of a non-streaming cloaked generation, bounded by the exchange's stream quota | Restoring its tool aliases and reading its message ID need the whole JSON, and the upstream request must stay the old route's byte for byte, so the upstream cannot be asked to stream | An owner, 2026-11-16: 「ok 合理，就按照它说的」, adopting Q20 option (a): 「例外允許 Claude 轉接收集有大小上限的 body，只限偽裝的非串流請求」 |
| Rust files and functions listed in tools/rust-size-ratchet.txt exceed the 600-line file and 80-line function caps | New and rewritten code meets the caps; existing items are refactored case by case later, and each entry may only go down (tools/check-rust-size.py `--update` lowers or removes, never adds or raises) | An owner, 2026-11-14: 「会不会太严厉需要的就做吧」 |
| A stream pool change merges against master's pool rather than the heap comparator: `bench/stream/gate.py` reports pool-against-heap losses without failing, and a storage-gate row still worse than master merges only after an owner accepts it with its numbers | Heap buffering is a benchmark-only comparator that production never ships (decision 38 forbids a heap fallback); master's pool is the shipped baseline a change can regress. This relaxes the G9 heap bar | 2026-11-17, decision 80, xz-dev: 「尽可能优化到 master 的水平」, then 「以 master 为准并记入 Settled」 |
| Concurrent-stream wall time with 16,384-byte frames is 2-5% above master's pool (rows concurrent-256 and concurrent-1024 of `bench/stream/`) | The same rows' TTFB p99 is 38-39% lower; an owner accepted the measured residual under decision 80, and closing it is deferred | 2026-11-18, decision 82, xz-dev: 「Accept, record follow-up in DEFERRED (Recommended)」 |

## Not yet enforced

Every incomplete Commands, Numbers or Enforcement row has one entry below. Due dates are calendar deadlines. Move a date later only with approval from an owner quoted in the commit body. Remove a deferral when its row is filled.

| Row | Current state | Plan | Due |
| --- | --- | --- | --- |
| Commands: Pre-commit | No hook/tier command | Add read-only changed-file checks; measure on build host before setting limit | 2027-01-31 |
| Commands: Merge gate | Lane commands and the requirements check run under `ci-ok`; tier baseline and limit unmeasured; `bench/gate.sh` runs by hand only (no perf stage) | Measure three same-host runs with load and set the limit | 2027-01-31 |
| Commands: Release | Tier baseline/limit and full release proof absent; `release.yml` runs on a release tag | Measure; add gate self-tests, reproducibility and deployment rehearsal | 2026-12-31 |
| Numbers: Slowest test package | Baseline from CI logs; no limit set and no build-host figure | Owner decides the limit; measure on the build host with cargo-nextest | 2027-01-31 |
| Numbers: Wait timeout before a stuck step is recorded and left | Owner setting absent | Resolve decision 13 | 2027-01-31 |
| Numbers: Context handoff limit (share of the model's window) | Owner setting absent | Resolve decision 13 | 2027-01-31 |
| Numbers: Status check interval while several jobs run | Owner setting absent | Resolve decision 13 | 2027-01-31 |
| Numbers: Linux release sizes | Existing gated ceilings; complete baseline pending; not gated in CI: `bench/gate.sh` and `bench/budgets.txt` run by hand, thresholds wait for an owner | Record date/host/load without raising limits | 2027-01-31 |
| Numbers: Duplicate linked crate versions | Existing gated ceiling; complete baseline pending; not gated in CI: `bench/gate.sh` and `bench/budgets.txt` run by hand, thresholds wait for an owner | Record dependency set and build context | 2027-01-31 |
| Numbers: Linux idle | Existing gated values; full baseline context pending; not gated in CI: `bench/gate.sh` and `bench/budgets.txt` run by hand, thresholds wait for an owner | Remeasure on build host; retain source tolerances | 2027-01-31 |
| Numbers: Field-mix soak peak | Existing gated value; full baseline context pending; not gated in CI: `bench/soak.sh` and `bench/budgets.txt` run by hand, thresholds wait for an owner | Record same-host soak evidence | 2027-01-31 |
| Numbers: Request heap budgets | Existing keyed budgets; full baseline context pending; not gated in CI: the `alloc_budget` test runs by hand with `--ignored`, lines it exceeds are printed and not asserted, thresholds wait for an owner | Record allocator workload and host/load | 2027-01-31 |
| Enforcement: crates/AGENTS.md#sensitive-values | Partial: no database constraint. SQLite adds a CHECK only by rebuilding the table, which is a new schema version and there are no upgrade steps; a text stored before the rule would then fail every later commit. | An owner decides whether the rule keeps the constraint | 2027-01-10 |
| Enforcement: crates/AGENTS.md: Admin panel (if present) | Runtime-setting/page mapping is manual; API-only classification awaits decision 12 | Resolve decision 12; compare runtime settings with the dashboard's pages and its `tools/api-allowlist.json` in a merge gate; plant an unmapped setting; meanwhile review under REVIEW.md, Checking against the rules | 2027-01-31 |
| Enforcement: crates/AGENTS.md: OpenAPI drift | Partial: `/admin/v0` is generated from the Rust types and checked for drift; the `/v8` and `/v0` routes are not in the document | Move each remaining route to `/admin/v0` with its operation declared | 2027-01-31 |
| Enforcement: crates/AGENTS.md: Management response schemas | Partial: every `/admin/v0` operation and status is checked; the `/v8` and `/v0` routes are not in the document | Move each remaining route with its cases, covering its envelopes/links, filters, preconditions, atomic failures and removed routes | 2027-01-31 |
| Enforcement: crates/AGENTS.md: Management API version | Partial: the Changes check runs on pull request events only, so two open pull requests can raise N to the same value and the second can merge unchecked | Require an up-to-date branch before a merge, or compare again on the push to the base branch | 2027-01-31 |
| Enforcement: crates/AGENTS.md: Background work (if present) | Partial: no idle gate in CI; `bench/gate.sh idle` runs by hand | Restore the idle gate; meanwhile review under REVIEW.md, Review guidelines | 2027-01-31 |
| Enforcement: crates/AGENTS.md: Performance | Partial: no size gate in CI (`bench/gate.sh size` runs by hand); tests are gated | Restore the size gate | 2027-01-31 |
