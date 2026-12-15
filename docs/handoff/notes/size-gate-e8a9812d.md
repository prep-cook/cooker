# Close the unchanged Rust size gate from `e8a9812d`

Source: `size-translate-unratcheted-adba7e8d/evidence/continue-65c84516/size.log` (exit 1). The 300 current diagnostics are 158 file and 142 function keys. This partitions every key by owning crate. The first count uses test paths; the second includes production **and** unclassified inline tests.

| Owner scope | Test paths | Other paths | Required local verification route |
|---|---:|---:|---|
| `ck-provider` | 25 | 150 | Group by executor or codec family. Run affected existing provider library, translation fixtures and closed local execution control before moving production code. Known top buckets are `src/xlate` 46 and `src/codec` 16 total. Credentials and refresh remain separate high-risk behavior packets. |
| `ck-server` | 27 | 45 | Partition management 33, runtime 9, Flow 8, store 6, Realtime 5, observation 3, selection 3 and remaining 5. Use the existing owner-path tests for routing, auth, persistence, quota, cancellation or observation as applicable. Code that controls rights, durable writes or quota requires the existing high-risk review. |
| `ck-translate` | 15 | 6 | Close the entire test scope as below. Then separately prove unchanged egress, multipart and normalization/history behavior for the six product keys. |
| `cooker` | 11 | 1 | Existing exact integration test targets first; protect service startup, profile, DB and quota with real local workflows. |
| `ck-config` | 1 | 4 | Existing parse/round-trip and validation tests. |
| `ck-data-control` | 2 | 3 | Existing selection, continuation, and owner-contract tests; review any behavioral change before coding. |
| `ck-quota` | 2 | 3 | Existing charged-once, persisted revision and recovery tests; no weakening of money or storage proof. |
| `ck-model-catalog` | 0 | 4 | Existing local import and projection tests. |
| `ck-stream` | 0 | 1 | Existing stream tests at the actual implicated owner; preserve detach/drain behavior. |

## Next whole test scope: `ck-translate`

Use the current checker's exact 15 test keys, not a string search for `mod tests`. Two keys are `--lib` `history_tests`; the other 13 are owned by integration targets `anthropic_codec` (2), `exec_media` (2), `golden` (1), `interactions_codec` (2), `realtime_codec` (1), `request_overreach` (1), `chat_codec` (1), `video_codec` (1), and `responses_codec` (2). Keep untouched ratcheted functions at the same path and size. `exec_media.rs` alone has 647 lines in four existing ratcheted functions; shrinking the existing 250-line `media_requests_reach_the_upstream_in_the_official_shape` via equivalent test helpers can make the file cap reachable. The original `--update` may delete just that entry after actual shrink; no new entry or increase. Confirm the exact diagnosis and same runnable test targets before edits.

Compile-check the affected entrances after moving modules and before sealing. Then run the same actual inventory on the original and sealed trees without losing fixtures, timing/ordering assertions or existing ignores. This closes only the test portion of the crate (target 285 outstanding if all 15 vanish). The separate product packet should prove the six remaining library paths: Anthropic and Gemini egress, multipart, Responses normalize and history expansion, and Chat request normalization. A complete crate packet is successful when there are no `ck-translate` diagnostics left in the original checker, not when a chosen subset vanishes.

Across the other crates, verify the indicated test entrance **before** assigning source changes. The raw log names the remaining paths. Eight current oversize files potentially have over 600 total lines in anchored functions; confirm disjoint spans before calling that a true lower bound. Keep old cap, ratchet policy and checker unchanged. Report the exact removed, new and grown keys after each serial composition. The delivery gate ends only at exit 0 on the final sealed tree. This plan has no release authorization or completion estimate.
