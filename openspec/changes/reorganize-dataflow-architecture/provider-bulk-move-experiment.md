# Experiment: bulk move of the remaining provider code into ck-provider (scratch, 2026-11-20)

Worktree `/var/tmp/cnx-exp` (branch `exp-provider` at master 2d171a3, throwaway, not committed). Scripts and raw output: `/var/tmp/exp-work/`.

## Step 1–2: copy and scripted rewrites

Script: `/var/tmp/exp-work/copy.py`. Result list: `/var/tmp/exp-work/copy.tsv`.

- **Selection:** every non-test baseline file from ck-exec, ck-core, ck-wire or ck-translate whose unit in `/var/tmp/depgraph/units.tsv` is P0, L5a, L5b, L5c, L7, L8 or L1p. Added to that: `registry.rs`, `registry/devin.rs`, `registry/dynamic.rs`, `config/credentials.rs`, `exec.rs` (ck-core) and `thinking/` (ck-wire).
- **Skipped:**
  - tokenizer files (none were selected);
  - test files;
  - `ck-wire/src/session.rs`, because master already merged it into `session/mod.rs`;
  - files whose only unit is DROP (old-arm-only files are not selected).
- **Copied:** 174 files, 98,758 baseline lines.

| Action | Files |
| --- | --- |
| new | 162, of which 49 contain old-arm spans |
| overwrote a partial master copy (same origin) | 11, of which 3 contain old-arm spans |
| overwrote a master file of another origin (`registry.rs` held the partial `dynamic.rs`; it is now baseline `registry.rs`, with `dynamic.rs` at `registry/dynamic.rs`) | 1 |
| already present in full | 1 |

52 copied files contain old-arm spans (pairs-audit `dead2.json`). Those spans were not removed.

**Placement**
- ck-exec files go to the crate root at their module path, with two exceptions:
  - `lib.rs` becomes `exec_root.rs`. Its `mod` lines are dropped, it gets `use crate::*;`, and the crate root gets `pub use exec_root::*;`.
  - `session.rs` becomes `exec_session.rs`, because master already has `session/` from ck-wire and ck-server.
- ck-wire `codex_client.rs` becomes `wire_codex_client.rs`, because its name collides with ck-exec's.
- ck-core `config/credentials.rs` becomes `credentials.rs`.
- ck-translate files go under `translate/`; `lib.rs` becomes `translate/mod.rs` with only the `mod` lines of copied files kept.

**Rewrites (regex only):**
- `ck_core::config::credentials` → `crate::credentials`;
- `ck_core::config` → `ck_config`;
- `ck_core::gostr` → `ck_config::gostr`;
- `ck_core::`, `ck_wire::` and `ck_exec::` → `crate::`;
- `ck_wire::codex_client` → `crate::wire_codex_client`;
- `ck_translate::codec` → `crate::codec`;
- `ck_translate::` → `crate::translate::`;
- crate-internal `crate::` paths adjusted for the renamed ck-exec/ck-wire/ck-core/ck-translate modules.

103 `pub mod` lines were added to `lib.rs`.

## Round 1 (after copy and rewrites)

`cargo check -p ck-provider`: 471 errors, all name resolution (E0433 417, E0432 43, E0425 2, other 9). rustc stops before type checking.

| Class | Count | Main causes |
| --- | --- | --- |
| a mechanical | 357 | 349 external crates or features missing from `ck-provider/Cargo.toml` (gjson 195, uuid 48, serde_yaml_ng 31, getrandom 19, btls 14, tokio-tungstenite 9, libc 7, http-body 5, …; wreq `ws`, async-compression brotli/zstd/deflate, futures-util sink); 7 data files (`include_str!`/`include_bytes!`) not copied; 1 module rename side effect |
| b seam collision | 3 | `candidate.rs` imports `crate::registry::{Registry, credential_prefix, provider_key, …}` (the slim registry is now baseline `registry.rs` + `registry/dynamic.rs`); `credentials.rs` `super::Config`, `super::AsJson` (baseline lived under `config/`) |
| c old arm / tokenizer | 16 | `tokenizer`/`codex_tokens` references in 8 files (`openai_compat_payload.rs`, `meta.rs`, `codex.rs`, `codex_exec.rs`, `gemini_stream.rs`, `meta_exec.rs`, `tokens.rs`, `xai.rs`) |
| d ck-translate / by-direction | 57 | see round 2 |
| f design gap | 1 | `wire_codex_client.rs` needs `codex_catalog` (L6 split) |
| unclassified | 37 | pair-module `mod`/`use` lines in `xlate/mod.rs` (the pair registry) — reclassified as c in round 2 |

## Round 2 (class a fixed by script: `fix_a.py`)

Mechanical fixes:
- **Cargo dependencies:** added 14 baseline dependencies with their baseline versions (gjson 0.8.1 with the vendored patch, uuid, serde_yaml_ng, getrandom, btls, tokio-tungstenite, libc, socket2, http-body, tower, httpdate, flate2, brotli-decompressor, rand), and turned on the baseline features (wreq `ws`, async-compression brotli/zstd/zlib/deflate, futures-util `sink`, chrono `serde`). `Cargo.lock` gained 208 lines.
- **Data files:** copied the 14 files that `include_str!`/`include_bytes!` read.
- **Fixtures:** the three credentials fixtures landed one level too high; moved them under `ck-provider/tests/fixtures`.
- **Rename:** finished the `session` → `exec_session` rename in `exec_root.rs`.

`cargo check -p ck-provider`: **112 errors, all still name resolution** (E0433 89, E0432 22, E0425 1).

| Class | Count | What it is |
| --- | --- | --- |
| a mechanical (found this round) | 36 | Executors reach ck-translate's top-level codec modules (`responses` 16, `anthropic` 6, `gemini` 5, `images` 4, `search` 3) and `mime`; after L1 these live at `crate::codec::<proto>`. The round-1 rewrite sent them to `crate::xlate` |
| b seam collision | 3 | as in round 1 |
| c old arm / pairs / tokenizer | 16 + 18 + 35 | tokenizer: 16 references in 8 files. Pair translators: 18 references from the **Antigravity pair files** (`xlate/antigravity_claude.rs` 7, `antigravity_responses.rs` 4, `antigravity_chat.rs` 3, `antigravity_gemini.rs` 2) and from `apply_patch_responses.rs` and `responses_tools.rs` (1 each) to other pair modules: `gemini_gemini` 5, `gemini_responses` 5, `gemini_chat_request` 2, `gemini_responses_response` 2, `claude_responses` 2, `gemini_chat_response` 1, `openai_claude` 1. Pair registry: 35 `mod`/`use` lines in `xlate/mod.rs` |
| f design gap | 1 | `wire_codex_client.rs:577` uses `codex_catalog` (L6 places it in ck-model-catalog, which ck-provider may not depend on) |

## Round 3 (more mechanical fixes only: `fix_r3.py`, log in `/var/tmp/exp-work/r3.log`)

- **Codec paths:** `crate::xlate::{responses, anthropic, gemini, images, audio, video, search, chat, media, live, codec}` → `crate::codec::…`.
- **Registry paths:** `crate::registry::X` → `crate::registry::dynamic::X` for items now in `registry/dynamic.rs` (60 rewrites, including `candidate.rs`).
- **Credentials paths:** `super::Config`/`AsJson` in `credentials.rs` → `ck_config::`.
- **`go_upper`:** added to ck-config's `GoStr` (baseline `gostr.rs:79,89-91`, missing from the partial copy, already flagged by L1).
- **Copied only so rustc reaches type checking (evidence for classes c and f, not a proposal to keep them):**
  - the remaining ck-translate files, i.e. all 48 pair translators, the pair registry `lib.rs`, `boundary`, `mime` and `realtime`;
  - `tokenizer.rs`, `codex_tokens.rs` and tiktoken-rs 0.7;
  - `codex_catalog.rs`.

`cargo check -p ck-provider`: **4 errors, all type errors**. Name resolution is finished, and wfcheck passed.

| Error | Where | Class |
| --- | --- | --- |
| E0599 `go_upper` ×3 | `aistudio.rs:110`, `devin_models.rs:186,190` | a (ck-config partial copy); fixed by the `go_upper` addition above |
| E0061 `selection_model` takes 3 args | `candidate.rs:451` (slice-2 code) calls the slim 2-arg version; baseline `registry/dynamic.rs:1729` takes the OAuth alias map first | b |

After the `go_upper` addition, **ck-provider, with about 98,800 baseline lines added, has exactly one error, in slice-2 code**. Not fixed (class b).

## Round 4 (probe copy `/var/tmp/exp-probe`, workspace check)

To see the downstream seams I copied the worktree to `/var/tmp/exp-probe`. Probe-only changes:
- one placeholder argument at `candidate.rs:451`, marked `// exp-probe only`; it is not a fix and not applied to `cnx-exp`;
- the same mechanical registry path rewrite in ck-server.

`cargo check --workspace` (lib targets): ck-config, ck-quota, ck-data-control, ck-stream, ck-utils and ck-provider compile. **ck-server has 15 errors, all in `flow.rs`** (E0308 6, E0061 4, E0560 2, E0432 1, E0425 1, E0599 1). `cooker` is not reached.

### Final classification

| Class | Count | Per file | Cause |
| --- | --- | --- | --- |
| a mechanical | 0 remaining | — | all cleared by script |
| b seam collisions | 16 (15 ck-server + 1 ck-provider) | `ck-server/src/flow.rs` 15, `ck-provider/src/candidate.rs` 1 | see below |
| c old arm / pairs / tokenizer | 0 compile errors once the files are copied; the hand work is removal | 52 copied files contain old-arm spans; 8 `Counted::Local` branches; pair use from executors (round 1: `pair` 23, `Error` 13, `APPLY_PATCH_UPSTREAM_ERROR` 11, `translate_token_count` 9, `RequestCtx`/`ResponseCtx`/`StreamTranslator` about 12) | old arm, pairs and tokenizer still compile in; deleting them is span-level work |
| d client-side / by-direction | 0 | — | every executor reference resolved to `crate::codec::<proto>` items L1 kept in ck-provider; no client-side-only item was needed by provider code |
| e ck-server/runtime types | 0 | — | provider code needs no server types |
| f design gaps | 1 | `wire_codex_client.rs:577` | needs `codex_catalog` in ck-provider, against L6's placement in ck-model-catalog |

**Class b in detail** (each is a slice-1/2 seam meeting the baseline file it replaced):

1. **Two `ExecError` types (4 × E0308, `flow.rs:1182,1188,1206,1217`):** cooker-next's slim `ck_provider::error::ExecError` (2 users) against the baseline `ck_provider::exec::ExecError` (70 users in the copied code). This is a duplicate type set: one of them must go, keeping the slice changes.
2. **`Attempt`/`Request`/pipeline seam (5 errors):**
   - E0560 `Attempt` has no field `timeouts` (`flow.rs:710,1170`);
   - E0432 `types::{ResponseReaders, UpstreamTimeouts}` (`flow.rs:56`);
   - E0061 `Request::owned` arity (`:1172`);
   - E0061 `pipeline::start` takes 5 args, 6 given, because `readers` was added (`:1173`).

   Overwriting `types.rs` and `pipeline.rs` with the baseline undid the slice-2 DataRef change (D6: Attempt carries the full Credential, no `Store`, `Streams` brings the ingress reader). The copied provider code has 9 direct `.store` uses (35 files mention `Store`).
3. **Registry signatures (2 + 1 E0061):** baseline `execution_models`/`selection_model` take the OAuth alias map (`flow.rs:559,571`, `candidate.rs:451`).
4. **Config shape (2 E0308):** `credentials::from_config` and `Registry::build` take the baseline `&Config` instead of `CompatEntry`/a bool (`flow.rs:92,96`). This is L2's planned CompatEntry swap.
5. **Slice-1 helpers gone (2):** `OpenAICompatExecutor::new` (`flow.rs:103`, E0599) and `openai_compat_exec::include_usage` (`flow.rs:368`, E0425).

Not measured: `--all-targets`. Test supports, for example `ck-provider/tests/support/mod.rs:25`, use `ResponseReaders`/`UpstreamTimeouts`, so tests will add more seam errors. Also not measured: `cooker`, which sits behind ck-server, and anything hidden behind ck-server's errors.

## Hand-work estimate per class

| Class | Work |
| --- | --- |
| a | Done by script in about 1.5 h, including three passes to find the rewrite rules. A reusable rule set now exists (`copy.py`, `fix_a.py`, `fix_r3.py`) |
| b | Small surface, high risk: about 16 lib errors plus test-support seams, concentrated in `types.rs`/`pipeline.rs`/`error.rs` (re-apply slice-2 D6 to the baseline files, settle on one `ExecError`) and `flow.rs`. Estimate 0.5–1 day for one writer, then the High-risk review, because it is the money/attempt path |
| c | The largest real job, and it does not block compilation: delete the old arm (pairs-audit §5.2, about 13.5k lines in 52 copied files plus 48 pair files and the pair registry), the 8 `Counted::Local` branches and the tokenizer, then do the contract-arm rebuilds (pairs-audit §5.3). One finding matters here: the **Antigravity exception is not 5 files**, because its pairs call `gemini_gemini`, `gemini_responses`, `gemini_chat_request`/`_response`, `claude_responses` and `openai_claude` (18 references). Keeping Antigravity's pairs means keeping those pair modules too, or moving the called helpers into the Antigravity adapter |
| d | None found at compile level. By-direction placement of client-side code is L4's job and does not block provider code |
| e | None |
| f | 1: decide where `codex_catalog` lives so that `wire_codex_client` can call it (inject it, or keep the client-catalog data in ck-provider as L6's P1 already did for `codex_client_models`) |

## Judgement

**A single ck-provider integration branch is feasible, and the per-unit order of lane-schedule §6 is not needed for ck-provider.**
- Copying all remaining provider code at once compiles down to one slice-2 seam error within ck-provider, after about 1.5 h of scripted, mechanical fixes. Classes d and e are empty.
- The module cycles that forced the unit split are internal to the crate, and rustc resolves them.
- The real work is:
  1. one focused seam unit: re-apply slice-2 D6 to the baseline `types.rs`/`pipeline.rs`/`error.rs`, one `ExecError`, the registry and config call sites in ck-server `flow.rs`. It is High risk, small and done by one writer;
  2. old-arm, pair and tokenizer removal plus the contract-arm rebuilds. These parallelise by provider directory, because the tree already compiles and each deletion can be checked with `cargo check`/tests per provider.

Suggested shape:
- Land the scripted bulk copy and the seam unit first, as one writer.
- Then up to 3 writers, each owning disjoint provider files:
  - core/openai-compat/Claude/Codex;
  - Gemini/Vertex/AI Studio/Antigravity;
  - xAI/Kimi/Meta/Devin.

  Each removes its old-arm spans and pairs, does its contract-arm rebuilds and brings its baseline tests (`exec_*`).

**Caveats:**
- Compiling is not behaving.
- `--all-targets` and `cooker` were not checked.
- Copied but unused code will raise dead-code warnings once the old arm goes.
- `cargo check` does not run tests: the baseline `exec_*` suites remain the acceptance gate per provider.
