# OpenSpec 8.2 native continuation bindings: diagnosis and implementation plan (partial)

Candidate: `7147b9579cde3466be97fd693d9de8f802f00a55` (detached at `LOCAL_ARTIFACTS/cnx-native-bindings-7147`).
Baseline: `BASELINE_546ca49d`.
Status: partial evidence saved early per steering; unverified points are explicitly marked.

## Confirmed defect shape

`crates/ck-data-control/src/continuation.rs` stores exactly one optional `NativeBinding` in each published `Entry` (`binding: Option<NativeBinding>`, candidate lines 179, 232, 267). `Index::fill` writes it once, `Index::native_binding` returns it once, and `Index::invalidate_native` either clears that single value or leaves it. There is no versioned collection and no representation for more than one binding.

`crates/ck-server/src/inference/responses_state.rs` carries one `Option<NativeBinding>` through `Progress`/`Publication::ended` and passes it to `Index::fill` (candidate lines 83, 117, 131). `crates/ck-server/src/flow.rs` line 2056 constructs at most one `NativeBinding` for a completed attempt from `NativeObservation::Stored`.

This confirms the coverage-matrix symptom: one optional binding per published entry, while requirement 8.2 calls for versioned 1:N bindings.

## To be verified before approval

The following sections are pending source inspection: exact owner/key isolation rules, native provider observation semantics, fingerprint construction, revocation/expiry triggers, restart/publication expectations, concurrency invariants, memory/storage bounds, baseline comparison, and the smallest implementation boundary.
