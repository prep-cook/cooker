# 通道 server-responses-http

Base: `a2d63efddd366d5257455975c866e57cedf41d2e`; source `546ca49d`. High-risk criteria in `/var/tmp/brief-responses-http.md` and continuation-design §2/§6. At the original base the route table registers Chat, completions and Messages; reuse the existing Responses client codecs. Preserve one `flow` dispatch and settlement.

- [x] Real cooker HTTP red: Responses generate, scoped GET/DELETE/cancel, full-history resend; loopback, disk SQLite/quota.
- [x] T2: copy `ck-translate::responses::history` and baseline tests with source headers.
- [x] V3: split baseline response ID/index/scope into `ck-data-control::continuation`; keep stream handles, HTTP rendering, and publication in `ck-server`. Use the existing `Run`/`Finalizer` and its settlement gate. Reserve at commitment and decide publication before buffered terminal delivery. Integrate background/cancel with Runtime ownership, preserve no-charge for refused work.
- [ ] Verify existing Responses executors at the public boundary, native continuation and same-target repair (design §3 precedence), stream resume/WS or state exact outstanding obligations at checkpoint.
- [ ] Exercise route wiring, scope, history, retention/publication, cancellation and quota mutations one at a time under separate scratch source and target. Verify D1–D3, existing snapshot/rotation, formatting, strict Clippy, crate dependencies and full workspace. Every probe/test: `/var/tmp/netless timeout … env TMPDIR=/dev/shm CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/responses-integ-target taskset -c 0-3 cargo … --locked --offline`. No staged files or changes to tasks.md.

## Recovered evidence

- `/var/tmp/responses-integ-work/red.log` records `responses_history_is_published_and_deleted_under_its_owner` failing before route registration. `green2.log` records the same real HTTP test passing (1 passed, 43 filtered). This evidence does not cover background cancellation, eviction or native continuation.
- Recovery added real cooker coverage for queued/in-progress/completed/failed/cancelled/deleted states, foreign GET/DELETE/cancel, unknown/unretained history, and durable quota before shutdown. `recovered-http3.log`: 3/3. The upstream mock can hold a buffered answer without changing its bytes; no live network.
- `shutdown-red.log`: a held buffered background request kept shutdown waiting for the 15 s mock hold, then completed and charged 5. The Runtime now cancels its background request tokens before draining Finalizers. Cancellation stops new selections and interrupts retry waits; the existing Finalizer accounts for already reported usage. `recovered-http4.log`: 4/4 including the shutdown regression (no upstream release needed, no charge).
- Baseline expiry/eviction cases adapted to the real router and a local HTTP upstream with an injected `ck_stream::ManualClock`; `retention1.log`: 2/2. The 59/61-minute case proves expiry and legacy header-source isolation; four stream headers support 10 successive turns while the first is evicted, and a rejected continuation never dispatches.
- `recovered-http6.log`: 6/6 on the real cooker binary with disk config and quota. The same control reference reads a response via either supported key header, but a distinct **initialized** ref cannot view or continue it and retains all 10 tokens. A successful stream yields a retained response by `response.completed` and one canonical 7-token debit. A client that closes after `response.created` still gets a completed resource afterwards; one upstream request and one debit.
- `ported-history1.log`: all six baseline `history_tests` pass. Moved whole file with original assertions, changing the provider/client codec paths and invoking the already public Antigravity envelope adapter (`translate_request_envelope`) instead of its private helper. Existing history projection, compaction, provenance, and tagged Gemini signature semantics are tested in the new crate split.

## Seam handoff and retained source changes

- `ck-data-control::continuation` owns generic scoped slots and `ResponseId` (already locked getrandom 0.4.3); `responses_state` owns Axum handlers, retained stream handles, full history expansion and release. Legacy scope stores a SHA-256 key fingerprint plus source rather than a second plaintext key; control scope uses the reference only, before the flow rewrites the provider-facing caller. `GET`, `DELETE`, and `/cancel` take no provider or quota lease.
- `flow.rs` shared seams: capture scope in `handle` with the existing request view; prepare a `Turn` and an expanded upload before `Run`; one `Finalizer` selects on background/Runtime cancellation, settles reported usage then publishes the committed result before opening the existing gate. In `Delivery::first`, foreground reserves on first output or buffered `Done`; the retained `Arc<Streams>` holds the request/response even when the client drops. Retain `Protocol::Responses`, `Run`/`Finalizer` fields and retrieval egress when merging Gemini's operation and URL-model changes. Append Responses routes to the existing authenticated group in `routes.rs`; keep Runtime `responses`/`response_shutdown` adjacent to independent management state. No sibling files edited.
- `ck-provider` changes are visibility/re-exports only, to let client history adopt/copy record anchors and restore/prune provenance. `ck-translate::responses::history`, `expand` and `splice` are the baseline implementation with crate paths adjusted. No body re-render in the retention index, extra dispatcher or separate charging sink.
- `ck-data-control` adapted `Index::{reserve,start,fill,release,resource,lookup}` from `responses_state.rs` to generic retained entries and cancellation tokens, holding the lock only for slot changes; only successfully completed turns can fill. The explicit cancel/delete invokes the token after releasing the index lock. Late completion neither republishes deleted data nor makes a cancelled turn continuable (`cancelling_or_deleting_during_publication_never_revives_a_turn`).

## Isolated regression ablations

`cd /var/tmp/responses-integ-abl && /var/tmp/netless timeout 1850 env TMPDIR=/dev/shm CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=/var/tmp/responses-integ-abl-target taskset -c 0-3 python3 /var/tmp/responses-integ-work/ablate.py`. Each test: `timeout 220 taskset -c 0-3 cargo test --locked --offline ...`; each independent mutation restored in scratch. `ablate.log` and `abl-*.log`: all 10 mutations exit 101 due to test assertions, not compile errors.

| Mutation | Failing regression |
| --- | --- |
| Remove the POST route | `responses_history_is_published_and_deleted_under_its_owner` |
| Bypass published ownership for control refs | same (foreign GET) |
| Ignore a legacy key's header source | `an_idle_turn_expires_and_a_legacy_scope_uses_the_original_key_source` |
| Bypass background ownership for control refs | `background_turns_publish_cancel_or_delete_once` |
| Treat every turn as retained | `an_unstored_turn_and_an_unknown_turn_are_indistinguishable` |
| Discard completed publications | `stream_terminal_follows_publication_and_the_only_debit` |
| Stop signalling explicit background cancellation | `background_turns_publish_cancel_or_delete_once` (unexpected charged usage) |
| Allow a late finalizer to fill cancelled slots | `cancelling_or_deleting_during_publication_never_revives_a_turn` |
| Omit Runtime cancellation on shutdown | `shutdown_cancels_a_held_background_attempt_before_draining` |
| Keep evicted publications in a full table | `eviction_keeps_the_new_turn_but_refuses_the_first` |

Three further isolated mutations in `ablate-extra.log` also reached failing assertions: skip history expansion (`responses_history_is_published_and_deleted_under_its_owner`), cancel on client disconnect (`/var/tmp/responses-integ-work/abl-disconnect.log`), and delete without cancelling the held job (`abl-delete-cancel.log`). The initial 10 plus these 3 are checkpoint evidence only.

## Final evidence from the stopped worker

`recovery-workspace-final.log` contains 2,426 passed, 0 failed, 8 ignored (95 test summaries); `recovery-clippy-final.log` has a successful strict workspace Clippy run. Source and test changes predate the final logs. The Cargo.lock change only adds the existing `getrandom 0.4.3` dependency edge; no external package change. The worker reached the time limit after these runs, so check the actual combined candidate (including formatting and crate dependency directions) before approval; do not relaunch the isolated suite to reconstruct its result.

## Acceptance boundary

No OpenSpec task was marked complete. This checkpoint proves local HTTP Responses resource and generation behavior primarily through the Chat-compatible executor, not the complete protocol matrix. The `RHTTP-1`/`RHTTP-2`/`RHTTP-3` rows preserve native continuation/repair, `/v1/streams`, WS/realtime, other provider HTTP execution, compact/count, and final usage/RESP verification. The independent review must verify this fixed checkpoint and its eventual combined HTTP candidates. Remaining tests include post-commit error parity, the full baseline background/stream resume matrix, native-wire learning/cooldown and end-to-end provider selection across accounts. No real upstream, staging or commits.
