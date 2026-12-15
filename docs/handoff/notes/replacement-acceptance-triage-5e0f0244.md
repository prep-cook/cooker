# Replacement acceptance triage at 5e0f0244

Use `openspec/changes/reorganize-dataflow-architecture/tasks.md:85–89` and `acceptance.md` as the gates. This is a scope and dependency note, not a coverage or pass report. The two pending Antigravity commands are a refactor baseline, not a replacement discriminator.

## Local gaps need distinct, reachable actions

- Responses cancellation (S1): the historical exact `54f0d154` mounted log `size-provider-responses-bd22fcfa/evidence/candidate-resume/mounted.log:20` passes `background_turns_publish_cancel_or_delete_once`. Its held JSON mock receives the operation but does not deliver an answer before the owner cancel; it proves public queued/background resource behavior, not cancellation of an ordinary native foreground stream after the first content. On `5e0f0244`, `crates/ck-server/src/flow.rs:744–746,848–869` creates a request cancellation token for a socket or separately queued, non-streaming Generate background request. `inference/responses_state.rs:311–351` cancels a registered pending resource and denies `NotBackground`. Do not add a route or change the producer solely to test ordinary foreground `/cancel`. Keep an active-producer runtime shutdown or actual in-flight revocation witness separate from HTTP detach and the socket lifecycle. Reuse an existing reviewable product seam rather than replay the known background test.
- Management: existing browser `403` tests do not establish an authenticated lower-privilege management principal. Confirm a supported principal and positive control before attempting denial; do not treat cross-origin or missing auth as a role result.
- Devin CLI: build a separate positive observation only if the existing loader admits an ordinary synthetic file fixture without direct provider/state overrides or live login. The prior Codex and general catalog positives are complete for their historical tree and must not be replayed as a substitute.

## Convergence and owner gates

- Final-tree only: full behavior/55 scenario mapping and Rust differential matrix (11.1–11.2); original backend/UI/harness/fmt/Clippy/deps/notice/size, paired performance checks (11.3); verified commands, joint backup recovery including corrupt/incomplete cases (11.4); independent fixed-diff/acceptance (11.5). Existing scoped receipts are reusable references for designing these runs, not combined results.
- Design/operational blockers: Count ownership has no independent verdict. RESP needs its existing same-tree precondition and an authenticated real live sender/no-replay proof; do not wire it early. The image line requires its already-requested, approved Linux Buildx executor and source-free OCI run/export proof. Signing, publication, production deploy and cutover stay separate.
