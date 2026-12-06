# 546ca49d 直接协议对转换审计

基线：`/var/tmp/cooker-baseline-546ca49d`（546ca49d，只读）。路径均相对 `crates/`，行号为 546ca49d。

## 0. 结论摘要

- 协议对只在两处运行：基线的**旧执行臂**（`Executors::execute`），和 **Antigravity 的契约臂**（owner 裁定 68-70 的登记例外）。其他契约臂全部走 codec（§1.1）。选臂没有配置开关，由 provider、客户端协议、操作和 force-mapping 别名逐候选决定。
- 运行时旧臂的客户端只有 Chat、Anthropic、Gemini：Responses 客户端一律跳过旧臂，Interactions 与旧 Completions 入口是 501（§1.2）。
- 48 个文件、41,569 行分类（§3）：**不可达 12 个、16,987 行**；**可由 codec 替代的重复 15 个、10,468 行**（仅别名 2,564、Gemini 上游 2,300、契约臂退回 5,604）；**唯一实现 10 个、9,440 行**（Interactions 上游 4,827、Antigravity 4,613）；共享助手 5 个、4,674 行。
- 真正的决定单位是做完基线自己的“旧臂 → 契约臂”迁移（§5）。旧臂去掉后 ck-exec 约 13.5k 行变死（编译器实测，§5.2）；要在契约臂重建 10 项能力，不含 Antigravity 时约 4,250-7,000 行（§5.3）。缺的 codec 件只有：Interactions 上游两个方向（2,000-3,000）和非 Responses 客户端的 `apply_patch` 规范化（500-1,000）。
- 四个 owner 问题（§6.2）：Antigravity 例外是否保留；别名路径以 codec 输出为准；Interactions 的兼容判据；Devin/AI Studio/`gemini-interactions` 是否服务 Responses 客户端。

## 1. 运行时服务矩阵

### 1.1 两条执行臂与选择规则

基线有两条执行臂。没有配置开关或 feature flag 决定走哪条；选择由 provider、客户端协议、操作和别名在每个候选上逐个决定。

- **契约臂（codec）**：`Executors::destination/refence/start`（`ck-exec/src/lib.rs:229-306`），经 `pipeline::start`。客户端请求先由 codec 解码成内部文档（`ck-server/src/inference/dispatch/exchange.rs:32-68`），再由各 provider 的 `Execute` 实现编码到上游。
- **旧臂（协议对）**：`Executors::execute`（`ck-exec/src/lib.rs:329-349`）由 `dispatch.rs:1462-1475` 调用。各 provider 的旧执行器用 `ck_translate::translate_request`/`pair`/`translate_token_count`（`ck-translate/src/lib.rs:297-388,440`）。

所有文本入口都先解码成 exchange（`openai.rs:459,505`、`claude.rs:200`、`gemini.rs:83` 调 `dispatch::exchange::serve`），所以 `arm` 总是 `Some`。对每个候选，`attempt::run`（`dispatch/attempt.rs:161-300`）按下列条件返回 `Ran::Old`，`dispatch.rs:1436-1439` 随后走旧臂：

| 条件 | 位置 | 触发者 |
| --- | --- | --- |
| `destination` 为 `None` | `lib.rs:229-243`、`attempt.rs:242-245` | `devin`、`aistudio`、`gemini-interactions`（`destination` 只匹配 `gemini`，`gemini_exec.rs:27`；`gemini::PROVIDERS` 含两者，`gemini.rs:36`）、Vertex Imagen 模型（`vertex_exec.rs:40-42`）、未知 provider |
| `refence` 返回 `codec::Error::Destination` | `attempt.rs:262-268` | Claude 客户端落在 thinking replay 生效的凭据上（`claude` provider、API key、is-compat 模型、无 OAuth，`claude/replay.rs:362-368`），且不是 compaction（`claude/execute.rs:183-196`；`lib.rs:254,262`）。理由见 `claude/execute.rs:185-188`：replay 只在响应确认完整后存储，而 `Execute` 看不到 producer 的校验结果。G5 的 cloak 原始字节已在契约臂（`docs/EXECUTION-CONTRACT.md:53`），不是旧臂触发条件；Kimi 的 Claude 客户端与全部 CountTokens（`kimi_exec.rs:40-50,126-133`）；Meta 的自定义 `apply_patch` 且客户端不是 Responses（`meta_exec.rs:54-57`） |
| force-mapping 别名且客户端不是 Responses | `dispatch.rs:1406,1420`、`attempt.rs:276-282` | 任一 provider；理由写在 `attempt.rs:276-277`：“only the old arm rewrites those protocols' response model” |

Responses 客户端从不走旧臂：`attempt.rs:221-235` 把旧臂对 Responses exchange 改成 `Ran::Skip(NoContract)`，Devin、AI Studio 对 Responses 客户端因此被跳过（`attempt.rs:224-225` 的 `ponytail:`）。

**例外：Antigravity 的契约臂调用协议对。** `antigravity_exec.rs:3-10` 写明：按 owner 裁定 68-70（`REQUIREMENTS.md` Exceptions 第 186 行），契约臂用客户端协议的 egress 把文档重新编码成客户端原请求（JSON 相等），再跑 `antigravity.rs` 的旧步骤：请求 `codex_client::translate_request_envelope`（`antigravity.rs:568,604-623`，即 `(client, Antigravity)` 对，Responses 客户端走 RequestEnvelope）、非流响应 `gemini::translate_non_stream`（`antigravity.rs:727,785`；`gemini.rs:425-449` 用 `pair(response, upstream)`）、流式（`antigravity.rs:846-857`）与 count 渲染 `translate_token_count`（`antigravity.rs:1013`）。编译器实验（§5.2）确认：删去 `Executors::execute` 后，仍存活且调用协议对的 ck-exec 函数只有 `antigravity.rs` 的 `translate`、`count_tokens`，`gemini.rs` 的 `apply_thinking`、`translate_non_stream`，以及 `codex_client.rs` 的 `translate_request_envelope`，全部属于这条 Antigravity 路径。

其余契约臂不调用协议对。方法：静态检查 `*_exec.rs`、`claude/execute.rs`、`pipeline.rs`、`xai_ws.rs`、`codex_ws.rs`、`media_exec.rs` 引用的 crate 内符号（如 `codex_exec.rs` 只用 `codex_request::{http_headers, base_model, ...}` 与 `codex_shape::shape_body`，不用调用 `translate_request` 的 `codex_request::shape`，`codex_request.rs:512-514`）；`ck-translate` 的 codec 及 `anthropic/`、`gemini/`、`responses/` 等模块不 `use` 任何协议对文件（§2 的 `nonpair` 列）。加上 §5.2 的编译器死代码实验为证；没有用插桩运行验证。

### 1.2 入口协议

| 客户端协议 | 路由 | 基线状态 |
| --- | --- | --- |
| Chat Completions | `/v1/chat/completions`（`ck-server/src/lib.rs:63`） | codec 解码；两条臂都可达 |
| Anthropic Messages、count_tokens | `/v1/messages`、`/v1/messages/count_tokens`（`lib.rs:83-90`） | codec 解码；两条臂都可达 |
| Gemini generateContent/stream/countTokens | `/v1beta/models/{*action}`（`lib.rs:108`；`gemini.rs:46-48,78`） | codec 解码；两条臂都可达 |
| Responses、compact、input_tokens、Codex 路径、Responses WS | `lib.rs:92-105`、`websocket::routes()` | 只走契约臂（`attempt.rs:221-235`） |
| Interactions | `/v1beta/interactions`（`lib.rs:107`） | 一律 501：“S1 has no Interactions codec”（`gemini.rs:123-130`） |
| 旧 Completions | `/v1/completions`（`lib.rs:68`） | 一律 501（`openai.rs:174-177`） |
| 媒体、Alpha Search、视频、语音 | `lib.rs:69-81`、`codex_alpha::routes()` | 契约臂；`dispatch.rs:1468-1471` 对非 DeferredChat 媒体旧臂答 `no_executor` |
| xAI deferred chat | `/v1/chat/deferred-completion/{id}`（`lib.rs:64-67`） | `dispatch::serve`（`xai_deferred.rs:114-115`）→ 旧臂 `deferred_chat`（`xai_deferred.rs:46`），不用协议对 |

因此，运行时请求方向的协议对，其客户端格式只可能是 OpenAI（Chat）、Claude、Gemini。`client = OpenAIResponse` 或 `Interactions` 的注册对在运行时不可达。

### 1.3 矩阵

旧臂的上游格式按 provider：OpenAI（OpenAI-compatible、Kimi Chat）、Claude（claude，Kimi 的 Claude 委托）、Codex（codex、Meta，`meta_request.rs:20-23`；xAI，`xai.rs:684`）、Gemini（gemini、vertex、aistudio）、Interactions（gemini-interactions，`gemini.rs:92-99`；devin，`devin.rs:410-420,544`）、Antigravity。

下表“codec”指契约臂；“对”指注册协议对（`lib.rs:297-330`）；“fallback”指 `translate_fallback`（`lib.rs:410-417`，同格式且未注册时只改写 `model`）。操作为 generate（含流与非流）与 count；compact 只有 Responses 客户端，因此只走 codec。

| 客户端 \ 上游 | OpenAI | Claude | Codex | Gemini | Interactions | Antigravity |
| --- | --- | --- | --- | --- | --- | --- |
| Chat | codec；别名时对 `openai`（同格式规范化） | codec；别名、Kimi count 时对 `claude_chat_*` | codec；别名、Meta apply_patch 时对 `codex_chat_*` | codec；别名、AI Studio、Vertex 非 Imagen-wire 时对 `gemini_chat_*` | **只有对** `openai_interactions`（gemini-interactions、devin） | **契约臂内的对** `antigravity_chat` |
| Claude | codec；别名时对 `openai_claude*` | codec（含 G5 cloak 原始字节）；thinking replay 凭据走 **旧臂、同格式 fallback** | codec；别名、Meta 时对 `codex_claude*` | codec；别名、AI Studio 时对 `gemini_claude*` | **只有对** `interactions_claude` | **契约臂内的对** `antigravity_claude*` |
| Gemini | codec；别名时对 `openai_gemini` | codec；别名、Kimi count 时对 `claude_gemini` | codec；别名、Meta 时对 `codex_gemini*` | codec；别名、AI Studio（`gemini_to_aistudio`，`lib.rs:179-183`）时对 `gemini_gemini` | **只有对** `gemini_interactions`（GEMINI_TO_INTERACTIONS） | **契约臂内的对** `antigravity_gemini` |
| Responses | codec | codec | codec | codec | 不可达（跳过） | **契约臂内的对** `antigravity_responses`（含 RequestEnvelope） |

各 provider 的 codec 覆盖以其 `Capability::validate` 为准；表中“codec”表示该 provider 有契约臂且未被上面的条件退回旧臂。

## 2. 48 个协议对文件逐一判定

分类代号：

- **X**：注册对的客户端是 Responses 或 Interactions，运行时不可达（§1.2）；只有 `tests/golden.rs`、`sdk_translator.rs` 与单元测试调用。
- **A**：Antigravity 契约臂在用（§1.1 例外，owner 裁定 68-70）。基线唯一实现，客户端含 Responses。
- **D**：只在 force-mapping 别名（非 Responses 客户端）时可达；同一组合无别名时由 codec 服务。
- **G**：上游为 Gemini 的对。除别名外，AI Studio 与 Vertex Imagen 模型（无契约臂）也走它们；codec 已有 Gemini 上游编码（`ck-translate/src/gemini/`，`gemini_exec.rs`、`vertex_exec.rs` 使用），缺的是这两类 provider 的契约臂，不是 codec。
- **I**：上游为 Interactions 的对（Devin、`gemini-interactions`）。**基线唯一实现**；codec 没有 Interactions（`gemini.rs:123-124`）。
- **U**：契约臂主动退回旧臂的组合所用的对：Kimi 的 CountTokens 经 Claude 委托（`kimi_exec.rs:43-44`）、Meta 的自定义 `apply_patch` 且客户端不是 Responses（`meta_exec.rs:54-57`）。组合本身 codec 能编码，但这两个条件下基线只走协议对。也在别名时可达。
- **H**：不是注册对，而是共享助手，被可达代码（含契约臂）使用。

| 文件 | 行 | 注册（`lib.rs:297-330`） | 类 | 证据与备注 |
| --- | --- | --- | --- | --- |
| `openai.rs` | 49 | (OpenAI, OpenAI) | D | OpenAI-compatible/Kimi 别名；`golden.rs:700` 字节透传测试 |
| `openai_claude.rs` | 549 | (Claude, OpenAI) | D | 含 `claude_input_tokens` token_count 渲染器（owner 要求保留）；用 `gemini_responses::go_base64*`（`openai_claude.rs:445,454`） |
| `openai_claude_response.rs` | 676 | (Claude, OpenAI) 响应 | D | |
| `openai_gemini.rs` | 945 | (Gemini, OpenAI) | D | |
| `antigravity_chat.rs` | 807 | (OpenAI, Antigravity) | A | |
| `antigravity_claude.rs` | 1395 | (Claude, Antigravity) | A | `strip_invalid_gemini_signature_thinking_blocks` 由旧臂 `antigravity_request.rs` 使用（`lib.rs:154`） |
| `antigravity_claude_response.rs` | 1153 | (Claude, Antigravity) 响应 | A | `gemini_claude_tool_use_id` 由旧臂 `antigravity_replay.rs` 使用（`lib.rs:138`） |
| `antigravity_gemini.rs` | 849 | (Gemini, Antigravity) | A | |
| `claude_chat_response.rs` | 345 | (OpenAI, Claude) 响应 | D | Kimi count 只用请求半边与 token_count |
| `gemini_chat_request.rs` | 554 | (OpenAI, Gemini) | G | 也是 `antigravity_*`、`gemini_interactions` 的助手 |
| `gemini_chat_response.rs` | 314 | (OpenAI, Gemini) 响应 | G | |
| `gemini_claude.rs` | 381 | (Claude, Gemini) | G | |
| `gemini_claude_response.rs` | 524 | (Claude, Gemini) 响应 | G | 用 `claude_tool_args` |
| `gemini_gemini.rs` | 527 | (Gemini, Gemini) | G | `gemini_to_aistudio`（`lib.rs:179-183`，`aistudio.rs:141`）；`token_count` 渲染器（owner 要求保留） |
| `openai_interactions.rs` | 981 | (OpenAI, Interactions)；(Interactions, OpenAI) | I；后者 X | Devin/`gemini-interactions` 的 Chat 客户端 |
| `openai_interactions_response.rs` | 731 | 上述响应 | I（部分） | |
| `interactions_claude.rs` | 908 | (Claude, Interactions) | I | |
| `gemini_interactions.rs` | 1328 | (Gemini, Interactions)；(Interactions, Gemini)；(Interactions, Interactions) 透传 | I；后两者 X | |
| `gemini_interactions_response.rs` | 879 | 上述响应 | I（部分） | |
| `claude_chat_request.rs` | 488 | (OpenAI, Claude) | U | Kimi count 经 Claude 委托；另有 `openai_to_claude_with_compat`（`lib.rs:163`，旧臂 is-compat） |
| `claude_gemini.rs` | 874 | (Gemini, Claude) | U | 同上 |
| `codex_chat_request.rs` | 471 | (OpenAI, Codex) | U | Meta apply_patch（`meta_request.rs:20-23`）；别名时 codex/xAI/Meta |
| `codex_chat_input.rs` | 269 | — | U | `codex_chat_request` 的助手 |
| `codex_chat_response.rs` | 818 | (OpenAI, Codex) 响应 | U | 用 `claude_responses::{qualify_namespace_name, tool_descriptors, tool_winners}`（`codex_chat_response.rs:6`） |
| `codex_claude.rs` | 573 | (Claude, Codex) | U | `claude_to_codex_with_compat`（`lib.rs:168`） |
| `codex_claude_request.rs` | 222 | — | U | 助手 |
| `codex_claude_response.rs` | 1021 | (Claude, Codex) 响应 | U | |
| `codex_gemini.rs` | 575 | (Gemini, Codex) | U | |
| `codex_gemini_request.rs` | 225 | — | U | 助手 |
| `responses_policy.rs` | 68 | — | U | `codex_*` 与 `meta.rs` 的策略 |
| `codex_responses.rs` | 426 | (OpenAIResponse, Codex) | X | `*_with_bridge` 导出（`lib.rs:126-131`）在 ck-exec/ck-server 无调用者；`meta.rs:12` 的 Responses 分支同样不可达 |
| `claude_responses.rs` | 1864 | (OpenAIResponse, Claude) 请求 | X；部分 H | `qualify_namespace_name` 等被 `codex_chat_response`、`responses_tools`、`apply_patch_responses`（契约臂在用）使用 |
| `claude_responses_response.rs` | 1878 | (OpenAIResponse, Claude) | X | |
| `gemini_responses.rs` | 2343 | (OpenAIResponse, Gemini) 请求 | X；部分 H | `go_base64*` 被 `openai_claude`（D）、`antigravity_claude`（A）使用；`antigravity_responses` 也引用它 |
| `gemini_responses_response.rs` | 2122 | (OpenAIResponse, Gemini) | X | |
| `openai_responses.rs` | 1139 | (OpenAIResponse, OpenAI) 请求 | X | |
| `openai_responses_response.rs` | 1007 | (OpenAIResponse, OpenAI) | X | |
| `antigravity_responses.rs` | 409 | (OpenAIResponse, Antigravity)，含 RequestEnvelope | A | `translate_request_envelope` 只对这个对生效（`lib.rs:418-436`）；Antigravity 契约臂经 `codex_client.rs:105-121` 调用 |
| `antigravity_interactions.rs` | 801 | (Interactions, Antigravity) | X | |
| `codex_interactions.rs` | 1152 | (Interactions, Codex) | X | |
| `claude_interactions.rs` | 1069 | (Interactions, Claude) | X | |
| `responses_interactions.rs` | 1104 | (OpenAIResponse, Interactions)；(Interactions, OpenAIResponse) | X | |
| `responses_interactions_response.rs` | 2082 | 上述响应 | X | |
| `apply_patch.rs` | 568 | — | H | `APPLY_PATCH_UPSTREAM_ERROR` 由 `meta_response.rs`、`kimi/chat.rs` 使用 |
| `apply_patch_responses.rs` | 1614 | —（`pub mod`） | H（契约臂） | `codex_events.rs`、`xai_events.rs`、`xai_shape.rs`、`meta_exec.rs` 在用 |
| `responses_tools.rs` | 693 | — | H | 经 `apply_patch_responses` 进入契约臂；`sanitized_function_name_map` 由旧臂 `antigravity_replay.rs` 使用 |
| `claude_tool_args.rs` | 1152 | — | H | `gemini_claude_response` 使用 |
| `gemini_web_search.rs` | 647 | — | H | `antigravity_claude`、`antigravity_responses`（A）与 Responses 对使用 |

其他只经协议对执行的行为：

- **thinking 摘要**：`translate_registered` 在每个注册对前后调用 `thinking::extract_translated_summary` 与 `apply_summary_for_model`（`lib.rs:390-406`）；未注册时只改写 `model`（`lib.rs:410-417`）。
- **with_compat 转换**：`lib.rs:158-200` 的 6 个函数只由 `codex_client.rs:47-52` 在 is-compat 模型上调用，属旧臂。其中 `responses_to_claude_with_compat` 的客户端是 Responses，不可达。
- **token_count 渲染**：`translate_token_count`（`lib.rs:440-445`）只由旧执行器调用：`claude.rs:517`、`codex.rs:543`、`gemini.rs:640`、`vertex.rs:809`、`antigravity.rs:1013`、`openai_compat.rs:396`、`meta.rs:270`。渲染器本身只有两个：`openai_claude::claude_input_tokens` 与 `gemini_gemini::token_count`。
- **go_stream**：`lib.rs:368-372` 标 `#[doc(hidden)]`，只供 `tests/golden.rs` 用。

## 3. 分类与规模

行数为 `wc -l`，合计 41,569 行，48 个文件（与任务给出的数一致）。

| 类 | 文件 | 行 | 处理 |
| --- | --- | --- | --- |
| X 不可达 | 12 | 16,987 | (a) 删。例外：`claude_responses` 的 `qualify_namespace_name`、`tool_descriptors`、`tool_winners` 与 `gemini_responses` 的 `go_base64*` 是可达代码的助手，需先移到各自的使用者旁（以若干百行计，未逐函数统计） |
| D 仅别名 | 5 | 2,564 | (b) codec 已服务同一组合。移除旧臂后，force-mapping 要在 codec 的 Chat/Anthropic/Gemini egress 改写响应 `model`（Responses egress 已用 `exchange.model`，`http/egress.rs:75`；旧臂的做法是 `dispatch.rs:1775-1860` 的字节级改写）。但 codec 输出与对的输出在字节上不同（§4），这一条路径的字节兼容会变：见 Q2 |
| G Gemini 上游 | 5 | 2,300 | (b) codec 已有 Gemini 上游编码。缺的是 AI Studio 与 Vertex Imagen 模型的契约臂（§5.3），不缺 codec |
| U 退回旧臂 | 11 | 5,604 | (b) 组合已有 codec 编码；缺 Kimi 经 Claude 格式的 count（涉及 1,362 行）与 Meta 非 Responses 客户端的自定义 `apply_patch`（涉及 4,242 行）两项契约臂能力 |
| I Interactions 上游 | 5 | 4,827 | (c) 唯一实现。要新建 codec 的 Interactions 上游两个方向（§5.3） |
| A Antigravity 契约臂 | 5 | 4,613 | (c) 唯一实现，且是 owner 裁定 68-70 的登记例外：见 Q1 |
| H 助手 | 5 | 4,674 | 保留到实际使用者旁；`apply_patch_responses`、`responses_tools` 契约臂在用；`claude_tool_args`、`gemini_web_search` 随 G、A 的去留；`apply_patch` 随 U（Meta）与常量 `APPLY_PATCH_UPSTREAM_ERROR` |

简计：可直接删 16,987 行；在 codec 补足能力后可删 10,468 行（D+G+U）；必须经内部格式重做或由 owner 保留例外的 9,440 行（I+A）；助手 4,674 行按使用者去留。

codec 内部格式当前无法表示、而协议对在做的行为：

- **Interactions 协议本身**：codec 没有 Interactions（`gemini.rs:123-124`）。对方接口的字段是否都能落进内部文档，需以 `openai_interactions*`、`interactions_claude`、`gemini_interactions*` 为规格逐字段核对，本审计未做。
- **thinking 摘要**：只在注册对外层执行（`lib.rs:390-406`）。
- **is-compat 的 with_compat 变体**（`lib.rs:158-200`）：只在旧臂。
- **Antigravity 的签名 thinking 回传与缓存、replay ledger、本地 compact**：owner 裁定要求沿用 CLIProxyAPI 的做法（`antigravity_exec.rs:3-7`）。`gemini/envelope.rs` 只有 1 行注释，Antigravity envelope 尚无 codec 实现。
- **Meta 的自定义 `apply_patch`**：codec 只在 Responses 客户端上接受（`meta_exec.rs:54-57`）。

## 4. 定义兼容性的测试与 fixtures

**协议对（字节级）**：`ck-translate/tests/golden.rs` 重放 CLIProxyAPI `6fecc6e`（Go 1.26）生成的 goldens（`tests/reference/README.md`）。`check`（`golden.rs:301-330`）逐字节比较，只屏蔽 `dynamic` 列出的 id/时间字段；流式按输入行比较，分块边界也算。`sdk_translator.rs` 对照 `fixtures/sdk_registry.json` 检查注册表与 fallback。本机运行：`golden` 10 passed、`sdk_translator` 2 passed（§5.6）。

`fixtures/pairs/*.json` 共 30 个文件、12,143 个用例（按 `path` 计：request、request_compat、request_envelope、non_stream、stream、token_count）。按 §2 的类：

| 类 | fixture（用例数） |
| --- | --- |
| A | claude-antigravity 761、gemini-antigravity 214、openai-antigravity 410、openai-response-antigravity 416（含 request_envelope 20） |
| I | openai-interactions 338、claude-interactions 635、gemini-interactions 194 |
| G | openai-gemini 397、claude-gemini 701、gemini-gemini 145 |
| U | openai-claude 561、gemini-claude 273、openai-codex 536、claude-codex 845、gemini-codex 201 |
| D | openai-openai 258、claude-openai 732、gemini-openai 182 |
| X | openai-response-{claude 971, codex 217, gemini 771, interactions 762, openai 595}、interactions-{antigravity 251, claude 188, codex 94, gemini 220, interactions 59, openai 98, openai-response 118} |

**codec（语义级）**：`tests/responses/golden.rs:3-26`、`tests/gemini/golden.rs:1`、`tests/anthropic/golden.rs` 把同一批 Go fixtures 作输入喋给 codec，断言“preserve semantics”（如 `recorded_request_inputs_preserve_semantics_or_fail_the_source_schema`），不与 Go 的对输出做字节比较。所以同一组合在基线里已经有两种输出：无别名走 codec，别名走对。

**执行器与路由**：

- 旧臂执行器测试（文件内有 `ExecRequest`）：`ck-exec/src/{aistudio_tests 458, antigravity_replay_tests 247, antigravity_tests 1127, codex_replay_tests 184, codex_tests 1644, codex_tokens_tests 163, devin_tests 914, gemini_tests 1143, openai_compat_tests 472, vertex_tests 652, xai_tests 985}.rs`、`claude/tests.rs` 2749、`codex_request/tests.rs` 143；`ck-exec/tests/{api_key_user_agent, exec_anthropic, exec_glm_effort, exec_meta}.rs`。这些文件也含契约臂用例，未逐个拆分。
- 旧臂端到端：`ck-server/tests/routes.rs:902` `config_models_alias_and_force_mapping_reach_upstream_and_client`（force-mapping）；`gemini_routes.rs:423-433`（`gemini-interactions` 只走旧臂）；`aistudio_relay.rs`（4 个）。
- Antigravity 契约臂：`ck-exec/tests/exec_antigravity.rs`（1216 行）、`ck-server/tests/antigravity_capabilities.rs`、`antigravity_credits.rs`。

## 5. 把基线的“旧臂 → 契约臂”迁移做完

基线自己把两条臂并存标为未完成的迁移：`lib.rs:224-227`（“Each provider unit adds its arm … and deletes its arm from the old methods below”）、`attempt.rs:224-225`（“providers with no contract path (Devin, AI Studio) are skipped for Responses clients until their executors move over”）、`attempt.rs:276-277`。owner 的“不要重复、不需要的删、需要的走内部格式”，等于做完这次迁移。

### 5.1 旧臂触发条件与它服务的能力

| 触发 | 位置 | 旧臂提供、契约臂缺少的能力 |
| --- | --- | --- |
| force-mapping 别名，非 Responses 客户端 | `attempt.rs:276-282`；`dispatch.rs:1406` | 把响应 `model` 改写成别名（`dispatch.rs:1775-1857` `rewrite_model/json/body/event/lines`）。Responses egress 已用 `exchange.model`（`http/egress.rs:75`） |
| Devin（无契约臂） | `lib.rs:229-243` | Devin 整个执行器：Interactions 上游（`devin.rs:410-420,544`）、Devin 会话/wire/payload/models |
| AI Studio（无契约臂） | 同上 | `/v1/ws` relay 上的 Gemini 生成（`aistudio.rs`、`wsrelay.rs`）与 `gemini_to_aistudio` |
| `gemini-interactions`（无契约臂） | `lib.rs:235`；`gemini.rs:36,92-99` | 原生 Interactions 上游 |
| Vertex Imagen 模型 | `vertex_exec.rs:40-42`；`vertex.rs:652-672` | Imagen 自有请求格式（仅 service account、非流）；其余经 Gemini 对 |
| Claude thinking replay 凭据上的 Anthropic 客户端 | `claude/execute.rs:183-196`；`claude/replay.rs:362-368` | 响应确认完整后才写入 replay 缓存；`Execute` 看不到 producer 校验结果 |
| Kimi：Anthropic 客户端、全部 CountTokens | `kimi_exec.rs:40-50,126-133` | 经内嵌 `ClaudeExecutor` 的 Claude 格式委托（`lib.rs:339`；`kimi.rs:141-160`） |
| Meta：自定义 `apply_patch` 且客户端不是 Responses | `meta_exec.rs:54-57,403-410` | `apply_patch` 工具在 Chat/Claude/Gemini 客户端上的转换（`meta_request.rs`、`codex_*` 对、`apply_patch.rs`） |
| xAI deferred chat | `xai_deferred.rs:114-115`（server）→ `dispatch.rs:1468` → `ck-exec/src/xai_deferred.rs:46` | 作业轮询；不是协议对，只是借用了旧臂的 `run_loop(arm=None)` 入口 |
| 未知 provider | `lib.rs:241,348` | 只是 `no_executor` 错误 |

### 5.2 旧臂去掉后消失的代码

方法（可复现）：在 `/var/tmp/pairs-audit/ws`（基线副本）把 ck-exec 各文件的 `pub fn` 改为 `pub(crate) fn`（保留被 `pub use` 的），先 `cargo check -p ck-exec --lib` 记录对照的 dead_code；再删去 `Executors::execute`（`lib.rs:329-350`），取新增的 dead_code，按条目跨度做区间并集。脚本：`fixvis.sh`、`dead2.py`；结果 `dead_union.json`。不含测试文件；跨度为估算（impl 块按缩进闭合、字段只计一行）。

**ck-exec 约 13,500 行变死代码**（678 个条目），按 provider：

| provider | 文件：变死行/文件行 | 小计 |
| --- | --- | --- |
| Devin | `devin.rs` 1372/1642、`devin_wire.rs` 1195/1605、`devin_request.rs` 860/947、`devin_payload.rs` 226/294、`devin_models.rs` 204/263 | 约 3,860 |
| Claude | `claude.rs` 1374/2392、`claude/replay.rs` 209/550、`claude/tool_search.rs` 101/221、`claude/stream.rs` 76/620、`claude/settings.rs` 8 | 约 1,770 |
| Codex（含 Meta 用的 Codex 响应处理） | `codex.rs` 478、`codex_response/processor.rs` 419、`codex_response.rs` 146、`codex_response/transport.rs` 141、`codex_sse.rs` 129、`codex_request.rs` 122、`codex_client.rs` 83、`codex_replay.rs` 31、`codex_shape.rs` 25 | 约 1,570 |
| Kimi | `kimi_http/usage.rs` 300、`kimi/chat.rs` 284、`kimi_replay.rs` 247、`kimi.rs` 116、`kimi/responses.rs` 102、`kimi/transport.rs` 61、`kimi_http.rs` 38、`kimi/policy.rs` 26、`kimi_http/capture.rs` 16 | 约 1,190 |
| Gemini/Vertex/AI Studio | `gemini.rs` 726、`vertex.rs` 524、`aistudio.rs` 471、`wsrelay.rs` 357、`gemini_payload.rs` 133 | 约 2,210 |
| OpenAI-compatible | `openai_compat_stream.rs` 281、`openai_compat.rs` 220、`openai_compat_chat.rs` 186、`openai_compat_http.rs` 122、`openai_compat_payload.rs` 42 | 约 850 |
| xAI | `xai.rs` 479、`xai_request.rs` 151、`xai_replay.rs` 135、`xai_response.rs` 73、`xai_shape.rs` 68 | 约 910 |
| Meta | `meta_response.rs` 284、`meta.rs` 117、`meta_request.rs` 86 | 约 490 |
| 共用 | `replay.rs` 335、`translate.rs` 288、`antigravity_compaction.rs` 45 | 约 670 |

Antigravity 几乎不变：它的契约臂整体调用旧步骤（§1.1）。ck-translate 的协议对全是 `pub fn pair()` 可达，不在这个统计内，去留见 §3。ck-server 的旧臂专用代码（未用编译器测量）：`dispatch.rs:1446-1857` 的旧臂分支与 `usage_client`、`track_usage`、`attempt_request`、`finish`、`rewrite_*`（约 400 行，其中刷新重试与 usage 追踪有一部分契约臂也要）、`Served::Old` 与各入口对 `Done` 的渲染。

只钉住旧臂的测试见 §4“执行器与路由”。另外，`claude.rs:1078-1099` 与 `claude/tool_search.rs` 变死，说明 Claude 的原生 tool search 判断只在旧臂；契约臂是否在 thinking replay 凭据上覆盖它，需要单独核对（未做）。

### 5.3 要在契约臂上重建的能力

估算以最接近的现有契约代码为尺度：`*_exec.rs` 217-641 行（`gemini_exec.rs` 362、`kimi_exec.rs` 419、`vertex_exec.rs` 513、`meta_exec.rs` 558）；codec 每种协议 5.5k-10k 行（`anthropic/` 6,164、`gemini/` 5,567、`responses/` 9,935），其中 Gemini 上游侧 `gemini/request_encode.rs` 543 + `gemini/response.rs` 347 + `gemini/response/` 995。数字是估算。

| 能力 | 需要的代码 | 估算 |
| --- | --- | --- |
| Interactions 上游（Devin、`gemini-interactions` 共用） | codec：内部格式→Interactions 请求编码、Interactions 响应/流→内部格式解码；规格是 I 类 4,827 行与 1,167 个 goldens | 2,000-3,000 |
| `gemini-interactions` 契约臂 | `Execute` 实现，类似 `gemini_exec.rs` | 300-400 |
| Devin 契约臂 | `Execute` 实现 + 把 `devin_*` 的会话、wire、payload、models 搬到契约接口下（大多是搬移） | 400-600 新写，约 3,000 搬移 |
| AI Studio 契约臂 | relay 传输上的 Gemini `Execute`；复用 Gemini codec 与 `wsrelay` | 400-600 |
| Vertex Imagen 模型 | 放开 `destination`，非 Imagen-wire 走 Gemini codec；Imagen-wire 的请求体从 `vertex.rs` 搬入 | 150-300 |
| Claude thinking replay | 提交/完整性信号交给 Claude 适配器（需要请求生命周期一个钩子）、`claude/replay.rs` 的 209 行搬入 | 200-400 |
| Kimi 的 Claude 格式（Anthropic 客户端、count） | Kimi `Execute` 内用 Anthropic 上游编码；count 走 `Counted::Upstream` | 200-400 |
| Meta 非 Responses 客户端的自定义 `apply_patch` | codec：Chat/Anthropic/Gemini 客户端上 `apply_patch` 工具与调用的规范化（规格：`apply_patch.rs` 568、`codex_chat_input.rs` 269 等） | 500-1,000 |
| force-mapping 的响应 model 改写 | Chat/Anthropic/Gemini egress 读 `exchange.model` | 50-150 |
| xAI deferred chat | 不经旧臂的作业轮询入口（媒体操作或独立路径） | 50-150 |
| Antigravity（仅当 Q1 选重做） | codec 的 Antigravity envelope、签名 thinking 回传与缓存、replay ledger、web search、本地 compact 经内部格式 | 3,000-5,000，High |

### 5.4 不是协议对、必须保留的职责

| 职责 | 基线位置 | 新工程位置（按 2026-11-20 “按方向划分”） |
| --- | --- | --- |
| G5：Claude cloak 用客户端原始字节 | 已在契约臂：`docs/EXECUTION-CONTRACT.md:53`；`claude/execute.rs:214-217`；`claude/cloak.rs`；`REQUIREMENTS.md` Exceptions | ck-provider 的 Claude 适配器；不受旧臂去留影响 |
| Claude thinking replay | `claude/replay.rs`（旧臂） | ck-provider Claude 适配器，完整性信号来自 ck-data-control 的 attempt 收尾 |
| xAI deferred chat | `ck-exec/src/xai_deferred.rs:46`；`ck-server/src/inference/xai_deferred.rs` | ck-provider xAI；服务端路由保留 |
| token_count 渲染器 | `openai_claude::claude_input_tokens`、`gemini_gemini::token_count`；`translate_token_count`（`lib.rs:440-445`） | 按客户端协议形状渲染，属“内部→客户端”，放 ck-translate；当前使用者是旧执行器与 Antigravity 契约臂（`antigravity.rs:1013`） |
| 上游 count | 各 provider `Counted::Upstream` | ck-provider |
| `local_count_refused` | `pipeline.rs:110,233` | ck-provider 的执行管线（保持契约臂语义） |
| `tokens::first_party` | `tokens.rs:7`；使用者 `claude.rs:588,1099`（两处都在旧臂） | ck-provider Claude 适配器；注意它的现有使用者会随旧臂消失，需要在契约臂上找到调用位置，否则它会变死代码 |
| model_router 字节启发式 | `ck-server/src/inference/model_router.rs:490-491` | 模型路由（ck-data-control 或 ck-model-catalog 一侧），与旧臂无关 |

### 5.5 做完迁移会新增的行为

- Devin、AI Studio（以及 `gemini-interactions`）开始可以服务 Responses 客户端。基线对它们跳过 Responses 客户端（`attempt.rs:221-235`），注释写明是“until their executors move over”的临时状态。见 Q4。
- Kimi 的 Anthropic 客户端与 count、Meta 的非 Responses `apply_patch`：由契约臂服务后，会获得契约臂的跨帐号推理扣留、fence 等规则；基线旧臂也做 admission（`attempt.rs:216-219`），差异小。
- force-mapping 别名路径的输出从协议对变为 codec：见 Q2。

### 5.6 本审计运行的命令

- `cargo test -p ck-translate --offline --locked --test golden --test sdk_translator`（基线，`CARGO_TARGET_DIR=/var/tmp/slice2M-base-target`）：golden 10 passed，sdk_translator 2 passed。
- `cargo check -p ck-exec --lib --message-format json`（副本 `ws`，对照与删去 `Executors::execute` 后各一次）：均通过编译；新增 dead_code 678 条。

## 6. 建议与 owner 问题

### 6.1 最小兼容终态（建议）

1. 新工程只保留契约臂：不搬 `Executors::execute`、各 provider 的旧 `execute`（§5.2，ck-exec 约 13.5k 行）、`dispatch.rs` 的旧臂分支与 `Done` 渲染。
2. 删去 X 类 16,987 行；先把 `claude_responses` 与 `gemini_responses` 里被可达代码用到的助手移到使用者旁。
3. 在契约臂补足 §5.3 的能力后，删去 D、G、U 类 10,468 行及其 goldens（或把这些 goldens 改写成 codec 的语义用例）。
4. Interactions：只建 codec 的上游侧（内部→Interactions 请求、Interactions 响应/流→内部），供 Devin 与 `gemini-interactions`；客户端侧 `/v1beta/interactions` 维持基线的 501。用 I 类 goldens 作兼容判据（字节级还是语义级由 Q3 定）。
5. Antigravity 按 Q1 的答复处理。
6. §5.4 的职责按表中位置保留。

### 6.2 owner 问题

**Q1（架构）：Antigravity 是否保留“用 CLIProxyAPI 翻译器处理客户端协议编码”的登记例外？** 基线 owner 裁定 68-70（`REQUIREMENTS.md` Exceptions；`antigravity_exec.rs:3-10`）与 2026-11-20 “不保留直接协议对”冲突。
- (a) **建议**：保留为 Antigravity 适配器内部的实现（A 类 4,613 行及其 H 类助手整体搬入 ck-provider 的 Antigravity 模块），不再作为通用协议对层暴露。理由：这是单一 provider 的 CLIProxyAPI 行为（签名 thinking 回传与缓存、replay ledger、本地 compact），有 1,801 个字节级 goldens；重做会把已裁定的行为重新推导一遍。
- (b) 重做在内部格式上：估算 3,000-5,000 行、High 风险，字节兼容难以保持。

**Q2（功能）：force-mapping 别名路径的输出以哪个为准？** 基线里同一请求无别名时走 codec，有别名时走协议对，两者字节不同。
- (a) **建议**：以 codec 输出加响应 `model` 改写为兼容目标。理由：基线走协议对只是因为旧臂会改写 model（`attempt.rs:276-277`），不是为了协议对的输出。
- (b) 对别名路径保留协议对的字节输出：要保留 D/G/U 全部协议对，与 2026-11-20 裁定冲突。
同一问题也适用于只在协议对外层执行的 thinking 摘要（`lib.rs:390-406`）与 is-compat 的 with_compat 变体（`lib.rs:158-200`）：建议以 codec 行为为准。

**Q3（功能）：Interactions 上游重建后，兼容判据是 Go goldens 的字节还是语义？**
- (a) **建议**：语义级，与现有 codec goldens 同一标准（§4）；在上游请求体上另加 Devin/Interactions 的关键字段断言。
- (b) 字节级：等于在内部格式上复刻协议对的字段顺序与异常路径，工作量大很多。

**Q4（功能）：Devin、AI Studio、`gemini-interactions` 是否开始服务 Responses 客户端？**
- (a) **建议**：是。基线的跳过是标明的临时状态（`attempt.rs:224-225`），契约臂对其他 provider 已统一这样做。
- (b) 继续跳过，严格保持基线行为。

本审计未确定、需在实施时核对：内部格式能否全部表示 Interactions 的字段；Claude 原生 tool search 在契约臂上的覆盖（§5.2）；`tokens::first_party` 在契约臂上的调用位置（§5.4）；ck-server 旧臂代码的精确行数。
