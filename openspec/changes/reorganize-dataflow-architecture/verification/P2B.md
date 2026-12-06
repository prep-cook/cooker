# 通道 P2B

ck-provider 阶段二 2a，Interactions 家族（migration-map §8 “ck-provider 阶段二的次序”，B 组）。分支 `lane-P2B`，起点 master bde1b7e。High 风险（Devin 登录/会话状态、新的上游 codec）。

## 范围与依据

- pairs-audit §5.3 三行：Interactions 上游 codec（Devin 与 `gemini-interactions` 共用）、`gemini-interactions` 契约臂、Devin 契约臂（`devin_*` 的会话、wire、payload、models 搬到契约接口下）。
- design §3 “2026-11-20：去掉旧执行臂”：重建的 Interactions 上游按 **语义等价** 判定（id/时间戳屏蔽，不要求与 Go 字节一致）；Devin、AI Studio、`gemini-interactions` 在契约臂上 **也服务 Responses 客户端**。
  - 偏差记录：任务说明写“re-point those goldens at the codec, same bytes”；design §3 的已决行为是语义等价，以 design 为准。可以做到字节相同的地方（Devin 上游 protobuf，见 M4）仍按字节比较。
- 不删旧臂代码与协议对文件（2b 负责）；不碰范围外 provider。
- 客户端侧 `/v1beta/interactions` 维持基线 501（pairs-audit §6.1 第 4 条），本单元只建上游侧。

## 目标文件

| 文件 | 内容 | 来源 |
| --- | --- | --- |
| `ck-provider/src/codec/interactions/mod.rs` | 模块、`InteractionsCapability`、`Egress`（`RequestEgress`） | 新代码；规格 `ck-translate/src/openai_interactions.rs`、`interactions_claude.rs`、`gemini_interactions.rs` 请求方向 @546ca49d |
| `ck-provider/src/codec/interactions/request_encode.rs` | 内部文档 → Interactions 请求 | 同上 |
| `ck-provider/src/codec/interactions/response.rs`（及子模块） | Interactions JSON / SSE → 规范事件（`ResponseIngress`） | 新代码；规格 `*_interactions_response.rs` 响应方向 |
| `ck-provider/src/codec/mod.rs` | `pub mod interactions;`（共享文件，一行） | — |
| `ck-provider/src/gemini_interactions_exec.rs` | `gemini-interactions` 的 `Execute` | 新代码，仿 `gemini_exec.rs`；URL/头/修订号取自 `gemini.rs` `interactions`、`interactions_revision`、`interactions_body` |
| `ck-provider/src/devin_exec.rs` | Devin 的 `Execute`：编码 → `parse_interactions` → protobuf；Connect 帧 → Interactions SSE → Interactions ingress | 搬移 `devin.rs` 的 `prepare_request`/帧循环中与协议对无关的部分 |
| `ck-provider/src/executors.rs` | `destination`/`refence`/`start` 加 `gemini-interactions` 与 `devin` 两臂（共享文件，合并时列出） | — |
| `ck-translate/tests/interactions/*`、`ck-translate/tests/fixtures/pairs/openai-interactions.json` | I 类 goldens 经 codec 的语义对照 | 测试；fixture 从基线拷入 |
| `ck-provider/src/devin_tests.rs` | 42 个 executor fixture 改走契约臂 | 基线测试，重指向 |

## 新增或改变的行为（每项要有消融）

1. Interactions 请求编码（内部文档 → Interactions JSON）：替代旧臂 `openai_to_interactions`、`claude_to_interactions`、`gemini_to_interactions`。
2. Interactions 响应解码（JSON 与 SSE 事件）：替代旧臂 `interactions_to_{openai,claude,gemini}_{non_stream,stream}`。
3. `gemini-interactions` 由契约臂服务（`destination` 不再为 `None`）。
4. Devin 由契约臂服务。
5. Devin 与 `gemini-interactions` 服务 Responses 客户端（基线跳过，owner 2026-11-20 “Allow”）。
6. CountTokens：Devin 没有上游计数端点 → `local_count_refused`（tokenizer 已删）。`gemini-interactions` 在 546ca49d 把计数发到 Gemini `countTokens`（fixture `int_count_uses_count_tokens`），契约臂照旧（更正：M0 计划写的 `local_count_refused` 与基线不符）。

## 定义“完成”的命令

- `cargo test -p ck-translate --test interactions_codec`（I 类 1,167 个用例的语义对照，含逐项记录的差异表）
- `cargo test -p ck-provider --lib devin_tests`（42 个 executor fixture 走契约臂：上游 protobuf 按字节、下游按语义）
- `cargo test -p ck-translate --test exec_gemini_interactions`（`gemini-interactions` 契约臂；更正：客户端 codec 在 ck-translate，ck-provider 的 lib 测试用不到，故不在 `gemini_tests` 里重指向，见 M3）
- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`

## 清单

- [x] M0 迷你计划
- [x] M1 Interactions 请求编码 + `InteractionsCapability`；I 类 request / request_compat goldens 语义对照
  - `codec/interactions/request.rs`（新）；`gemini_interactions_exec::summarized`（旧臂 `translate_registered` 的 summary 步骤，执行器在编码后调用）。
  - `ck-translate/tests/interactions_codec.rs` `request_goldens_through_the_interactions_egress`：1,016 个 request/request_compat 用例；628 个与 Go 的 JSON 值相同，21 个 Go 与 codec 都拒绝，364 个由客户端协议自身的 ingress 拒绝（基线两臂之前都先经 codec 解码，pairs-audit §1.1，故与基线相同），3 个有差异且逐项记录理由（`ACCEPTED_REQUEST_DIFFERENCES`），0 个只被 Interactions fence 拒绝，0 个 Go 拒绝而我们编码。
  - 测试适配（只为让 Go 单元测试向量通过客户端协议自身的 schema）：缺 `model` 时填 fixture 的 model；Claude 缺 `max_tokens` 时填 4096 并在比较前从我们的输出删去对应 `max_output_tokens`；`bytes: true` 的用例按字节还原输入；Gemini 客户端的 `tools` 按集合比较（ingress 把函数声明与内置工具分开保存，无法恢复交错次序，声明次序无语义）。
  - 按客户端协议跟随各自协议对的写法（同一内部字段在不同协议对中写法不同之处）：`stream`、`tool_choice`、thinking、Gemini 每个 part 一个 step、Gemini 调用 id 写作 `call_id`、Gemini 签名作为 thought step、Claude 工具结果按调用次序对齐、Claude 字符串形状的工具结果、Chat 的 `image_url`/`file_url`、Chat 的会话字段（`previous_interaction_id`、`environment_id`、`agent_config`）与 Antigravity 改名。
- [x] M2 Interactions 响应 ingress（JSON、SSE）；I 类 non_stream / stream goldens 语义对照
  - `codec/interactions/response.rs`（新，`codec::ResponseIngress`，`Ingress::new(owner, identity, operation, BodyMode, limit)`）。事件按 JSON `event_type` 区分（Go 不看 SSE 事件名）；非 JSON 载荷与 `[DONE]` 不带内容；完成或失败之后的事件一律不读；同一时刻只开一个 step（Go 的 Claude 协议对一样）；`steps` 是数组或对象都遍历（gjson `ForEach`）；只含空白的文本保留，`content.text` 也读；`environment_id` 进 base；Antigravity 模型撤销请求侧的沙盒工具改名；签名作为 gemini 类 `ReasoningSignature`。
  - 用量：`final:true`；input/output 先取 `input_tokens`/`output_tokens`，否则 `total_*`；`input_uncached_tokens` 按 Go Claude 协议对的算法；canonical output 含 thought tokens（`INTERNAL-STREAM.md` §3.5，与 Gemini ingress 相同）；上游没报 total 而 input、output 都已知时导出 total 并标 `derived:["total_tokens"]`（Go 的 Gemini 协议对也导出 `totalTokenCount`）。
  - 失败：`interaction.failed`/`response.failed` 按 `mapInteractionsErrorToGemini` 定状态；错误码取第一个文本非空的候选（数字按其数字文本计，与 gjson `String()` 相同；修正前数字码一律 500，测试先失败：`429: producer: 500`）。上游消息不外传。
  - 流在完成事件之后若有未结束的尾巴（`int_gemini_client_stream` 上游体以无空行结尾的 `event: trailing`），不再算截断：完成之后的字节不带内容（修正前 contract 臂整条流 502 `Invalid boundary input`）。
  - 测试 `ck-translate/tests/interactions/response.rs`（经 `interactions_codec.rs` 引入）：`response_goldens_through_the_interactions_ingress` 让 I 类 non_stream（92 个 fixture × 客户端）与 stream（59 个）的 Interactions 输入经我们的 ingress 和 chat/anthropic/gemini egress，与 Go 的客户端输出按语义摘要比较（id/时间屏蔽）。固定计数 `RESPONSE_SUMMARY`：non_stream claude 差异 8/相同 30/拒绝 12，gemini 3/7/2，openai 2/20/8；stream claude 4/15/3，gemini 2/9/1，openai 5/18/2。每个差异或拒绝都在 `ACCEPTED_RESPONSE_DIFFERENCES` 里配理由常量（`NOT_JSON`、`TRUNCATED`、`ARGUMENTS`、`SIGNATURE`、`UNKNOWN_COUNTS`、`INCLUSIVE_OUTPUT`、`CHAT_TEXT`、`NO_ID`、`MALFORMED`）。`stream_text_keeps_white_space_and_reads_content_text` 覆盖流式文本的两条规则（goldens 未覆盖，消融时发现）。
- [x] M3 `gemini-interactions` 契约臂；executors 三个方法加臂
  - `gemini_interactions_exec.rs`：`GeminiInteractions<'a>(&GeminiExecutor)` 实现 `Execute`（与 Gemini 共用 client）。生成：`Egress { model: 去 thinking 后缀的上游模型, upstream_stream }` → `summarized`（旧臂 `translate_registered` 的 summary 步骤，读客户端原始体）→ `Call::thinking("gemini", …)`（from/to = interactions）→ `sanitize_interactions_input_ids` → payload 规则（protocol interactions）；POST `{base}/v1beta/interactions`，头 `Content-Type`、`x-goog-api-key`、key 的自定义头（含 `$CPA-SESSION-ID`）、`User-Agent: cooker`、`Api-Revision`（key 的头，否则客户端的，否则 `2026-05-20`）；非 2xx → `gemini_exec::refused`（上游状态与体）。旧臂 `interactions_body` 最后的 `stream` 步骤去掉：egress 已写 `stream:true`，该步骤无可改（消融为 MISSED 后删除）。
  - `GeminiInteractionsCapability`：生成按 `InteractionsCapability` 校验，计数按 `GeminiCapability` 校验（计数发往 Gemini）；`count_tokens` → `GeminiExecutor::count(…, "interactions")`，即 Gemini `countTokens`；`compact` → `Unsupported`。
  - `executors.rs` 的 `destination`/`refence`/`start` 各加一臂（`gemini_interactions_exec::PROVIDER`）。
  - 测试 `ck-translate/tests/exec_gemini_interactions.rs`（经 `Executors` 的 `destination`→`refence`→`start`，本地 mock 上游）：`gemini_go.json` 中 provider 为 `gemini-interactions`、客户端为 Chat/Anthropic/Gemini 的 4 个场景（`int_openai_client`、`int_claude_client_stream`、`int_gemini_client_stream`、`usage_openai_stream_interactions`）：上游路径、JSON 体、`Api-Revision`/`Content-Type`/`x-goog-api-key`/`X-Static` 与 Go 相同，客户端输出按语义相同。来源为 Interactions 的 15 个场景不能在契约臂上跑（没有 Interactions 客户端 ingress，路由维持 501），其执行器行为改用 Chat 客户端覆盖：修订号三级优先、模型后缀 → `thinking_level`（无效后缀丢弃）、payload 规则、上游拒绝（400；流式 503）、CR 行分帧、计数到 `countTokens`、计数按 Gemini schema 围栏、`interaction.failed` 的状态码。Responses 客户端两个场景与 Codex 来源场景属 M5。
  - 消融（`/var/tmp/P2B-ablate.py`，每项改一处、跑测试、还原）：M2 13 项、M3 12 项全部 CAUGHT，见下方“消融记录”。
- [x] M4 Devin 契约臂与搬移；31 个可达客户端 fixture 改指向契约臂，11 个以未开放的 Interactions 为客户端的 fixture 仍在基线回归中覆盖 transport（见下文分母）
- [x] M5 Responses 客户端到达两个 provider 的契约臂；成功、畸形和命名空间工具；HTTP/Codex 来源接线留 P2B-1、P2B-2
- [x] M6 逐项消融、fmt、clippy、全 workspace 测试、crate 依赖检查；2b 输入见末节

## 消融记录（M2、M3）

| 项 | 改动 | 失败的测试 |
| --- | --- | --- |
| m2-truncated-after-completion | 完成后的未结束尾巴仍算截断 | `chat_anthropic_and_gemini_clients_reach_the_interactions_upstream` |
| m2-derived-total | 不导出 total | 同上 |
| m2-inclusive-output | output 不含 thought | 同上 |
| m2-nothing-after-terminal | 完成后继续读事件 | `response_goldens_through_the_interactions_ingress` |
| m2-skip-non-json | 非 JSON 载荷报错 | 同上 |
| m2-steps-object | `steps` 只认数组 | 同上 |
| m2-whitespace-text | 丢弃空白文本 delta | `stream_text_keeps_white_space_and_reads_content_text` |
| m2-content-text | 不读 `content.text` | 同上 |
| m2-error-status-numeric | 数字码一律 500 | `a_failed_interaction_fails_the_attempt_with_its_code` |
| m2-error-code-number-counts | 数字码不算候选 | 同上 |
| m2-uncached-input | 忽略 `input_tokens` | `response_goldens_through_the_interactions_ingress` |
| m2-antigravity-names | 不撤销沙盒工具改名 | 同上 |
| m3-client-revision | 不取客户端 `Api-Revision` | `the_api_revision_is_the_keys_then_the_clients_then_the_default` |
| m3-default-revision | 不写默认修订号 | 同上，及场景测试 |
| m3-key-headers | 不写 key 的自定义头 | 同上 |
| m3-summary-step | 不调 `summarized` | 场景测试（`usage_openai_stream_interactions` 的 `thinking_summaries`） |
| m3-thinking | 不应用模型后缀 thinking | `the_model_suffix_becomes_the_thinking_level` |
| m3-payload-rules | 不应用 payload 规则 | `the_payload_rules_apply_to_the_interactions_upload` |
| m3-refusal | 非 2xx 当成功 | `an_upstream_refusal_fails_the_attempt_with_its_status_and_body` |
| m3-count-to-gemini | 计数按 Interactions schema 围栏 | `a_count_is_fenced_against_the_gemini_schema` |
| m3-dispatch | `start` 去掉本臂 | `exec_gemini_interactions` 全部 7 个经 `Executors` 的测试 |
| m3-stream-flag | 去掉旧臂 `stream` 步骤 | MISSED → 该步骤无可改，已删除 |

M1 的消融（交接里列的 7 项）尚未跑，归入 M6。

## 体变更记录（相对 546ca49d）

1. **Chat 客户端 `completion_tokens` 含推理 tokens**（`usage_openai_stream_interactions`：22 → 26 = 22 + 4；prompt 11、total 39、reasoning 4、cached 2 不变；额度扣减按上游报的 total 39，不变）。用户于 2026-11-21 确认（主线 `e4dec45`，design §3“输出 token 统一包含思考 token”）：canonical output 含推理，不加按来源的例外。Responses fixture `usage_responses_execute_interactions` 的输出同理 30 → 35，总数与扣费 55 不变。
2. **Gemini 客户端计数的上游体**：Go 经 Interactions 协议对来回一次后发 `{"model":…,"contents":[]}`（丢了内容）；契约臂用 Gemini 计数 egress 发客户端的 `contents`（`a_count_goes_to_gemini_count_tokens` 断言）。
3. 其余差异见 `ACCEPTED_RESPONSE_DIFFERENCES`（M2 goldens，客户端输出的语义差异，每项有理由）。

## 合并时列出的共享文件改动

- `ck-provider/src/codec/mod.rs`：`pub mod interactions;`（M1）。
- `ck-provider/src/lib.rs`：`pub mod gemini_interactions_exec;`（M1）。
- `ck-provider/src/executors.rs`：`destination`/`refence`/`start` 各加 `gemini-interactions` 臂（+13 行）。
- `ck-provider/src/gemini_exec.rs`：`Call` 加 `protocol` 字段（默认 gemini）与 `speaking(protocol)`；thinking 抽成 `Call::thinking(provider, upload)`；payload 规则用 `self.protocol`；`source` 改 `pub(crate)`；加 `attempt()`、`request()`；`Execute::count_tokens` 改为调用新的 `pub(crate) GeminiExecutor::count(attempt, request, streams, destination)`（Gemini 行为不变，`gemini_tests` 全过）；模块文档一句。
- `ck-translate/tests/support/mod.rs`：`Exchange::request_client()`（`request()` 改为调用它，行为不变）。

## 交接（HANDOFF，M3 之后）

状态：树可编译；`cargo fmt --all --check`、`cargo clippy -p ck-provider -p ck-translate --all-targets -- -D warnings` 通过；`cargo test -p ck-translate -p ck-provider`：35 个测试二进制，1,392 通过，0 失败。未跑全 workspace 测试与 `tools/check-crate-deps.sh`（M6）。

### 已改文件（M2、M3）

- 新：`ck-provider/src/codec/interactions/response.rs`、`ck-translate/tests/interactions/response.rs`、`ck-translate/tests/exec_gemini_interactions.rs`。
- 改：`codec/interactions/mod.rs`（`pub mod response;`）、`gemini_interactions_exec.rs`（`Execute` 实现）、`interactions_codec.rs`（引入 response 模块）及上节共享文件。

### 下一步（按次序）

1. **M4 Devin**（High 风险）：`devin.rs` 1,642 行（`prepare_request` 403 行、`execute` 498 行、`consume_frames` 745 行、`DevinStream` 997–1,560 行），另有 `devin_request.rs`、`devin_wire.rs`、`devin_payload.rs`、`devin_models.rs`、`devin_auth.rs`。契约臂 `devin_exec.rs`：编码（M1 egress）→ `summarized` → `parse_interactions` → protobuf；Connect 帧 → Interactions SSE 字节 → M2 ingress。42 个 executor fixture（`devin_tests.rs` `EXECUTOR_FIXTURES`、`check_executor_fixture`）改走契约臂：上游 protobuf 按字节，下游按语义；`count-tokens` → `local_count_refused`。需要客户端 codec 的部分照 `exec_gemini_interactions.rs` 放在 ck-translate。apply_patch 工具名、会话/配额信号（`observe_quota`）、敏感词 matcher 都要保留。
2. **M5**：Responses 客户端到两臂（`int_responses_client_stream`、`usage_responses_execute_interactions`、Devin 的 `responses-*` fixture）；`int_codex_source_uses_generate_content`（Codex 来源走 `generateContent`）要确认契约臂如何识别 Codex 来源；路由不在本树时列给服务端单元（本树 ck-server 尚未经 `Executors::destination` 派发，bulk move 之后才接上）。
3. **M6**：M1 的 7 项消融与 M4/M5 的消融；全 workspace 测试、fmt、clippy、`tools/check-crate-deps.sh`；2b 清单（本范围内选臂不再引用的旧臂片段与协议对函数：`gemini.rs` 的 `interactions_*`、`xlate/*interactions*` 中 `interactions_to_*`/`*_to_interactions`、`devin.rs` 帧循环中被契约臂替代的部分等，逐项列出）。

## M4–M5 恢复与验证记录（gpt-6.2-sol）

- 恢复原四个未提交文件。首次实跑 `exec_devin`：`chat-nonstream` 上游请求逐字节通过，客户端正文差异；对 31 个有客户端 codec 的 fixture 做独立巡检，初始 15 个失败（日志 `/var/tmp/P2B-devin-survey.log`），其中 CountTokens 误用仅支持生成的 Chat ingress，不能视为 provider 失败。
- **Devin native transport:** `devin.rs` 抽出 `open_chat` 与 `buffered_interactions`，沿用凭据检查、会话绑定/turn、模型 UID、敏感词、protobuf payload rules、HTTP/代理、捕获、Connect 解帧和错误处理。旧执行臂单独调用 `legacy_interactions` 并保留自己的输出翻译；`devin_exec.rs::Execute` 经 Interactions codec 调 `execute_interactions`，不调 `DevinExecutor::execute` 或协议对。`ExecRequest::source_format` 为原客户端格式（用 `devin_payload_rules_keep_the_original_client_protocol` 显式限定 `from-protocol: openai` 验证；两个基线 payload fixture 未配置这个谓词）。`RequestSide` 只转发捕获及请求侧时序和模型信号，不重复发布响应 usage。
- **Devin stream:** failure 事件仍被捕获，但契约臂把已有的 typed body failure 交给 producer（保留状态、scope 与错误信息），不让同一次失败再经合成 SSE 解码。`responses-stream-ordering` 的迟到 tool name/id 在单一调用上补齐：契约臂仅在不完整时暂存参数，所暂存的总字节受已有 Connect frame 上限约束；不重复发送 tool start。旧臂仍用其原先的 late-update 规则。
- **Usage:** Connect 明报的 input/output/cache 保留，未上报的 usage 不发布合成的全 0；Devin 自己不会上报总数，契约臂不把合成的总数标作上游数据，由 Interactions ingress 对已知 input/output 导出。测试从生产所用 `usage_snapshot::read` 验证 14+7=21、46+9=55，和未报告的结果。旧臂原有表现不变。
- **Responses custom tool:** 客户端 ingress 将 custom 声明保留在 `x_ck.tools`。Interactions request egress 复用 baseline `apply_patch` 的 description/grammar/parameters 助手而非调用协议对；`responses-apply-patch-legacy` 和 `responses-apply-patch-trailer` 的上传字节与既有 502 错误对照。该次恢复时成功工具回调与命名空间尚无证据；已由下方两个契约路径的新增测试补齐。
- **Devin fixture 分母:** `devin_tests.rs::EXECUTOR_FIXTURES` 的 42 项中，31 项有现存的 Chat、Anthropic、Gemini 或 Responses 客户端 codec，走 `exec_devin.rs` 的 `Executors::destination/refence/start`；11 个原生 Interactions 客户端 fixture 没有 HTTP ingress（仍为 501），保留 baseline `devin_tests::executor_matches_go_fixtures` 对同一 Connect transport 的原生结果测试，不能称为契约臂的客户端测试：`interactions-nonstream`、`interactions-stream-gzip`、`interactions-stream-ordering`、`interactions-nonstream-ordering`、`interactions-payload-bad-signature`、`interactions-temperature-infinite`、`user-turn-image-uri`、`user-turn-document-file-uri-stream`、`user-turn-inline-audio`、`user-turn-whitespace-video`、`user-turn-emptied-before-text`。其余测试从 Go fixture 的独立 stream 选项设置 `Client::streaming`，Anthropic 无 model 的直接调用补 fixture model，原 Chat count 用实际 Anthropic count 请求断言无上游调用和 baseline `local_count_refused`。
- **语义差异逐项固定:** 比较忽略动态 id/时间；Chat buffered 有工具调用时保留正文（旧 pair 清空，M2 `CHAT_TEXT`）；Claude 最终 `cache_read_input_tokens` 显式 0（Connect 报 0）；Gemini 维度用量不虚构 TEXT 维度，`gemini-stream` 的两项相同 id、空参数改为一个具有原始参数的 `get_weather`；无 usage 的两个 Chat fixture 不合成全 0；有报告的 Responses usage 保留未缓存输入和 cache-write，并省略未报告的 reasoning counter。Claude 仅有不支持的附件在 fence 拒绝（400、无上游请求）而不是在 Devin 构建请求时拒绝。Responses 流按 delta 或完成态语义比较；没有原生 `summary` 时 canonical egress 用 `reasoning_text` 内容载体保存相同文本。
- **共享文件:** `ck-provider/src/lib.rs` `devin_exec` 声明一行，`executors.rs` 三处 `devin` dispatch，`xlate/mod.rs` 一处扩大 `apply_patch` 为 crate-private（2b 必须保留 grammar 助手，不须保留 pair），`devin_wire.rs` 既有 `MAX_FRAME` 变 crate-private。未删除旧臂。

## Responses 工具身份：接手后复验

- `codec/interactions/tools.rs`：从规范文档复用 Responses 的声明序列化，只还原声明（含 `additional_tools`），不重跑 pair 或重解码整个客户端 HTTP 请求。使用基线 `responses_tools::{descriptors,winners}` 选同名声明：顶层优先、直接声明优先、最后以首次声明为准。请求的同一赢家表给响应识别本地名称、命名空间、普通/自定义以及是否确为 `apply_patch`；不能按 wire 名猜测。命名空间历史调用的名称限定、自由输入包为 `{"input":…}`，结果沿其 `call_id` 恢复名称。Gemini 的 payload 清洗仍把历史 `call_id` 映射为 wire ID；测试固定实际发出的 `id`。
- `codec/interactions/response.rs`：工具用 canonical `ToolStart` 的 kind、arguments format、namespace 传递身份；Responses egress 自己发 `custom_tool_call`，没有 Responses↔Interactions 直译。普通 custom 按基线解除输入包装；`apply_patch` 复用 `InputDecoder` 逐片解码、保留分片间转义状态、在 step stop/整体响应验证完整输入、拒绝与已发文本冲突的快照，保留迟到名称之前的片段和调用 ID；同一活动 patch 的名称或 ID 更新冲突时拒绝。在合成 SSE/缓冲步骤传递 Devin 的 legacy `invalid_json_str` 标志以拒绝假装为正常 JSON 的旧参数。保留现有 canonical usage 路径。赢家身份映射、片段、快照及 pending 状态占用响应流的 metadata budget，累计长度受已有 codec limit 限制。
- `exec_devin::a_namespaced_devin_patch_uses_the_custom_call_and_canonical_usage`：真 Connect 包格式经 loopback mock，测试缓冲/流式各一个成功（含跨包 JSON 转义、`custom_tool_call` 的 local name/namespace 和 canonical total 5）和 legacy malformed 502。旧录制的两个 malformed 用例仍在 31 案例中。
- `exec_gemini_interactions` 两个 Responses 工具回归：命名空间函数与自定义身份、声明冲突赢家、`additional_tools`、历史调用及结果；跨 SSE 的半代理对与换行转义、迟到名称、冲突 ID/快照、截断或多余字段都经过真实契约派发，成功用量仍为 5。既有两条 Responses fixture 完整保留（无新 fixture 或 baseline 改动）。
- 当前定向验证 `/var/tmp/P2B-custom-7.log`：Devin 2（其一包含 31 个原始可达 fixture，另一包含上述四条 Connect 场景），Gemini Interactions 11，Interactions codec 3+1 ignored，均无失败。命令：`/var/tmp/netless timeout 420 taskset -c 0-3 cargo test -p ck-translate --test exec_devin --test exec_gemini_interactions --test interactions_codec --locked --offline`，按通用环境变量。

### 2b 删除输入（不在本工作树删除）

- `devin.rs::{execute,legacy_interactions}` 的旧协议对派发、`DevinStream` 的旧 translator/output 臂与兼容的 `contract` 选择字段，确认原生 fixture 以共享 transport 入口继续验证后删。**保留** `open_chat`、`prepare_request`、Connect 结构、`consume_frames`、`execute_interactions`、`devin_exec.rs` 的 canonical 路由与 usage 分界。
- `gemini.rs::{interactions,interactions_body,interactions_revision,interactions_exchange,interactions_lines}` 逐个检查 `vertex` 与原测试调用再删；`native_interactions` 的 Codex 源选择先落实义务 P2B-2。**保留** `gemini_interactions_exec.rs`、`gemini_payload::sanitize_interactions_input_ids` 与契约臂依赖。
- Interactions 旧 pair 文件（`openai_interactions{,_response}`、`interactions_claude`、`gemini_interactions{,_response}`、`responses_interactions{,_response}`）仅在全部旧调用和对应测试替换后删；保留 Antigravity 明确批准的内部转换，保留 `apply_patch` grammar/decoder、`responses_tools` declaration/identity helpers、`qualify_namespace_name`，由 2b 抽出供普通 codec 使用，不能删或保留整个非 Antigravity pair 仅为一个函数。

### 最终验证与消融

环境：`CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/P2B-target TMPDIR=/dev/shm`；所有测试、探针、消融通过 `/var/tmp/netless`，内部 `timeout` 和 `taskset -c 0-3`，不访问真实上游。消融修改 `/var/tmp/P2B-final-abl` 副本，一次一项并恢复；主 worktree 未应用消融。

| 独立消融 | 结果 |
| --- | --- |
| M1 围栏、Gemini stream、Chat 会话、Gemini call id、Claude 结果对齐、Antigravity 工具改名、Gemini 签名 | 7/7；`request_goldens_through_the_interactions_egress` 检出 |
| M2 数字错误码 | `a_failed_interaction_fails_the_attempt_with_its_code` 检出 |
| M3 count 围栏 | `a_count_is_fenced_against_the_gemini_schema` 检出 |
| M4 Devin dispatch、保留 typed upstream failure、无上报不造全零 | 3/3；`devin_fixtures_on_the_contract_arm` 检出 |
| M4 `from-protocol` | 旧 fixture 未用来源筛选，原消融未捕获；加入明确来源筛选的 `devin_payload_rules_keep_the_original_client_protocol`，使用独立 session 后消融捕获 |
| M5 声明赢家、响应 namespace、custom kind、historical tool 名称 | 4/4；`responses_tool_winners_keep_the_client_namespaces_and_usage` 检出 |
| M5 strict delta、迟到身份、活动身份冲突 | 3/3；`responses_apply_patch_decodes_split_input_and_checks_its_final_snapshot` 检出 |
| M5 Devin 缓冲的 `invalid_json_str` | `a_namespaced_devin_patch_uses_the_custom_call_and_canonical_usage` 检出 |

共 21 个独立消融捕获（脚本 `/var/tmp/P2B-final-ablate.py`，日志 `/var/tmp/P2B-final-ablation-{summary,extra,numeric,source}.log`；同名以修正锚点后的结果为准）。此外上文保留 M2/M3 的原消融证据。`cargo fmt --all --check`、`git diff --check`、`sh tools/check-crate-deps.sh` 通过。`/var/tmp/netless timeout 600 taskset -c 0-3 cargo clippy --workspace --all-targets --locked --offline -- -D warnings` 通过。`/var/tmp/netless timeout 900 taskset -c 0-3 cargo test --workspace --locked --offline`：84 个汇总，2,185 通过、0 失败、8 忽略（`/var/tmp/P2B-workspace-verified.log`）。`devin::tests::executor_matches_go_fixtures` 和 `gemini::tests::go_reference_scenarios` 同时通过；后者保留 `int_codex_source_uses_generate_content` 原生用例，新契约集另外覆盖普通 Responses 的 `/v1beta/interactions`。Gemini count 的录制 `contents:[]` 来自 **原生 Interactions 客户端**；契约测试是实际 Gemini 入参，因此发送该客户端的内容，不能把不同客户端的请求体当同一 fixture。

父代理在独立验收前从目标目录清理 ck-provider/ck-translate 的构建，重建后复跑 `cargo test -p ck-translate --test exec_devin --test exec_gemini_interactions --test interactions_codec --locked --offline`（`/var/tmp/netless timeout 320 taskset -c 0-3`）：17 通过，0 失败，1 忽略（`/var/tmp/P2B-parent-rebuild.log`）。不代替独立高风险审查。

残留：P2B-1/2 为最终 HTTP 路由和 Codex 来源标记；以未开放的 Interactions 协议为客户端的 11 项仍验证旧 fixture 的 transport，并非已运行的 HTTP 契约。新合成的 malformed Responses 验证拒绝/502，不声称与每一种旧 pair SSE 错误字节相等；两个录制的 Devin malformed fixture 保留原状态与消息断言。未提交、未暂存；进入 High-risk 独立审查，再按 P2B-3 处理 2b 的声明和语法助手。
