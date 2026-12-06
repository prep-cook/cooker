# Experiment: bulk move of the remaining ck-server and cooker code (scratch, 2026-11-21)

Worktree `/var/tmp/cnx-exp2` (branch `exp-server` at lane-L2f `30f119c`, throwaway, not committed). Scripts and raw output: `/var/tmp/exp2-work/`. **Replay:** `/var/tmp/exp2-work/replay.sh` (measured state) or `replay.sh probe` (adds the probe rounds). It discards uncommitted changes in that worktree first, then reruns every step below; the last replay reproduced every count in this report (r9 281, p3 40, p4 6), in about 1 minute with a warm target dir.

Check command (every round): `cargo check --offline -p ck-server -p cooker` (lib and bin targets only, no test targets), `CARGO_BUILD_JOBS=2`, `CARGO_INCREMENTAL=0`, `taskset -c 0-3`, target `/var/tmp/exp2-target`, via `check.sh`. Each round's errors are in `<round>.json`; `classify2.py <round>` gives the classes, `stats.py <round>` the per-file counts.

The parent's threshold (`decision-threshold.md`) was read only for its categories. This report measures and does not judge.

## Step 1–2: copy and scripted rewrites

Script: `copy2.py`. Result list: `copy.tsv`.

- **Selection:** every non-test file under baseline `crates/ck-server/src` and `crates/cooker/src` (141 files, 88,844 lines), plus the leftovers of other crates whose unit is L3b/L3c/L6b2/L9/L10 and are not migrated: `ck-translate/src/responses/history{,/expand,/splice}.rs` (L9) and `ck-wire/src/idle.rs` (L9). `ck-server/src/scheduling/refresh.rs` is also taken, because no unit migrated it yet.
- **Skipped:**

| Reason | Files | Which |
| --- | --- | --- |
| moved by design in earlier units | 8 | `scheduling/{affinity,classify,lcp,provider_policy,scheduler,session,mod}.rs`, `observability/usage_snapshot.rs` |
| L2f's (store, in progress or done) | 17 | all of `store/` |
| on the tree in full, or rewritten for the new design (header says so) | 12 | `http/{errors,gojson,mod}.rs`, `inference/{errors,keepalive,sanitize}.rs`, `net/access.rs`, `observability/{api,logging,usage}.rs`, `testing.rs`, `testing/installation_effects.rs` |
| tokenizer, old-arm-only | 0 | none in ck-server or cooker |

- **Copied:** about 66,600 baseline lines.

| Action | Files | Baseline lines |
| --- | --- | --- |
| new | 88 | 50,120 |
| overwrote a partial copy of the same file (`http/{body_limit,respond}.rs`, `inference/{claude,openai,dispatch}.rs`, `management/api.rs`, `management/api/oauth.rs`) | 7 | 7,886 |
| `mod` files: baseline content plus the tree's own `mod` lines (`lib.rs`, `inference/`, `management/`, `net/`, `observability/`, `runtime/` mod.rs) | 6 | 327 |
| leftovers of other crates (history ×3 to ck-translate, `idle.rs` to ck-server, `refresh.rs` to ck-provider) | 5 | 1,447 |
| `runtime/state.rs` → `runtime/state_baseline.rs` (see below) | 1 | 4,100 written |
| `cooker/src/main.rs` → module `cooker/src/baseline_main.rs` (see below) | 1 | 2,750 written |

**Placement**
- ck-server and cooker files keep their baseline paths.
- `runtime/state.rs`: the tree keeps its own `Runtime` (L2f is writing its fields and constructor). The rest of the baseline file goes to `runtime/state_baseline.rs` as `impl Runtime` blocks and free items. Left out: the struct, 18 L2f methods (constructor, config publication, `store`, `registry`, `policy`, `request_snapshot` …), 4 methods the tree `Runtime` already has (`config`, `streams`, `begin_shutdown`, `finish_shutdown`), the request control slice 2 replaced (`acquire`, `lease_credential`, lines 1463–1694 `AcquireError`/`Selection`/`Outcome`/`admission`/`Lease`, `Completing`) and the L2f range 1695–4135 (`CredentialStore`, commit/refresh documents, Codex refresh file).
- `cooker/src/main.rs`: the tree's `main.rs` stays the bin root. The baseline main becomes module `baseline_main` (`main` renamed `baseline_main`, its submodules by `#[path]`, their `crate::` paths pointed at `crate::baseline_main::`). `db_path` and `load_config` are cut, because L2f moves them into cooker's `lib.rs`.
- `lib.rs`: the baseline `lib.rs` (router, `app`, `install_registry`, OAuth callback) replaces the tree's module list. The tree's `mod flow;` and `mod log;` are kept. The tree's `routes.rs` (a subset of the baseline router) is left on disk but not declared, so the Chat route goes through the baseline `inference::openai` handler, not `flow.rs`.
- `scheduling/`: only `registry.rs` stays in ck-server, because it names `crate::Runtime`. `refresh.rs` (pure) goes to `ck-provider/src/refresh.rs`, per migration-map §2 V10.
- `idle.rs` goes to `ck-server/src/idle.rs`, per §8 "L1 开工核查". The history files go to `ck-translate/src/responses/history*`, per §2 T2.
- The baseline `build.rs` is copied. It needs `ui/dist`, so a one-file stub `ui/dist/index.html` is created in the scratch worktree.

**Rewrites (regex only, `copy2_rules.py`):**
- `ck_core::config::credentials` → `ck_provider::credentials`;
- `ck_core::config::go_url` → `ck_config::go_url`;
- `ck_core::config` → `ck_config`;
- `ck_core::gostr` → `ck_config::gostr`;
- other `ck_core::` → `ck_provider::`;
- `ck_wire::codex_catalog` → `ck_model_catalog::codex_catalog`;
- `ck_wire::codex_client` → `ck_provider::wire_codex_client`;
- other `ck_wire::` and `ck_exec::` → `ck_provider::`;
- `ck_translate::codec` → `ck_provider::codec`;
- `ck_translate::set_antigravity_signature_cache_config` → `ck_provider::xlate::…`;
- in ck-server, the migrated `crate::scheduling::{classify,lcp,session,affinity,provider_policy,refresh}` → `ck_provider::classify`, `ck_data_control::lcp`, `ck_provider::session::resolve`, `ck_data_control::select::affinity`, `ck_data_control::select::balance`, `ck_provider::refresh`;
- `crate::store::{config_diff,cooldown_store,config_store::resources}` → `ck_config::config_diff`, `ck_utils::cooldown`, `ck_config::resources`;
- `crate::observability::usage_snapshot` → `ck_provider::usage_snapshot`.

## Round 1 (after copy and rewrites)

1 error: the copied `build.rs` cannot import `flate2`. rustc never reaches the libraries.

## Round 2 (baseline dependencies: `fix_cargo.py`)

**Mechanical fixes:**
- **ck-server:** added the baseline dependencies and features (async-compression, btls, gjson, hyper-util, socket2, tokio-btls, url, tower, base64, bcrypt, getrandom, wreq, libc/pprof/windows-sys targets, optional webrtc/rtc/async-trait/backtrace, the `media-relay`/`pprof`/`testing` features, axum `ws`, serde_json `raw_value`, build-dependency flate2) plus `ck-model-catalog`.
- **cooker:** added the baseline dependencies (ratatui, socket2 `all`, tower, url, wreq, …) plus ck-provider, ck-translate and ck-model-catalog.
- **Cargo.lock:** grew by 1,941 lines (151 new packages), resolved offline. 13 packages came out at versions other than the baseline's: deranged, indoc, kasuari, litrs, memmap2, num_threads, powerfmt, rustls, rustls-webpki, unicase, unicode-width, webrtc and windows-sys. A real landing must pin them back.

**Result:** 15 errors, all in ck-translate's copied `responses/history*`: E0603 ×8 and E0624 ×7, private items of ck-provider's codec. In the baseline, history lived in the same crate as the codec.

## Rounds 3–5 (by-direction visibility, listed in `replay.sh`)

**Mechanical fixes:**
- 12 `pub(crate)` → `pub` edits in `ck-provider/src/codec/{provenance,provenance/admit,identity,document/edit,document/iter}.rs`;
- `document::{edit,iter}` made `pub mod`.

This is the same class as L4's 158 private → `pub` changes. ck-translate then compiles.

**Result:** **128 errors in ck-server, all name resolution** (E0603 43, E0432 36, E0425 29, E0433 15, E0422 3, E0583 1, E0774 1). Classified by hand from the messages:
- **about 85 mechanical:**
  - `http::egress` missing from the kept `http/mod.rs` (17);
  - client-side re-exports in ck-translate are `pub(crate) use ck_provider::codec::<proto>::*` (`Mode`, `Decoder`, `Phase`, `Action`, `Dialect`, `RequestFailure`, `retrieve`, `with_originals`, Gemini `response`);
  - `ck_exec::session` items now live in `ck_provider::exec_session`;
  - `use ck_config::{…, credentials}` brace groups;
  - `crate::scheduling::{classify, lcp}` brace groups;
  - private `ck_provider::{xai_url, session::resolve, refresh::RefreshState, usage_snapshot::observe}`;
  - `check_route_only`/`canonical_model_raw` private in the overwritten `dispatch.rs`;
  - helpers earlier partial copies left out (`compact_json`, `openai_stream_body`, `hide_key`, `current_clock`, `query_error`, `escape_error`, `usage_snapshot::dimension_member`);
  - the Codex client catalog store, which L6a put in `ck_provider::registry::codex_client_models`, not `ck_model_catalog::codex_catalog`;
  - two orphan `#[derive]` lines from the state.rs slicing;
- **the rest:** request control, scheduler and L2f items, which stay unresolved below.

## Rounds 6–9 (mechanical only: `fix_r6.py`, `fix_r8.py`, `fix_r9.py`)

The rules above were applied by script (path rewrites, brace-group splits, `pub` re-exports and visibility, 8 helper functions appended verbatim from 546ca49d, `mod egress`), with logs in `fix_r6.log`.

**Measured state (round 9): 281 errors in ck-server.**
- **Name resolution (29):** all of them are request control, scheduler or L2f items.
- **Type checking (252):** rustc type-checks everything except expressions that touch an unresolved name. Those expressions become error types and hide whatever would follow them.
- **cooker:** not reached, because ck-server emits no metadata.

| Class | Count | What it is |
| --- | --- | --- |
| L2f pending | 137 | `Runtime::store()` 87, `registry()` 20, `policy()` 5, the config publication (`subscribe_config`, `accepts_config`, `bind_configuration`, `install_service_configuration`, `service_configuration_installed`, `request_snapshot`, `config_commit`, `publish_policy`), `refresh_credential`, plus credential-store items (`PatchError`, `Commit`, `CredentialActivity`, `RECENT_BUCKET_SECONDS`, `RefreshFence`, `commit_refresh`, `refresh_codex_file`, `wait_codex_lock`) |
| cascade (follows L2f) | 11 | `select!` arms over the missing config subscription (type `!`), and `Source::File` paths from the missing store snapshot |
| seam: Runtime | 98 | `Runtime.executors` is the slice-1 `OpenAICompatExecutor`, but the baseline calls `Executors` (`codex`, `supports`, `readiness`, `prepare*`, `claude`, `google`, bindings …), 43 errors. Missing fields of units not yet migrated (`codex_refreshes`, `refresh_state`/`task`/`done`, `oauth_sink`, `pool_offsets`, `catalogs`, `model_router`, `deny_external`, `usage`), 35. `Runtime::streams()` returns the `ck_stream::Store`, but the baseline expects `inference::streams::Registry`, 19. `Drop`, 1 |
| seam: dispatch (request control) | 15 | `Lease`, `Outcome`, `AcquireError`, `Completing`, `Selection`, `Admit`, `admission`, `acquire`, `lease_credential` (cooker-next replaced them with `flow.rs` + ck-data-control); 2 in the selection helper `ready` |
| seam: scheduler | 12 | `crate::scheduling::scheduler` (`Policy`, `Scheduler`) 6; baseline `provider_policy::Providers` methods (`global`, `out_of_scope`, `excludes`) on ck-config's data-only `Providers`, 5; `ck_data_control::lcp::Request::new`, 1 |
| seam: executor contract | 3 | `Executors::start`/`start_turn` take the slice-2 `ResponseReaders` (2); `Attempt` has no `store` (1) |
| partial-copy collision | 3 | `flow.rs` against the overwritten `dispatch.rs` (2); the rewritten `access.rs::authenticate` (keys from data control) against the baseline AI Studio relay caller (1) |
| tokenizer | 1 | `Request::upstream_count()`, removed in phase 1 (`dispatch/attempt.rs:340`) |
| old arm | 1 | `dispatch.rs:1473` `deferred_chat`; the rest of the old-arm branch is hidden behind unresolved `Lease`/`Outcome` |
| genuine design gap | 0 | — |

**Threshold terms:** seam collisions plus design gaps come to 131 errors, in 26 files. The top 20 files hold 125 of them (95%).
- **Counted:** seam-runtime 98, seam-dispatch 15, seam-scheduler 12, seam-codec 3, partial-copy 3.
- **Not counted:** L2f 137, cascade 11, old arm 1, tokenizer 1.

**Top files, all classes:** `runtime/state_baseline.rs` 86, `management/api/auth_files.rs` 34, `inference/dispatch.rs` 27, `management/api.rs` 15, `inference/model_router.rs` 14, `management/api/siwc.rs` 11, `inference/dispatch/attempt.rs` 10, `inference/dispatch/exchange.rs` 8, `inference/aa.rs` 8.

**Top files, counted only:** `runtime/state_baseline.rs` 48, `inference/dispatch.rs` 11, `dispatch/attempt.rs` 9, `dispatch/exchange.rs` 8, `management/api/auth_files.rs` 7, `inference/model_router.rs` 6, `realtime/api/http.rs` 5, `inference/aa.rs` 5.

These counts understate the dispatch and scheduler seams, because their unresolved names hide the expressions that use them. A word count over the baseline sources (tests excluded; `oauth.rs`'s own `Outcome` enum excluded) gives their real reach:
- **request control:** about 70 references in 16 files. The main ones are `inference/dispatch.rs` 23, `dispatch/attempt.rs` 15 and `realtime/api.rs` 11. Outside dispatch, realtime, management and pprof make 10 direct `Runtime::acquire`/`lease_credential` calls (`realtime/api/relay.rs` 5, `pprof.rs` 2, `realtime/api.rs`, `realtime/api/media.rs`, `management/api/oauth.rs`), and `realtime/api/{session,calls,http}.rs` hold the resulting `Lease`.
- **scheduler:** 38 references in 9 files: `dispatch.rs` 13, `management/api.rs` 7, `model_router.rs` 6, `model_updater.rs` 4, `testing.rs` 4 and others.

## Probe rounds (`/var/tmp/cnx-exp2`, evidence only; not fixes, not proposals)

To see what the unresolved names hide, the probe puts the rest of the baseline runtime layer in place: `probe.py`, `probe_paths.py`, `probe2.py`.
- the whole baseline `runtime/state.rs`, including the request control and the L2f ranges, minus tests, the constructor and the 4 duplicate methods;
- the baseline `Runtime` fields added to the tree's struct. The exceptions are `streams`, whose type is the seam, and the tree's `registry`, which the baseline `registry()` cache replaces. `executors` becomes `Executors`;
- the baseline `scheduling/scheduler.rs` and `scheduling/provider_policy.rs`, copied unchanged.

**p3: 40 errors, all type errors, in 13 files. Name resolution is finished.**

| Cause | Errors | Where |
| --- | --- | --- |
| `Runtime::streams()` is the `ck_stream::Store`, but the baseline uses `inference::streams::Registry` (`.store()`, `.spawn()`, `.attach()`, `.responses()`, `.spawn_session()`, and `&Registry` arguments) | 19 | `dispatch/attempt.rs`, `dispatch/exchange.rs`, `responses_state.rs`, `streams/resume.rs`, `realtime/api/session.rs`, `realtime/websocket.rs`, `media.rs`, `sessions.rs` |
| `flow.rs` against the baseline `Runtime`: the `registry` cache is now `Mutex<…>`, and `Executors` does not implement flow's `Execute` | 10 | `flow.rs:311-331,663,746,1149` |
| two constructors and two shutdowns: the tree's `new`, and the tree's `finish_shutdown` moving fields out against the baseline's `impl Drop for Runtime` and its shutdown path | 5 | `runtime/state.rs:85,88,90,120`, `state_baseline.rs:528` |
| executor contract (slice-2 DataRef): `ResponseReaders` argument ×2, `Attempt.store` | 3 | `dispatch/attempt.rs:92,102,193` |
| tokenizer: `upstream_count()` | 1 | `dispatch/attempt.rs:341` |
| LCP API: `ck_data_control::lcp::Request::new` | 1 | `dispatch.rs:1024` |
| rewritten `access.rs::authenticate` | 1 | `realtime/aistudio_relay.rs:100` |

**p4 (`probe3.py`):** placeholders marked `todo!("exp-probe")` at those 40 sites, with `mod flow;` undeclared and a probe `streams_registry()`. ck-server and cooker's lib then compile. **The cooker bin has 6 errors, all L2f/assembly:**
- `db_path` ×2 and `load_config`, which were cut for L2f;
- `Runtime::new` takes 4 arguments in the baseline (`config, credentials, executors, CredentialDb`) and 2 on the tree;
- `Management::with_options` gets the wrong config-store type;
- `ck_server::runtime::state::ConfigChanges`, which becomes L2f's `config_publication`.

The tree's `cooker/src/lib.rs` assembly (`Assembly`, quota) and the baseline main now sit side by side. Merging the two assembly paths is not visible as compile errors.

### Final classification

| Class | Measured state (r9) | Hidden work behind it (probe and word counts) |
| --- | --- | --- |
| a mechanical | 0 remaining | about 85 name errors, 15 visibility errors in ck-translate and 1 build error, all cleared by script |
| L2f pending | 137 + 11 cascade (+ 6 in cooker) | goes away when L2f lands its planned items (store, `registry()`, Rules, config publication, `Runtime::new(db)`, `db_path`/`load_config`) |
| seam: Runtime | 98 | 19 streams-registry sites + 5 constructor/shutdown + the executors field (43 errors in r9, 4 left in `flow.rs` once it is `Executors`) |
| seam: dispatch | 15 | about 70 references in 16 files, plus the 10 `flow.rs` errors in p3 |
| seam: scheduler | 12 | 38 references in 9 files, plus 1 LCP API |
| seam: executor contract | 3 | 3 (same in p3) |
| partial-copy | 3 | 1 left in p3 (`access.rs`) |
| old arm / tokenizer | 1 + 1 | the old-arm code compiles in, because ck-provider still carries `Executors::execute`: `dispatch.rs:1446-1857` (about 400 lines), `attempt.rs::old_arm`, and the `respond.rs` stream forwarder that the overwrite brought back |
| genuine design gap | 0 | — |

## The flow.rs ↔ baseline dispatch/attempt/exchange seam

**What each side does**
- **Baseline:** every inference entry point already funnels into one engine:
  - `dispatch::exchange::serve` (6 callers: Chat, Responses, compact, input_tokens in `openai.rs`; Messages in `claude.rs`; Gemini in `gemini.rs`);
  - `serve_exchange` (1 caller, `media.rs`, which serves images, speech and video) and `serve` (1 caller, `xai_deferred.rs`);
  - `exchange::run` (2 callers: Responses WebSocket turns in `realtime/websocket.rs`, the model-router judge in `model_router.rs`).

  These decode the client protocol into an exchange (`exchange.rs` `Decoded`/`Ingress` over every protocol), and then run `run_loop`/`attempt`. That loop takes a `Runtime::acquire` lease bound to the credential store and the `Scheduler`, runs `attempt::run` through the `Arms` trait on `Executors`, and ends each attempt with `Lease::finish(Outcome)` and `settle_spawn`.
- **cooker-next's `flow.rs`:** the same loop, but only for Chat. Picks go through the ck-data-control `Selector`, each attempt has its own Admission scope and its own finalizer on the `TaskTracker`, and the settlement gate (D1–D3) orders completion. It calls its executor through `Execute`.

**What an adapter must do**
1. Make flow's `Run`/`Finalizer`/`Delivery` the only attempt engine, taking the baseline's `Codec`/`Output` (any protocol) instead of the Chat ingress and egress.
2. Point the 10 baseline entry calls at it.
3. Replace `Arms` on `Executors` with flow's `Execute`, or the reverse.
4. Carry over the `run_loop` features flow lacks: routed models and model routers, Antigravity credits, `refresh_after_unauthorized`, `Trace` and usage-record tracking (L3b), and force-mapped alias display.
5. Give realtime, management and pprof (10 direct `acquire`/`lease_credential` calls: `realtime/api/relay.rs` 5, `pprof.rs` 2, `realtime/api.rs`, `realtime/api/media.rs`, `management/api/oauth.rs` 1 each) the same Selector/Admission path.
6. Choose one streams type for `Runtime`: the baseline `streams::Registry` wrapping the store, or the bare `Store`.

**One decision or many**

Step 1 is one design decision, the interface of a single engine (roughly `serve(rt, Call, Codec, render)`). This is possible because the baseline already has one entry funnel and one executor trait. Steps 2–3 follow from it mechanically. Steps 4–6 are separate, smaller decisions:
- feature parity inside the engine;
- the realtime lease path;
- the streams type, where 19 sites switch together.

The scheduler seam is mostly contained in the same files (`dispatch.rs`, `model_router.rs`, `management/api.rs`).

## Hand-work estimate per class

| Class | Work |
| --- | --- |
| a | Done by script in about 1.5 h. The reusable rules are `copy2.py`, `copy2_rules.py`, `fix_cargo.py`, `fix_vis.py`, `fix_r6.py`, `fix_r8.py` and `fix_r9.py`. The landing also needs: pinning the 13 lockfile versions, the `ui/dist` build for `build.rs` (or the Dockerfile stage), and the baseline `http/mod.rs` `egress` line kept |
| L2f pending | No extra work beyond L2f's planned M4/M5. When L2f lands, its `Runtime` fields and methods have to be the ones the copied code calls (`store()`, `registry()`, `request_snapshot()`, `subscribe_config()`, `Runtime::new(…, db)`, `ConfigChanges`) |
| seam: Runtime | Small and concentrated: one `Runtime` struct holding the baseline fields of the unmigrated units (refresh, OAuth sink, pool offsets, catalogs, model router, usage queue, `deny_external`), `Executors` instead of the slice-1 executor, one streams type (19 sites), and one constructor and shutdown order. About 0.5 day for one writer. High risk, because the shutdown order and the finalizers belong to the money path |
| seam: dispatch | The central job: one engine per the adapter paragraph. It touches `flow.rs`, `dispatch.rs` (2,083 lines, of which about 400 are old arm and get deleted), `attempt.rs` and `exchange.rs`, plus the 10 realtime/management/pprof lease calls. Estimate 1–2 days for one writer, then the High-risk review, with slice_route/slice_chat/quota and the D1–D3 ablations rerun |
| seam: scheduler | 38 references in 9 files, mapped onto the `Selector`/`Rules`/ck-config `Providers` (`global`, `out_of_scope`, `excludes`, `rank`, `name`, `problems` move to wherever L2f's `Providers::problems` port lands). About 0.5 day; it overlaps the dispatch work |
| seam: executor contract | 3 sites: re-apply the slice-2 DataRef change (readers via `Streams`, no `Attempt.store`) in `attempt.rs`, as `flow.rs` already does. Under an hour |
| partial-copy | `access.rs` (the AI Studio relay must ask data control like `authenticate` now does), plus the overwritten partials' L3a body changes, which have to be compared line by line (`http/respond.rs`, `inference/dispatch.rs`) |
| old arm / tokenizer | Delete `dispatch.rs:1446-1857`, `attempt.rs::old_arm`, the `respond.rs` forwarder and the `upstream_count` call, together with provider phase 2 |
| design gaps | none found at compile level |

## Measurement summary (no judgement)

- **Copy size:** about 66,600 baseline lines of ck-server, cooker and leftovers were copied by script.
- **Mechanical rounds:** after about 1.5 h, name resolution in ck-server is down to 29 errors, all request control, scheduler or L2f items.
- **Measured state:** 281 errors, of which 131 count as seam collisions in the threshold's terms (26 files, 95% in the top 20 files) and 150 are L2f, cascade, old-arm or tokenizer.
- **Probe with the baseline runtime layer present:** ck-server type-checks down to 40 errors in 13 files (39 counted, all in those 13 files). cooker then shows 6 errors, all L2f/assembly.
- **Design gaps:** none at compile level.
- **Concentration:** the seam work sits in `runtime/state*.rs`, `inference/dispatch{,/attempt,/exchange}.rs`, `flow.rs`, `management/api{,/auth_files}.rs` and `inference/model_router.rs`.

**Caveats**
- Compiling is not behaving.
- Unresolved names hide downstream errors, so the r9 seam counts are a lower bound. The word counts and the probe bound them from the other side.
- The probe used the baseline `CredentialStore`/`Scheduler`, not L2f's D1 version without the scheduler.
- Not measured: `--all-targets` (tests), clippy and dead-code warnings.
- The overwritten partial copies may have silently undone L3a body changes that still compile (for example `http/respond.rs`, `inference/openai.rs`).
- Cargo.lock was resolved offline, and 13 packages are not at their baseline versions.
