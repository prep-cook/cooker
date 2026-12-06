# 通道 P2C

ck-provider 阶段二 2a，能力组 C（migration-map §8 “ck-provider 阶段二的次序”）：Kimi 的 Claude 格式与 count、Meta 非 Responses 客户端的自定义 `apply_patch`、xAI deferred chat、AI Studio 契约臂、Vertex Imagen、Antigravity 所用的其他协议对函数移入其适配器。基线 546ca49d（`/var/tmp/cooker-baseline-546ca49d`）。工作树 `/var/tmp/cnx-P2C`（lane-P2C，起点 master c7f2554）。High 风险（Antigravity 签名 thinking、AI Studio relay 凭据）。

不删旧执行臂代码与协议对文件（2b 统一删除）；P2A（已合入）、P2B（Interactions 家族，并行）不在本单元范围。

## 开工核查（2026-11-21）

现状（本树）：

- `Executors::destination` 对 `aistudio` 返回 `None`（无分支），对 Vertex Imagen 模型返回 `None`（`vertex_exec::destination`）；`refence` 对 `aistudio` 答 `codec::Error::Destination`；`start` 对 `aistudio` 答 `no_executor`。cooker-next `flow.rs:663-673` 把 `Destination` 当作 `Ran::Stop`，所以这几类请求现在直接失败（基线走旧臂）。
- Kimi：`KimiCapability::validate` 对 Anthropic 客户端与全部 CountTokens 答 `Destination`（`kimi_exec.rs:40-50`），`count_tokens` 同样答 `Destination`；旧臂 `KimiExecutor::execute_claude`（`kimi.rs`）经 `ClaudeExecutor::execute_delegated` + `Delegation{upstream_model: Coding 时 normalize_upstream_model, count_upstream: true, request_log_provider: "kimi"}`，凭据改写 `delegate_nonce` 与 `base_url = claude_base_url`，Kimi 自己的 thinking replay（`kimi_replay::prepare`/`clears_after`/`store_response`/`wrap_stream`），响应 model 还原（`restore_response_model`）。
- Meta：`MetaCapability::validate` 对“有自定义 `apply_patch` 且客户端不是 Responses”答 `Destination`（`meta_exec.rs` `custom_apply_patch`）；旧臂 `meta_request::prepare` 经 `codex_*` 协议对译成 Codex/Responses，`apply_patch_responses::State::new(req.source_format, original, &original_translated)`（Chat 客户端时 `prefer_chat_function_patch_tools`：同名普通函数优先于自定义工具），`normalize_executor_request(&body, Some(original))`；响应经桥接后再由 `codex_*` 响应对译回客户端格式。契约臂已有的 Chat codec 两个方向都支持自定义工具（`codec/chat/reduction.rs` `custom`、`response_tool.rs`；`ck-translate/src/chat/request_messages.rs:219-235`），所以缺口在 Meta 的 shape（桥接用 `Format::OpenAIResponse` 与空原文构造）与 fence 的退回，不在 codec。
- xAI deferred chat：唯一入口 `Executors::deferred_chat` → `XaiExecutor::deferred_chat(credential, ExecRequest, cfg)`（`xai_deferred.rs`），基线服务端经 `dispatch::serve`/`run_loop(arm=None)` 调用；它不用协议对，但输入是旧臂类型 `ExecRequest`，usage 经 `UsageSink::response_body` 报告（旧臂的 usage 报告方式），而 cooker-next 的扣费读契约臂 ingress 发布的 usage。见“待裁定 D1”。
- AI Studio：只有旧臂 `AiStudioExecutor::execute`（`aistudio.rs`）：Gemini 客户端走 `gemini_to_aistudio`，其他客户端经 `g::translate`（Gemini 对），Claude 客户端补 `max_tokens`→`maxOutputTokens`，`apply_thinking_with_source_payload`、`fix_image_aspect_ratio`、`session_id` 删除、首尾 user 内容、`normalize_thinking_level`（大写）、count 删 `generationConfig/tools/safetySettings`、payload 规则；relay 上 `non_stream`/`stream`；非流与流式块经 `ensure_colon_spaced_json`；count 的 `totalTokens <= 0` 是错误；compact 501。
- Vertex Imagen：旧臂 `VertexExecutor::generate`（`vertex.rs:651-770`）：Imagen 模型的 action 恒为 `predict`；service account 且非流时用 Imagen 自有请求体（`imagen_request`）与响应改写（`imagen_response`，`responseId: imagen-<UnixNano>`，usage 全 0）；其余（API key，或流式）经 Gemini 对发往 `:predict`（流式时不加 `alt=sse`）。
- Antigravity：契约臂（`antigravity_exec.rs`）整体调用旧步骤（`antigravity.rs`）经 `xlate` 注册表跑 `antigravity_*` 协议对（owner 裁定 68-70 的登记例外，保留为适配器内部实现）。`antigravity_*` 协议对调用的其他协议对文件中的函数：`gemini_chat_request::{audio_mime, content_node, function_declaration, text_part}`、`gemini_chat_response::non_stream`、`gemini_gemini::{attach_default_safety_settings, has_function_response, token_count, …}`（`antigravity_claude.rs:21-23` 的导入另计）、`gemini_responses::{go_base64, go_base64_decode, merge_adjacent_user_contents, convert_with_sources}`、`openai_claude::claude_input_tokens`。H 类助手（`responses_tools`、`gemini_web_search`、`common`、`stream`、`thinking`、`replay_cache`）不是协议对文件，不动。
- 基线 exec 测试中属于本组的：`ck-exec/tests/{exec_kimi.rs + exec_kimi/, exec_meta.rs + exec_meta/, exec_gemini.rs + exec_gemini/（AI Studio 与 gemini 的契约臂用例）, exec_vertex.rs + exec_vertex/, exec_xai.rs + exec_xai/, exec_antigravity.rs}`（共约 8.7k 行），尚未迁入本树；协议对字节 goldens `ck-translate/tests/golden.rs`（与 `sdk_translator.rs`）也未迁。`exec_media.rs` 已由 P2A 迁入（含 xAI），不再复制。

## 设计

1. **Antigravity 移入（M2）**：新文件 `ck-provider/src/xlate/antigravity_support.rs`（Source 头列出每个来源文件），把上面列出的函数连同只为它们服务的私有助手原样移入；原协议对文件改为 `use` 回来（它们在 2b 前仍在用），所以是移动不是复制。之后 `antigravity_*` 不再引用 `gemini_chat_*`、`gemini_gemini`、`gemini_responses`、`openai_claude`；2b 可直接删这些文件。字节判据：迁入的 `golden.rs`（全部协议对，含 4 个 Antigravity fixture 共 1,801 例）与 `exec_antigravity.rs`。
2. **Vertex Imagen（M3）**：`vertex_exec::destination` 放开 Imagen；Imagen 模型在契约臂上：service account 且非流 → Imagen-wire（`imagen_request` 从 Gemini egress 的上传体取 prompt 等，与旧臂从 Gemini 译文取相同；`:predict`；响应先经 `imagen_response` 再交 Gemini ingress）；其余 → Gemini codec 上传体发往 `:predict`（不加 `alt=sse`），与旧臂相同。需要一个 `Method::Predict`（`google_wire.rs`）。`imagen_request`/`imagen_response` 从 `vertex.rs` 移入 `vertex_exec.rs`（`vertex.rs` 旧臂改为调用它们）。
3. **AI Studio 契约臂（M4）**：`impl Execute for AiStudioExecutor`（新文件 `aistudio_exec.rs`）：Gemini egress 上传体 → 与旧臂相同的上传调整（`gemini_to_aistudio` 只对 Gemini 客户端，按旧臂原样调用于 egress 输出；Claude 客户端 `max_tokens`；thinking；`fix_image_aspect_ratio`；`session_id`；首尾 user；大写 thinking level；count 删字段；payload 规则）→ relay 的 `non_stream`/`stream` 事件转成上游字节体（非流：一份 JSON；流式：每个 chunk 一行 SSE `data:`）→ Gemini ingress。`ensure_colon_spaced_json` 是旧臂对客户端输出的格式化（客户端是 Gemini 时字节可见）：契约臂上客户端输出由 Gemini egress 渲染，按 design §3 语义等价判定，列为行为差异，审查判定。relay 的错误状态与首事件非 2xx 规则原样保留；count 的 `totalTokens <= 0` 错误保留。`destination`/`refence`/`start` 加 `aistudio` 分支。Responses 客户端（owner 决定 2026-11-20）经同一 Gemini egress 到达本臂；路由层由服务端单元接入，写一条 obligations 行。
4. **Kimi 的 Claude 格式（M5）**：Anthropic 客户端与全部 CountTokens 走 Claude 适配器的契约路径（`claude/execute.rs` 的 `messages`/`count`），带 Kimi 的 `Delegation` 与凭据改写；Kimi replay 的回填/清除/存储挂在与 P2A 相同的位置（准备前回填、发送失败按 `kimi_replay::clears_after` 清除、canonical `done` 后存储）；响应 model 还原交给客户端 egress 的 `show_model` 之外的 Kimi 规则（旧臂把客户端请求的 model 写回响应）——契约臂上响应 model 本来就由客户端 egress 写客户端看到的 model，先核对是否已等价。`Executors::{destination,refence,start}` 对 Kimi 的 Anthropic/count 情形用一个 `KimiClaude { kimi, claude }`（`Execute` 实现，`Capability = AnthropicCapability`）调用 `pipeline`。count：`Delegation.count_upstream` 时不走 `local_count_refused`，Chat/Gemini 客户端的 count 经 Anthropic egress 编码后发往 Kimi 的 `/anthropic/v1/messages/count_tokens`（`Counted::Upstream`）；旧臂用 `claude_chat_*`/`claude_gemini` 协议对编码，上游请求体字节不同，按语义等价记录。
5. **Meta 非 Responses 客户端 `apply_patch`（M6）**：去掉 fence 的 `Destination` 退回；shape 中桥接用客户端协议与客户端原文构造（`State::new(source, request.client.original, &body)`，Chat 客户端同名普通函数优先），`normalize_executor_request(&body, Some(original))` 同旧臂；响应桥接把函数调用还原成自定义工具调用，经 Responses ingress → canonical → 客户端 egress（Chat 的 `custom` 工具调用）。判据：旧臂（`codex_*` 协议对 + 桥接）对同一请求的上游字节与客户端语义；`apply_patch_responses.rs` 测试与 fixture（`apply_patch_responses.json`、`codex_chat_go.json`）迁入。
6. **xAI deferred chat（M7）**：见待裁定 D1。

## 行为 hunk（每项需消融）

| # | hunk | 基线依据 |
| --- | --- | --- |
| A1 | `antigravity_*` 调用的协议对函数移入 `antigravity_support.rs`（纯移动；字节不变） | `antigravity_exec.rs:3-10`、owner 裁定 68-70 |
| V1 | `vertex_exec::destination` 不再对 Imagen 返回 `None` | `vertex_exec.rs:40-42` |
| V2 | Imagen-wire：service account + 非流 → `imagen_request` 体，`:predict`，响应 `imagen_response` | `vertex.rs:659-735` |
| V3 | Imagen 非 wire（API key 或流式）→ Gemini 上传体发往 `:predict`，无 `alt=sse` | `vertex.rs:683-693` |
| S1 | `aistudio` 的 `destination/refence/start` 分支 | `lib.rs:229-243` 无分支 → 旧臂 |
| S2 | AI Studio 上传调整（各步，同旧臂 `translate`） | `aistudio.rs` `translate`/`translate_body` |
| S3 | relay 非流/流式事件 → 上游体；首事件非 2xx 收集错误体；`HTTP_RESPONSE` 非 2xx | `aistudio.rs` `stream`/`Events::process` |
| S4 | count：无自定义头与 alt；`totalTokens <= 0` 为错误；compact 拒绝 | `aistudio.rs` `count_tokens`/`execute` |
| K1 | Kimi Anthropic 客户端经 Claude 契约路径（Delegation、凭据改写） | `kimi.rs` `execute_claude` |
| K2 | Kimi count 恒走上游（任何客户端协议） | `Delegation.count_upstream`、`kimi_exec.rs:43-44` |
| K3 | Kimi replay 回填/清除/存储 | `kimi_replay` |
| K4 | 响应 model 为客户端请求的 model | `restore_response_model` |
| M1 | Meta fence 不再对非 Responses 客户端的自定义 `apply_patch` 退回 | `meta_exec.rs:54-57` |
| M2 | Meta 桥接按客户端协议与原文构造（Chat 同名函数优先） | `meta_request.rs:80-81` |
| X1… | xAI deferred chat（按 D1 定） | `xai_deferred.rs` |

## 待裁定

- **D1 xAI deferred chat 的形状**：父代理裁定 (a)（2026-11-21）：契约操作 `Operation::Media(ChatDeferredCreate / ChatDeferredRetrieve)`，xAI capability/fence 与 executor 走 `pipeline`（同 `ImageRetrieve`）；create 经不发布 usage 的透传 ingress 回答上游的 `{"request_id"}`；poll 202 → 空的 pending 体；poll 200 → buffered Chat ingress 发布 usage 一次，任务表的 `settle()` 让之后的 poll 不再报告。只有一条扣费路径（契约 ingress 发布的 usage）。保持基线：任务绑定创建者（他人 poll 按基线拒绝）、create 与 poll 的客户端字节、状态码、poll 的准入。测试：多次 200 poll 只扣一次（断言额度）、create 不扣、他人不能 poll，并消融。共享改动（`codec/mod.rs` 两个 Media 变体）保持小并列出；服务端路由接入写 obligations 行。

## 清单

- [x] M0 mini-plan（本文件）
- [x] M1 迁入本组基线 exec 测试到 `ck-translate/tests`（`exec_kimi*`、`exec_meta*`、`exec_gemini*`、`exec_vertex*`、`exec_xai*`、`exec_antigravity.rs`）与协议对字节 goldens（`golden.rs`、`sdk_translator.rs`，放 `ck-translate/tests`，见“与地图的偏差”）；现有退回用例（`Destination`、`imagen_models_keep_the_old_path`、`interactions_keys_keep_the_old_path`）先按基线保留，后续里程碑把它们改为契约臂期望（先失败的证据）
- [x] M2 Antigravity 函数移入（A1）
- [x] M3 Vertex Imagen（V1–V3）
- [x] M4 AI Studio 契约臂（S1–S4，owner 已批准两条 Chat SSE 都交付，原录制未动）
- [x] M6 Meta 非 Responses `apply_patch`（M1–M2；待整体验收）
- [x] M7 xAI deferred chat（D1；无旧臂调用，已跑 loopback 契约）
- [x] M5 Kimi 的 Claude 格式与 count（K1–K4；在 P2Afix 的共享 Anthropic usage/stop 规则之上完成并回放录制）
- [x] M8 消融表、fmt、clippy、全 workspace 测试、`tools/check-crate-deps.sh`；2b 输入清单；`integration-obligations.md` 行

## 目标文件

- `crates/ck-provider/src/{executors.rs, vertex_exec.rs, vertex.rs, google_wire.rs, aistudio.rs, aistudio_exec.rs（新）, kimi_exec.rs, kimi.rs, claude/execute.rs, claude.rs（只在必要处）, meta_exec.rs, xai_deferred.rs, xlate/antigravity_support.rs（新）, xlate/antigravity_*.rs, xlate/{gemini_chat_request,gemini_chat_response,gemini_gemini,gemini_responses,openai_claude}.rs, xlate/mod.rs, lib.rs}`
- `crates/ck-translate/tests/exec_{kimi,meta,gemini,vertex,xai,antigravity}*`；`crates/ck-provider/tests/{golden.rs, sdk_translator.rs}` 与 fixtures

共享文件（合并时注意）：`executors.rs`（P2B 也会加分支）、`lib.rs` 的 `mod` 行、`claude/execute.rs`（P2A 已改，本单元只加 Delegation 参数）。

## M1 结果

- 复制脚本 `/var/tmp/P2C-work/copy.py`（P2A 规则 + fixture 路径改写）：22 个文件。`include_str!` 的 fixture 指向 `ck-provider/tests/fixtures`（P1 已在那里，含 E1 改动），不复制第二份；`device_fixtures` 同理指向 ck-provider。
- 测试侧的函数体改动：`executors.start`/`pipeline::start`/`start_turn` 补 `ResponseReaders`（`streams.readers(response.id())`）；`exchange.attempt(store)` → `attempt()`，随之删除只为它而建的 `let streams = Streams::new();`（`exec_gemini.rs`、`exec_kimi.rs`、`exec_vertex.rs`、`exec_xai/flow.rs` 各一处）与 `exec_gemini/fence.rs` `fenced` 的 `streams` 参数；`exec_xai/socket.rs` 的 `ck_provider::session::{CancelTurn, Turns}` → `exec_session`（P1 的改名），自建 `types::Streams` 补 `published`；客户端侧 `chat::request::Ingress`/`chat::egress` → `ck_translate::chat`，`responses::request::{ResponsesCapability, Egress}` → `ck_provider::codec::responses::request`；`ck_config::credentials::from_config` → `ck_provider::credentials`；`ck_translate::APPLY_PATCH_UPSTREAM_ERROR` → `ck_provider::xlate::APPLY_PATCH_UPSTREAM_ERROR`；`golden.rs`/`sdk_translator.rs` 的 `ck_translate::`、`ck_core::`、`ck_wire::json` → `ck_provider::xlate`/`ck_provider`。
- 补齐 `ck-translate/tests/fixtures/pairs` 缺的 8 个 fixture（`interactions-{antigravity,codex,interactions,openai}`、`openai-{antigravity,codex,interactions,openai}`）与 `claude_tool_search.json`、`sdk_registry.json`（基线原样）。

改变的测试期望（规则：owner tokenizer 移除，`local_count_refused`）：

| 测试 | 原期望 | 新期望 |
| --- | --- | --- |
| `exec_meta.rs` `a_count_is_local_and_matches_the_old_path` | 本地计数，与旧臂数值相等 | 改名 `a_count_is_refused_as_on_the_old_path`：契约臂与旧臂都 `refused_local_count`，不发上游 |
| `exec_vertex/openapi.rs` `a_count_is_local` | 本地计数 `> 0` | 改名 `a_count_is_refused`：`refused_local_count`，无上游、无 token 交换 |
| `exec_vertex/openapi.rs` `a_count_sees_the_normalized_model` | payload 规则改变本地计数 | 删除：它只能经本地计数观察，别无其他断言 |
| `exec_xai/flow.rs` `a_count_is_local` | 本地计数非 0 | 改名 `a_count_is_refused` |

结果：`exec_kimi` 32、`exec_meta` 43、`exec_gemini` 23、`exec_vertex` 35、`exec_xai` 42、`exec_antigravity` 6、`golden` 10、`sdk_translator` 2，全部通过。

## M2 结果

- `antigravity_*` 调用其他协议对文件的 18 个函数（`gemini_chat_request::{audio_mime, content_node, function_declaration, text_part}`、`gemini_chat_response::non_stream`、`gemini_gemini::{attach_default_safety_settings, merge_adjacent_contents, set_function_response_raw, set_function_response_result, has_function_response, token_count}`、`openai_claude::claude_input_tokens`、`gemini_responses::{go_base64, go_base64_decode, merge_adjacent_user_contents, convert_with_sources}`、`gemini_responses_response::{non_stream, go_stream}`）连同它们在协议对文件中的传递闭包，原样移入新模块 `xlate/antigravity_support/`（每个来源文件一个子模块，Source 头写明来源）。闭包由脚本按顶层条目计算（`/var/tmp/P2C-work/closure.py`，移动脚本 `move.py`；以函数值传递而扫描看不到的 `gemini_responses::{audio_mime, video_mime}` 手工加入根），跨文件闭包另带入 `claude_responses::{extract_call_id, normalize_tool_call_outputs, qualify_namespace_name, is_output_type}` 与 `claude_responses_response::{pick_request, Echo, copy_request_fields, set_value}`。规模：`gemini_responses` 2,139/2,344 行、`gemini_responses_response` 2,041/2,123 行（`convert_with_sources` 与 `go_stream`/`non_stream` 本就是这两个文件的主体）、`gemini_chat_response` 158、`gemini_gemini` 115、`claude_responses` 132、`claude_responses_response` 102、`gemini_chat_request` 40、`openai_claude` 4。
- 来源文件以 `pub(crate) use crate::xlate::antigravity_support::<file>::*;` 重新导出，2b 之前其他协议对与旧臂的原路径照旧可用；`antigravity_*` 与 `antigravity_support/*` 改为直接引用 `antigravity_support`。
- 函数体改动：无。只改路径（上一条）与可见性：`antigravity_support/gemini_chat_response.rs` 的 `base`、`function_call_id`、`image_payload`、`image_url`、`inline_data`、`part_text` 由私有改为 `pub(crate)`（来源文件余下的代码仍调用它们）；两边未用的 `use` 由 `cargo fix` 删除。逐行核对：`antigravity_support/` 中除 `use` 与注释外的每一行都能在来源文件的删除行中找到（只差路径改写与 rustfmt 换行）。
- 新测试（grep 门）：`xlate::antigravity_support::tests::the_antigravity_pairs_reach_no_other_pair_file`：`antigravity_*` 与 `antigravity_support/*` 只引用适配器自己的模块与共享助手（`common`、`stream`、`thinking`、`responses_tools`、`gemini_web_search`、`mime`、`replay_cache`、`apply_patch`）。
- 移动脚本把 `gemini_responses::url_path_base` 的文档注释留在了来源文件（注释与函数之间隔着 `// ponytail:` 行，clippy `empty_line_after_doc_comments` 发现），已手工移到 `antigravity_support/gemini_responses.rs` 的函数上方；脚本核对 8 个来源文件 HEAD 版的每一行注释都仍在来源文件或 `antigravity_support/` 中。
- 字节判据：`golden`（全部 30 个协议对 fixture，含 Antigravity 4 个共 1,801 例）10 passed、`sdk_translator` 2、`exec_antigravity` 6、`ck-provider --lib` 718 passed（1 ignored）。

## M3 结果

- 选择：删去 `vertex_exec::destination`（对 Imagen 返回 `None` 的那个），`Executors::destination` 的 Vertex 分支改为 `Some(pipeline::destination(..))`（共享文件 `executors.rs` 一行）。`exec_vertex` 的 `imagen_models_keep_the_old_path` 改为 `imagen::imagen_models_run_on_the_contract_arm`（先失败：master 上 `destination` 为 `None`）。
- `vertex_exec.rs` `google()`：`imagen = 非 count && is_imagen(基础模型)`；Imagen 流式与否按客户端（不看多候选）；`imagen_wire = imagen && !stream && service account`（同旧臂 `vertex.rs:661`）。Gemini egress 上传体照常编码；wire 时 `imagen_request(&upload)`（旧臂读译后的 `req.body`），baseline 取自该 Imagen 体，再走 payload 规则，`Method::Predict`；非 wire 的 Imagen 把 `call.generate(strip_call_ids(upload))` 发往 `Method::Predict`。`predict` 回答一份 JSON：Imagen 的 ingress 一律 Buffered，回答先经新函数 `imagen_answer`（`proxy::read_all` 读到 `MAX_LINE`+1，`vertex::imagen_response` 转成一个 Gemini 响应；无 `predictions` 原样；超限原样交 ingress 拒绝）。
- `google_wire.rs`：`Method::Predict` → `predict`，无查询串（旧臂 `vertex.rs:683-693`：Imagen 流式也不加 `alt=sse`）。
- `vertex.rs`：`imagen_request`、`imagen_response` 由私有改 `pub(crate)`，函数体不变；旧臂照旧调用。
- 函数体改动：仅上面列出的 `vertex_exec.rs`、`google_wire.rs`、`executors.rs` 一行；`vertex.rs` 只改可见性。
- 与设计的偏差：设计第 2 条写“`imagen_request`/`imagen_response` 移入 `vertex_exec.rs`”。实际留在 `vertex.rs`，与契约臂已在用的 `is_imagen`、`strip_call_ids`、`check_url`、`PROVIDER` 同处（`vertex.rs` 不是纯旧臂文件；2b 只删 `VertexExecutor::generate` 等旧臂段）。2b 输入：这两个函数仍被契约臂引用，不可删。
- 行为差异（记录，待审查判定）：
  1. 非 wire 的 Imagen（API key，或流式）：旧臂把 `predict` 的回答原样交给客户端（`key_imagen_untranslated_response` 输出即 `{"predictions":[...]}`，流式 chunk 同）；契约臂客户端输出由 egress 从 canonical 渲染，无法透传原始体，改为与 wire 相同地经 `imagen_response` 转成 Gemini 响应（客户端得到图片的 `inlineData`）。上游字节不变。
  2. 契约臂的 Gemini egress 给每个 candidate 写 `"index":0`；旧臂的转换结果没有（测试中显式核对后剥离再与 `sa_imagen_predict` 输出比较）。
  3. 用量：上游未报告 token，`imagen_response` 写 0；契约 ingress 发布 0，不扣费；旧臂同为 0。
- 无法在本单元证明的部分（obligations 行）：Gemini 客户端在契约臂上恒为流式（Gemini 请求 codec 没有 stream 标志，`gemini_exec::streaming` 对 Gemini 来源默认流式；服务端的 Gemini 路由尚未接入契约臂）。因此 `sa_imagen_predict` 那种只有 Gemini 体才带的 Imagen 选项（`aspectRatio`、`sampleCount`、`negativePrompt`）走 wire 的路径在本单元不可达；V1 测试改用 Chat 客户端（prompt 来自译后的 `contents`，上游字节 `{"instances":[{"prompt":"a red fox"}],"parameters":{"sampleCount":1}}`，与旧臂对同一译文的 `imagen_request` 相同）。
- 测试（`crates/ck-translate/tests/exec_vertex/imagen.rs`，5 个）：`imagen_models_run_on_the_contract_arm`；`a_service_account_sends_imagen_format_to_predict`（V1：`/token` 后 `:predict` 的字节、客户端输出对 `sa_imagen_predict` 的 candidates/usage/modelVersion）；`a_chat_prompt_reaches_imagen_and_a_missing_one_is_refused`（V1：对 `sa_imagen_messages_prompt` 字节；无文本 prompt 时 `imagen: no prompt found in request` 且无上游请求）；`an_api_key_sends_the_gemini_upload_to_predict`（V2/V3：buffered 与流式都发往 `:predict`、无查询串、Gemini 上传体、客户端得到图片）；`a_streamed_service_account_generation_sends_the_gemini_upload`（V3：`sa_imagen_stream`）。service account 走 Google 主机：测试用本地 CONNECT 代理终止 TLS（`vertex_go.json` 的 `*.googleapis.com` 证书与 CA，`VertexExecutor::with_hooks`），且 resolve 钩子把 Google 主机指向关闭的本地端口，漏过代理的请求只会在本地失败。`ck-translate` 新增 dev-dependency `btls`、`tokio-btls`（与 `ck-provider` 同版本，`Cargo.lock` 无新包）。
- 事故记录：该测试的第一版没有代理与 resolve 钩子，service account 的两次 `predict` 发到了真实的 `us-central1-aiplatform.googleapis.com`（伪造 bearer `ya29.vertex-test`、测试 prompt），均被 401 `ACCESS_TOKEN_TYPE_UNSUPPORTED` 拒绝，无生成、无真实凭据。已向父代理报告；修正后的测试不再可能出网。
- 结果：`exec_vertex` 39 passed；`ck-provider --lib vertex` 17 passed（含旧臂 `go_reference_scenarios`）。

### M3 消融

| # | 消融 | 失败的测试 |
| --- | --- | --- |
| V0（选择） | Vertex 分支对 Imagen 返回 `None` | 全部 5 个 `imagen::*` |
| V1 | `imagen_wire` 恒假（service account 也发 Gemini 上传体） | `a_service_account_sends_imagen_format_to_predict`、`a_chat_prompt_reaches_imagen_and_a_missing_one_is_refused` |
| V2/V3 | 非 wire 的 Imagen 发往 `generateContent`/`streamGenerateContent` | `an_api_key_sends_the_gemini_upload_to_predict`、`a_streamed_service_account_generation_sends_the_gemini_upload` |
| V3a | 不转换 `predict` 回答 | `a_service_account_sends_imagen_format_to_predict`、`a_chat_prompt_reaches_imagen_and_a_missing_one_is_refused`、`an_api_key_sends_the_gemini_upload_to_predict` |
| V3b | 流式 Imagen 用 Streaming ingress 读 | `an_api_key_sends_the_gemini_upload_to_predict` |

（消融脚本 `/var/tmp/P2C-work/ablate.py`，规格 `ablate-vertex.json`；每项改动后恢复原文件。）

## 与地图的偏差

- exec 测试放 `ck-translate/tests`（同 P2A：用客户端 codec，ck-provider 不依赖 ck-translate）。
- 协议对字节 goldens（`golden.rs`、`sdk_translator.rs`）也放 `ck-translate/tests`：它们读 `tests/fixtures/pairs/*.json`，而这批 fixture 已在 ck-translate 作为 codec 语义 goldens 的输入（2b 之后也留着），放在 ck-provider 会复制 30 个大文件。2b 删除非 Antigravity 协议对时同步删去这两个文件里对应的行。

## 完成命令

- `cargo test -p ck-translate --test exec_kimi --test exec_meta --test exec_gemini --test exec_vertex --test exec_xai --test exec_antigravity`
- `cargo test -p ck-translate --test golden --test sdk_translator`；`cargo test -p ck-provider --lib`
- `cargo fmt --all --check`；`cargo clippy --workspace --all-targets --locked -- -D warnings`；`cargo test --workspace --locked`；`sh tools/check-crate-deps.sh`

## 2b 输入（截至 M3）

- 协议对：`antigravity_*` 与 `antigravity_support/*` 不再引用任何其他协议对文件（grep 门 `the_antigravity_pairs_reach_no_other_pair_file`）。`claude_responses`、`claude_responses_response`、`gemini_chat_request`、`gemini_chat_response`、`gemini_gemini`、`gemini_responses`、`gemini_responses_response`、`openai_claude` 中留下的内容与它们的 `pub(crate) use crate::xlate::antigravity_support::<file>::*;` 重新导出，只剩旧臂与其他协议对在用；2b 删这些文件时删去重新导出，`antigravity_support/` 保留。
- 旧臂段：`Executors::destination` 对 `vertex` 恒为 `Some`，选择不再退回 Vertex 旧臂：`vertex.rs` 的 `VertexExecutor` 旧臂执行（`Executor` 实现、`generate` `vertex.rs:651-770` 及只为它服务的助手）不再被选择引用。仍被契约臂引用、不可删：`vertex.rs` 的 `PROVIDER`、`is_imagen`、`imagen_request`、`imagen_response`、`strip_call_ids`、`check_url`、`api_creds`/`openapi_route` 等（以编译为准）。

## 当前状态（HANDOFF 时）

- 完成：M0–M3。未开始：M4、M6、M7、M5（最后）、M8。
- 命令（2026-11-21，M3 后）：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets --locked -- -D warnings` 通过；`cargo test --workspace --locked` 2,234 passed / 0 failed / 7 ignored；`sh tools/check-crate-deps.sh` “crate dependency directions hold”。`Cargo.lock` 只多 `ck-translate` 的两条 dev 依赖名（`btls`、`tokio-btls`），无新包、无版本变化。

## 恢复检查点（GPT worker，M4/M6）

- 在 `8226f50` 上保留前次已写的 `aistudio_exec.rs`、`exec_aistudio.rs` 与接线改动。复跑首个差异：`execute_openai` 中 `safetySettings` 已经一致，缺的是 `thinkingConfig.includeThoughts: true`。546ca49d 的 `xlate::translate_registered` 先按来源请求提取摘要意图、再把它写到译后 Gemini body；`thinking::translated_request_summary_config` 不会在已经做过转换的目标 body 中重复补该意图。契约臂在 `shape` 先恢复这一步，然后照旧做模型/suffix 处理。`execute_responses` 录制体无 `model`（Chat/Claude 有）；仅 Chat/Claude 补名。无 fixture 编辑。
- `aistudio_exec.rs`：AI Studio 有独立 capability key（普通操作复用 Gemini fence；Compact 进入已有的、保持 501 的 executor 拒绝，不能在共享 Gemini fence 提早返回）；Gemini 原生 body 保留客户端自带的安全策略、工具 schema 与生成字段。原生角色修正、共享 Gemini 安全默认常量/函数从旧 helpers **原样移动**到 `gemini_payload/native_request.rs`，旧臂仍调用同一实现，AI Studio 不依赖 Antigravity 或协议对。relay 只用传入凭据的会话 ID；非流式数组回答经 `Framing::JsonArray`，流式把裸 JSON 封装成 SSE，已有 SSE 帧原样交 scanner。`countTokens` 不带自定义头或 alt，不接受零/缺少 `totalTokens`。
- `codec/gemini/response{.rs,/candidate.rs}`：仅当 AI Studio 选择 Anthropic 客户端模式、第一 candidate 报 `MALFORMED_FUNCTION_CALL` 且没有实际工具调用时，按旧 `gemini_claude_response.rs` 发布已知的 502；正常内容先发布，同一次 `usageMetadata` 先经 Gemini 的规范化计数（录制失败为 5），再发布末尾 error，不会被随后的 relay error 覆盖。不向旧 `UsageSink::response_body` 写第二份。`ck-translate/anthropic/egress/envelope.rs` 对这个固定的 canonical `code` 恢复旧 `api_error` 信封与内容块结束；其他错误仍使用已清理的通用消息，不把上游任意文字转给客户端。
- `exec_aistudio` 加载原 fixture + v8.0.35 的覆盖，另重放基线的 Gemini 字段形状变体；对齐 Rust 端 `aistudio_expectations::{body,chunks}`，不是以更早的 Go 录制回退 native 请求参数。Compact producer fixture 原来从 `ExecRequest` 获得模型；给测试的 Responses ingress 补该模型，但 `Client::original` 仍是原 fixture。历史裸 `codex` pair-only fixture 不代表 HTTP 客户端协议，原基线测试留在 ck-provider 供 2b 对照。Gemini/Claude/Chat/Responses 在同一真实 `Executors` 契约入口、私有本地 relay 上测试。`stream_client_drop` 不等待用量 observer（该模拟只停止读取，不等待自然结束）；本次验证的失败计数由观察完整的失败流检查。
- M4 唯一未裁定的 case 单独留在 `multiple_chat_events_in_one_relay_chunk`：上游一次 relay chunk 带 `he` 与 `llo`（后者 STOP、上游报告 5），旧 Chat pair 只发 `he`，未收尾、未报告 usage；规范 scanner 收齐全部。父代理已向 owner 询问（应保留完整文本还是旧异常），**在得到批准前不改其期望**。其余 `relay_scenarios_run_on_the_contract_arm` 通过，三条 malformed（包括 relay error 优先级）均核对 502、文本、无 `message_stop`、规范 usage 5。
- M6 `meta_exec.rs`：删除只为旧臂选择服务的 custom patch 扫描；bridge 从实际来源协议/原始请求确定同名普通函数优先，`normalize_executor_request` 对 Chat 使用同一原始请求。Chat 普通函数既未声明 `strict` 时给上游 `false`，与旧 `codex_chat_request::tools` 相同，显式值保留。无 bridge 解析器重写。`exec_meta` 先失败为 `Destination`，后验证纯 custom、两种顺序的 ordinary/custom 同名请求；对照旧 Chat pair fixture 使用的 flat 声明与 Chat codec 的 native nested `custom`（老 direct pair 把两种形式视为不同；旧 HTTP 路由原本也先解析客户端 codec）。上游函数声明与旧路径一致；响应的 freeform 数据完整，旧 direct pair 包成普通函数 JSON arguments，canonical Chat 按声明输出 `custom`，同名普通函数则仍输出 `function`。独立复制 `apply_patch_responses.rs` 与逐字节 Go fixture，测试只改 Rust crate 路径；`codex_chat_go.json` 已在 ck-provider，无新增副本。
- 检查点实测（每次用 `/var/tmp/netless timeout … env CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/P2C-target TMPDIR=/dev/shm taskset -c 0-3 cargo … --locked --offline`）：`test -p ck-translate --test exec_aistudio relay_scenarios_run_on_the_contract_arm` 1 passed（单独 case 未运行；运行全部时它仍是 red）；`test -p ck-translate --test exec_meta --test apply_patch_responses` 45 passed；两 crate `clippy --all-targets -- -D warnings` 通过；命令日志 `/var/tmp/P2C-work/gpt-m4-10.log`、`gpt-m6-5.log`、`gpt-m4m6-clippy.log`。工作树未暂存、未提交。

### 下一个检查点（HANDOFF）

1. 先应用 owner 对 `multiple_chat_events_in_one_relay_chunk` 的裁定。当前 red 有意隔离：fixture 不变、其他分支通过；如果批准完整输出，按该 case 的第二条 Gemini event 断言 `hello`、`stop`、usage total 5（包含实际 canonical snapshot）；否则先与父代理确认如何在保持规范流完成与准入结算的同时保留旧异样。不是无限重试同一个用例。M4 HTTP 链路仍按 `P2C-2/3` 接入。
2. M7 xAI deferred Chat（“待裁定 D1”已批准，不另设执行/扣费臂）。基线 `xai_deferred.rs::deferred_chat` 用 `using_api`、`scoped`、`chat_base_url`、`request_headers(..., false)`、`JobKind::Chat` 与 `VideoJobs`；`Executors::chat_binding` 已有 caller+job pin。服务器基线 `inference/xai_deferred.rs::{create,retrieve,serve}` 识别 literal `deferred:true`，poll 404 跨 caller，pending 202 无 body，create/complete 200。向 `codec::Media` 加两个已批准的操作；`XaiCapability`、`XaiExecutor::execute`/`serve_media`、`XaiIngress`、ck-translate 的 buffered request/egress 随之接入；grep 所有穷举 `Media` match，并记共享文件。
   - 先做 loopback create/poll 回归（2 个同 job 的 200 并发或重放，左余额 100→95 不二次扣；202/创建不扣；错误 caller 或不匹配绑定无上游；payload 规则后 `stream:true`/`deferred` 被抹掉仍拒绝；重复 poll 客户端仍保留上游 usage 和原有字节）。`exec_media.rs` 现已存在，别再复制其 baseline 副本。
   - 重用 `xai_media.rs::Admission::settle_with`，使 job claim 与 canonical usage 发布一起成功；**不要**在 Chat ingress 能验证或发布 usage 之前调用 `settle()`（失败或取消时会丢后续可扣费机会），也不要从原正文进入旧 `UsageSink::response_body`。`codec/chat/response_buffered.rs::Buffered::finish` 是验证缓冲 Chat 的入口，`response_finish.rs::State::emit_usage` / `usage_snapshot::read` 是会用于 quota 的边；`XaiIngress` 已有缩装多种 ingress 的分派模式。重复 poll 静默的是**计费记录**，不是上游响应里的 usage 字段。准确字节走同一个 ingress/egress 边界，不能另开响应/扣费路径。
3. M5 最后：按上文 Claude/Kimi replay、`Counted::Upstream`、credential/header/routing 与响应 model；P2Afix 的共享 Anthropic 映射已在 `8226f50`（含后续 0 不覆盖与 `message_stop` 完成）。加入 Kimi replay caller/credential 隔离与实际 count fixture，消融覆盖 K1–K4。
4. M8：用 `/var/tmp/netless` 跑不存在已知 red 的完整 workspace、fmt/clippy/deps、确认 Cargo.lock 无新外部版本；补 2b 的删除清单/obligations。已不需要的仅是用于 Meta 退回的专用扫描（本改动已删），不是任何真实旧执行/协议对；保留 `apply_patch_responses` bridge、`gemini_payload/native_request.rs` 与规范 ingress/egress。AI Studio 旧 `execute`/`stream` 可由 2b 移除；`endpoint`、`header_map`、`http_request`、`non_stream_captured`、capture helpers、thinking 大写仍被契约臂使用。

## AI Studio 裁定验证（M4）

Owner 的裁定已记录在 `b97cbe9`（design §3 / `docs/OPEN-QUESTIONS.md`）。原 fixture 不改：隔离用例同时断言旧记录只含 `he`，新请求交付 `hello`、`stop` 与 `[DONE]`，客户端三项 token 数为 3/2/5；实际规范流的 usage 总量为 5，传入 quota 后 100→95，重复结算同一 attempt 被拒。所有 AI Studio 用例（包括 502 malformed 原文本、usage 及失败帧优先级）无过滤通过。测试命令：`/var/tmp/netless timeout 200 env CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/P2C-target TMPDIR=/dev/shm taskset -c 0-3 cargo test -p ck-translate --test exec_aistudio --test exec_meta --test apply_patch_responses --locked --offline`：2 + 45 + 1 通过，见 `/var/tmp/P2C-work/gpt-ai-owner.log`。实际 HTTP 额度/路由仍由 P2C-2/3 验收。

### 检查点测试和消融

- 全工作区（`-- --skip multiple_chat_events_in_one_relay_chunk`，仅过滤正在裁定的一个测试）：2365 passed / 0 failed / 7 ignored；`/var/tmp/P2C-work/gpt-m4m6-ws.log`。随后新增 `anthropic_and_gemini_apply_patch_stays_an_ordinary_function`，单独重跑 `exec_meta` 45 passed 和 `apply_patch_responses` 1 passed。AI Studio 单独跑待裁定测试属已知且可复现的 red：`hello` / stop / 5 对旧 Go fixture 的 `he` / 无 stop / 无 usage；`gpt-m4-pending-owner.log`。`cargo fmt --all --check`、`git diff --check`、`sh tools/check-crate-deps.sh` 通过；没有 Cargo.lock 改动。
- 在 `/var/tmp/P2C-abl` 副本下的消融（`gpt-ablate.py`，整个脚本在 `/var/tmp/netless` 下跑、每项 `timeout 250`）。脚本每项还原副本源文件。共享本单元构建目录时，回主 worktree 之前需强制重编译已变异的 crate（否则 Cargo 可能复用更新的变异产物）；本次更新主树三处源码的 mtime 后，重跑 Meta 与 pending AI Studio 各自的未变异路径。

| 消融 | 失败测试及断言 |
| --- | --- |
| S1 删除 AI Studio `destination` 选臂 | `relay_scenarios_run_on_the_contract_arm`：`execute_gemini` 没有 destination |
| S2a 不把摘要意图写入 Gemini 上传体 | 同上：`execute_openai` 少 `includeThoughts` |
| S2b 不给跨协议 AI Studio 请求补 Gemini 安全默认 | 同上：`execute_openai` 的 `safetySettings` 不匹配 |
| S3a 缓冲数组用 `Framing::Json` 读 | 同上：`execute_alt_json` 502 |
| S3b 关闭 AI Studio 的 Anthropic malformed 识别 | 同上：`execute_claude_malformed` 不再是带 usage 的 502 |
| S4 接受零/缺失 `totalTokens` | 同上：`count_missing_total` 的错误不匹配 |
| M6 恢复原不允许 Chat custom 的 fence（实现前红） | `chat_apply_patch_uses_the_contract_bridge_and_keeps_function_precedence`：`Destination` |
| M6 bridge 不读来源协议/原文 | 同上：同名普通函数返回 custom |
| M6 上传归一化不读原文 | 同上：同名普通函数上传工具不匹配 |
| M6 默认 strict 改为 true | 同上：同名普通函数的 `strict` 与旧臂的 false 不同 |

最终 M8 仍需分项覆盖未消融的 relay/status/shape 边、M7 和 M5，再重跑不带过滤的工作区测试。

## M7 和 M5：恢复执行结果

- M7 `xai_deferred_contract` 复用 `serve_media` 的 xAI 传输与 `VideoJobs/JobLedger`：create 仍上传原始 Chat body，仅改出站模型并最后应用 payload 规则；重检 `deferred:true`/非 stream 后预留槽。poll 在同一锁内复核 caller、job kind、credential ID 与 routed model，再发原 GET。任何已发起的 deferred attempt 的网络错误或管道超时均为 request scope，不能在另一凭据重试。
- `chat::request::deferred::Ingress`/`chat::deferred_response`：使用规范请求 fence 与响应生命周期，不建第二条传输或计费路径。回复用 `Pending` 一次解析 JSON，基于原始 leased bytes 发布 document media、保留本机响应实体字节；仅 pending 202 不分配 body scanner。校验 request_id/choices 后，完成 poll 把实际 Chat usage 通过现有 `Accounting::emit` 写给 `usage_snapshot`，在 `Admission::settle_with` 持锁且发布成功时标记已计；不把 usage 从回复体删掉。旧 Chat 计数别名（`input_tokens`/`output_tokens`、cache/reasoning）照读，provider cost 保留为独立量纲，不折成 tokens；只有缺失 total 才由已知 input/output 合计。创建、pending、无报告的 200 不占 settlement。无第二份 `UsageSink::response_body`。
- M5 `kimi::{delegated}`：原凭据改写、nonce、coding 模型归一与 provider 日志身份共用；`kimi_exec::Contract` 按来源选择现有 Chat/Responses 或共享 Claude contract，count 所有可达客户端使用 `Counted::Upstream`。`claude::execute` 使用实际 fence 的 destination，保留 Claude 默认行为；委派生成按 546ca49d 的客户端 body 做 G5、使用 Kimi cache，输出 `response.start` 的 model 还原为 client model。共享 Claude `Ingress` 的完成钩子在 canonical done 后缓存 buffered/stream 内容；Kimi applied replay 在 400/422 或 upstream error event 后清除。Kimi cache 的 execution session 额外绑定 caller（provider + principal hash）和 credential id，不把签名的历史跨凭据或控制 caller 重放；缓存按模型 family、session 的行为不变。
- M5 证据：`claude-count-tokens-upstream` 和 `claude-replay-sequence` 的 6 次上游请求经实际 `Executors` 与 loopback fixture 逐项对照；Anthropic/Gemini count 均发 `/coding/v1/messages/count_tokens?beta=true`、解出 9；同一 execution session 的其他 caller 或 credential 不恢复签名，同一 caller+credential 仍恢复；usage 后续显式 0 不覆盖先前 5，收到 `message_stop` 而没有 `message_delta` 正常完成（总量 7），无 `message_stop` 拒绝。
- M7 证据：loopback 的 `exec_xai_deferred` 模拟创建、202、无 usage、格式错误、截断与并发完成。第二个 200 body 字节相同但无 canonical snapshot；100→95 一次。存储限制使 usage 发布失败时下次 poll 能正常报告 5。stage timeout 为 504/request scope。payload 规则打开 stream 或删除 deferred 时均在发起网络请求前 400。变动前的编译、fence/用量未接线判别及迭代结果见 `/var/tmp/P2C-work/gpt-m7-*.log`。
- `integration-obligations.md` P2C-5/6 交接真实 HTTP 路由及端到端验收；这里验证到契约入口、client codec、canonical usage 与 quota，不把 HTTP 接线视为已交付。

## M8：最终验证（本工作树）

所有网络测试/探针均经 `/var/tmp/netless`；无真实上游。环境 `CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/P2C-target TMPDIR=/dev/shm`，执行 `taskset -c 0-3`，Cargo 使用 `--locked --offline`。

| 命令 | 结果 / 证据 |
| --- | --- |
| `cargo test -p ck-translate --test exec_kimi --test exec_xai_deferred --locked --offline`，外层 `timeout 185` | 37 + 5 passed，`/var/tmp/P2C-work/gpt-m5m7-final.log`；最后增强的失败发布探针单独绿，`gpt-x7-base.log` |
| `cargo fmt --all --check`，`git diff --check` | 通过 |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`，外层 `timeout 420` | 通过，`/var/tmp/P2C-work/gpt-m8-clippy-final.log` |
| `cargo test --workspace --locked --offline`，外层 `timeout 850`，无过滤 | **2377 passed / 0 failed / 7 ignored**，`/var/tmp/P2C-work/gpt-m8-workspace-final.log` |
| `sh tools/check-crate-deps.sh`，对比 baseline 和 `HEAD` 的 lockfile | 依赖方向通过；本工作树 Cargo.lock 未修改，无新增外部依赖版本 |

每项只改 `/var/tmp/P2C-abl` 中一个位置、单独 `timeout 225` 跑定向测试再恢复；隔离构建目录 `/var/tmp/P2C-abl-target`；在 `/var/tmp/netless` 下运行 `gpt-m8-ablate.py`（外层 3500s）与 `gpt-relay-ablate.py`（780s）。下表 24 项均在测试运行时失败。X7 初版 500 B 限制在原响应记录阶段先失败，无法证明计费原子性，故增强为 60 KB native usage + 52 KB 单记录上限（原响应分片可发布，usage 单记录无法发布）；原树随后通过，先标记再发布变异失败，结果见 `gpt-x7-abl.log`。另保留本文件前列的 M2/M3 与 S1–S4、Meta 消融。

| ID | 抹掉或破坏的行为 | 捕获用例 |
| --- | --- | --- |
| S5 / S6 / S7 / S8 | relay 自定义头 / 首个非 2xx / 流中非 2xx HTTP response / Compact 501 | `relay_scenarios_run_on_the_contract_arm`（每项独立） |
| SSE | 一个 relay chunk 的后续 SSE 被截断 | `multiple_chat_events_in_one_relay_chunk` |
| X1 / X3 / X4 / X5 / X6 / X11 | 出站模型 / 复核 job binding / 200 状态归一 / pending 空体 / job 只结算一次 / 无报告不占 claim | `deferred_chat_publishes_only_one_charge_and_keeps_all_wire_bytes`（每项独立） |
| X2 | payload 规则后不校验 deferred、stream | `deferred_chat_rejects_streaming_or_removed_deferred_after_the_payload_rules` |
| X7 | 在 usage 真正发布前标记已计 | `a_failed_usage_publish_does_not_claim_the_job` |
| X8 | deferred attempt timeout 用可换凭据的 transport scope | `an_already_sent_deferred_create_that_times_out_is_not_retryable` |
| X9 / X10 | 不对 alias 计数推导 total / 丢 provider 的 cost 量纲 | `deferred_chat_counts_token_aliases_but_does_not_convert_cost_to_tokens` |
| K1 / K3-restore / K3-clear / K3-store / K4 | 不接受 Messages fence / 不回填 / 400 后不清除 / 不缓存完成的 buffered content / 返回 wire model | `kimi_messages_replay_the_recorded_tool_turns_through_the_contract`（每项独立） |
| K2 | 不强制真正 upstream count | `kimi_count_matches_the_upstream_fixture` |
| K3-credential / K3-caller | 同一 execution session 可跨凭据 / 可跨 caller 恢复签名 | `kimi_replay_is_bound_to_both_caller_and_credential`（每项独立） |

父代理清理原目标目录的 ck-provider/ck-translate 后重建并在仅回环网络中复跑 `exec_aistudio`、`exec_meta`、`apply_patch_responses`、`exec_kimi`、`exec_xai_deferred` 和 `exec_vertex`：129 通过、0 失败（`/var/tmp/P2C-work/parent-rebuild.log`）。这不代替独立高风险审查或 HTTP 对照。

### 2b 接手清单（补充）

- `executors.rs` 旧臂分发后，清理 AI Studio 的旧 `execute` / `stream` / `count_tokens` / `translate*`，但保留契约调用到的 `endpoint`、`http_request`、`header_map`、`non_stream_captured`、relay capture/error helpers、`gemini_payload/native_request.rs`，按编译及 fixture 校验。
- 删除 `xai_deferred.rs` 的 `ExecRequest` 入口与 `Executors::deferred_chat`；`DEFERRED_CHAT_POLL`、`Executors::chat_binding`、`VideoJobs`/`JobLedger`、`xai_deferred_contract.rs`、Chat 原字节 codec、`reports_usage`/`Admission::settle` 的其余 media 调用须保留。`send_buffered` 有其它 xAI 旧/新调用，不能整模块删。
- Kimi 的 `execute_claude` / `restore_response_model` 只留给旧臂；Claude 的 `execute_delegated`、Kimi 旧 replay 的 `prepare`/`store_response` 与旧 `ExecRequest` 依编译器引用清理。保留 `kimi::delegated`、`kimi_replay::{prepare_contract,Scope}`、`claude::execute` 的共享缓存完成钩子。保留 Meta `apply_patch` bridge（Chat 与 Responses）、`xlate::apply_patch_responses`，非 Antigravity 的旧协议对只在确认无调用后删。Vertex 的 `imagen_request` / `imagen_response` 仍由契约调用，不能随旧 `generate` 删除。
- 共享文件交接：`executors.rs`、`codec/mod.rs`、`pipeline.rs`、`openai_compat_exec.rs`、`codec/usage.rs`/`usage_snapshot.rs`、`claude/{execute.rs,../codec/anthropic/response.rs}` 与 Chat 请求/会计 glue。未改 P2B Interactions codec 或其测试 helpers、未删旧臂、未提交。以本文件的 M3 记录核对 Vertex 已知客户端响应形状差异；最终 HTTP binding/额度与后续 2b 接线由义务表覆盖，非本次验证范围。全变更仍需 High 风险独立审查。
