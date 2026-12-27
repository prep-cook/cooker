# crates/AGENTS.md: backend rules

The root `AGENTS.md` applies. Numbers, gates and exceptions live in root `REQUIREMENTS.md`.
Paths here are relative to the repository root.

## Backend

Current crate responsibilities:

- `crates/ck-stream`: shared mmap pool, positions, publication, reader leases and cache retention. No workspace dependencies or transport/provider work.
- `crates/ck-config`: the `config.yaml` layout, decoding and validation.
- `crates/ck-quota`: the token counts of client keys with a limit, and the quota algorithm.
- `crates/ck-data-control`: admission and the numbering of requests and attempts; it decides and drives no provider.
- `crates/ck-utils`: SQLite and file storage adapters.
- `crates/ck-provider`: protocol codecs, upstream adapters, provider normalization and normalized usage.
- `crates/ck-translate`: client-side protocol conversion, calling `ck-provider`.
- `crates/ck-model-catalog`: model catalog composition and presentation.
- `crates/ck-server`: axum routes, client auth, credential selection, runtime wiring, management API.
- `crates/cooker`: the binary; assembly, start and shutdown order.

A workspace reorganization updates this list in the same PR.

`ck-stream` owns storage and position-backed views; it owns no HTTP, credentials, provider dispatch or durable state. Client boundaries, scheduling, resume authorization and runtime-owned producers belong in `ck-server`; `cooker` remains bootstrap.

Add a dependency between crates only together with its actual use.

A request's finalizer holds the attempt's guards until the producer ends and usage settles once; a client that disconnects releases its reader and cancels the attempt, before the first byte too, and the usage reported so far is charged. Only a background response and a request that carries `X-Ck-Stream-Cursor` run to the end without their client. After a client leaves a Responses WebSocket mid-turn or interrupts its turn there, or an HTTP request of a key with a limit, the upstream is drained for up to 30 seconds so its reported usage is charged. Retained response history and native bindings are scoped by the SHA-256 of the client key's value, because ids are used again; open access shares one scope. Only a full-history send publishes a native reference, and one response keeps at most 8 targets.

### APIs and modularity

- Keep API abstractions and responsibility boundaries clear. URLs, paths, configuration, upstream fees, limits and rules are data rather than hardcoded policy. Keep endpoints working.
- Inside the router, every transport protocol is represented as one SSE event stream in an internal format that extends OpenAI Chat Completions chunks with extra attributes, carried in reserved `x_ck` JSON fields and named `event:` events under one versioned grammar. Unknown fields and events are kept and passed to egress. Convert to it only at ingress and from it only at egress, including for same-protocol requests; no raw-byte passthrough path. Two exceptions: an Anthropic request the Claude OAuth cloak or Claude Code identity shapes, which is prepared from the client's own bytes; and live-session messages (Realtime, Live, WebRTC), which are forwarded as received while only their metadata projection enters the stream. Internal stages process the unbounded stream incrementally and never wait for a complete body.
- The internal stream is stored in one process-owned mmap pool, never in heap buffers. Fixed-size frames hold the bytes; a position is a frame number and offset scoped by stream generation. Stages hold positions, not body copies or retained raw pointers. The pool is private to the process user and closes only after owned work and leases end. A document stream's response stays cached across completion and disconnect until expiry or eviction; a client disconnect closes a live session and cancels an in-flight Responses WebSocket turn or HTTP request (exceptions above), and live-session streams are never resumable; request/scratch ranges may release after their last dependent reader.
- Non-SSE payloads of document streams (images, audio files, video) travel in the same stream as custom data in chunks of at most 50 KB, published within 100 ms. Live-session messages (Realtime, Live, WebRTC) are forwarded as received; only their metadata enters the stream.
- A rewrite replaces the old code in the same change. Do not keep old and new paths side by side, adapters to the old form or unreachable legacy code.
- Case mapping and case-insensitive comparison use `ck_config::gostr::GoStr`: `go_lower`, `go_upper`, `go_eq_fold`, matching Go's `strings.ToLower`, `strings.ToUpper` and `strings.EqualFold`. `clippy.toml` disallows Rust's full `str::to_lowercase` and `str::to_uppercase` mappings. Use `eq_ignore_ascii_case` only for ASCII-defined inputs such as headers and protocol tokens, or explicitly ASCII comparisons. An ASCII literal alone is insufficient: Go folding also matches `ſ` with `s` and the Kelvin sign with `k`.

### Compatibility

- cooker is a full rewrite and keeps no backward compatibility: config keys, database schema, CLI flags, environment variables, routes, response shapes, file paths, crate names and log targets change whenever a better design needs it. See `REQUIREMENTS.md`, "Exceptions".
- Change every caller in the same PR: the pinned dashboard (OpenAPI drift, below), TUI, tests, docs, scripts and installers. Leave no fallback, alias or shim for the old form.
- Existing import features, such as first import of a CLIProxyAPI YAML config, stay only while they are useful and carry no compatibility guarantee.
- Remove a replaced management route in the same PR as its replacement. Every management operation is under `/admin/v0`, beside `GET /admin`; no other family has a route or a special answer. Prove removal against the actual router, including fallback paths. Follow the root caller-migration rule.

### Logging

- Use one log format and meaningful debug, info, warn and error levels. Expected cases are not errors; failures are not silently swallowed.
- Apply root Secrets rules. Observation is off by default and records only approved structured facts, through `crates/ck-server/src/observability/capture/`. No raw bodies, keys, tokens, private references, media, reversible identifiers or free error text reach observations, logs, temporary files or client persistence. Do not format or log captured bytes elsewhere. The `error-*.log` file that `crates/ck-server/src/observability/error_log.rs` writes for a failed inference request is an allowed place for the facts in `crates/ck-server/src/log.rs`, with the request's method, route template and error classes.

### Security (if present)

- Every endpoint checks authorization or is explicitly public at its route definition with a reason. Validate input at the boundary; apply CSRF, CORS and rate limits where needed. [rule: authz]
- Validate management `Host` and reject a cross-site `Origin` or `Sec-Fetch-Site` before comparing the key, so a web page cannot drive the local API or trigger the loopback ban. [rule: management-cross-site]
- End-user errors exclude upstream/internal vendor names, ids and raw messages. Operators running the upstream connection may see that detail for troubleshooting.
- Refuse or mask card numbers, secrets and tokens at each free-text write boundary, with a database constraint as backstop. No log, including database logs, echoes refused values. [rule: sensitive-values]
- Load credential and key files through one path checking owner and mode, rather than ad hoc reads or plain environment variables where other credentials use files.
- Define and test recovery from every lockout or ceiling. Admin recovery invalidates old credentials and opens the account only through its own recovery step.
- Known and unknown accounts receive the same answers and do the same work.
- Exchange the dashboard's management key for a server-issued, server-revocable HttpOnly, SameSite=Strict session cookie, with Secure over HTTPS. Revoke the session on sign-out. Require a same-origin check using Origin or Sec-Fetch-Site for cookie-authenticated unsafe methods. TUI/CLI keep Bearer authentication.
- Mask ordinary management reads, revisions, effective config, credential-list API-key account values and per-key usage. Explicit secret exports, credential downloads and usage queue/RESP records retain their documented plaintext access.
- Bind retained secrets to their destination; changing it requires plaintext re-entry.

### Money and state (if present)

Money clauses apply only where billing or a ledger exists.

- Money-moving operations are idempotent under concurrent requests and out-of-order callbacks. [rule: money-idempotent]
- Other operations a client, upstream or job can retry are idempotent; the rest remain concurrency-safe.
- A ledger balances to every balance it feeds and supports replay/reconciliation. [rule: ledger]
- Do not close accounts or records while money is in motion.
- SQLite is the sole durable authority for configuration and OAuth credentials. YAML is an explicit first-import format, not a watched runtime file or an asynchronously mirrored backup. Config mutations use management resources and atomic revisions. Preserve OAuth-only scope on import; do not silently discard unsupported input. Credential state is separate from config revisions: restoring configuration must never resurrect a revoked token.
- One running process owns a database and serves its state from memory; offline commands that write it are refused while it runs, and online changes go through the management API. The `--db` file is a standalone SQLite snapshot without WAL, SHM or journal companions, published atomically before a commit succeeds, so copying it while the server runs is a complete backup; `config backup` encodes the accepted state into a new file. Keep snapshots, temporary working databases and backups private; logical deletion is not a promise of physical erasure from disk.
- Keep config commits and credential writes atomic against concurrent writers, runtime publication and token refresh. Serialize refresh-token rotation across processes sharing a database so a refresh token is never spent twice.
- A request uses one snapshot even if configuration or credentials change during it.

### Background work (if present)

- Contain failing or panicking rounds: log the job name, raise an alert and keep the service and other jobs running.
- A background task or thread stops with its owner. Stop it on drop or shutdown and wait for it before deleting directories it can still write; otherwise tests fail with `DirectoryNotEmpty`.
- Wait on events (channels, `Notify`, file watchers), not polling timers. Keep the idle server within the limits in `REQUIREMENTS.md`, "Numbers".

### Operations (if present)

- cooker is one service, not a cluster. When memory, disk or file descriptors run out, fail visibly so downstream services see the error, and leave recovery to the operating system and the supervisor. Add no degradation or fallback path for resource exhaustion; degradation belongs to the cluster. Choosing another upstream or credential after an upstream failure is routing, not degradation.
- Deploy production only from merged `master`; an override skipping that check must refuse the production target. Approval follows root Rule priority.
- Backups need a written restore procedure covering work since the last backup and the location, never values, of required key files. Preserve the single-file recovery contract above.

### Admin panel (if present)

- Minimize maintenance burden and cut unnecessary features rather than over-engineering.
- Every setting changed while the service runs has an admin page. Deploy-only values stay in config. Operations listed with a reason in the dashboard repository's `tools/api-allowlist.json` need no page, subject to the exceptions in `REQUIREMENTS.md`.

### Performance

- Watch storage, CPU and memory against the baseline; add no unnecessary dependencies.
- Keep request preparation and config loading linear in input size. Walk JSON or YAML once instead of rescanning from the start for each element; use path-based JSON edits as in `crates/ck-provider/src/claude/signals.rs`.
- Prompt-cache changes preserve request semantics and stable prefixes, and show cache-read and cache-write usage for warm, changed-context and idle continuations before merge. Never add inference keepalive pings. A proof by hand against a live Claude login is subject to root live-upstream approval.

### Verification

- Use isolated VMs or network namespaces with disposable data when needed. Verify storage behaviour against a real private database; builds and unit tests alone do not prove it.
- Tests use local mock upstreams and never send traffic to real provider accounts. Give every test a private SQLite database and a private `auth-dir` for its credential files.
- Build test runtimes with `crate::testing::runtime` in `ck-server`; that module compiles only in its tests, and the `testing` feature exposes `ck_server::realtime_test_runtime` to other crates.
- The full suite is slow and memory-heavy because of BoringSSL and release linking. For a provider change, run its unit tests and the matching executor integration target, for example `cargo test -p ck-provider kimi` and `cargo test -p ck-translate --test exec_kimi`. Run `cargo test -p ck-translate --test golden` for translation changes. CI runs fmt, clippy with warnings denied and the full suite. On shared or small machines use `CARGO_BUILD_JOBS=2 nice -n 19`.

### Cargo workspace layout

1. Keep a virtual root manifest and flat `crates/<name>/` directories whose names match their crates. `Cargo.toml` is the current member list.
2. Name new crates by responsibility using one naming convention, rather than common, util, helper or misc.
3. Put new management API code in the crate that owns management routes. Set boundaries from callers, not speculative interfaces. Keep provider execution separate from translation and organize executors by provider.
4. Begin a new crate's `lib.rs` with its responsibility, allowed dependencies and prohibited work. Update architecture documentation before adding a crate.
5. Record allowed dependency directions in one table and check actual workspace metadata against it in CI. Prove the check fails on a forbidden edge.

   Allowed dependency directions. `tools/check-crate-deps.py` compares every normal, build and dev edge between workspace crates, whatever its feature or target condition, with this table; a crate may also name itself as a dev dependency for its test features.

   | Crate | May depend on |
   | --- | --- |
   | `ck-stream` | none |
   | `ck-config` | none |
   | `ck-quota` | none |
   | `ck-utils` | `ck-config` |
   | `ck-data-control` | `ck-config`, `ck-quota` |
   | `ck-provider` | `ck-config`, `ck-data-control`, `ck-quota`, `ck-stream` |
   | `ck-model-catalog` | `ck-config`, `ck-provider` |
   | `ck-translate` | directly: `ck-config`, `ck-provider`, `ck-stream`, `ck-quota` (tests only) |
   | `ck-server` | the crates above |
   | `cooker` | the crates above and `ck-server` |

6. Keep unit tests beside modules and crate integration tests in `crates/<name>/tests/`. Keep Go recordings and fixtures excluded from published packages with `exclude = ["tests/"]`.

### Management API contract

Routes under `/admin/v0` follow this contract; v0 is EXPERIMENTAL.

- Return named collection envelopes with relative `next` links and single resources directly. Use limit/marker pagination and return 400 for unknown filters.
- Every state-changing operation declares its precondition authority or an explicit exemption. Use the resource revision for resource writes, the global config revision for apply/import/restore, and the credential-document hash for credential writes. Configuration writes missing a required precondition return 428; stale preconditions return 412. Clearing logs, draining the usage queue (it removes whatever is queued at that moment, which has no revision), cancelling sign-in, and the dashboard's own sign-in and sign-out are exempt. Verify missing conditions, stale conditions and atomic failure of multi-resource writes.
- Generate `X-Request-Id` in the outermost layer before access logging. Logs, response headers and error bodies carry the same value, including authorization failures, unknown routes and shutdown errors.
- Every operation has an operationId, tag, summary and description. Describe every parameter and field.

### OpenAPI drift

Generate `api/openapi.json` from Rust request and response types with utoipa. CI regenerates it and rejects drift; edit the types, not the generated file. The dashboard, in `prep-cook/gnocchi`, generates its API types from this document.

To add an operation under `/admin/v0`:

1. Derive `Serialize` or `Deserialize` and `utoipa::ToSchema` on its types, with a doc comment on each type and field. JSON field names are snake_case.
2. Put `#[utoipa::path]` on the handler: method, full path, `operation_id`, `tag`, every parameter and status, errors as `response = Errors`. `document` in `v0.rs` adds what the layers in front of every handler answer (401, 403, 413, 503) and the two credentials; a handler lists only its own. Its doc comment is the summary, a blank line, then the description.
3. List it in `operations` in `crates/ck-server/src/management/api/v0.rs` as `.routes(routes!(handler).map(&guard))`, which registers the route, its guard and its description together.
4. Remove the old route and register new error codes in `admin/codes.rs`.
5. Raise N of `API_VERSION` (`0.N`) in the same file, once per pull request that changes the document. Then run `UPDATE_OPENAPI=1 cargo test --locked -p ck-server --lib committed_openapi` and commit the document.
6. Add its cases (operation, expected status, path, body, setup) to its area's table in `management/api/v0/tests/contract.rs`; the guard's 401, 403 and 503, the 406 of another version and the body limit's 413 come by themselves. Run `UPDATE_EXAMPLES=1 cargo test --locked -p ck-server --lib v0::tests::contract` and commit `api/examples.json`.
7. Pin a dashboard built for the new version, in the same pull request: in a `prep-cook/gnocchi` checkout run `npm run contract -- <this checkout>`, adapt and release it, then update `dashboard.lock`. Until then every build that requires the dashboard fails, because the dashboard names its version in each request and the server answers any other with 406.

### Management response schemas

Contract tests exercise every documented operation and validate actual response bodies and required headers against the generated contract. An operation without coverage fails the check. Generate an example for every response status from those responses and check example drift. Prove that a changed field shape and a missing required header each fail the check.

### Management API version

Send `Ck-API-Version: 0.N` in requests and responses; reject a mismatch with 406 and `api.version_mismatch` before mutation. A change to the generated OpenAPI document increments N and adds a `changes/<branch-slug>.md` fragment. Unauthenticated `GET /admin` reports v0 as EXPERIMENTAL and the current version; it returns 404 when management is disabled.

### Management error catalog

Use one error type and schema: an `errors` array with request_id, code, status, title, detail and links, plus pointer, pointers and resource where applicable. Register every published code, including authorization failures, in the catalog and keep its name stable. Clients classify errors by code, not message text.

### Dashboard artifact integrity

Backend development builds and tests work without dashboard assets. Release, Docker and installer builds require the real dashboard and fail if it is missing. `dashboard.lock` pins the package; `tools/dashboard.py` validates the archive against its SHA-256 there and every file against the package's manifest, and a missing, extra or mismatched file fails the check.
