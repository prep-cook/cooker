# Open questions

## Settled

- 2026-12-15: “那你开到新的分支上去，我们所有的工作和接下来的工作都限制这个分支即可，不要再分支开花了”. Use `cooker-next` as the only development branch. This supersedes the initial plan to advance `master`. Leave `master` and the dated checkpoint unchanged.
- 2026-12-15: “新版接管根目录 我们在交接文档里用 git commit id 的方式记录代际即可”. Keep the new workspace at the root of `cooker-next`. Refer to the prior Rust generation by commit `546ca49dec5697ec84f8fb75015c2fafbc4574fc`. See [Handoff.md](../Handoff.md). This changes the handoff layout, not the functional acceptance, image or production gates.

- 2026-12-05 — **“显式版本化 (Recommended)”**: keep the five existing observation routes in `obs1.v1`; only the proven Count rejection uses `obs1.v2`. An old binary needs a verified compatible observation snapshot. Preserve the stopped newer observations separately; do not rewind config or quota. See [Backup and restore](BACKUP-RESTORE.md).

- 2026-12-05 — **“只记已证事实 (Recommended)”**: for an explicit upstream protocol error after HTTP streaming has started, retain the proven protocol origin and terminal phase, omit status when not supplied, and preserve the client-facing error, retry and accounting.

- 2026-12-04 — “由 cooker 独占持久目录 (Recommended)”. The persistent Docker observation directory is exclusively administered by cooker; see the deployment contract in `README.md`.

- 2026-12-04: “先交请求和尝试观测 (Recommended)”. Count gateway executor dispatches, not transport sends. Report selected target/model separately from outbound model; physical sends are unknown, and outbound model is unavailable without a typed producer. No exception or policy change.

- 2026-12-04: “观测独立推进 (Recommended)”. Structural observation may proceed independently of the proposed refresh patch after independent pre-code review. Existing refresh and all review and release gates are unchanged.
- 2026-12-04: “请求内区分 (Recommended)”. Distinguish uncatalogued selected models only within one exchange, by exact equality and a bounded request-local ordinal. Export neither spellings, hashes nor mappings. Capacity loss discards observation, not forwarding.

- 2026-12-04: “仅修无参数请求 (Recommended)”. For native Gemini generation on the `gemini` executor, restore forced-alias wire compatibility only when neither `alt` nor `$alt` is explicit. Preserve the existing behavior for every explicit spelling, including bare, empty, and `sse` values; baseline explicit-alt parity remains separate.

- 2026-11-29: 「两次共扣 14 个」。One outer admission authorizes separate charges for actual reported private Chat judge usage and for each actual metered attempt. A judge reporting 4 and an answer reporting 10 move a control balance from 100 to 96 to 86; the answer still reports 10. Unsent attempts, Jev and count do not debit. Replay does not charge again.

- 2026-11-26: “我说，日志不要考虑任何隐藏问题，因为日志是给我们自己用来看的”。Treat explicitly enabled capture as an operator diagnostic, not a public view. Preserve operator-useful detail instead of blanket body omission. The repository's Secrets rule still applies to storage, including private spill files. This statement grants no access, default-capture, or secret-storage exception.

- 2026-11-22: “完整返回（推荐）”。AI Studio delivers both valid SSE events when one relay chunk contains two. Chat clients receive the full text and a normal completion; quota uses the reported upstream usage. See the [OpenSpec decision](../openspec/changes/reorganize-dataflow-architecture/design.md#decisions).
- 2026-12-30: “就这样吧，我暂时没有别的模型了”。No additional review model is available now. Retain the Astra review within its recorded scope. This answer does not approve a fixed High-risk range or grant an exception.

## Open

- Authorized request capture must retain operator-useful detail without persisting credentials or private continuation references, even in an unpublished spill. The narrow free-text projection exposed a separate valid synthetic caller key. Prove which sources and fields may be retained safely before writing; the isolated patch cannot be adopted. See [the fixed listener evidence](../openspec/changes/reorganize-dataflow-architecture/verification/obs-1-safe-body-98e4b70.md). Keep existing access, default/forced-error capture, retention, forwarding and settlement behavior.

- High-risk adoption for `reorganize-dataflow-architecture` still requires the repository's independent review. With no additional model family available, an owner can review the fixed ranges and assembly seams. See the [combined evidence](../openspec/changes/reorganize-dataflow-architecture/verification/product-composite.md#frozen-diagnostic-assembly-speech-and-online-import). Continue local implementation and verification without adopting the unreviewed ranges.
