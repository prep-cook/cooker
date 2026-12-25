# Open questions

## Settled

- 2026-12-24: 「三份都算（建議）」. Devin reports the prompt as uncached, cache-write and cache-read tokens. All three count as input and are charged. This applies to new requests only; nothing is charged afterwards for earlier ones.
- 2026-12-24: 「停用，直到人工啟用或重新登入（建議）」. An Antigravity login that the upstream answers with 403 `PERMISSION_DENIED` and the `ErrorInfo` reason `TOS_VIOLATION` is disabled until a person enables it or logs in again. Every other 403 keeps its 30 minutes.
- 2026-12-24: 「四個都照建議改」. Four behaviours change when the management API moves to `/admin/v0`: a batch write of credentials needs a document hash for each item and is refused when it does not match; no request deletes all credentials, each file is named; draining the usage queue is a `POST`, and it still consumes; management answers may be read cross-origin only by the origins the settings list. They are built in later pull requests.
- 2026-12-24: 「之後我們前端應該是要再次重新設計一下和分離的 這個cooker應該淪為後端only」. This repository becomes the backend only. For releases: 「倉庫只有後端，發布時帶入指定版本的管理頁」, so a release takes in the dashboard at a named version.
- 2026-11-13: 「API 要不直接从 v0 开始计，不要向后兼容」. The management API starts at EXPERIMENTAL `/admin/v0` with no backward compatibility: a moved route loses its old form in the same change. See the Exceptions in [REQUIREMENTS.md](../REQUIREMENTS.md).
- 2026-12-24: 「預設擋下，設定裡可以列出允許的網站和網域」. Management refuses requests that another web site started and host names other than IP addresses and `localhost`; `management.allowed-hosts` lists the exceptions. A panel on another site and a domain behind a reverse proxy each need an entry after the upgrade.
- 2026-12-24: 「拒絕並回 400」. The management API refuses a secret or a card number in plain text with 400. The error names the field and never repeats the text. Only clear formats count: `sk-…`, `ghp_…`, a Bearer value, a JWT, and a card number that passes the Luhn check. Fields meant to hold a secret are not affected. See [Text that is refused](CONFIGURATION.md#text-that-is-refused).

- 2026-12-05 — **“显式版本化 (Recommended)”**: keep the five existing observation routes in `obs1.v1`; only the proven Count rejection uses `obs1.v2`. An old binary needs a verified compatible observation snapshot. Preserve the stopped newer observations separately; do not rewind config or quota. See [Backup and restore](BACKUP-RESTORE.md).

- 2026-12-05 — **“只记已证事实 (Recommended)”**: for an explicit upstream protocol error after HTTP streaming has started, retain the proven protocol origin and terminal phase, omit status when not supplied, and preserve the client-facing error, retry and accounting.

- 2026-12-04 — “由 cooker 独占持久目录 (Recommended)”. The persistent Docker observation directory is exclusively administered by cooker; see the deployment contract in `README.md`.

- 2026-12-04: “先交请求和尝试观测 (Recommended)”. Count gateway executor dispatches, not transport sends. Report selected target/model separately from outbound model; physical sends are unknown, and outbound model is unavailable without a typed producer. No exception or policy change.

- 2026-12-04: “观测独立推进 (Recommended)”. Structural observation may proceed independently of the proposed refresh patch after independent pre-code review. Existing refresh and all review and release gates are unchanged.
- 2026-12-04: “请求内区分 (Recommended)”. Distinguish uncatalogued selected models only within one exchange, by exact equality and a bounded request-local ordinal. Export neither spellings, hashes nor mappings. Capacity loss discards observation, not forwarding.

- 2026-12-04: “仅修无参数请求 (Recommended)”. For native Gemini generation on the `gemini` executor, restore forced-alias wire compatibility only when neither `alt` nor `$alt` is explicit. Preserve the existing behavior for every explicit spelling, including bare, empty, and `sse` values; baseline explicit-alt parity remains separate.

- 2026-12-23: With observation off, the lease that made a token-count attempt receives its `Selected::Neutral` outcome, and the RESP `errors` channel publishes from that outcome. No separate typed proof of the upstream rejection is needed.

- 2026-11-21: 「统一为包含思考」. Output tokens include reasoning tokens. A Chat client's `completion_tokens` includes `completion_tokens_details.reasoning_tokens`, with no exception for one source.

- 2026-11-19: “Keep 65536 (Recommended)”. At most 65536 requests hold an ID at once; a full set answers 503 `server_busy`. It is not a setting.

- 2026-11-29: 「仅本机回环 (Recommended)」. The pprof debug listener is off by default and separate from the main listener. It accepts verified loopback bindings only, with no wildcard or remote access.
- 2026-11-29: 「移除并返回 404 (Recommended)」. `/debug/pprof/cmdline` is absent from the index, returns 404 to direct requests and does not read process arguments.
- 2026-11-29: 「停止可取消采样 (Recommended)」. Disabling pprof or changing its address stops accepting and cancels interruptible work. Native work already running is tracked until it exits; a timeout or a dropped join handle is not proof that it stopped.
- 2026-11-29: 「仅允许这两种情况 (Recommended)」. On the pprof listener, only the bodyless HTTP/1 400 or 431 that the transport sends for a malformed or oversized head may omit `Cache-Control: no-store`. Every response from the service includes it, and none echoes request data. The 60-second sampling ceiling is unchanged.

- 2026-11-29: 「两次共扣 14 个」。One outer admission authorizes separate charges for actual reported private Chat judge usage and for each actual metered attempt. A judge reporting 4 and an answer reporting 10 move a control balance from 100 to 96 to 86; the answer still reports 10. Unsent attempts, Jev and count do not debit. Replay does not charge again.

- 2026-11-26: “我说，日志不要考虑任何隐藏问题，因为日志是给我们自己用来看的”。Treat explicitly enabled capture as an operator diagnostic, not a public view. Preserve operator-useful detail instead of blanket body omission. The repository's Secrets rule still applies to storage, including private spill files. This statement grants no access, default-capture, or secret-storage exception.

- 2026-11-22: “完整返回（推荐）”。AI Studio delivers both valid SSE events when one relay chunk contains two. Chat clients receive the full text and a normal completion; quota uses the reported upstream usage.
- 2026-12-30: “就这样吧，我暂时没有别的模型了”。No additional review model is available now. Retain the Astra review within its recorded scope. This answer does not approve a fixed High-risk range or grant an exception.
- 2026-12-24: 「額度扣除算扣費，用現有測試當依據；帳本標成不適用」. Quota debits count as charges, and the present `ck-quota` tests are the evidence for `money-idempotent`. The `ledger` rule does not apply. See the Enforcement rows in [REQUIREMENTS.md](../REQUIREMENTS.md).
- 2026-12-24: 「照規則拒絕」. A setting that nothing reads is refused, not ignored: `requests.streaming.keepalive-seconds` and `requests.streaming.send-keepalive-before-ft` are unknown settings.
- 2026-12-24: 「最多等 30 秒，之後切斷並結算」. After the stop signal, HTTP responses in progress have 30 seconds in total; then they are cut and the reported usage is charged and saved. See [INSTALL.md](INSTALL.md).
- 2026-12-24: 「改成規則的格式，管理頁一起改」. `/admin/v0` errors take the `errors` array of [crates/AGENTS.md](../crates/AGENTS.md), "Management error catalog", and the dashboard and the CLI change with them; the old fields are gone and there is no compatibility switch.
- 2026-12-24: 「馬上停，只有要求可接回的請求才繼續（建議）」. A client that disconnects from an ordinary HTTP request cancels the upstream request at once; the usage reported so far is charged. A request of a key with a quota is the exception: it is read on for at most 30 seconds to collect its usage, as a WebSocket turn is. Only a background response, or a request that asked for a resumable stream with `X-Ck-Stream-Cursor`, runs to the end. Live sessions and Responses WebSocket turns keep their rules. See [CLIENTS.md](CLIENTS.md), "When a client disconnects".

## Open

- CI does not build or test the `ck-server/pprof` feature, so the CPU profiler and symbol resolver are unchecked there.

- Not verified as of 2026-12-23: requests to real upstreams, a load test that compares each reported usage with the total charge, and recovery when the process stops during a save.

- Authorized request capture must retain operator-useful detail without persisting credentials or private continuation references, even in an unpublished spill. The narrow free-text projection exposed a separate valid synthetic caller key. Prove which sources and fields may be retained safely before writing; the isolated patch cannot be adopted. Keep existing access, default/forced-error capture, retention, forwarding and settlement behavior.

- High-risk adoption for `reorganize-dataflow-architecture` still requires the repository's independent review. With no additional model family available, an owner can review the fixed ranges and assembly seams. Continue local implementation and verification without adopting the unreviewed ranges.
