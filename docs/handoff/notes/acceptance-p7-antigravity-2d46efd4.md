# P7 Antigravity: evidence links for OpenSpec 11.1

Inventory anchor: `openspec/changes/reorganize-dataflow-architecture/acceptance.md:53` (`P7 Antigravity`). The matched source is the sealed `2d46efd46da619ca0c3866410274e89e24c81c0f` candidate; it is not the final candidate and is pending source review. No execution was added for this note.

| Behavior | Current source and evidence | Limit |
| --- | --- | --- |
| Request/response translation for Chat, Gemini and Interactions | `crates/cooker` replacement uses the `ck-provider/src/xlate/antigravity_*` adapters. `crates/ck-translate/tests/golden.rs:432` loads the pair fixture matrix. `antigravity-candidate-5e0f0244.MmkSWVJs/evidence/final/golden.log:15–17` records the filtered `reference_goldens` test passing; the isolated baseline `golden-coverage.txt` inventories those three distinct Antigravity pairs. | This is an existing fixture comparison, not a new Rust baseline differential. The nine out-of-scope sibling tests were filtered, not validated. |
| Recorded Antigravity executor attempts and client output | `crates/ck-translate/tests/exec_antigravity/recorded_exchanges.rs:364`, `evidence/final/exec_antigravity.log:15` under the same candidate. | Uses recorded fixtures, not a live upstream or deployment. |
| Provider response/reporting path and signature preservation | `evidence/final/exec_antigravity.log:14,16–19`: one outcome and reported-use check, one canonical stream reporting check, three signature checks. | Canonical reporting is not durable quota settlement under sustained load; no live refresh/account lifecycle claim. |
| Adapter dependency boundary | `crates/ck-provider/src/xlate/antigravity_support/mod.rs` scans both moved files using its existing allowlist. `evidence/final/import-boundary.log:14–16` records that exact test passing. | Architectural guard only, not a separate provider-functional scenario. |

P7 stays open for the final candidate and fixed `546ca49d` differential, the rest of the capability/model and credit scheduling paths named by the inventory, and applicable account lifecycle evidence. A move that preserved fixtures does not close the whole 11.1 or 11.2 check. Do not replay these already captured cases on the same bytes just to attach a new file name.
