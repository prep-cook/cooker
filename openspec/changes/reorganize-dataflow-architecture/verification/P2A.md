# 通道 P2A

ck-provider 阶段二 2a，provider：核心 + OpenAI-compatible + Claude + Codex（migration-map §8 “ck-provider 阶段二的次序”）。基线 546ca49d（`/var/tmp/cooker-baseline-546ca49d`）。工作树 `/var/tmp/cnx-P2A`（lane-P2A，起点 master 458beb0）。High 风险（Claude thinking replay 跨帐号携带签名 thinking）。

## 核查结论（开工前）

- 本组 provider 在基线里退回旧臂（`Executors::execute`）的条件只有一个：Claude 客户端（Anthropic Messages）落在 thinking replay 生效的凭据上（`claude` provider、API key、is-compat 模型、无 OAuth token），且不是 compaction。`Executors::refence/start` 用 `ClaudeExecutor::contract_path` 拒绝它（`codec::Error::Destination`），基线服务端随后走旧臂。在 cooker-next 的 `flow.rs` 里 `Destination` 是 `Ran::Stop`，即现在这类请求直接失败。OpenAI-compatible、Codex 的 `destination/refence/start` 恒走契约臂，没有别的退回条件（pairs-audit §1.1 表、§5.1）。
- force-mapping 别名的退回条件在基线服务端（`dispatch.rs:1406`、`attempt.rs:276-282`），不在 ck-provider。cooker-next 的 Chat 路由已在契约臂上运行别名并由 `show_model` 改写响应 model（L4 M4）；ck-provider 内本组 provider 没有与别名有关的选臂代码要改。Anthropic/Gemini 路由接入时调用 `show_model` 属于服务端单元（已记在 L4 行）。
- Claude 原生 tool search 的判断（`tool_search_fallback`）只作用于 Responses 请求，基线 Responses 客户端从不走旧臂，所以旧臂里它不可达；契约臂上的 Responses → Claude 行为是基线契约臂原样，不是本单元的退回项。
- `tokens::first_party` 在契约臂上有调用者：`ClaudeExecutor::send` 的逐跳路由（`claude.rs` `route`）与 `Ctx::new` 的 `first_party`，`messages`/`count` 都经过它们；不会变成死代码。

## 设计：thinking replay 上契约臂

基线旧臂对这类请求做的事（`claude.rs` `generate`/`generate_with`/`send`）：

1. 请求：客户端 Messages 体按同格式 fallback 处理（`codex_client::translate_request(Claude, Claude)`：Codex 客户端的整数工具类型，加改写 `model`），`replay::prepare` 先把缓存的签名 thinking 回填进 `req.body`，再 `prepare_messages(Input{original_body: 未回填, body: 已回填}, 已回填译文, 未回填译文)`，准备走旧路径（`ctx.contract = false`：`sanitize_for_upstream`、`enable_prefix_drop`（thinking 恢复）、`disable_thinking_if_tool_choice_forced`、`normalize_sampling` 等）。
2. 发送：`send(.., Some(scope))`；首次被上游以历史错误拒绝且可恢复时去掉已完成 thinking 重发一次，并 `scope.recover()`；上游 400/422 拒绝且本次回填过时 `scope.clear()`。
3. 响应：流式时 `wrap_stream` 观察 relay 后的事件，流正常结束且内容完整（`Accumulator::content`）时追加缓存，遇到上游 `error` 事件且回填过时清除；非流式时对还原后的整体 `store_response`。

契约臂上的做法（不改 ck-server `flow.rs`）：

- **请求准备沿用旧路径**：与 G5（cloak / Claude Code 身份）同一机制。`shaped` 增加一个条件：Anthropic 客户端、非 compaction、`replay::eligible` 成立时，按旧路径准备（清 `ctx.contract`，用客户端原始字节，`codex_tools` 同旧臂的同格式译文）。于是上游请求体与旧臂逐字节相同。回填按旧臂顺序：`replay::prepare` 在客户端体上回填，`Input.body` 与译文用回填后的体，`Input.original_body` 与 `original_translated` 用未回填的体。count 走同一 `shaped` 条件。
- **发送**：`messages` 把 scope 传给 `send`（恢复时 `recover`），发送失败时按 `upstream_rejects` 清除。
- **完整性信号（请求生命周期钩子）**：放在 `ClaudeIngress`（Claude 适配器的响应 ingress，producer 每一步都经过它）。它已用同一方式在 canonical ingress 判定 `done` 之后才记录线程别名与会话连续性。replay 同理：`advance` 收到的就是 relay 之后的字节（与旧臂 `wrap_stream` 观察的相同）；流式送进 `Accumulator`，非流式累积整体（上限见下）；`inner.completed()` 成立时才写缓存（producer 在 `done` 后即结束，这就是“确认完整”）；看到上游 `error` 事件且回填过时清除；未完成的响应不写。
- `contract_path` 删除；`Executors::refence/start` 的 Claude 分支恒走契约臂。

## 行为 hunk（每项需消融）

| # | hunk | 基线依据 |
| --- | --- | --- |
| H1 | `Executors::refence/start` 不再因 replay 凭据拒绝 Claude 请求（删除 `contract_path`） | `lib.rs:254,262` 旧臂退回 |
| H2 | `shaped`：replay 生效的 Anthropic 请求按旧路径准备（`ctx.contract = false`，原始字节） | 旧臂 `generate_with` 的准备 |
| H3 | 回填：`replay::prepare` 在准备前回填，`Input.body`/译文为回填体，`original` 为未回填体 | `generate` |
| H4 | `send` 收到 scope：历史拒绝恢复时 `recover` | `send` |
| H5 | 发送失败且 `upstream_rejects` 且回填过：清除 | `generate_with` |
| H6 | 流式：canonical `done` 后用 `Accumulator` 内容追加缓存 | `wrap_stream` |
| H7 | 流式：上游 `error` 事件且回填过：清除 | `wrap_stream` |
| H8 | 非流式：`done` 后 `store_response` 整体 | `generate_with` |
| H9 | 未完成（截断、无 `message_stop`）不写缓存 | `Accumulator::content` / 流错误 |
| H10 | compaction 请求不进入 replay（仍走契约臂、不回填、不记录） | `contract_path` 的 compaction 例外 |

## 清单

- [x] M0 mini-plan（本文件）
- [x] M1 replay 上契约臂（H1–H10），删除 `contract_path`
- [x] M2 `exec_anthropic.rs` 与 `exec_anthropic/{cloak,compaction,parity}.rs` 迁入 `ck-translate/tests`（测试用客户端 codec，与 L4 的 `exec_openai_compat` 同一位置）；新增 `exec_anthropic/replay.rs`：Go 的 replay 序列向量（原 `claude/tests.rs` `compat_replay_sequence_matches_go`，旧臂）改走契约臂；存储/回填/拒绝清除/历史恢复/截断不写/compaction 不记录；与旧臂的上游字节对照
- [x] M3 其余本组 exec 测试迁入 `ck-translate/tests`：`exec_codex.rs` 与 `exec_codex/*`、`exec_glm.rs`、`exec_glm_effort.rs`、`exec_harness.rs`、`exec_openai_compat_echo.rs`、`execution_contract.rs`、`api_key_user_agent.rs`；`exec_openai_compat.rs` 补齐 Anthropic/Gemini/Responses 客户端用例并去掉切片措辞
- [x] M4 消融表（H1–H10）
- [x] M5 fmt、clippy -D warnings、全 workspace 测试、`tools/check-crate-deps.sh`；2b 输入清单（本组 provider 中不再被选臂引用的旧臂片段与协议对函数）

## 目标文件

- `crates/ck-provider/src/claude/execute.rs`、`claude/replay.rs`、`claude.rs`（只在必要处）、`executors.rs`
- `crates/ck-translate/tests/exec_*.rs` 与子目录、`tests/support`（按需）

## 完成命令

- `cargo test -p ck-translate --test exec_anthropic --test exec_codex --test exec_glm --test exec_glm_effort --test exec_harness --test exec_openai_compat --test exec_openai_compat_echo --test execution_contract --test api_key_user_agent`
- `cargo test -p ck-provider --lib`
- `cargo fmt --all --check`；`cargo clippy --workspace --all-targets --locked -- -D warnings`；`cargo test --workspace --locked`；`sh tools/check-crate-deps.sh`

## 与地图的偏差

- migration-map §4 把这些 exec 测试写成 `-p ck-provider --test`。它们用客户端 codec（`ck_translate::{anthropic,chat,gemini,responses}` 的请求 ingress 与响应 egress），而 ck-provider 不依赖 ck-translate，所以放在 `ck-translate/tests`，与 L4 已迁的 `exec_openai_compat.rs` 同处。

## 结果（2026-11-21）

### 改动的文件

- `crates/ck-provider/src/claude/execute.rs`：删除 `contract_path` 与只为它服务的 `attempt_ctx`；新增 `replaying`；`shaped` 多一个 `replay` 参数；`messages` 回填、把 scope 交给 `send`、发送失败时清除、把 `Replaying` 交给 `ClaudeIngress`；`count` 用同一 `shaped` 条件；`ClaudeIngress` 新增 `replay` 字段，`advance` 观察字节，`settle` 在 canonical `done` 后写缓存、在上游 `error` 事件后清除；新增 `REPLAY_BODY_LIMIT`、`Replaying`、`Seen`；模块文档补一段 replay。
- `crates/ck-provider/src/claude/replay.rs`：新增 `Scope::store_events`、`Scope::upstream_error`（`wrapClaudeThinkingReplayStream` 结束时的两种处理，原样拆出）。
- `crates/ck-provider/src/replay.rs`：新增 `Accumulator::upstream_error`（只读访问器）。
- `crates/ck-provider/src/executors.rs`：`refence`/`start` 的 Claude 分支不再有 `contract_path` 守卫；`destination` 删去过时注释。
- `crates/ck-provider/src/claude.rs`：只改 `ClaudeExecutor::execute` 的文档注释（旧路径现在只剩 Kimi 委托在用）。
- `crates/ck-translate/Cargo.toml`：dev-dependencies 加 `axum`（`exec_codex/codex_socket.rs` 的本地 WebSocket 上游）与 `regex`（Go 向量的归一化）；两者版本已在 `Cargo.lock`，锁文件只在 ck-translate 的依赖列表多两行。
- `crates/ck-translate/tests/support/mod.rs`：恢复基线的 `Exchange`（`route`、`alt`、`streaming`、`session`、`derived_session`，客户端 key `sk-client-test`，`Exchange::new(credential, model, route)`，`request_with`）、`responses_egress` 与 `credential` 的 id/section；`attempt()` 不带 store（DataRef 接缝）。切片期的窄版本删除。
- 新增测试（`ck-translate/tests`，各带 Source 头）：`exec_anthropic.rs`、`exec_anthropic/{cloak,compaction,parity,replay}.rs`、`exec_codex.rs`、`exec_codex/{alpha,codex_socket,common,count,failures,parity,socket,usage}.rs`、`exec_glm.rs`、`exec_glm_effort.rs`、`exec_harness.rs`、`exec_media.rs`、`exec_openai_compat_echo.rs`、`execution_contract.rs`、`api_key_user_agent.rs`、`fixtures/codex_ws_errors.json`；`exec_openai_compat.rs` 换成基线全文（含 Anthropic/Gemini/Responses 客户端用例），切片措辞的 Chat-only 版本删除。复制脚本 `/var/tmp/P2A-work/copy.py`。

### 函数体改动

| 位置 | 改动 | 理由 |
| --- | --- | --- |
| `execute.rs` `messages` | 先算 `compaction` 与 `replaying`；`replaying` 时 `replay::prepare` 回填，`Input.body`/译文为回填体，`original_translated` 为未回填体；`send(.., scope)`；失败且 `upstream_rejects` 且 applied 时 `clear`；`ClaudeIngress.replay` | 旧臂 `generate`/`generate_with` 的同一步骤（H3–H5） |
| `execute.rs` `count` | `compaction` 提前计算，`shaped(.., replaying)` | replay 生效的请求在基线 count 也走旧路径准备 |
| `execute.rs` `shaped` | 条件加 `!replay` | H2，与 G5 同机制，旧路径准备 |
| `execute.rs` `ClaudeIngress::{advance,settle}` | 观察 relay 之后的字节；`done` 后写缓存；上游 `error` 事件后清除 | H6–H9；完整性信号即 producer 的 `done` |
| `executors.rs` `refence`/`start` | Claude 分支无条件走契约臂 | H1 |
| `claude/replay.rs` | `store_events`、`upstream_error` 从 `wrap_stream` 结束处理拆出，保留 `recovered` 判断 | 同一 Go 行为在 ingress 上调用 |
| `replay.rs` `Accumulator` | 新增 `upstream_error()` 访问器 | 同上 |

测试侧的函数体改动（DataRef 接缝与 tokenizer 移除，逐项）：

- 所有 `pipeline::start`/`Executors::start` 调用补上 `ResponseReaders`（`streams.readers(id)`），所有 `exchange.attempt(&streams.store)` 改为 `exchange.attempt()`；`exec_codex/codex_socket.rs` 与 `exec_harness.rs` 自建的 `types::Streams` 补 `published`；`exec_harness.rs` 的探针用 `response::Ingress::reading`（不再从 Attempt 读 store）；`exec_codex/alpha.rs` 删去只为 `attempt(&streams.store)` 建的 `Streams`。
- `execution_contract.rs`：删去 `attempt.store.used_frames()`（Attempt 不带 store）；`count_tokens` 返回 `local_count_refused()`（`Counted::Local` 已删）；`server_task` 多一个 `published: Reader` 参数；上游侧响应 ingress 的路径改为 `ck_provider::codec::<协议>::response::Ingress`。
- `exec_openai_compat.rs` 的 grep 门：`include_str!` 路径指向 `ck-provider/src`；被禁字符串 `ck_translate::pair` 改为 `xlate::`（协议对现在在 `ck_provider::xlate`）。
- 客户端侧与上游侧路径按方向改写（客户端请求 ingress 与 egress 在 `ck_translate`，Capability、上游 Egress、上游响应 ingress、媒体 Decoder 在 `ck_provider::codec`）。

### 改变的测试期望

| 测试 | 原期望 | 新期望 | 规则 |
| --- | --- | --- | --- |
| `exec_anthropic/compaction.rs` `replay_eligible_compaction_takes_new_arm` | replay 凭据上 Anthropic 普通生成被 `refence`/`start` 以 `Destination` 拒绝（留给旧臂） | 移到 `replay.rs` 并改名 `replay_eligible_requests_take_the_contract_path`：契约臂完成并到达上游 | 去掉旧执行臂（design §3 2026-11-20） |
| `exec_anthropic.rs` `a_count_away_from_anthropic_is_local_and_sends_nothing` | 本地计数 `input_tokens > 0` | 改名 `..._is_refused_and_sends_nothing`：`refused_local_count`，不发上游 | owner tokenizer 移除 |
| `exec_anthropic/cloak.rs` `a_shaped_local_count_matches_the_old_route` | 新旧两路本地计数数值相等 | 改名 `a_shaped_count_away_from_anthropic_is_refused_as_on_the_old_route`：两路都 `refused_local_count` | owner tokenizer 移除 |
| `exec_codex/count.rs` `a_count_is_local` | Anthropic/Gemini 计数为正且有大小关系 | 改名 `a_count_is_refused`：两种协议都 `refused_local_count`，不发上游 | owner tokenizer 移除 |
| `exec_openai_compat.rs` `a_count_is_local` | 本地计数 `> 3` | 改名 `a_count_is_refused` | owner tokenizer 移除 |

### 新增测试（`exec_anthropic/replay.rs`）

`replay_eligible_requests_take_the_contract_path`、`a_streamed_turn_is_cached_once_complete_and_restored_next_turn`、`a_buffered_turn_is_cached_once_complete_and_restored_next_turn`、`a_turn_the_canonical_ingress_refuses_is_not_cached`、`a_cut_turn_is_not_cached`、`an_upstream_refusal_of_restored_thinking_clears_it`、`an_error_event_after_restored_thinking_clears_it`、`a_recovered_history_rejection_drops_the_cache_and_caches_nothing`、`a_compaction_request_neither_restores_nor_caches`、`a_replayed_request_reaches_the_upstream_as_the_old_route_sent_it`（与旧臂逐字节对照）、`the_go_replay_sequence_reaches_the_upstream_as_go_sent_it`（`claude/testdata/go_executor.json` 的 6 个 `replay-*` 步骤经契约臂，上游请求体与 Go 捕获相同；原旧臂版本 `claude/tests.rs` `compat_replay_sequence_matches_go` 还在，随旧臂删除）。

### 消融（脚本 `/var/tmp/P2A-work/ablate.py`，副本 `/var/tmp/P2A-abl`，每次只还原一处，跑 `cargo test -p ck-translate --test exec_anthropic`）

| hunk | 还原内容 | 失败的测试 |
| --- | --- | --- |
| H1 | 恢复 `contract_path` 与 `refence`/`start` 守卫（即改动前） | replay.rs 全部 11 个与 replay 凭据有关的测试（`replay_eligible_requests_take_the_contract_path`、Go 序列、存储、回填、清除、恢复、compaction、旧臂对照等） |
| H2 | `shaped` 去掉 `!replay` | `a_recovered_history_rejection_drops_the_cache_and_caches_nothing`、`a_replayed_request_reaches_the_upstream_as_the_old_route_sent_it` |
| H3 | 回填结果不用于 `Input.body`/译文 | `a_buffered_turn_..`、`a_streamed_turn_..`、`a_recovered_history_rejection_..`、`an_error_event_after_restored_thinking_clears_it`、`an_upstream_refusal_of_restored_thinking_clears_it`、`the_go_replay_sequence_..` |
| H4 | `send` 收到 `None` | `a_recovered_history_rejection_drops_the_cache_and_caches_nothing` |
| H5 | 发送失败不清除 | `an_upstream_refusal_of_restored_thinking_clears_it`、`the_go_replay_sequence_..` |
| H6 | 流式完成不写缓存 | `a_streamed_turn_..`、`an_error_event_after_restored_thinking_clears_it` |
| H7 | 上游 `error` 事件不清除 | `an_error_event_after_restored_thinking_clears_it` |
| H8 | 非流式完成不写缓存 | `a_buffered_turn_..`、`a_recovered_history_rejection_..`、`an_upstream_refusal_..`、`the_go_replay_sequence_..` |
| H9 | 不等 canonical 判定（`step` 出错或 `finish` 时也写） | `a_turn_the_canonical_ingress_refuses_is_not_cached` |
| H10 | `replaying` 去掉 `!compaction` | `a_compaction_request_neither_restores_nor_caches`、`compaction::compact_then_replay_sends_the_block_first_and_unchanged` |

H1 的还原就是改动前的代码，所以它同时是这些测试“先失败”的证据。

### 命令与结果（合并 master 458beb0 之上的树）

- `cargo test -p ck-translate --test exec_anthropic`：45 passed。
- `cargo test -p ck-translate --test exec_codex`：43 passed；`exec_glm` 3；`exec_glm_effort` 3；`exec_harness` 4；`exec_media` 8；`exec_openai_compat` 16；`exec_openai_compat_echo` 6；`execution_contract` 1；`api_key_user_agent` 10。
- `cargo fmt --all --check`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过（0 条警告）。
- `cargo test --workspace --locked`：2036 passed，0 failed，7 ignored。
- `sh tools/check-crate-deps.sh`：crate dependency directions hold。
- 树是绿的。

### 与基线的行为差异（有意，记录在案）

- 契约臂只在 canonical ingress 发布 `done` 后写 replay 缓存；旧臂在流结束、累加器认为内容完整时就写，不经任何判定。canonical ingress 拒绝的响应（尝试本身失败）不再进缓存（`a_turn_the_canonical_ingress_refuses_is_not_cached`）。这是基线自己写下的理由（`contract_path` 注释 Q1：“replay stores a response only once it is known complete”）。
- 非流式响应为 replay 最多收集 `MAX_BYTES_PER_ENTRY + 1 MiB`（9 MiB）；超出时不缓存。旧臂对整个还原后的响应体取 `content`，而 `content` 超过 8 MiB 本来就不缓存，所以只有其余成员（id、model、stop、usage）超过 1 MiB 时结果才不同。
- 客户端看到的响应由 Anthropic egress 从 canonical 事件重新渲染（契约臂），不是旧臂的 relay 原字节；语义等价由 `anthropic/golden.rs` 的完整原生消息保真用例覆盖（design §3 “Semantic equivalence”）。
- usage 由契约臂的 ingress 发布，不再是旧臂 `UsageSink::response_*` 的那套报告；Go 序列测试因此不再断言旧臂的 usage 报告顺序。

### 与地图的偏差

- exec 测试放 `ck-translate/tests` 而不是 `-p ck-provider --test`（理由见上）。
- `exec_media.rs` 同时覆盖 Codex、OpenAI-compatible 与 xAI 的媒体；按 Codex/OpenAI-compatible 归本单元迁入，xAI 单元不要再复制它（会 add/add 冲突）。
- 没有改 ck-server `flow.rs`：完整性信号在 Claude 适配器自己的响应 ingress 上，不需要请求生命周期的服务端钩子。

### 给 2b 的输入（本组 provider 中不再被选臂引用的旧臂代码）

生产代码里 `Executors::execute` 已没有调用者（cooker-next 的 `flow.rs` 只走契约臂）；Claude 的契约臂现在覆盖全部请求。以下只剩测试与 Kimi 委托引用：

- `executors.rs`：`Executors::execute` 的 `claude`、`codex`、OpenAI-compatible 分支（整个方法随 2b 删除）。
- Claude：`ClaudeExecutor::execute`；`execute_delegated`/`run`/`generate`/`generate_with`/旧 `count_tokens`（Kimi 的 Anthropic 客户端与 count 委托仍在用，等 Kimi 的契约臂重建后变死）；`Input::of`；`Ctx::tool_search_fallback`（只作用于 Responses 请求，基线里本就不可达）；`claude/replay.rs` `Scope::wrap`；`crate::replay::wrap_stream`（Kimi、xAI 旧臂也用）；`claude/stream.rs` `relay_translated`、`validate_buffered`、`buffered_message_id`；`translate.rs`（Kimi 委托也经过）；`claude/tool_search.rs` 中只被 `tool_search_fallback` 使用的 `has`/`stripped`。
- Claude 旧臂测试：`claude/tests.rs` `compat_replay_sequence_matches_go`（契约臂版本已在 `exec_anthropic/replay.rs`）与该文件其余调用 `execute()` 的用例；`claude/go_exec.rs` 与 `claude/go_unit.rs` 中 `fn` 为 `execute`/`execute_stream`/`count_tokens`/`count_tokens_upstream` 的录制调用（经 `go_exec::replay` 走旧路径）；`exec_anthropic.rs` 的 `old_route`/`old_request` 与 `exec_anthropic/{cloak,parity}.rs`、`replay.rs` 中与旧臂对照的部分（2b 删旧臂时改成只断言契约臂一侧，期望值保留）；`exec_glm_effort.rs`、`api_key_user_agent.rs` 的旧臂分支。
- Codex：`CodexExecutor::execute`（`codex.rs:140`）与 pairs-audit §5.2 Codex 行列出的旧臂片段（`codex.rs`、`codex_response/*`、`codex_sse.rs`、`codex_request.rs` 的 `shape`、`codex_client.rs`、`codex_replay.rs`、`codex_shape.rs`）；`codex_client::translate_request_envelope` 是 Antigravity 契约臂在用的，保留。
- OpenAI-compatible：`OpenAICompatExecutor::execute`（`openai_compat.rs:251`）与 §5.2 OpenAI-compatible 行（`openai_compat_stream.rs`、`openai_compat.rs`、`openai_compat_chat.rs`、`openai_compat_http.rs`、`openai_compat_payload.rs` 的旧臂片段）。
- 协议对（上游为 OpenAI、Claude、Codex 的 D/U 类，`xlate/` 下文件名为 `<上游>_<客户端>`）：`openai.rs`、`openai_claude.rs`、`openai_claude_response.rs`、`openai_gemini.rs`；`claude_chat_request.rs`、`claude_chat_response.rs`、`claude_gemini.rs`、`claude_tool_args.rs`；`codex_chat_request.rs`、`codex_chat_response.rs`、`codex_claude.rs`、`codex_claude_request.rs`、`codex_claude_response.rs`、`codex_gemini.rs`、`codex_gemini_request.rs`。其中 `claude_chat_*` 还被 Kimi 的 count 委托、`codex_*` 与 `codex_chat_input.rs` 还被 Meta 的 `apply_patch` 旧臂引用，要等 P2C 的对应重建合入后才能删；Antigravity 契约臂调用的 18 处协议对函数按 §8 移入其适配器后再删文件。

### 未验证

- 只用本地模拟上游，没有真实 Anthropic 兼容端点。
- `claude/go_unit.rs` 的 Go 单元向量里经 `go_exec::replay` 走旧路径的录制（含 `claude_thinking_replay_test.go` 中的执行器级调用）没有改走契约臂；契约臂上的 Go 执行器向量只覆盖 `go_executor.json` 的 6 个 replay 步骤。
- Responses → Claude 的 tool search 在契约臂上的行为是基线契约臂原样，本单元未另行核对。
