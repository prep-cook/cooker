# Remaining gate batches and next local acceptance gap

Anchor: private tree `54f0d154`, `size-provider-responses-bd22fcfa/evidence/candidate-resume/size.log`, 268 findings and exit 1. This is the adopted-tree inventory before #175, not #175's result. The counts come from exact checker keys. The graph's November 28 coverage is stale for these scopes, so use the sealed source and actual rule output.

## Size gate batches

- `ck-provider/src/xlate/`: 46 findings, distinct from the already-clean standalone `ck-translate` crate. Filenames group into Antigravity (10 including support), OpenAI (8), Claude (7), Gemini (7), Responses (5), Codex (3), and six misc. groups of one. Group by actual call path and shared tests, not by these filename prefixes alone. First bound a coherent Antigravity set using `ck-translate/tests/exec_antigravity.rs` and a directly affected codec/protocol selector where needed. A single >2,000-line Responses adapter need not share one edit with every smaller Antigravity file just because the test entrance overlaps.
- `ck-server/src/management/`: 33 findings including 11 test-like keys. Separate test-only extraction and production money/login paths. Do not treat successful refactor work as permission to alter an authorization or storage boundary.
- `ck-provider/src/codec/`: five findings at this anchor: Anthropic (#175 in progress), Gemini candidate, images response, media and Chat deferred. Verify each against its own existing codec and executor entrance. Combine only changes that actually share a test build with fair coverage. Do not repeat the prior Responses work.
- Remaining crates: batch by module and shared test seam. Take the pre-edit baseline once per exact input and preserve its results through resumptions. Keep one serial adoption lineage, stop after a genuine failure, and do not claim throughput from watchdog wall time or count a grandfathered physical exceedance as a fresh gate finding. Recompute inventory after adoption; only gate exit 0 closes size work.

## Acceptance gap

#17's ordinary management import and clean DB-only restart have scoped receipts. What is missing is a successful authentication with insufficient permission for an existing management action. The existing browser test in `crates/cooker/tests/slice_route/management_http.rs:30–72` exercises origin/session behavior; its `403`s are not role checks. Before scheduling a run, identify a supported lower-privilege management principal and its allowed positive control on the current sealed source. If none applies, record the contract gap and do not fabricate authority or add an API just to satisfy the matrix. Retain the successful Codex/general CLI cold-start receipts separately; do not replay them to chase the remaining Devin projection.
