# 通道 P2Afix

P2A 独立审查（gpt-6.1-sol，`/var/tmp/review-P2A-findings.md`，复现 `/var/tmp/review-P2A-harness/`）FIX FIRST 的三项修复。规则：migration-map §8 “Anthropic 格式上游的 usage 合并与流完成（2026-11-21，P2A 审查之后）”。工作树 `/var/tmp/cnx-P2Afix`（lane-P2Afix，起点 master 80dc4c1）。基线 546ca49d（`/var/tmp/cooker-baseline-546ca49d`）。High 风险（usage 进入 quota 扣费；签名 thinking replay）。

## 清单

- [x] M0 mini-plan（本文件）
- [x] M1 usage 合并：`ck-provider/src/codec/anthropic/usage.rs` 在汇合点实现“后来显式的 0 不抹掉先前报告的正数”（基线 `observe_merged`）
- [x] M2 流完成：`codec/anthropic/response.rs` 有 `message_stop` 即完整（缺 `message_delta` 不补造用量），没有 `message_stop` 仍截断
- [x] M3 replay 缓冲上限：`claude/execute.rs` 去掉 9 MiB 整体资格上限，只收集顶层 `content`
- [x] M4 测试：9 个录制 replay 调用永久改走契约臂；扣费对照（ck-quota 结算）；第一方 fixture 不变；填充空白回归
- [x] M5 重跑全部 Anthropic codec goldens，列出预期变化（若有）
- [x] M6 消融表；fmt、clippy -D warnings、全 workspace 测试、`tools/check-crate-deps.sh`；集成待办行

## 行为 hunk（每项需消融）

| # | hunk | 基线依据 |
| --- | --- | --- |
| U1 | 计数字段（未缓存输入、cache read、cache write、输出、thinking）上，更新的值为 0 或缺失且先前已报告正数时保留先前的数 | `usage_record.rs:1137` `observe_merged` 的逐字段规则 |
| U2 | cache write 的 5m/1h 分桶：更新缺失时沿用先前的值，更新显式给出（含 0）时用更新的值 | `observe_merged` 的 `cache_creation_5m.or(..)` |
| U3 | 推导的输入与总量由合并后的各字段计算（总量 = 合并后的输入 + 输出；有上报总量时仍以上报为准） | `observe_merged` 末尾 `calculated` |
| S1 | 流以 `message_stop` 结束、此前没有带 `stop_reason` 的 `message_delta`：选择完成（`finish_reason` 记 `stop`，标记为合成，无 `native_finish_reason`），不补造 usage，`done` 发布 | 旧臂 relay 接受；`claude_responses_response.rs` `message_stop` 以空 `stop_reason` 记 completed |
| S2 | 没有 `message_stop` 的流仍是截断（不变，负向测试） | 现行 |
| R1 | 缓冲 replay 响应只收集顶层 `content` 成员的原始字节，不对整个响应设上限；收集量受 ingress 自身的体积上限约束（超过的响应 ingress 本就拒绝） | 旧臂 `store_response(&整个体)` 只读 `content`；`valid_content` 只限制 content |

## 目标文件

- `crates/ck-provider/src/codec/anthropic/usage.rs`、`codec/anthropic/response.rs`
- `crates/ck-provider/src/claude/execute.rs`
- `crates/ck-translate/tests/exec_anthropic/replay.rs`、`exec_anthropic.rs`、`anthropic_codec.rs`（新增用例）
- `crates/ck-translate/Cargo.toml`（dev-dependency `ck-quota`，只用于扣费断言；`check-crate-deps.sh` 只查 normal/build 依赖）

## 完成命令

- `cargo test -p ck-translate --test exec_anthropic --test anthropic_codec`（及其余 Anthropic codec golden 测试）
- `cargo test -p ck-provider --lib`
- `cargo fmt --all --check`；`cargo clippy --workspace --all-targets --locked -- -D warnings`；`cargo test --workspace --locked`；`sh tools/check-crate-deps.sh`

## 结果（2026-11-21）

### 改动的文件与函数体改动

- `crates/ck-provider/src/codec/anthropic/usage.rs`（U1–U3）：`Usage` 增加 `counts: Counts`。`update` 在原生成员合并（不变，仍按 Anthropic SDK 累加器：更新给出的成员替换旧值）之后，算出这次的计费计数，并用 `Counts::over` 与已发布的计数合并：未缓存输入、cache read、cache write、输出、thinking 上，更新为 0 或缺失且先前为正数时保留先前的数；5m/1h 分桶为 `更新.or(先前)`。`write` 改为读 `counts`（原先每次从原生文档重算），推导的 `input_tokens`、`total_tokens` 因此由合并后的计数得出；`x_ck.total_tokens` 上报总量仍优先；原生 `native.value` 不变，所以 Anthropic 客户端看到的 usage 仍是上游所发（与旧臂向 Anthropic 客户端原样转发一致）。计数的溢出校验从 `write` 提前到 `update`（同为 `Error::Schema`）。
- `crates/ck-provider/src/codec/anthropic/response.rs`（S1）：新增 `finish_unstated`；`done` 在流式 `message_stop` 到达、消息已开始、选择未完成时先调用它：发 `ItemEnd`（completed）与 `finish_reason: "stop"` 的 Chunk（`x_ck` 只带 `source`，没有 `native_finish_reason`），不发 usage。仍有未关闭的块时照旧 `Truncated`；没有 `message_start`、没有 `message_stop` 的流照旧截断。
- `crates/ck-provider/src/claude/execute.rs`（R1）：删除 P2A 的 `REPLAY_BODY_LIMIT` 与整个响应体的收集；`Seen::Body` 改为 `Content`：按字节流扫描 JSON，只保留第一个顶层 `content` 成员（数组）的原始字节，名字含转义时解码比较（同 gjson 取第一个匹配；字符串、`null` 等非数组的 `content` 不缓存，旧臂此时走 SSE 累加器回退，对 JSON 体结果为空）。收集量以 ingress 自身的体积上限（`stream::MAX_LINE`，超过的响应 ingress 拒绝，不会完成）为界；`Replaying::new` 多一个 `limit` 参数。完成后调用新的 `Scope::store_content`。新增 `content_tests` 单元测试。
- `crates/ck-provider/src/claude/replay.rs`：新增 `Scope::store_content`（`store_response` 在已取出 `content` 时的那一步：未 recover 时 `store`）。
- `crates/ck-translate/Cargo.toml`：dev-dependency `ck-quota`（只用于扣费断言；`check-crate-deps.sh` 只查 normal/build 依赖，仍通过）；`Cargo.lock` 只在 ck-translate 的依赖列表多一行。
- `crates/ck-translate/tests/support/mod.rs`：`Streams::with_all_limits` 改为 `pub`（大响应测试需要更大的单事件上限）。

### 测试

新增：
- `exec_anthropic/replay.rs`：`the_recorded_go_replay_executions_restore_and_render_as_go_did`（`go_unit.json` / `claude_thinking_replay_test.go` 的全部 9 个执行记录：每次上游收到的 `messages` 与 Go 发出的相同（签名恢复），成败与 Go 相同（400 的状态与体），成功时 Anthropic 客户端渲染的 `content`/`stop_reason`（缓冲时还有 `id`、`model`）与 Go 转发的相同，四个客户端 egress 都接受，结算读到的 usage 为空——录制里没有 usage）；`a_later_zero_keeps_the_reported_counts_and_is_charged_once`（审查的 5/1/3/2 → 0/7/0/0：结算 usage 为未缓存 5、read 3、write 2、5m 2、输入 10、输出 7、总量 17；按 flow 的映射交给 ck-quota：扣 17，余额 100 → 83，再次结算 `AlreadySettled`）；`a_buffered_turn_behind_a_large_envelope_is_still_cached`（9 MiB + 1 字节空白信封）；`a_buffered_turn_past_the_content_limit_is_stored_as_the_old_route_stored_it`（content 超过 8 MiB：可 replay 的不缓存且保留先前的轮次；不可 replay 的清除先前的轮次，同旧臂 `store`）。
- `anthropic_codec.rs`：`a_later_zero_never_erases_a_count_reported_earlier`（含 thinking、TTL 缺失沿用、TTL 显式 0 照用、后来的正数照常替换、原生 usage 不变）；`first_party_streams_report_the_same_counts_under_the_merge`（三份第一方 Claude 实录 `fixtures/live/{a1b_chat,a2_tools_t1,b3_think}_stream.sse`：最终快照等于最后一个 `message_delta` 的累计计数，即合并规则不改变第一方的扣费）；`message_stop_without_a_stop_reason_completes_the_message`（完成、`end_turn`、无 usage、合成的 `stop` 无原生原因；无原因的 `message_delta` 不改变结果；未关闭的块与只有 ping 的流仍 `Truncated`）。
- `ck-provider` `claude::execute::content_tests`：4 个（顶层 `content` 原样、任意分片；嵌套或后出现的不算；转义名字；超过上限丢弃）。

第一方 fixture 核查：仓库里所有带 `message_delta` 的 fixture 中，后来显式为 0 而先前为正的，只出现在协议对 fixtures 的 Claude **客户端侧输出**（其他上游转成 Claude 格式）与非 Anthropic 上游的 Go 记录里；第一方 Claude 实录的 `message_delta` 重复累计值，没有覆盖为 0 的情形。

### 改动的已有测试（不悄悄改写）

| 测试 | 原预期 | 新预期 | 规则 |
| --- | --- | --- | --- |
| `anthropic/streams.rs` `every_recorded_native_sse_stream_obeys_lifecycle_and_preserves_payloads`（基线 golden 的判定函数 `expected`） | `message_stop` 前没有带 `stop_reason` 的 `message_delta` 即无效 | 消息已开始、无未关闭块即完整，`stop_reason` 为 `end_turn`；另补 codec 既有规则：不指向已有工具块的服务器工具结果无效（原先被前一条规则掩盖） | migration-map §8 “Anthropic 格式上游的 usage 合并与流完成” |
| `exec_anthropic/cloak.rs` `only_a_completed_turn_records_thread_state`（基线） | 用“`message_stop` 缺 `message_delta`”作为被拒绝的轮次 | 改用“`message_stop` 时仍有未关闭的块”（relay 同样读到 message ID，ingress 仍拒绝），测试意图不变 | 同上 |

受新规则影响的协议对 Go fixtures：4 个语料中有 46 个流式用例以 `message_stop` 结束而没有带 `stop_reason` 的 `message_delta`（`openai-response-claude` 41、`gemini-claude` 3、`openai-claude` 1、`interactions-claude` 1；均为 Go 自己的转换测试，Go 把它们当完整的流处理）；其中 45 个现在由 ingress 完成并与 oracle 一致，`TestWebSearchResultWithoutMatchingUseIsIgnored` 仍按孤立工具结果拒绝。没有任何 golden 的 usage 预期改变。

### 消融（脚本 `/var/tmp/P2Afix-work/ablate.py`，副本 `/var/tmp/P2Afix-abl`，日志 `ablate.log`）

| # | 回退 | 失败的测试 |
| --- | --- | --- |
| U1 | 不合并计数（`counts.over(..)` → 只用更新的计数） | `a_later_zero_never_erases_a_count_reported_earlier`；`replay::a_later_zero_keeps_the_reported_counts_and_is_charged_once` |
| U2 | TTL 分桶也按“0 保留正数”合并 | `a_later_zero_never_erases_a_count_reported_earlier` |
| U3 | （推导的输入与总量来自合并后的计数）与 U1 同一处，U1 的消融使总量 17 的断言失败 | 同 U1 |
| S1 | `done` 不完成无原因的选择 | `golden::streams::every_recorded_native_sse_stream_obeys_lifecycle_and_preserves_payloads`；`message_stop_without_a_stop_reason_completes_the_message`；`replay::the_recorded_go_replay_executions_restore_and_render_as_go_did` |
| S1r | 合成的完成原因改为 `length` | 同 S1 三项 |
| S1g | 去掉“消息已开始”的条件 | `message_stop_without_a_stop_reason_completes_the_message`（只有 ping 的流须为 `Truncated`；初次消融未捕获，补断言后捕获） |
| R1 | 整个 R1 回退到 master 的 `execute.rs`（9 MiB 整体上限） | `replay::a_buffered_turn_behind_a_large_envelope_is_still_cached`；`replay::a_buffered_turn_past_the_content_limit_is_stored_as_the_old_route_stored_it` |
| R1l | content 收集上限改为 9 MiB | `replay::a_buffered_turn_past_the_content_limit_is_stored_as_the_old_route_stored_it` |
| R1e | 名字不解码转义 | `content_tests::an_escaped_member_name_is_read_decoded` |
| R1f | 后出现的 `content` 也收集 | `content_tests::a_nested_or_later_content_is_not_the_message_content` |
| R1s | 字符串 `content` 不算“已遇到” | `content_tests::a_nested_or_later_content_is_not_the_message_content` |
| R1r | `store_content` 不查 `recovered` | 未捕获：按等价接受。`recover()` 已删除缓存项并使本响应的快照代数失效，`append_if_unchanged` 因代数不符而不写；与 `store_response`/`store_events` 的同一检查保持一致 |

### 完成命令与结果

- `cargo fmt --all --check`：通过。
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：通过。
- `cargo test --workspace --locked --offline --no-fail-fast`：2168 通过，0 失败，7 忽略（master 80dc4c1 为 2157，新增 11）。日志 `/var/tmp/P2Afix-work/workspace.log`。
- `sh tools/check-crate-deps.sh`：通过。

### 与基线的剩余差异与未验证项

- 缓冲响应 `stop_reason: null` 仍被 ingress 拒绝且不缓存（P2A 记录的存储关口差异，审查已接受；本单元的规则只针对流的 `message_stop`）。
- 无 `stop_reason` 时 Chat 客户端得到 `finish_reason: "stop"`（旧臂 Chat 转换不发完成原因、Responses 记 completed、Anthropic 客户端原样转发无 `message_delta`）；规范流要求选择有完成原因，按 design §3 的语义等价处理。
- 扣费断言经 `usage_snapshot::read` 与 ck-quota 结算完成，未经 cooker 的 HTTP 路由（Runtime 的 executors 尚不含 Claude，服务端阶段一接入；见集成待办）。
- 没有使用真实的 Anthropic 兼容上游。
