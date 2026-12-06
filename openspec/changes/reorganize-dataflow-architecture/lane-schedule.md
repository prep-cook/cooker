# cooker-next 迁移通道的类型级依赖图与重新切分

日期：2026-11-20。只读分析，基线 prep-cook/cooker `546ca49d`（`/var/tmp/cooker-baseline-546ca49d/crates`，863 个 `.rs`），迁移图为 cooker-next master `844ca31`（派生时；§6.1 复核到 `8478714`）的 `migration-map.md`（§2 行、§4 通道、§8 裁定）。


## 0. 结论摘要

- **原通道之间有环，且不止一个。** 按迁移图（§2 行 + §8 裁定）归属后，生产边把除 MASTER、L4 外的全部通道连成一个强连通分量，另有 L1 ↔ L4（§5）。这解释了 L1、L2、L3、L6 开工后反复改范围。
- **环的来源集中在少数文件。** 执行器契约与 HTTP 客户端（ck-exec `lib`/`types`/`pipeline`/`proxy` 等）、`config/credentials.rs`、流交换核心（`streams*`）、`registry/dynamic.rs`，以及散在 provider 文件里的 40 余个通用条目（`meta_wire`、`xai_url`、`encoding`、`claude_login` 回调等）。它们被 3 个以上通道使用，却归在晚的通道（§3，189 个骨干条目、66 个定义文件）。
- **断环只需移动归属与按职责拆文件**，不需要新类型、过渡视图或新 crate：新增骨干单元 P0（执行器契约与传输）、L2c（`config/credentials.rs`）、L3c（流核心与 L3a 中依赖后续单元的条目）；L6 拆为 L6a/L6b1/L6b2；L5 拆为 L5a/L5b/L5c/L5r/L5t。拆分后单元图无环（`schedule.py`：`cycles: []`）。
- **复核纠正**：完整 `Credential` 已在 master；L1 已合并；payload 已随 thinking 归 L6。
- **现在可开始**：L2c（High，约 1,700 行）与 L4（Medium，约 33,000 行，多为测试）。进行中的 L3a 应把 13 个文件中 231 处依赖 P0/L2f/L6b1/L6b2/L3c 的条目留给 L3c；L6a 应带入 payload 与 `for_each_model_name`。
- **3 个写入者的排期**（§6.3）：A：L3a → P0 → L5a → L5c → L9；B：L6a → L6b1 → L2f → L6b2 → L3c → L3b → L5r → L5t → L5b；C：L2c → L4 → L7 → L8；最后 L10 按子目录三路并行。关键路径 L3a → P0 → L5a → L5c → L9 → L10。
- **需父会话裁定**：Antigravity 契约臂仍用 §8 判定不迁移的 `ExecRequest`/`ExecResponse`/`ResponseBody`/`ExecStream`（51 处，§4），建议作为 Antigravity 适配器内部类型。

## 1. 方法与可复现性

脚本与数据都在 `/var/tmp/depgraph/`：

| 步骤 | 文件 | 内容 |
| --- | --- | --- |
| 1 抽取 | `extract.py` → `files.tsv`、`edges.tsv`、`test_spans.json` | 从每个 crate 根（`src/lib.rs`、`src/main.rs`、`build.rs`、`tests/*.rs`、`tests/*/main.rs`、`examples/*`）沿 `mod` 声明建模块树，处理 263 个 `#[path]`（被 `#[path]` 载入的文件按 mod.rs 规则解析子模块）与 `#[cfg(test)]`；863 个文件全部到达。逐文件解析 `use`（含嵌套 `{}`、`as`、`self`、`*`、`super`/`self`/`crate`/统一路径）与正文中的限定路径 `crate::…`、`ck_*::…`，以及“模块别名::条目”（如 `gj::get`）。每个条目按模块路径解析到定义文件；经 `pub use` 重导出与 glob 追到定义处；找不到时按名字在本 crate 唯一定义回退（标 `item?`/`module?`，共 336 条，其中生产代码 38 条）。共 21,180 条引用 |
| 2 测试标记 | 同上 | `tests/` 下文件、`#[cfg(test)]` 模块与条目、`#[test]`/`#[tokio::test]` 函数体为测试。`use` 引用按被绑定名字在正文的出现行判定：只在测试行出现的算测试边 |
| 3 归属 | `classify.py` → `edges_lane.tsv`、`lane_edges.tsv`；`classify_v1.py` → `*_v1.tsv` | 文件经 `/var/tmp/map-work/rules.py`（§2 行）得行与通道，再套 §8 裁定（见下）；`runtime/state.rs` 按行段拆到 L3a/L2f/L5/L7/丢弃；旧执行臂按行段丢弃（§4）。`use` 引用按绑定名字的每个使用行分别归属，所以同一文件内只在死代码里用的导入不产生边 |
| 4 聚合 | `lane_edges_v1.tsv`（原通道）、`spine.py` → `spine.tsv`、`spine_files.tsv`；`pair.py <源> <目标>` 查看某对通道的具体条目；`backedges.py <次序>` 列出某个次序下的回边；`inputs.py` 列出每个单元的输入 | |
| 5 重新切分 | `classify.py`（v2，默认）→ `units.tsv`（单元 → 文件 → 行数 → 是否测试） | §6 的提升与拆分都写在 `classify.py` 的 `L1_SHARED`、`P0_FILES`、`L3C_FILES`、`ITEM_HOIST`、`INTEGRATION_SITES` 与 `base_lane` 中，可直接复查 |

§8 裁定在 v1 中的实现：`thinking/` → L6；`payload` → L1p（L1 在 L2 之后的后续里程碑）；`binary_strings_go` → L2；`idle.rs` → L9；`management/watching` → L10；`ck-core/src/exec.rs` 观测类型 → L3a，旧臂类型 `ExecRequest`/`ExecStream`/`ResponseBody`/`ExecResponse`（`exec.rs:48-109,427-437,540-577`）丢弃；V18 集成测试按 §8 分到 L5/L4/最终验收；V11 的 `usage_record`、`request_logging`、`error_events` → L3b，其余 → L3a；协议对按 `pairs-audit.md` §2 分类：X/D/G/U/I 不迁移，A → L7，`claude_tool_args`、`gemini_web_search` → L7，`apply_patch` → L4；T4 的 `lib.rs`、`meta.rs`、`thinking.rs` 暂记 `DROP?`，`replay_cache.rs` → L7，其余 `T4?` 由使用者决定（§6）。

通道状态以 cooker-next master `8478714`（2026-11-20 复核）与各工作区为准：MASTER（ck-stream）、L2（领域部分）、L1 已在 master；L3a、L6a 在进行中（`/var/tmp/cnx-L3`、`/var/tmp/cnx-L6`）；其余未开始。副本状态由 `status.py`、`copyratio.tsv` 按各树文件头 `Source: prep-cook/cooker 546ca49d <路径>` 与副本行数判定，只说明有副本，不说明行为完整。

## 2. 通道间依赖边

按迁移图原通道（v1：§2 行加 §8 裁定，未做 §6 的提升）统计。引用按使用行展开后共 51,142 条，其中生产 38,536、测试 12,606；10,961 条的一端在不迁移代码中（§4），不计入下表。同一通道内部的引用不计。完整数据：`lane_edges_v1.tsv`（每对通道的使用处数、文件对数与 3 个不同源文件的例子），逐条：`edges_lane_v1.tsv`。

要点：

- 所有通道都重度依赖 L1（json/gjson、gostr、Format、codec 内部格式）。L1 在进行中，这些边不阻塞重新排期，只要求后续单元在 L1 合并后开始。
- 迁移图假设“与之无关”的通道之间实际有生产边：L3a → L6（134，registry/dynamic、registry、codex_catalog、model_router、thinking 后缀）、L3a → L5（53，执行器契约 `Executors`/`Attempt`/`Request`/`Started`）、L3a → L9（46，streams 的 `Exchange`/`Registry`/`Owner`/`Settled`、resume 的 `Uncommitted`）、L3a → L2f（99，完整运行时 `Credential` 与 `config/credentials.rs`）、L6 → L2f（26）、L6 → L5（17，`proxy.rs` 的 HTTP 客户端）、L5 → L8（28）、L7 → L8（80）、L8 → L10（52）。这些就是 L1、L2、L3、L6 开工后反复改范围的原因。
- 很多“通用”条目定义在以 provider 命名的文件里：`meta_wire.rs`（Go 风格 JSON 槽读取，L5/L7 用）、`xai_url.rs`（URL 与传输拒绝，L5/L7 用）、`kimi_http.rs` 的 `go_os`/`go_arch`/`expiration`、`meta_auth.rs` 的元数据合并、`devin_wire.rs` 的 `SensitiveWords`、`codex_exec.rs`/`gemini_exec.rs` 的 `encoding`、`claude_login.rs` 的回调与浏览器交互、`codex_quota.rs` 的 `Snapshot`、`replay.rs` 的 session 键。按文件名分通道会把它们放进晚的通道，造成环（§5）。
- 管理与服务端文件里也有通用条目：`management/api/multipart.rs` 的 `body`（媒体入口用）、`management/api.rs` 的 `percent_decode`、`management/api/oauth.rs` 的 `HeldLogin`/`LoginRejected`（配置存储用）、`net/listener.rs` 的 `ConnectionWork`（实时会话用）、`observability/api.rs` 的 `current_request_id`/`Clock`/`hide_key`。

生产边（使用处 ≥ 10）：

| 源通道 | 依赖的通道 | 使用处 | 文件对 | 例（源文件:行 → 条目 → 定义文件:行） |
| --- | --- | --- | --- | --- |
| L4 | L1 | 2397 | 219 | ck-translate/src/anthropic/egress.rs:54 -> Table -> ck-translate/src/codec/table.rs:26；ck-translate/src/anthropic/egress/envelope.rs:235 -> error_type -> ck-translate/src/anthropic/mod.rs:31；ck-translate/src/anthropic/request_stream.rs:1 -> * -> ck-translate/src/anthropic/request.rs:1 |
| L7 | L1 | 2062 | 105 | ck-translate/src/antigravity_chat.rs:50 -> json -> ck-wire/src/json.rs:1；ck-translate/src/antigravity_claude.rs:270 -> json -> ck-wire/src/json.rs:1 |
| L8 | L1 | 1397 | 123 | ck-exec/src/devin_auth.rs:389 -> json -> ck-wire/src/json.rs:1；ck-exec/src/devin_models.rs:9 -> GoStr -> ck-core/src/gostr.rs:75；ck-exec/src/devin_request.rs:10 -> GoStr -> ck-core/src/gostr.rs:75 |
| L5 | L1 | 1146 | 142 | ck-wire/src/codex_client.rs:16 -> GoStr -> ck-core/src/gostr.rs:75；ck-exec/src/lib.rs:250 -> RequestView -> ck-translate/src/codec/mod.rs:183；ck-exec/src/claude.rs:43 -> GoStr -> ck-core/src/gostr.rs:75 |
| L5 | L3a | 563 | 41 | ck-exec/src/lib.rs:274 -> ExecError -> ck-core/src/exec.rs:591；ck-exec/src/claude.rs:658 -> CaptureEvent -> ck-core/src/exec.rs:450；ck-exec/src/claude/cloak/compaction.rs:17 -> ExecError -> ck-core/src/exec.rs:591 |
| L9 | L1 | 446 | 64 | ck-translate/src/responses/history.rs:120 -> Error -> ck-translate/src/codec/mod.rs:77；ck-translate/src/responses/history/splice.rs:90 -> Error -> ck-translate/src/codec/mod.rs:77；ck-translate/src/responses/history/expand.rs:279 -> ClientCapability -> ck-translate/src/codec/mod.rs:286 |
| L8 | L3a | 399 | 57 | ck-exec/src/devin.rs:342 -> ExecError -> ck-core/src/exec.rs:591；ck-exec/src/kimi.rs:105 -> ExecError -> ck-core/src/exec.rs:591；ck-exec/src/kimi_auth.rs:278 -> ExecError -> ck-core/src/exec.rs:591 |
| L1 | MASTER | 391 | 103 | ck-translate/src/anthropic/content.rs:8 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-translate/src/anthropic/index.rs:15 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-translate/src/anthropic/request.rs:229 -> ScratchLease -> ck-stream/src/publication/scratch.rs:264 |
| L3a | L1 | 350 | 58 | ck-core/src/exec.rs:119 -> Format -> ck-core/src/format.rs:4；ck-server/src/http/egress.rs:71 -> Identity -> ck-translate/src/codec/event.rs:42；ck-server/src/http/gojson.rs:28 -> GoValue -> ck-wire/src/json.rs:2911 |
| L8 | L5 | 347 | 59 | ck-exec/src/devin.rs:384 -> Snapshot -> ck-exec/src/codex_quota.rs:374；ck-exec/src/devin_auth.rs:378 -> GoHeaders -> ck-exec/src/proxy.rs:393；ck-exec/src/kimi.rs:35 -> ensure_responses_usage_details -> ck-exec/src/openai_compat_payload.rs:395 |
| L6 | L1 | 281 | 26 | ck-core/src/registry.rs:225 -> GoStr -> ck-core/src/gostr.rs:75；ck-core/src/registry/devin.rs:21 -> GoStr -> ck-core/src/gostr.rs:75；ck-core/src/registry/dynamic.rs:24 -> GoStr -> ck-core/src/gostr.rs:75 |
| H? | L1 | 271 | 4 | ck-translate/src/apply_patch_responses.rs:1030 -> Format -> ck-core/src/format.rs:4；ck-translate/src/responses_tools.rs:298 -> json -> ck-wire/src/json.rs:1 |
| L7 | L5 | 244 | 30 | ck-exec/src/antigravity.rs:201 -> status_err -> ck-exec/src/types.rs:239；ck-exec/src/antigravity_auth.rs:294 -> proxy -> ck-exec/src/proxy.rs:1；ck-exec/src/antigravity_exec.rs:248 -> copy -> ck-exec/src/codex_exec.rs:620 |
| L10 | L1 | 212 | 32 | ck-server/src/management/api.rs:20 -> GoStr -> ck-core/src/gostr.rs:75；ck-server/src/management/api/admin.rs:122 -> GoStr -> ck-core/src/gostr.rs:75；ck-server/src/management/api/api_call.rs:5 -> GoStr -> ck-core/src/gostr.rs:75 |
| T4? | L1 | 187 | 5 | ck-translate/src/common.rs:4 -> GoStr -> ck-core/src/gostr.rs:75；ck-translate/src/stream.rs:53 -> Format -> ck-core/src/format.rs:4 |
| L10 | L2 | 183 | 43 | ck-server/src/management/api.rs:58 -> Config -> ck-core/src/config.rs:391；ck-server/src/management/api/access.rs:114 -> Config -> ck-core/src/config.rs:391；ck-server/src/management/api/admin.rs:142 -> CommitError -> ck-server/src/store/config_store.rs:222 |
| L4 | MASTER | 175 | 43 | ck-translate/src/anthropic/egress.rs:222 -> Lease -> ck-stream/src/publication/reader.rs:191；ck-translate/src/anthropic/request_stream.rs:14 -> ScratchReservation -> ck-stream/src/publication/scratch.rs:199；ck-translate/src/codec/chat/egress.rs:73 -> Lease -> ck-stream/src/publication/reader.rs:191 |
| L9 | L5 | 175 | 13 | ck-server/src/inference/sessions.rs:103 -> Close -> ck-exec/src/session.rs:33；ck-server/src/realtime/api.rs:255 -> bearer_token -> ck-exec/src/codex_live.rs:680；ck-server/src/realtime/api/calls.rs:87 -> valid_call_id -> ck-exec/src/codex_live.rs:513 |
| L9 | L3a | 171 | 43 | ck-server/src/inference/responses_state.rs:880 -> Caller -> ck-core/src/exec.rs:29；ck-server/src/inference/sessions.rs:490 -> Runtime -> ck-server/src/runtime/state.rs:92；ck-server/src/inference/streams.rs:80 -> Caller -> ck-core/src/exec.rs:29 |
| L10 | L2f | 167 | 22 | ck-server/src/management/api.rs:418 -> credentials -> ck-core/src/config/credentials.rs:1；ck-server/src/management/api/access.rs:71 -> TrustedProxies -> ck-core/src/config/trusted.rs:40；ck-server/src/management/api/api_call.rs:221 -> credentials -> ck-core/src/config/credentials.rs:1 |
| L5 | L2f | 157 | 26 | ck-exec/src/lib.rs:331 -> Credential -> ck-core/src/credential.rs:25；ck-exec/src/claude.rs:81 -> Credential -> ck-core/src/credential.rs:25；ck-exec/src/claude/identity.rs:26 -> Credential -> ck-core/src/credential.rs:25 |
| L3b | L1 | 148 | 7 | ck-server/src/observability/request_logging.rs:10 -> GoStr -> ck-core/src/gostr.rs:75；ck-server/src/observability/usage_record.rs:1065 -> Format -> ck-core/src/format.rs:4 |
| L3a | L6 | 134 | 26 | ck-core/src/exec.rs:517 -> ModelInfo -> ck-core/src/registry.rs:58；ck-server/src/lib.rs:109 -> codex_alpha -> ck-server/src/inference/codex_alpha.rs:1；ck-server/src/inference/codex_models.rs:172 -> ModelInfo -> ck-core/src/registry.rs:58 |
| L10 | L5 | 124 | 30 | ck-server/src/management/api.rs:72 -> GoClients -> ck-exec/src/proxy.rs:247；ck-server/src/management/api/admin.rs:556 -> unlock -> ck-exec/src/codex_siwc_bind.rs:187；ck-server/src/management/api/api_call.rs:338 -> proxy -> ck-exec/src/proxy.rs:1 |
| L7 | T4? | 122 | 13 | ck-translate/src/antigravity_chat.rs:80 -> UserTurnDrops -> ck-translate/src/common.rs:1499；ck-translate/src/antigravity_claude.rs:929 -> UserTurnDrops -> ck-translate/src/common.rs:1499；ck-translate/src/antigravity_claude_response.rs:324 -> go_runes -> ck-translate/src/common.rs:703 |
| L9 | MASTER | 121 | 24 | ck-translate/src/responses/history.rs:107 -> Reader -> ck-stream/src/publication/reader.rs:15；ck-translate/src/responses/history/splice.rs:21 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-translate/src/responses/history/expand.rs:25 -> Reader -> ck-stream/src/publication/reader.rs:15 |
| L3b | L3a | 116 | 14 | ck-server/src/observability/error_events.rs:47 -> ExecError -> ck-core/src/exec.rs:591；ck-server/src/observability/request_logging.rs:229 -> Section -> ck-server/src/observability/request_logging_spool.rs:72；ck-server/src/observability/usage_record.rs:531 -> usage_snapshot -> ck-server/src/observability/usage_snapshot.rs:1 |
| L1p | L1 | 115 | 3 | ck-wire/src/payload.rs:24 -> GoStr -> ck-core/src/gostr.rs:75；ck-wire/src/payload/baseline.rs:18 -> json -> ck-wire/src/json.rs:1 |
| L6 | L3a | 112 | 24 | ck-server/src/inference/aa.rs:251 -> Runtime -> ck-server/src/runtime/state.rs:92；ck-server/src/inference/codex_alpha.rs:71 -> Caller -> ck-core/src/exec.rs:29；ck-server/src/inference/model_router.rs:706 -> Operation -> ck-core/src/exec.rs:20 |
| L7 | L3a | 105 | 8 | ck-exec/src/antigravity.rs:199 -> ExecError -> ck-core/src/exec.rs:591；ck-exec/src/antigravity_auth.rs:95 -> ExecError -> ck-core/src/exec.rs:591；ck-exec/src/antigravity_compaction.rs:36 -> ExecError -> ck-core/src/exec.rs:591 |
| L3a | L2f | 99 | 13 | ck-server/src/inference/codex_models.rs:76 -> Credential -> ck-core/src/credential.rs:25；ck-server/src/inference/dispatch.rs:752 -> Credential -> ck-core/src/credential.rs:25；ck-server/src/inference/dispatch/attempt.rs:197 -> auth_index -> ck-core/src/config/credentials.rs:1556 |
| L5 | MASTER | 90 | 23 | ck-exec/src/lib.rs:272 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-exec/src/claude/execute.rs:664 -> ScratchLease -> ck-stream/src/publication/scratch.rs:264；ck-exec/src/claude/stream.rs:287 -> Writer -> ck-stream/src/publication/writer.rs:18 |
| L10 | L3a | 82 | 42 | ck-server/src/management/api.rs:50 -> Runtime -> ck-server/src/runtime/state.rs:92；ck-server/src/management/api/admin.rs:403 -> is_too_large -> ck-server/src/http/body_limit.rs:50；ck-server/src/management/api/api_call.rs:240 -> FirstJson -> ck-server/src/http/body_limit.rs:217 |
| L7 | L8 | 80 | 15 | ck-exec/src/antigravity.rs:377 -> SensitiveWords -> ck-exec/src/devin_wire.rs:665；ck-exec/src/antigravity_auth.rs:153 -> meta_wire -> ck-exec/src/meta_wire.rs:1；ck-exec/src/gemini.rs:349 -> capture_metadata -> ck-exec/src/kimi_http/capture.rs:98 |
| L8 | L2f | 73 | 13 | ck-exec/src/devin.rs:76 -> Credential -> ck-core/src/credential.rs:25；ck-exec/src/devin_auth.rs:651 -> parse_weight -> ck-core/src/config/credentials.rs:1023；ck-exec/src/kimi.rs:79 -> Credential -> ck-core/src/credential.rs:25 |
| L7 | L2f | 65 | 10 | ck-exec/src/antigravity.rs:171 -> Credential -> ck-core/src/credential.rs:25；ck-exec/src/antigravity_auth.rs:632 -> Credential -> ck-core/src/credential.rs:25；ck-exec/src/antigravity_credits.rs:77 -> Credential -> ck-core/src/credential.rs:25 |
| L5 | L2 | 64 | 24 | ck-wire/src/codex_client.rs:47 -> Config -> ck-core/src/config.rs:391；ck-exec/src/lib.rs:333 -> Config -> ck-core/src/config.rs:391；ck-exec/src/claude.rs:189 -> Config -> ck-core/src/config.rs:391 |
| L1 | L4 | 59 | 20 | ck-translate/src/anthropic/request.rs:82 -> validate -> ck-translate/src/anthropic/request_schema.rs:9；ck-translate/src/anthropic/request_encode.rs:142 -> thinking_type -> ck-translate/src/anthropic/request_schema.rs:443；ck-translate/src/codec/chat/request.rs:19 -> read_request -> ck-translate/src/codec/chat/request_records.rs:27 |
| L3a | L5 | 53 | 9 | ck-server/src/inference/codex_models.rs:54 -> handles -> ck-exec/src/openai_compat.rs:42；ck-server/src/inference/dispatch.rs:110 -> TurnCancel -> ck-exec/src/lib.rs:149；ck-server/src/inference/dispatch/attempt.rs:443 -> Producer -> ck-exec/src/pipeline.rs:48 |
| L2f | L2 | 52 | 7 | ck-core/src/config/credentials.rs:153 -> Config -> ck-core/src/config.rs:391；ck-server/src/runtime/state.rs:31 -> Config -> ck-core/src/config.rs:391 |
| L8 | L10 | 52 | 2 | ck-server/src/inference/images.rs:406 -> Failed -> ck-server/src/management/api/multipart.rs:52；ck-server/src/inference/videos.rs:577 -> Failed -> ck-server/src/management/api/multipart.rs:52 |
| L3a | L2 | 51 | 14 | ck-server/src/http/respond.rs:55 -> Config -> ck-core/src/config.rs:391；ck-server/src/inference/codex_models.rs:32 -> Config -> ck-core/src/config.rs:391；ck-server/src/inference/dispatch.rs:620 -> Config -> ck-core/src/config.rs:391 |
| L5 | L6 | 47 | 30 | ck-wire/src/codex_client.rs:577 -> snapshot -> ck-wire/src/codex_catalog.rs:48；ck-exec/src/claude.rs:625 -> account_info -> ck-core/src/registry/dynamic.rs:272；ck-exec/src/claude/execute.rs:87 -> catalog -> ck-core/src/config/model_catalog.rs:109 |
| L3a | L9 | 46 | 14 | ck-server/src/lib.rs:123 -> aistudio_relay -> ck-server/src/realtime/aistudio_relay.rs:1；ck-server/src/http/egress.rs:135 -> Cursor -> ck-server/src/inference/streams/cursor.rs:10；ck-server/src/inference/dispatch.rs:98 -> SocketKey -> ck-server/src/inference/responses_state.rs:78 |
| L2f | L1 | 44 | 3 | ck-core/src/config/credentials.rs:23 -> GoStr -> ck-core/src/gostr.rs:75；ck-server/src/runtime/state.rs:1895 -> GoValue -> ck-wire/src/json.rs:2911 |
| L3a | MASTER | 43 | 15 | ck-server/src/http/egress.rs:125 -> Terminal -> ck-stream/src/lib.rs:27；ck-server/src/inference/dispatch.rs:110 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-server/src/inference/dispatch/attempt.rs:407 -> Terminal -> ck-stream/src/lib.rs:27 |
| L8 | L6 | 40 | 23 | ck-exec/src/devin.rs:316 -> is_api_key -> ck-core/src/registry/dynamic.rs:296；ck-exec/src/kimi.rs:22 -> ModelCaps -> ck-wire/src/thinking/mod.rs:165；ck-exec/src/kimi/transport.rs:123 -> is_api_key -> ck-core/src/registry/dynamic.rs:296 |
| L10 | L8 | 40 | 11 | ck-server/src/management/api/auth_files.rs:133 -> PROVIDER -> ck-exec/src/devin.rs:48；ck-server/src/management/api/oauth.rs:1192 -> DevinAuth -> ck-exec/src/devin_auth.rs:299；ck-server/src/management/api/quota_probe.rs:67 -> parse -> ck-exec/src/xai_url.rs:46 |
| L7 | L6 | 39 | 14 | ck-translate/src/antigravity_responses.rs:77 -> registry -> ck-core/src/registry.rs:1；ck-translate/src/gemini_web_search.rs:44 -> registry -> ck-core/src/registry.rs:1；ck-exec/src/antigravity.rs:539 -> parse_suffix -> ck-wire/src/thinking/mod.rs:213 |
| L8 | MASTER | 36 | 12 | ck-exec/src/meta_exec.rs:189 -> Writer -> ck-stream/src/publication/writer.rs:18；ck-exec/src/xai_events.rs:345 -> ScratchLease -> ck-stream/src/publication/scratch.rs:264；ck-exec/src/xai_exec.rs:395 -> ScratchLease -> ck-stream/src/publication/scratch.rs:264 |
| L7 | L2 | 34 | 8 | ck-exec/src/antigravity.rs:69 -> Config -> ck-core/src/config.rs:391；ck-exec/src/antigravity_auth.rs:709 -> Config -> ck-core/src/config.rs:391；ck-exec/src/antigravity_credits.rs:66 -> Config -> ck-core/src/config.rs:391 |
| H? | L4 | 31 | 2 | ck-translate/src/apply_patch_responses.rs:56 -> apply_patch -> ck-translate/src/apply_patch.rs:1；ck-translate/src/responses_tools.rs:454 -> is_custom_tool -> ck-translate/src/apply_patch.rs:26 |
| L8 | L2 | 29 | 15 | ck-exec/src/devin.rs:310 -> Config -> ck-core/src/config.rs:391；ck-exec/src/devin_auth.rs:987 -> Config -> ck-core/src/config.rs:391；ck-exec/src/kimi.rs:79 -> Config -> ck-core/src/config.rs:391 |
| L3a | L8 | 29 | 6 | ck-server/src/lib.rs:69 -> images -> ck-server/src/inference/images.rs:1；ck-server/src/inference/dispatch.rs:788 -> PROVIDERS -> ck-exec/src/kimi.rs:52；ck-server/src/inference/dispatch/attempt.rs:393 -> PROVIDERS -> ck-exec/src/kimi.rs:52 |
| L9 | L4 | 28 | 10 | ck-translate/src/responses/history/expand.rs:39 -> read_request -> ck-translate/src/codec/chat/request_records.rs:27；ck-server/src/inference/streams/protocol.rs:15 -> egress -> ck-translate/src/anthropic/egress.rs:1；ck-server/src/realtime/api/http.rs:399 -> Realtime -> ck-translate/src/realtime/mod.rs:102 |
| L5 | L8 | 28 | 9 | ck-exec/src/lib.rs:354 -> JobBinding -> ck-exec/src/xai_media.rs:105；ck-exec/src/codex_events.rs:86 -> DISCONNECTED -> ck-exec/src/meta.rs:56；ck-exec/src/codex_live.rs:318 -> check_valid -> ck-exec/src/meta_wire.rs:246 |
| L6 | L2f | 26 | 3 | ck-core/src/registry/dynamic.rs:205 -> Credential -> ck-core/src/credential.rs:25；ck-server/src/inference/model_router.rs:581 -> Credential -> ck-core/src/credential.rs:25 |
| L5 | L1p | 24 | 7 | ck-exec/src/claude/execute.rs:88 -> of -> ck-wire/src/payload.rs:187；ck-exec/src/codex_exec.rs:504 -> of -> ck-wire/src/payload.rs:187；ck-exec/src/codex_media.rs:249 -> Request -> ck-wire/src/payload.rs:31 |
| L2f | L3a | 23 | 7 | ck-server/src/runtime/state.rs:2540 -> ExecError -> ck-core/src/exec.rs:591 |
| L10 | L7 | 22 | 4 | ck-server/src/management/api/oauth.rs:543 -> UploadError -> ck-exec/src/vertex_auth.rs:847；cooker/src/main.rs:1164 -> import -> ck-exec/src/vertex_auth.rs:695 |
| H? | T4? | 21 | 2 | ck-translate/src/apply_patch_responses.rs:155 -> trim_space -> ck-translate/src/common.rs:18；ck-translate/src/responses_tools.rs:242 -> sanitize_function_name -> ck-translate/src/common.rs:1054 |
| L7 | H? | 19 | 5 | ck-translate/src/antigravity_chat.rs:590 -> disambiguated_tool_name_map -> ck-translate/src/responses_tools.rs:328；ck-translate/src/antigravity_claude.rs:832 -> map_sanitized_function_name -> ck-translate/src/responses_tools.rs:320；ck-translate/src/antigravity_claude_response.rs:409 -> disambiguated_tool_name_map -> ck-translate/src/responses_tools.rs:328 |
| L8 | H? | 19 | 5 | ck-exec/src/meta.rs:23 -> apply_patch_responses -> ck-translate/src/apply_patch_responses.rs:1；ck-exec/src/meta_exec.rs:206 -> apply_patch_responses -> ck-translate/src/apply_patch_responses.rs:1；ck-exec/src/xai_events.rs:111 -> apply_patch_responses -> ck-translate/src/apply_patch_responses.rs:1 |
| L8 | L4 | 19 | 4 | ck-exec/src/meta_exec.rs:54 -> validate_meta -> ck-translate/src/responses/request/meta.rs:7；ck-server/src/inference/images.rs:289 -> multipart -> ck-translate/src/codec/multipart.rs:1 |
| L6 | L5 | 17 | 5 | ck-wire/src/codex_catalog.rs:40 -> CLIENT_MODELS_JSON -> ck-wire/src/codex_client.rs:34；ck-server/src/inference/aa.rs:204 -> default_client -> ck-exec/src/proxy.rs:351；ck-server/src/inference/model_router.rs:642 -> GoClients -> ck-exec/src/proxy.rs:247 |
| L8 | L1p | 17 | 6 | ck-exec/src/kimi_exec.rs:211 -> of -> ck-wire/src/payload.rs:187；ck-exec/src/kimi_http.rs:247 -> payload -> ck-wire/src/payload.rs:1；ck-exec/src/meta_exec.rs:215 -> from_config -> ck-wire/src/payload.rs:187 |
| L7 | MASTER | 15 | 6 | ck-exec/src/antigravity_exec.rs:125 -> Store -> ck-stream/src/cache.rs:320；ck-exec/src/gemini_exec.rs:341 -> ScratchLease -> ck-stream/src/publication/scratch.rs:264；ck-exec/src/vertex_exec.rs:90 -> Writer -> ck-stream/src/publication/writer.rs:18 |
| L6 | L2 | 14 | 6 | ck-core/src/config/model_catalog.rs:50 -> Config -> ck-core/src/config.rs:391；ck-core/src/registry/dynamic.rs:440 -> Config -> ck-core/src/config.rs:391；ck-server/src/inference/model_router.rs:172 -> Config -> ck-core/src/config.rs:391 |
| L3a | L3b | 14 | 5 | ck-server/src/lib.rs:46 -> request_logging -> ck-server/src/observability/request_logging.rs:1；ck-server/src/inference/dispatch.rs:715 -> current -> ck-server/src/observability/request_logging.rs:45；ck-server/src/inference/dispatch/attempt.rs:169 -> Facts -> ck-server/src/observability/usage_record.rs:1971 |
| L9 | L10 | 14 | 6 | ck-server/src/realtime/aistudio_relay.rs:107 -> ConnectionWork -> ck-server/src/net/listener.rs:123；ck-server/src/realtime/api.rs:215 -> current_request_id -> ck-server/src/observability/api.rs:28；ck-server/src/realtime/api/socket.rs:102 -> ConnectionWork -> ck-server/src/net/listener.rs:123 |
| L8 | L7 | 13 | 1 | ck-exec/src/kimi_exec.rs:86 -> copy -> ck-exec/src/gemini_exec.rs:341 |
| L9 | L2 | 13 | 6 | ck-server/src/inference/responses_state.rs:586 -> Config -> ck-core/src/config.rs:391；ck-server/src/realtime/aistudio_relay.rs:41 -> Config -> ck-core/src/config.rs:391；ck-server/src/realtime/api.rs:210 -> Config -> ck-core/src/config.rs:391 |
| L2f | L6 | 12 | 2 | ck-core/src/config/credentials.rs:1322 -> for_each_model_name -> ck-core/src/registry/dynamic.rs:1126；ck-server/src/runtime/state.rs:31 -> Registry -> ck-core/src/registry/dynamic.rs:1266 |
| L2 | L2f | 11 | 6 | ck-core/src/config.rs:383 -> TrustedProxies -> ck-core/src/config/trusted.rs:40；ck-core/src/config/schema.rs:356 -> go_trim_space -> ck-core/src/config/trusted.rs:13；ck-server/src/store/config_store/state.rs:236 -> sha256 -> ck-server/src/runtime/state.rs:1908 |
| L3b | L10 | 11 | 4 | ck-server/src/observability/request_logging.rs:74 -> Management -> ck-server/src/management/api.rs:49；ck-server/src/observability/usage_record.rs:1981 -> Clock -> ck-server/src/observability/api.rs:37 |
| L9 | L3b | 11 | 4 | ck-server/src/realtime/api.rs:214 -> Facts -> ck-server/src/observability/usage_record.rs:1971；ck-server/src/realtime/api/http.rs:242 -> current -> ck-server/src/observability/request_logging.rs:45；ck-server/src/realtime/api/session.rs:61 -> Facts -> ck-server/src/observability/usage_record.rs:1971 |
| L2 | L10 | 11 | 3 | ck-server/src/store/config_store.rs:49 -> HeldLogin -> ck-server/src/management/api/oauth.rs:640；ck-server/src/store/config_store/state.rs:203 -> HeldLogin -> ck-server/src/management/api/oauth.rs:640；ck-server/src/store/credential_store.rs:157 -> LoginRejected -> ck-server/src/management/api/oauth.rs:608 |

使用处少于 10 的生产边：L3b→L2f（9）、L3a→L10（8）、L10→L6（8）、L3b→L6（8）、L9→L2f（8）、L9→L7（7）、L2→L5（7）、L3b→L2（6）、L6→L8（5）、L2→L3a（5）、L5→H?（4）、L7→L1p（4）、L3b→L5（4）、L1p→L2（3）、L3a→L7（3）、L2f→L5（3）、L2→L1（2）、L4→T4?（2）、L5→L7（2）、L5→T4?（2）、L6→MASTER（2）、L6→L7（2）、L9→L6（2）、L2f→L9（2）、L10→L9（2）、L2→L6（1）、L1p→L6（1）、T4?→L2（1）、L3a→L4（1）、L3b→L9（1）、L3b→L8（1）、L2f→L10（1）、L2f→L3b（1）、L10→L3b（1）。

测试边（使用处 ≥ 20；测试边不阻塞生产代码，但决定“完成”命令能否在本单元运行，§6 中按单元列出）：

| 源通道 | 依赖的通道 | 使用处 | 文件对 |
| --- | --- | --- | --- |
| L4 | L1 | 2686 | 234 |
| L5 | L1 | 807 | 148 |
| L5 | L3a | 573 | 94 |
| L4 | MASTER | 191 | 120 |
| L9 | L1 | 186 | 30 |
| L5 | MASTER | 186 | 55 |
| L2 | L3a | 186 | 10 |
| L8 | L1 | 185 | 58 |
| L10 | L3a | 172 | 45 |
| L8 | L3a | 153 | 31 |
| L7 | L1 | 149 | 42 |
| L3b | L3a | 134 | 14 |
| L9 | L5 | 124 | 18 |
| L8 | L5 | 113 | 29 |
| L5 | L2f | 111 | 38 |
| L10 | L5 | 108 | 45 |
| L10 | L2 | 103 | 40 |
| L9 | MASTER | 102 | 18 |
| L9 | L3a | 88 | 24 |
| L3a | L1 | 82 | 14 |
| L3a | L2f | 78 | 14 |
| L5 | L2 | 76 | 36 |
| L10 | L2f | 76 | 20 |
| L3b | L1 | 71 | 3 |
| L7 | L3a | 68 | 17 |
| L3a | L2 | 67 | 19 |
| L8 | MASTER | 54 | 20 |
| L1 | MASTER | 50 | 23 |
| L2f | L2 | 46 | 5 |
| L7 | MASTER | 38 | 12 |
| L4 | L3a | 37 | 1 |
| L10 | L1 | 35 | 8 |
| T4? | L1 | 33 | 4 |
| L7 | L5 | 30 | 18 |
| L6 | L2 | 29 | 10 |
| L3a | L5 | 27 | 8 |
| L6 | L3a | 27 | 17 |
| L3a | L6 | 26 | 7 |
| L1 | L1p | 24 | 1 |
| L5 | L10 | 23 | 10 |
| L6 | L1 | 22 | 4 |
| L7 | L6 | 22 | 6 |
| L6 | L2f | 21 | 7 |
| L7 | L2f | 21 | 11 |
| L9 | L2 | 21 | 7 |
| L3a | MASTER | 21 | 6 |
| L2f | L3a | 20 | 3 |

## 3. 骨干项（3 个以上通道使用）

由 `spine.py` 从重新切分后的边（v2）计算：一个定义文件里的条目被本单元以外至少 3 个单元在生产代码中使用。共 189 个条目，分布在 66 个定义文件；按文件合计（文件内各条目的使用单元取并集）有 92 个文件达到 3 个单元。完整列表 `spine.tsv`（条目级）与 `spine_files.tsv`（文件级）。“原通道”是迁移图（含 §8）给的通道，“提供单元”是 §6 重新切分后负责带入的单元。状态按各树文件头 `Source: prep-cook/cooker 546ca49d <路径>` 的副本行数判定（`status.py`、`copyratio.tsv`）：副本达到基线 95% 记 master，否则写出副本行数/基线行数。

| 定义文件 | 条目（使用单元数） | 使用单元 | 原通道 | 提供单元 | 状态（2026-11-20） |
| --- | --- | --- | --- | --- | --- |
| `ck-core/src/config.rs` | Config(15) | L10,L1p,L2c,L2f,L3a,L3b,L5a,L5b,L5c,L5r,L6,L7,L8,L9,P0 | L2 | L2 | master |
| `ck-core/src/gostr.rs` | GoStr(14), quote(8) | L10,L1p,L2,L2c,L3a,L3b,L5a,L5b,L5c,L6,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-core/src/credential.rs` | Credential(13), MetadataPatch(8), Source(7) | L10,L2f,L3a,L3b,L5a,L5b,L5c,L5r,L6,L7,L8,L9,P0 | L2f | MASTER | master |
| `ck-wire/src/json.rs` | json(12), get(12), parse(12), GoValue(11), Res(11), Kind(11) 等 26 项 | L10,L1p,L2f,L3a,L3b,L5a,L5b,L5c,L5r,L6,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-stream/src/publication/writer.rs` | Writer(12) | L1,L3a,L3c,L4,L5a,L5b,L5c,L6,L7,L8,L9,P0 | MASTER | MASTER | master |
| `ck-core/src/exec.rs` | ExecError(11), FailureScope(8), CaptureSink(8), CaptureEvent(7), UsageSink(6), Caller(5) 等 13 项 | L10,L2f,L3b,L3c,L5a,L5b,L5c,L5r,L6,L7,L8,L9,P0 | L3a | L3a | master 部分（80/647） |
| `ck-translate/src/codec/mod.rs` | codec(11), Operation(11), Result(10), Error(10), RequestView(10), RequestFence(9) 等 14 项 | L3a,L3c,L4,L5a,L5b,L5c,L6,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-core/src/format.rs` | Format(10) | L3a,L3b,L5a,L5b,L5c,L6,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-translate/src/codec/document.rs` | Document(9), Value(9), Name(3) | L3a,L3c,L4,L5a,L5b,L5c,L7,L8,L9 | L1 | L1 | master |
| `ck-stream/src/lib.rs` | Gone(9), StorageExhausted(9), Error(6), Terminal(4), Closed(3) | L1,L3a,L3c,L5a,L5b,L5c,L7,L8,L9,P0 | MASTER | MASTER | master |
| `ck-core/src/registry/dynamic.rs` | auth_kind(9), account_info(6), canonical_model(4) | L10,L2f,L3a,L3b,L5a,L5b,L5c,L5r,L7,L8,L9 | L6 | L6b1 | master 部分（1582/2199） |
| `ck-stream/src/publication/scratch.rs` | ScratchLease(8) | L1,L3c,L4,L5a,L5b,L5c,L7,L8 | MASTER | MASTER | master |
| `ck-wire/src/thinking/mod.rs` | parse_suffix(8), thinking(3), ModelCaps(3) | L1p,L3a,L3b,L5a,L5b,L5c,L7,L8 | L6 | L6a | 进行中（L6a） |
| `ck-stream/src/cache.rs` | Store(8) | L1,L3a,L3c,L4,L6,L7,L8,P0 | MASTER | MASTER | master |
| `ck-wire/src/gostr.rs` | trim_space(7), lower_bytes(4) | L10,L3a,L3b,L5c,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-exec/src/proxy.rs` | GoClients(7), GoHeaders(6), Proxy(6), read_all(6), canonical_header(6), MAX_ERROR_BODY(5) 等 15 项 | L10,L5a,L5b,L5c,L6,L7,L8,L9 | L5 | P0 | master 部分（1174/2351） |
| `ck-translate/src/codec/event.rs` | Identity(7), Kind(5), LocalId(5), Direction(5), Scope(3), Emitter(3) | L3a,L3c,L4,L7,L8,L9,P0 | L1 | L1 | master |
| `ck-exec/src/types.rs` | Attempt(6), Request(6), Upstream(5), Streams(5), Counted(5), Execute(5) 等 8 项 | L3a,L5a,L5b,L5c,L7,L8 | L5 | P0 | master 部分（195/254） |
| `ck-server/src/runtime/state.rs` | Runtime(6) | L10,L3b,L3c,L6,L8,L9 | L3a | L3a | 进行中（L3，92/9283） |
| `ck-stream/src/publication/reader.rs` | Reader(6), Lease(4), Read(4) | L1,L3a,L3c,L4,L9,P0 | MASTER | MASTER | master |
| `ck-wire/src/payload.rs` | of(6), Request(6), apply(6) | L5a,L5b,L5c,L7,L8,P0 | L1p | L6a | 进行中（L6a） |
| `ck-exec/src/login_store.rs` | LoginSave(5), save_login(5) | L10,L5b,L5c,L7,L8 | L5 | P0 | 未开始 |
| `ck-core/src/config/credentials.rs` | auth_index(5), credentials(3), parse_weight(3) | L10,L2f,L3a,L3b,L5b,L7,L8,L9 | L2f | L2c | master 部分（292/1981） |
| `ck-wire/src/session.rs` | cpa_session_id(5), Meta(3), bound_session_identity(3) | L3a,L3b,L5a,L5b,L5c,L7,L8,L9 | L1 | L1 | master |
| `ck-wire/src/headers.rs` | custom_headers(5) | L5a,L5b,L5c,L7,L8 | L1 | L1 | master |
| `ck-translate/src/images/mod.rs` | images(4) | L3c,L5a,L5c,L8 | L1 | L1 | master 部分（23/25） |
| `ck-translate/src/codec/encode.rs` | Encoder(4), encode(4), scratch(4) | L3a,L4,L8,L9 | L1 | L1 | master |
| `ck-server/src/http/egress.rs` | Framing(4), Output(4), Protocol(4) | L3c,L6,L8,L9 | L3a | L3a | 进行中（L3a） |
| `ck-exec/src/codex_exec.rs` | encoding(4), copy(4) | L5a,L5c,L7,L8 | L5 | P0 | 未开始 |
| `ck-translate/src/codec/internal.rs` | internal(4), decode(3) | L3a,L3c,L4,L9 | L1 | L1 | master |
| `ck-translate/src/codec/chat/mod.rs` | chat(4) | L3a,L3c,L7,L9 | L1 | L1 | master |
| `ck-wire/src/redact.rs` | url(4), urls_in(4) | L10,L3a,L5b,L8,P0 | L1 | L1 | master |
| `ck-wire/src/thinking/apply.rs` | RequestThinking(4), apply_request_thinking(4) | L5a,L5c,L7,L8 | L6 | L6a | 进行中（L6a） |
| `ck-core/src/config/validate.rs` | parse_duration(4) | L3a,L5c,L7,L8 | L2 | L2 | master |
| `ck-core/src/config/go_url.rs` | parse(4) | L10,L2c,L6,L7 | L2 | L2 | master |
| `ck-core/src/registry.rs` | lookup_model(4), ModelInfo(3) | L3a,L5b,L5c,L7,L8,P0 | L6 | L6a | 进行中（L6，948/946） |
| `ck-translate/src/lib.rs` | Error(4), StreamTranslator(3), ResponseCtx(3) | L5a,L5c,L7,L8 | DROP? | RESIDUE | 未开始 |
| `ck-exec/src/xai_url.rs` | parse(4), transport_refusal(3), new_request(3) | L10,L5a,L5c,L7,L8 | L8 | P0 | master 部分（459/587） |
| `ck-server/src/http/body_limit.rs` | is_too_large(4) | L10,L3b,L8,L9 | L3a | L3a | 进行中（L3，192/539） |
| `ck-wire/src/codex_client.rs` | from_config(4) | L3a,L5c,L8,L9 | L5 | P0 | 未开始 |
| `ck-server/src/inference/dispatch.rs` | dispatch(3), Failure(3), Peer(3), Call(3), peer(3), Trace(3) | L3b,L6,L8,L9 | L3a | L3a | master 部分（286/2083） |
| `ck-translate/src/video/mod.rs` | video(3), Dialect(3) | L3a,L3c,L5a,L8 | L1 | L1 | master |
| `ck-wire/src/mime.rs` | MediaType(3), parse_media_type(3) | L5c,L8,P0 | L1 | L1 | master |
| `ck-translate/src/responses/response.rs` | Ingress(3) | L5a,L5c,L8 | L1 | L1 | master |
| `ck-server/src/http/respond.rs` | gin_json(3), error_detail(3) | L10,L3c,L6,L8,L9 | L3a | L3a | 进行中（L3，158/410） |
| `ck-translate/src/audio/mod.rs` | audio(3) | L3c,L5a,L8 | L1 | L1 | master |
| `ck-translate/src/images/request.rs` | Destination(3) | L5a,L5c,L8 | L1 | L1 | master |
| `ck-server/src/http/gojson.rs` | trim(3) | L10,L3b,L8 | L3a | L3a | 进行中（L3，199/197） |
| `ck-server/src/scheduling/scheduler.rs` | Policy(3) | L10,L2f,L5r | L3a | L3a | master |
| `ck-server/src/store/credential_store.rs` | CredentialDb(3) | L10,L3a,L5r | L2 | L2f | 未开始 |
| `ck-translate/src/codec/live.rs` | Opcode(3) | L4,L9,P0 | L1 | L1 | master |
| `ck-exec/src/meta_wire.rs` | check_valid(3) | L5c,L7,L8 | L8 | P0 | 未开始 |
| `ck-translate/src/images/response.rs` | Ingress(3), Wire(3) | L5a,L5c,L8 | L1 | L1 | master |
| `ck-translate/src/codec/media.rs` | Registry(3) | L3a,L4,L9 | L1 | L1 | master |
| `ck-translate/src/codec/chat/request.rs` | ChatCapability(3) | L5a,L7,L8 | L1 | L1 | master |
| `ck-exec/src/oauth.rs` | pkce(3) | L10,L5b,L5c | L5 | P0 | 未开始 |
| `ck-server/src/net/access.rs` | query_get(3) | L10,L8,L9 | L3a | L3a | master 部分（172/279） |
| `ck-exec/src/codex_siwc_bind.rs` | open_lock_file(3), try_lock(3) | L10,L2f,L5r | L5 | L2 | master |
| `ck-core/src/config/trusted.rs` | go_trim_space(3) | L10,L2,L3b | L2f | L2c | master |
| `ck-translate/src/responses/request.rs` | Egress(3) | L5a,L5c,L8 | L1 | L1 | master 部分（140/396） |
| `ck-exec/src/codex_quota.rs` | Snapshot(3) | L10,L5b,L8 | L5 | P0 | 未开始 |
| `ck-translate/src/codec/chat/response.rs` | Ingress(3) | L5a,L7,L8 | L1 | L1 | master |
| `ck-server/src/testing/installation_effects.rs` | run(3) | L10,L2,L2f | L3a | L3a | 进行中（L3a） |
| `ck-exec/src/replay.rs` | claude_code_session(3) | L5c,L7,L8 | L5 | P0 | 未开始 |
| `ck-exec/src/claude_login.rs` | print_ssh_tunnel_instructions(3), parse_callback_input(3) | L5c,L7,L8 | L5 | P0 | 未开始 |
| `ck-exec/src/upstream.rs` | scope_for(3) | L5b,L5c,L7 | L5 | P0 | master 部分（19/547） |

需要注意的骨干项：

- **完整运行时 `Credential`（`ck-core/src/credential.rs`，155 行）**：8 个单元用，363 处，包括进行中的 L3a（80 处）与 L6（22 处）。复核发现它已在 master：`ck-provider/src/credential.rs` 与基线只差文件头（`copyratio.tsv`）。真正阻塞 L3a、L6、L2f 的是 `config/credentials.rs`（`credentials`、`auth_index`、`resolve_api_key_entry`、`entry_names`、`oauth_excluded`；master 只有 292/1981 行）。§6 把它作为独立单元 L2c，现在就能开始。
- **执行器契约与 HTTP 客户端（`ck-exec/src/{lib,types,pipeline,proxy,upstream,session,login_store,oauth,tls,multipart}.rs`；master 已有 `proxy` 1174/2351、`pipeline` 407/523、`types` 195/254、`upstream` 19/547、`xai_url` 459/587 行的切片副本）**：L3a、L5、L6、L7、L8、L9、L10 都用。迁移图放在 L5 内部，等于让 L6 的服务端部分、L7、L8、L10 都等 L5 全部完成。§6 把它们连同 provider 文件里的通用条目提升为单元 P0。
- **C6 观测类型（`ck-core/src/exec.rs`）**：`ExecError`、`CaptureEvent`、`CaptureSink`、`UsageSink`、`Caller`、`FailureScope` 被 7 个单元用，已按 §8 进 L3a。注意 §4 的发现：Antigravity 仍用 §8 判定不迁移的旧臂类型。
- **`codex_client.rs`（W4，Codex 客户端请求改写）**：L3a、L5、L8、L9 用；§6 提升进 P0。
- **`streams.rs`、`streams/resume.rs`、`streams/cursor.rs`（V3 的流交换核心）**：L3a 的 http egress、dispatch、attempt 用（31 处）。迁移图放在 L9，§6 提升为 L3c，`streams/protocol.rs` 的 `ProtocolEgress` trait 进 L3c，各协议实现进 L4。
- **registry（`ck-core/src/registry.rs`、`registry/dynamic.rs`）与 `thinking/`**：L3a、L5、L7、L8、L9、L10 用；在进行中的 L6。master 已有 `dynamic.rs` 的 1582/2199 行。剩余部分需要 L2c 的 `oauth_excluded`，服务端模型文件需要 Runtime 与 P0 的 `proxy`，所以 L6 拆成 L6a（进行中）、L6b1（`dynamic.rs` 剩余）与 L6b2（服务端模型文件，§6）。

## 4. 旧执行臂与不迁移代码的排除

排除方式（`classify.py` 的 `dead`、`PAIR`、`base_lane_v1`）：

| 类别 | 依据 | 文件 | 行 |
| --- | --- | --- | --- |
| ck-exec 旧臂死代码 | `/var/tmp/pairs-audit/dead2.json`：删去 `Executors::execute` 后编译器报告的 dead_code 条目跨度（审计 §5.2 的方法） | 51 | 13,516 |
| ck-server 旧臂分支 | `inference/dispatch.rs:1446-1857`（审计 §5.2 的估计，未用编译器测量） | 1 | 412 |
| exec.rs 旧臂类型 | `ExecRequest`、`ExecStream`、`ResponseBody`、`ExecResponse`（`exec.rs:48-109,427-437,540-577`；§8“L3 续接核查”） | 1 | 111 |
| 协议对 X（不可达） | 审计 §2 | 12 | 16,999 |
| 协议对 U、D、G、I | 审计 §2、§3；I 类由 L7 经内部格式重建，旧文件只作规格与 goldens | 26 | 15,321 |
| T4 注册表与 `translate_request` | `ck-translate/src/{lib,meta,thinking}.rs`（`lib.rs` 中 Antigravity 适配器需要的翻译器类型除外，见下） | 3 | 684 |
| 本地 tokenizer | E0 | 3 | 352 |
| `runtime/state.rs` 的 `Completing` 与两条旧臂测试 | §8；L3 记录的不迁移理由 | 1 | 约 140 |

旧臂行内的 `use` 不产生边：每条导入按被绑定名字在正文的使用行归属，只在死代码行使用的导入被丢弃。

排除后，仍有保留的生产代码引用被排除的条目（250 处，另 24 处记为旧臂残留）。这些不能简单当作“不迁移”，需要通道处理：

| 使用方（单元） | 被排除的条目 | 处数 | 判断 |
| --- | --- | --- | --- |
| L7 `antigravity.rs`（33）、`antigravity_exec.rs`、`antigravity_replay.rs`、`gemini.rs` | `exec.rs` 的 `ExecRequest`（22）、`ExecResponse`（14）、`ResponseBody`（10）、`ExecStream`（5） | 51 | **与 §8 冲突。** Antigravity 契约臂整体调用旧步骤（审计 §1.1，`antigravity_exec.rs:3-10`），需要这些旧信封类型。§8 说它们不迁移。建议：作为 Antigravity 适配器的内部类型放在适配器模块内，与“协议对作为 provider 内部实现”的裁定一致；不放回共享的 `exec.rs`。需父代理确认 |
| L7（Antigravity） | `gemini_chat_request.rs` 的 `content_node`、`text_part`；`gemini_gemini.rs` 的 `has_function_response`、`attach_default_safety_settings`、`set_function_response_*`；`gemini_responses.rs` 的 `convert_with_sources`（及审计提到的 `go_base64*`） | 约 40 | 审计 §2 已指出这些 G/X 文件是 Antigravity 的助手。按审计“移到各自的使用者旁”，随 L7 进 Antigravity 适配器 |
| P0（`responses_tools.rs`） | `claude_responses.rs` 的 `qualify_namespace_name`、`tool_name`（审计还列了 `tool_descriptors`、`tool_winners`） | 12 | 随 `responses_tools` 进 P0 |
| owner 要求保留但所在文件不迁移 | `openai_claude.rs::claude_input_tokens`（D）与 `gemini_gemini.rs::token_count`（G）两个 token_count 渲染器 | — | 当前唯一的生产调用方是旧执行器与 `antigravity.rs:1013`。owner 规则要求保留，审计 §5.4 定位在 ck-translate；归 L4（Antigravity 的调用随 L7） |
| L5b `claude.rs` 的 `Ctx`、`Input`、`ClaudeExecutor`、`rebuild_mid_system`；`claude/replay.rs` 的 `Gate`；L5c `codex_request.rs` 的 `Settings`；L8 `xai_request.rs` 的 `Prepared`、`kimi_http/usage.rs` 的 `DeferredUsage` 等 | 落在审计的死代码跨度内 | 约 60 | 很可能是跨度估计过宽（审计注明“impl 块按缩进闭合、字段只计一行”）或同名条目解析偏差。各通道开工时按条目核对，不能据此删除 |
| L5a、L8、P0 | `tokenizer.rs` 的 `Encoding`、`O200kBase`、`encoder` | 6 | 这是任务 4.7 的删除点：调用方随删除本地计数回退一起改 |
| L5a `openai_compat.rs`、L5c `codex_client.rs`、L8 `kimi.rs`/`meta.rs`/`xai.rs` | `ck-translate/src/lib.rs` 的 `StreamTranslator`、`RequestCtx`、`ResponseCtx`、`Error`、`Pair`、`translate_request_envelope` | 24（`RESIDUE`） | 旧臂残留（流翻译与 is-compat 的 `with_compat` 路径，审计 §2“with_compat 转换”）。死代码分析没有覆盖到这些导入，通道开工时确认后删去；不构成依赖 |

## 5. 环与拆环

`cycles.py <边文件>` 对生产边求强连通分量。按迁移图原通道（v1），除 MASTER 与 L4 外的通道全部落在一个强连通分量里（L1p、L2、L2f、L3a、L3b、L5、L6、L7、L8、L9、L10），另有 L1 ↔ L4。原通道不存在没有回边的次序。下表列出实质的双向对、证据（源文件:行 → 定义文件::条目（处数））与断法。断法只有两种：把条目移到首个需要它的单元（不改代码，只改由哪个单元带入），或把一个文件按职责分给两个单元。都不需要新类型、过渡视图或新 crate。

| 环 | 证据 | 断法 |
| --- | --- | --- |
| L1 ↔ L4（59 / 2397） | `responses/request.rs:16` → `responses/request/validate.rs::validate`（10）；`responses/request/write.rs:185` → `request/native.rs::native`（8）；`gemini/request_encode.rs:400` → `gemini/request_schema.rs::is_result`（3）；另有 `chat/request_index.rs::Index` | 上游侧编码器用的 15 个 request_schema/native/validate 文件与 `chat/request_index.rs` 归 L1（`L1_SHARED`）；剩下 L4 → L1 单向 |
| L3a ↔ L6（134 / 112） | `inference/dispatch.rs:1083` → `registry/dynamic.rs::canonical_model`（18）；`exec.rs:517` → `registry.rs::ModelInfo`（12）；`inference/codex_models.rs:156` → `codex_catalog.rs::ModelFacts`（6）；反向 `inference/aa.rs:251` → `runtime/state.rs::Runtime`（22）、`inference/model_router.rs:582` → `scheduling/registry.rs::registry`（10）、`inference/models.rs:50` → `http/respond.rs::respond`（8） | L6 按职责拆成 L6a（`registry.rs`、`thinking/`、`codex_catalog.rs`、AI-gateway 部分，进行中）、L6b1（`registry/dynamic.rs`，需要完整 `Credential`）、L6b2（服务端模型文件 `aa`、`codex_alpha`、`codex_models`、`model_router`、`model_updater`、`models`、`scheduling/registry`）。L3a 中用到动态注册表的位置移到 L3c |
| L3a ↔ L5（53 / 563） | `dispatch/attempt.rs:49` → `types.rs::Attempt`（13）；`dispatch.rs:913` → `lib.rs::Executors`（6）；`attempt.rs:59` → `pipeline.rs::Started`（6）；反向 `ck-exec lib.rs:274` → `exec.rs::ExecError`（363） | 执行器契约与 HTTP 客户端（ck-exec `lib`、`types`、`pipeline`、`proxy`、`upstream`、`session`、`login_store`、`oauth`、`tls`、`multipart`、`meta_wire`、`xai_url`，W4 `codex_client`）和散在 provider 文件里的通用条目（`ITEM_HOIST`，40 余项）提升为 P0。L3a 中调用它们的行移到 L3c |
| L3a ↔ L9（46 / 171） | `http/egress.rs:59` → `streams.rs::Exchange`（12）；`egress.rs:60` → `streams/resume.rs::Uncommitted`（9）；反向 `responses_state.rs:879` → `Runtime`（27）、`responses_state.rs:305` → `http/egress.rs::Framing`（27） | `streams.rs`、`streams/resume.rs`、`streams/cursor.rs` 与 `streams/protocol.rs` 的 `ProtocolEgress`、`response_identity` 提升为 L3c；各协议的 `ProtocolEgress` 实现归 L4；`responses_state` 留 L9。`dispatch.rs`、`attempt.rs`、`exchange.rs` 中调用 `responses_state` 的 18 行是 L9 的集成点 |
| L3a ↔ L2f（99 / 23）与 L2f ↔ L6（26 / 12） | `inference/codex_models.rs:76` → `credential.rs::Credential`（80 处，遍布 L3a）；`net/capabilities.rs:92` → `config/credentials.rs::credentials`（8）；`dispatch.rs:754` → `auth_index`（4）；反向 `runtime/state.rs:350` → `scheduler.rs::Policy`（10）；`registry/dynamic.rs:205` → `Credential`（22）、`state.rs:2512` → `dynamic.rs::Suspension`（9） | 完整 `Credential` 与 `config/credentials.rs`、`config/trusted.rs` 提升为 L2c，只依赖 master 上的 L2。`config/credentials.rs:1322` 调用的 `registry/dynamic.rs::for_each_model_name`（`dynamic.rs:1126`，纯 JSON 遍历）随 L2c 带入。L2f（存储编排与 Runtime 凭据段）排在 L2c、L3a、L6b1 之后 |
| L2 ↔ L2f（11 / 52）、L2 ↔ L10（11 / 183） | `store/config_store/state.rs:236` → `runtime/state.rs::sha256`（5）；`config.rs:383` → `trusted.rs::go_trim_space`（2）；`store/config_store.rs:49` → `management/api/oauth.rs::HeldLogin`（3）、`state.rs:280` → `LoginRejected`（3）、`state.rs:215` → `oauth_provider_key`（4） | L2 已在 master；这些使用处属于 L2 后续里程碑，归 L2f。`HeldLogin`、`LoginRejected`、`oauth_provider_key` 作为配置存储的登录暂存类型随 L2f 带入（`ITEM_HOIST`），L10 再用它们 |
| L5 ↔ L8（28 / 347）、L7 ↔ L8（80 / 13） | `codex_live.rs:318` → `meta_wire.rs::check_valid`（4）；`ck-exec lib.rs:354` → `xai_media.rs::JobBinding`（3）；`antigravity_auth.rs:147` → `meta_wire.rs::Slot`（30）；反向 `kimi_exec.rs:74` → `gemini_exec.rs::encoding`（10）、`devin_auth.rs:378` → `proxy.rs::GoHeaders`（24） | `meta_wire.rs`、`xai_url.rs` 进 P0；`gemini_exec`/`codex_exec` 的 `encoding`、`copy`、`streaming`、`source`，`meta_auth` 的元数据合并，`devin_wire::SensitiveWords`，`kimi_http` 的 `go_os`/`go_arch` 等进 P0（`ITEM_HOIST`）；契约中 xAI 媒体任务的 `JobBinding`/`JobKind` 随 P0 |
| L5 ↔ L6（47 / 17） | `claude.rs:1114` → `thinking/mod.rs::parse_suffix`（6）；`claude/execute.rs:501` → `dynamic.rs::auth_kind`（5）；反向 `inference/aa.rs:208` → `proxy.rs::new`（4）、`read_all`（3） | `proxy` 进 P0 后为 L6b2 → P0；L5 拆为 L5a/L5b/L5c 后，L6b2 的 `codex_models.rs:54,69` 调用 `openai_compat::handles`、`claude::native_tool_search` 的两行是 L5a、L5b 的集成点 |
| L8 ↔ L10（52 / 40） | `inference/images.rs:128` → `management/api/multipart.rs::body`（47）；反向 `management/api/oauth.rs:1111` → `meta_auth.rs::save_login`（5） | `management/api/multipart.rs` 归 L8（V15 媒体入口）；`save_login`/`write_login` 在 P0 的 `login_store` 之上，留 L8，L10 → L8 单向 |
| L3a ↔ L3b（14 / 116） | `dispatch.rs:1276` → `usage_record.rs::Facts`（4）；`lib.rs:46` → `request_logging.rs`（2）；反向 `usage_record.rs:58` → `usage_snapshot.rs::Dimension`（18） | L3a 中调用 `usage_record`/`request_logging` 的 10 行是 L3b 的集成点；L3b → L3a 单向 |

提升之后（`classify.py`，v2），仍有一个强连通分量，全部来自 L3a 的服务端调用点用到后续单元：`scheduler.rs`（`Credential`、`CredentialDb`、`cooldown_store`，69 处）、`dispatch/attempt.rs`（`Attempt`、`Started`、streams，55 处）、`state.rs`（动态注册表、凭据，55 处）、`net/capabilities.rs`（registry 与凭据，48 处）、`dispatch.rs`（29 处）。`schedule.py` 把这些行改记到 L3c，把调用后续单元功能的行改记为该单元的集成点后，单元图无环（输出 `cycles: []`）。

测试边带来的环不阻塞生产代码，但决定“完成”命令能否在本单元运行：L3a 测试用到 L2c（71）、L2f（40）、P0（25）、L3c（13）；L4 测试用到 L7（109，Antigravity 的 golden）；L2c 测试用到 L6b1（19）。这些测试随最后一个依赖单元迁入（§6）。

## 6. 重新切分的工作单元与排期

### 6.1 起点（2026-11-20 复核）

master 已到 `8478714`，比派生时的 `844ca31` 多出 L1 合并（`cc9f19d`，L1 记录“L1 剩余：无”）与裁定更新 `af37b3d`：payload 随 thinking 移到 L6。所以已完成的是 MASTER、L2（领域部分）、L1；进行中的是 L3a（`/var/tmp/cnx-L3`，37 个文件已改）与 L6a（`/var/tmp/cnx-L6`）。`/var/tmp/cnx-L1` 已不存在。

复核时纠正了一个前提：完整运行时 `Credential` 已在 master（`ck-provider/src/credential.rs`，155 行，与 `ck-core/src/credential.rs` 只差文件头）。被它阻塞的只有 `config/credentials.rs`（master 只有 292/1981 行）。下面的单元图已经把 `credential.rs` 当作 master。

L1 留给 L4 的客户端侧文件（L1“实际放置与偏差”）在本分析里仍记在 L1 下，约 2,200 行（`responses/request/normalize.rs`、`images/response_egress.rs`、`images/request_form.rs`、`responses/opaque.rs`、`responses/content.rs`、`video/egress.rs`、`gemini/request_config.rs`、`gemini/request_names.rs`），计入 L4。

### 6.2 单元

图由 `schedule.py` 计算（输出 `schedule.out`，`cycles: []`）。“输入”只列生产边，数字是使用处；“规模”是基线行数（生产 + 测试），括号内是扣除已在 master 或进行中树的副本后的剩余。“集成点”是本单元加入、但落在别的单元所有文件中的行，由那个文件的所有者在本单元合并后加入，或本单元按所有者的安排直接加入。所有单元遵守同一规则：一个单元只加入完整的条目（函数、impl、类型），需要后续单元的条目由后续单元加入；不写桩、开关或过渡类型。

| 单元 | 内容（基线） | 生产输入（单元:处） | 规模（剩余） | 风险 | 目标与共享文件 |
| --- | --- | --- | --- | --- | --- |
| **L3a**（进行中） | V9–V11 服务端核心：`exec.rs` C6 观测类型、http（respond、gojson、errors、body_limit）、access 日志、`dispatch.rs`/`attempt.rs`/`exchange.rs`/`scheduler.rs`/`capabilities.rs`/`lcp.rs`/`classify.rs` 中不依赖后续单元的条目、`state.rs` 的 L3a 行段 | L1:345、MASTER:118、L2:29 | 22,039（8,300） | High（调度、额度冷却） | ck-server、`ck-provider/src/exec.rs`。**范围调整**：下面列给 L3c 的 231 处使用所在的条目不在 L3a 做 |
| **L6a**（进行中） | `registry.rs`、`registry/devin.rs`、`thinking/`、`payload`（裁定 `af37b3d`）、`codex_catalog.rs`、ck-model-catalog 与 AI-gateway 兜底 | L1:335、L2:6 | 9,390（6,090） | Medium | ck-provider registry、thinking、payload；ck-model-catalog。**范围调整**：一并带入 `registry/dynamic.rs::for_each_model_name`（`dynamic.rs:1126-1137`，纯 JSON 遍历），L2c 的 `openapi_models`（`config/credentials.rs:1318-1322`）要用它 |
| **L2c**（可立即开始） | `config/credentials.rs` 其余部分：OAuth 别名与排除、`auth_index`、`parse_weight`、`resolve_api_key_entry`、`entry_names`、扫描与合成 | MASTER:24、L2:21、L1:1；`for_each_model_name` 来自 L6a（只有 `openapi_models` 一处，放在本单元最后） | 2,351（1,690） | High（凭据） | `ck-provider/src/credentials.rs` 与其测试；独占 |
| **L4**（可立即开始） | 客户端侧 codec（ck-translate：请求解析与响应编码、`codec/multipart` 除外）与其 golden/语义测试，加上 L1 留下的约 2,200 行 | L1:1,206、MASTER:139 | 40,776 + 2,200（33,200；其中测试 29,519） | Medium | 新建的 ck-translate crate（ck-translate → ck-provider）；独占 |
| **L6b1** | `registry/dynamic.rs` 其余部分：`auth_kind`、`account_info`、`Suspension`、`canonical_model` 全量、全局别名 | L6a:24、MASTER:21、L2:4、L2c:2 | 2,200（618） | High（凭据的模型挂起与额度状态） | `ck-provider/src/registry/dynamic.rs`；所有者 L6 写入者 |
| **P0** | 执行器契约与传输：ck-exec `lib`（`Executors`、`TurnCancel`、`Readiness`）、`types`、`pipeline`、`upstream`、`session`、`proxy`、`tls`、`multipart`、`login_store`、`oauth`、`payload_barrier`、`meta_wire`、`xai_url`；W4 `codex_client`；`apply_patch`、`apply_patch_responses`、`responses_tools`、`sse`；`ITEM_HOIST` 中 40 余个散在 provider 文件的通用条目（`encoding`/`copy`/`streaming`、`claude_login` 回调与浏览器交互、`replay` session 键、`codex_quota::Snapshot`、`quota::retry_after`、`common::sanitize_function_name` 等） | L1:511、L3a:177（全是 `exec.rs` C6 类型）、MASTER:86、L2:21、L6a:6 | 13,264（11,010） | High（登录存储、OAuth、代理凭据） | ck-provider（`proxy.rs`、`pipeline.rs`、`types` 等 master 上已有部分副本）；ck-provider `lib.rs` 的模块列表与 L5*、L6*、L7、L8 共用 |
| **L2f** | L2 后续：`store/credential_store.rs`、`cooldown_store.rs`、`config_store/{commit,state}.rs` 等存储编排，`state.rs` 的 L2f 行段（Runtime 凭据与存储胶合）；`management/api/oauth.rs` 的 `HeldLogin`、`LoginRejected`、`oauth_provider_key` | MASTER:79、L1:43、L2:40、L3a:28（`scheduler::Policy` 等）、L2c:17、L6b1:11 | 10,476（10,174） | High（凭据存储、配置持久化） | ck-utils 存储、`ck-server/src/runtime/state.rs`（共享，见 6.4） |
| **L5a** | openai-compat 与媒体执行器（`openai_compat*`、`media_exec`）及 E8 测试 | L1:317、P0:87、L3a:49、MASTER:20、L6a:20 | 8,702（6,811） | High（上游密钥） | ck-provider `openai_compat*`；集成点 `codex_models.rs:54`（L6b2 的文件） |
| **L5b** | Claude 执行器（`claude*`、`wire`、`rawjson`、`replay`、`quota`）及测试 | P0:110、L3a:102、L1:209、MASTER:26、L6a:15、L6b1:3 | 18,391 | High（OAuth、额度） | ck-provider `claude*`；集成点 `codex_models.rs:69`、`scheduling/classify.rs:28` |
| **L6b2** | 服务端模型路由：`aa`、`codex_alpha`、`codex_models`、`model_router`、`model_updater`、`models`、`scheduling/registry` | L3a:105、L6a:33、L6b1:25、P0:17、L1:66 | 4,304 | Medium | ck-server inference 模型文件；独占 |
| **L5c** | Codex 执行器（`codex*`：live、ws、oauth、siwc、refresh、replay、upload、quota）及 E9 测试 | L1:442、L3a:201、P0:199、MASTER:80、L6a:20、L5a:15 | 20,447 | High（OAuth、刷新、跨账号续接） | ck-provider `codex*` |
| **L3c** | 流交换核心 `streams.rs`、`streams/resume.rs`、`streams/cursor.rs`、`streams/protocol.rs`，加上 L3a 留下的条目：`dispatch.rs`（41 处）、`attempt.rs`（51）、`state.rs`（46）、`capabilities.rs`（37）、`scheduler.rs`（27，冷却持久化 `scheduler.rs:1730-1788` 等）、`http/egress.rs`（12）、`exchange.rs`（6）、`openai.rs`（6）、`media.rs`（3）、`provider_policy.rs`（2）、`lcp.rs:810`、`exec.rs:517` | L6b1:65、P0:52、L3a:50、L6b2:29、L2f:21、L6a:20、L2c:15、L4:8（`protocol.rs` 的各协议分支） | 1,307 + 231 处使用所在的条目 | High（调度冷却与额度持久化） | L3a 的同一批 ck-server 文件；所有者 L3 写入者或接手者 |
| **L3b** | `usage_record.rs`、`request_logging.rs`、`error_events.rs`、X17 | L3a:123、L1:148、P0:5、L2f:3、L3c:1 | 7,778 | High（用量计费） | ck-server observability；集成点 `dispatch.rs:715,810,945,1276,1380` 等 10 行 |
| **L5r** | 凭据刷新：`state.rs` 的刷新行段（生产 `state.rs:137-167,510-532,710-1292,1333-1413,3695-4135,4263-4286`，测试 `:4376-4471,6066-9180`）与 `scheduling/refresh.rs` | L3a:40、MASTER:38、L5c:6、L2f:4、P0:3 | 4,620（生产约 1,400，测试约 3,200） | High（刷新、凭据） | `state.rs`（共享）、`scheduling/refresh.rs` |
| **L5t** | V18 服务端集成测试（`routes.rs`、`stream_pipeline.rs`、`scheduler_attempts.rs`、`quota_*`、`cooldown_races.rs`、`soonest_reset.rs`、`alloc_budget.rs`、`body_limit_go.rs`） | 测试：L3c、L5a、L5b、L5c、L2f | 6,014（全为测试） | High（额度） | `ck-server/tests` |
| **L7** | Gemini/AI Studio/Vertex/Antigravity（含 A 类协议对进适配器、`wsrelay`、`replay_cache`），`state.rs:4244-4262` | L1:2,302、P0:433、L3a:106、MASTER:79、L6a:56、L5a:10、L5c:1 | 30,529 | High（OAuth、凭据文件） | ck-provider `gemini*`/`antigravity*`；`state.rs` 19 行由其所有者加入 |
| **L8** | Kimi、xAI、Devin、Meta 执行器与登录，`management/api/multipart.rs`、`inference/images.rs` 等媒体入口，`xai_deferred` | L1:1,372、L3a:398、P0:317、MASTER:106、L5a:92、L6a:53、L5c:39、L4:13 | 30,960（30,845） | High（OAuth、登录） | ck-provider `kimi*`/`xai*`/`devin*`/`meta*`；集成点 `openai.rs:138` |
| **L9** | 实时会话与 Responses 状态（`realtime/`、`responses_state.rs`、`idle.rs`） | L1:341、L3a:125、L5c:111、P0:64、L3c:28、L4:12、L3b:11、L7:7（`wsrelay`） | 18,577 | High（跨账号续接键） | ck-server realtime；集成点 `dispatch.rs:98,107`、`attempt.rs:301,466,571`、`exchange.rs:212` 等 18 行 |
| **L10** | 管理 API、TUI、`cooker` main | 除 L4 外所有单元 | 42,820（42,249） | High（OAuth、配置持久化） | ck-server management、cooker；可按子目录分给 3 个写入者（`management/api/{auth_files,oauth}.rs` 一组，其余 management 一组，`cooker`/TUI 一组） |
| 最终验收 | `ck-server/tests/execution_flow.rs` 等 | 全部 | 423 | High | — |

单元依赖层级（`schedule.out`）：1 层 L2c、L3a、L4、L6a；2 层 L6b1、P0；3 层 L2f、L5a、L5b、L6b2；4 层 L3c、L5c；5 层 L3b、L5r、L7、L8；6 层 L9；7 层 L10。

### 6.3 排期（最多 3 个写入者）

| 写入者 | 次序（每步的开始条件） |
| --- | --- |
| A（现 L3） | L3a（进行中，按 6.2 缩小范围）→ P0（L3a 合并后；关键路径）→ L5a（P0 合并后）→ L5c（L5a 合并后）→ L9（L5c、L3c、L3b、L7 合并后） |
| B（现 L6） | L6a（进行中，加 `for_each_model_name`）→ L6b1（L6a、L2c 合并后）→ L2f（L3a、L6b1 合并后）→ L6b2（P0 合并后）→ L3c（L2f、L6b2、P0、L4 合并后；接手 L3a 的文件）→ L3b → L5r（L5c 合并后）→ L5t → L5b |
| C（空闲） | L2c（现在）→ L4（现在可开始；L2c 完成后接着做）→ L7（P0、L5a 合并后）→ L8（L5c、L4 合并后） |
| 收尾 | L10 在其余单元合并后由 3 个写入者按子目录并行，最后是最终验收 |

剩余行数（含测试）：A 约 65k，B 约 59k，C 约 96k（L4 中 29.5k 是逐字搬运的测试）。关键路径是 L3a → P0 → L5a → L5c → L9 → L10。

任一时刻，三个进行中的单元的目标文件不相交：L3a/L6a/L2c 分别在 ck-server 与 `exec.rs`、ck-provider registry/thinking/payload、`ck-provider/src/credentials.rs`；P0/L6b1/L4 分别在 ck-provider 执行器文件、`registry/dynamic.rs`、ck-translate；L2f 在 ck-utils 存储与 `state.rs`，此时 L3a 已合并。

### 6.4 共享文件的所有者

| 文件 | 写入单元 | 所有者与规则 |
| --- | --- | --- |
| `ck-server/src/runtime/state.rs` | L3a、L2f、L3c、L5r、L7（19 行） | L3a 合并前是 L3 写入者；之后是写入者 B（L2f、L3c、L5r 都在 B）。L7 的 19 行由 B 在 L7 合并后加入 |
| `inference/dispatch.rs`、`dispatch/attempt.rs`、`dispatch/exchange.rs` | L3a、L3c，集成点来自 L3b（10 行）、L9（18 行） | L3a 时归 A，L3c 起归 B；L9 的 18 行由 L9（A）在 B 完成 L3b 后加入 |
| `inference/codex_models.rs` | L6b2，集成点来自 L5a（`:54`）、L5b（`:69`） | B；L5a、L5b 合并后由 B 加入 |
| `ck-server/src/lib.rs` 路由表 | 每个带处理器的单元 | 各单元加入自己的路由行（`classify.py` 把这些行算作处理器所在单元的集成点）；按合并次序 rebase |
| `inference/openai.rs:138`（`xai_deferred::create`） | L3a/L3c，集成点来自 L8 | B；L8 合并后加入 |
| `scheduling/classify.rs:28` | L3a，集成点来自 L5b | B |
| `ck-provider/src/lib.rs` 模块列表、`Cargo.toml` | 所有 ck-provider 单元 | 每个单元只加自己的 `mod` 与依赖行；合并时由父会话按次序解决 |
| `ck-provider/src/registry/dynamic.rs` | L6a（`for_each_model_name`）、L6b1 | B |

### 6.5 现在就能开始的单元

- **L2c**：输入 MASTER、L2、L1 都在 master；唯一的外部条目 `for_each_model_name` 请 L6 写入者在当前里程碑带入，L2c 把 `openapi_models` 放在最后。
- **L4**：输入只有 L1 与 MASTER。前提是把 `streams/protocol.rs` 的协议分支（260 行）留给 L3c，因为它们依赖 `http/egress.rs` 的 `Protocol`/`Framing`/`Output` 与 `ProtocolEgress`。
- 进行中的 **L3a**、**L6a** 继续，但要按 6.2 调整范围：L3a 不做依赖 P0、L2f、L6b1、L6b2、L3c 的条目（列表见 `schedule.py` 的 deferred 输出，13 个文件、231 处）；L6a 带入 payload 与 `for_each_model_name`。

只有 3 个写入者时，现在的组合是 L3a、L6a 与 L2c；L2c 约 1,700 行，完成后 C 接着做 L4。

## 7. 不确定处

| 项 | 影响 | 处理 |
| --- | --- | --- |
| 336 条解析不确定的引用（`edges.tsv` 第 7 列带 `?`：`alias:module?` 162、`path:module?` 63、`path:item?` 52、`use:item?` 33、`use:module?` 26） | 只有 38 条在生产代码中；其余几乎都在 ck-translate 测试别名（`anthropic_codec.rs`、`chat_codec.rs`）与 ck-translate/ck-exec `lib.rs` 的模块级引用。按名字在本 crate 唯一定义回退，可能指错文件 | 生产的 38 条不影响任何跨单元次序；测试的只影响测试归属 |
| glob 导入（220 条：`glob` 8、`glob:module` 212） | 边只能指到模块文件，不能指到条目。生产 glob 主要是模块内的 `pub use x::*` 重导出（同一单元）；跨单元的只有 `store/config_store.rs` 的 3 处（L2 → L2f） | 被拆分的文件（`state.rs`、死代码跨度所在文件）若被 glob 导入会算到整个文件；本次没有这种情况 |
| 宏生成的路径 | 21 处 `$crate::` 在 `ck-translate/src/lib.rs`（T4 注册表宏，不迁移）与 `management/api/quota_probe/gojson.rs`（L10 内部）；`management/api.rs:982` 的 `include!(…/dashboard.rs)` 是构建生成文件 | 不跨单元；忽略 |
| ck-server 旧臂跨度 `dispatch.rs:1446-1857` | 审计 §5.2 的估计，未用编译器测量；ck-exec 的跨度来自编译器（`dead2.json`），但审计注明“impl 块按缩进闭合、字段只计一行” | §4 列出约 60 处保留代码引用落在跨度内的条目（`claude.rs::Ctx`、`codex_request.rs::Settings`、`xai_request.rs::Prepared` 等），很可能是跨度过宽。L3c、L5b、L5c、L8 开工时按条目核对 |
| `runtime/state.rs` 的行段（`classify.py` 的 `STATE_RANGES`、`STATE_TEST_RANGES`） | 手工按职责划分（Runtime 核心、凭据存储、刷新、Antigravity、旧臂 `Completing`）。边界错几十行会改变少量 L3a/L2f/L5r 归属 | §6 的 `state.rs` 所有者规则（L3a 之后全归 B）使这类误差不影响并发 |
| `T4?`/`H?`/`DROP?` 判断 | `apply_patch_responses`、`responses_tools`、`sse`、`apply_patch` 归 P0（审计列为助手）；`translate lib.rs`、`meta.rs`、`thinking.rs` 记为不迁移（`DROP?`）；`mime.rs`（771 行）与 `go_helper_tests.rs` 记 `T4?`，而 master 已有 `ck-provider/src/mime.rs` | 需父会话确认 `translate/thinking.rs`、`meta.rs` 确实不再被任何契约臂使用；`mime.rs` 的剩余部分随首个使用者（L7 的 1 处） |
| `tokens::first_party` | 生产调用方只在旧臂 | 随旧臂不迁移；需确认没有管理端用到 |
| Antigravity 用旧臂信封类型（§4，51 处） | 与 §8“`ExecRequest` 等不迁移”冲突 | 建议作为 Antigravity 适配器内部类型，由父会话裁定 |
| 进行中工作区的实际内容 | 只按文件头和行数判定副本，不核对行为；cnx-L3 有 37 个已改文件，其中 `dispatch.rs`、`openai.rs`、`state.rs` 也在 L3c 的范围内 | L3 写入者对照 `schedule.py` 的 deferred 列表确认哪些条目已经带入 |
| 规模 | 基线行数，不是工作量；L4、L5t 主要是逐字搬运的测试；“剩余”按副本行数比例估算 | 仅用于排期平衡 |
| ck-server 路由表行 | `ck-server/src/lib.rs` 的路由行算作处理器所在单元的集成点，不产生边 | 合并顺序决定 rebase 量，不影响依赖 |
| `scheduling/refresh.rs`、`scheduling/registry.rs`、`inference/codex_models.rs` | 迁移图未逐行指定；本分析分别放到 L5r、L6b2、L6b2 | 父会话可改；改动不引入环（`schedule.py` 可复算） |
