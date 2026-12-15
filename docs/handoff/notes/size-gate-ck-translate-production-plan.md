# Close the six remaining production codec size keys

Plan for `13004555ba4d171c1adb0c1941dc95375a9b7930`, only if the independent test-layout review accepts that tree. It is not adopted yet. Medium mechanical-refactor packet: no protocol, stored data, accounting, auth, quota or capability semantics change. Stop if preserving an existing branch requires a behavior change.

| Exact production scope | Current finding | Boundaries to preserve |
|---|---|---|
| `crates/ck-translate/src/anthropic/egress.rs` | 640-line file, no ratchet | Move a coherent existing emission group to a child; keep raw shape, optional fields, metadata outcomes, ordering and refusal behavior. |
| `crates/ck-translate/src/gemini/egress.rs` | 709-line file, no ratchet | Move an existing output/render group; preserve native versus translated encoding, terminal order and existing opaque/drop behavior. |
| `crates/ck-translate/src/multipart.rs` | 605-line file, no ratchet | Move existing types/helpers only; preserve boundary parsing, limits, incremental remainder and malformed-body error order. |
| `crates/ck-translate/src/responses/request/normalize.rs` | 619-line file, no ratchet | Move existing preservation/normalization helpers; preserve caller shape, ordering, unknown-field/omission behavior and first error. |
| `crates/ck-translate/src/chat/request_messages.rs::normalize_message` | 83-line function, no ratchet | Extract one meaningful substage, preserving equivalence of explicit null, absent, malformed and valid fields. |
| `crates/ck-translate/src/responses/history/expand.rs::expand` | 81-line function, no ratchet | Extract a preexisting stage without changing order of history expansion, quota/limit-related refusal, identity checks or resolution. |

Before edits, record runnable baseline results for the existing `anthropic_codec`, `gemini_codec`, `chat_codec`, `responses_codec`, `images_codec` and `boundary_codec` integration targets plus `--lib history_tests::`. Verify that their selected names reach the six seams; add an already-existing adjacent target only if needed rather than adding fixtures for coverage counts. Use isolated synthetic loopback, verified read-only source and UI, offline locked Cargo and private runtimes. After extraction, compile-check affected test entrances, then seal and run identical selected cases exactly once. Compare outcomes, ignore inventory, fixture bytes and the original size-check output. Only these six keys may disappear; do not touch the ratchet or report overall pass (expected global 279/1). Zero remaining `ck-translate` diagnostics would close this crate, not the workspace or image. Independent fixed-diff review after actual checks.
