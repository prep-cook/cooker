# 续接与 Responses 设计说明（design §15 第 5 步）

本文是本地续接、原生续接与 Responses 入口的设计说明，不是实现证据，也不再是切片计划：owner 定了“不做渐进重构”（design §3“不做渐进重构”行），剩余工作按迁移图（`migration-map.md`）的并行迁移 lane 执行，由其中负责 Responses/续接的 lane 实现本文（§9）。来源基线为 prep-cook/cooker `546ca49d`（下文 `@546ca49d`，路径相对 `crates/`，另注明者除外），只读副本在 `/var/tmp/cooker-baseline-546ca49d`；新工程现状为 cooker-next master `8ecdd85`（下文无 `@` 的 `crates/...` 路径指 `8ecdd85`；“切片 1/2”只用于指称这些已有代码的来历）。owner 2026-11-20 的决定见 design §3 的 2026-11-20 各行，下文按行名引用。

术语：本文的“一轮”（turn）是一次已发布的 Responses 交换，由一个 `ResponseId` 标识；design §9 与 spec 里的“历史版本”在本变更里只指这一轮（design §3“续接的其余规则”行）。本文不引入任何版本号字段。

## 1. 范围

本文对应 design §15 第 5 步：“迁移本地完整历史展开，再加入原生 delta/1:N 绑定与失效重建。验证目标切换不复用错误帐号的原生 key、历史淘汰会使绑定失效。”它覆盖任务 8.1、8.2、8.3，以及这一步离不开的其他任务的一部分（见“纳入”与“触及的任务”）。各任务只在其完整范围实现并验证后勾选；原 Q8“8.3 本切片不勾选”在不分切片后就是这条规则。

覆盖范围的理由：

- **8.1/8.2/8.3 是本步本身。** 8.1 是本地历史与 provenance，8.2 是原生绑定，8.3 是失效重建与淘汰联动。
- **必须带入 Responses 入口（7.1 的一条路由、2.2 的 Responses codec）。** `previous_response_id` 只存在于 Responses 协议（`ck-translate/src/responses/request/normalize.rs:163@546ca49d` 把它移入 `x_ck.session`，`ck-server/src/inference/responses_state.rs:753-775@546ca49d` `previous` 读取它）；cooker-next 目前只有 `POST /v1/chat/completions`（`crates/ck-server/src/flow.rs:112-116`），ck-provider 只有 Chat codec（`crates/ck-provider/src/codec/mod.rs:54-66` 的模块表里没有 `responses`），`boundary.rs` 只迁入了 `enter`（`crates/ck-provider/src/boundary.rs:1-2` 的来源注释写明其余函数“return with their codecs, task 2.2”）。没有 Responses 入口就没有可续接的请求。
- **带入 7.4 的资源与 background 生命周期。** spec “History was deleted before reconstruction”与 8.3 的“历史删除联动”需要删除入口 `DELETE /v1/responses/{id}`（`ck-server/src/lib.rs:95-99@546ca49d`、`responses_state.rs:896-902@546ca49d`）；`GET`、`DELETE`、`POST …/cancel` 共用同一个 `Index::resource`（`responses_state.rs:272-327@546ca49d`）与同一个作用域检查。owner 选择“Pull in, background too”（design §3“第三个切片的 Responses 范围”行）：缓冲的 background 轮（立即回答 `queued`，在服务任务上运行，`GET` 轮询 `in_progress`/`completed`/`failed`/`cancelled`）与 `POST /v1/responses/{id}/cancel` 一并迁入（`responses_state.rs:119-152`、`:208-228`、`:723-751`、`:801-962@546ca49d`）。流续传 `/v1/streams` 不在 owner 的范围里，留在 7.4。
- **必须带入 3.3 的两处编排。** 一是发布屏障：已提交的轮在提交时预留槽位、由 finalizer 在 `done` 时填入，客户端终态等槽位决定（`responses_state.rs:372-484@546ca49d`）；二是“可识别的引用失败后在同一候选上以完整历史修复一次”这一新的重试种类（§3 R8′）。两者都改变 Exchange/Lease 的提交与重试编排，属 3.3；3.3 其余部分（stream_pipeline/execution_flow 回归）由迁移图的请求控制 lane 负责。
- **3.4 只触及一点。** 客户端断开后 producer 继续、轮照常发布（`ck-server/src/inference/dispatch/attempt.rs:489-497@546ca49d` 在与客户端无关的 stream task 上调用 `publication.ended`），用 §6.1 的一个用例验证；取消、WS、shutdown 规则不变。
- **建立 ck-translate，转换代码按方向划分。** owner 选择“Create it in this slice”（design §3“ck-translate”行）与“Split by direction”（design §3“协议转换代码按方向划分”行）：ck-translate 负责客户端协议 ↔ 内部格式（解析客户端请求、把响应写回客户端、选择转换链），ck-provider 负责内部格式 ↔ 上游协议；同一协议两侧共用的语法代码只由 ck-provider 持有，ck-translate 调用它，ck-provider 不依赖 ck-translate。Responses 既是客户端协议也是上游协议，其 codec 按这条规则拆开（§2）。
- **原生续接靠 provider 能力加运行时自动探测，默认开启、可关闭。** owner 选择“Auto-detect per provider”，并说“支持的上游它传回会有 previous_response_id 这种数据”；探测不得以丢失上下文的增量请求为代价（design §3“原生续接的启用方式”行）。546ca49d 里没有任何 provider 在生成时向上游发送 `previous_response_id`，原因各不相同（§5.2）：Codex 后端要求 `store: false`（`ck-exec/src/codex_upload.rs:1-17@546ca49d`），上游不保存对话；xAI 的生成删掉它（`ck-exec/src/xai_shape.rs:167-169@546ca49d`）是旧 owner 裁定“Responses state ends at cooker”（`docs/OPEN-QUESTIONS.md:64@546ca49d`，Settled 54）与去掉 Go 版 xAI WS 的 transcript/id 表（`docs/STREAM-GOLDEN-CHANGES.md:16@546ca49d`）的结果，但 xAI compact 仍把客户端的 `previous_response_id` 发往上游（`ck-exec/src/xai_shape.rs:199-211@546ca49d`）；OpenAI-compatible 生成只走 `/chat/completions`（`ck-exec/src/openai_compat_exec.rs:1-3@546ca49d`）。design §9 写明“原生 delta 发送是新增能力”。探测与冷却规则与 provider 无关，照搬 owner 指定的参考实现 `~/Code/ai/openai-api-pi-extension` 的 response checkpoints（§5.2）。OpenAI-compatible 的线路由 owner 定为“Try /responses first”（design §3“OpenAI-compatible 的 Responses 线路”行）：Responses 客户端先发 `/responses`，404/405/501 即端点不存在且未执行，同一 attempt 改发 `/chat/completions` 并按帐号、端点与模型记住。owner 另定 xAI 也参与同一套探测，Codex 保持 `store: false` 与完整历史；原生续接默认开启，配置可全局、按 provider 或按上游条目关闭，关闭时不发 `store: true` 与 `previous_response_id`、每次发送完整历史（design §3“xAI 加入原生续接与开关”行，§4、§5.3）。端到端的原生 mock 目标因此有两类：OpenAI-compatible 条目（两个支持 `/responses` 的主机与一个只有 Chat 的主机）与一个 xAI mock（§6.1）。

### 目标与结束条件

- `POST /v1/responses`（流式与非流式）经已有的路由、选择、准入与 failover 路径服务；每个 Responses exchange 向客户端只展示一个 cooker 签发的 `resp_` id，failover 不改变它（`responses_state.rs:1-4@546ca49d`）。
- 本地续接：带 `previous_response_id` 的请求在发送任何上游字节之前展开为完整语义请求（旧 `history::expand`，`ck-translate/src/responses/history/expand.rs:37@546ca49d`）；不支持原生续接的目标（Chat 线协议目标、没有 `/responses` 的 OpenAI-compatible 上游、不保存响应的 Responses 上游）收到完整历史，从不收到 `previous_response_id`。
- OpenAI-compatible 线路：Responses 客户端先发 `/responses`；完整历史请求得到 404/405/501 时同一 attempt 改发 `/chat/completions`，不计重试，并按 `(帐号, 端点, 模型)` 记住（design §3“OpenAI-compatible 的 Responses 线路”行）。
- 原生续接（OpenAI-compatible `/responses` 与 xAI）：只有在同一帐号、端点、实际模型上，从一个已完成且上游确认已保存（`store: true`）的响应里取得了引用，续接该轮时才只发新输入与该引用；学习只来自完整历史请求的响应，不为探测发送任何增量；第一次增量只在流式请求上发送并在任何可交付字节之前核对回显，非流式请求只对已经确认的 key 发增量（§5.2）。目标切换、换模型、续接其他轮时发送完整历史，从不把一个帐号的原生引用发给另一个帐号。
- 开关：原生续接默认开启；配置全局、按 provider/模型或按上游条目关闭后，对应目标从不收到 `store: true` 或 `previous_response_id`，每次收到完整历史（§4）。Codex 无论开关如何都是 `store: false` 与完整历史。
- 失效与修复：上游以可识别的引用失败拒绝增量且尚未向客户端提交时，废弃该绑定，在同一候选上以完整历史、不带 `store` 与 `previous_response_id` 修复一次，并对该帐号/端点/模型开启验证冷却；失败的修复不再修复、不在同一候选重发，其提交前的失败按既有策略分类，可以转到下一个候选；提交后不修复；一般超时、断连、任意 404、非 400 的拒绝不算引用失败，保留绑定并按已有错误策略处理。
- background 与 cancel：缓冲的 `background: true` 请求立即得到 `queued`，`GET` 依次显示 `in_progress`、`completed`/`failed`/`cancelled`，`POST …/cancel` 停止未完成的 background 轮、对非 background 的轮 回答 400，与旧服务一致（`responses_state.rs:801-962@546ca49d`）。
- 历史缺失（未知 id、其他控制作用域、已删除、已过期或淘汰、`store: false` 的 HTTP 轮）一律在上游发送前得到与旧服务逐字节相同的 400 `previous_response_not_found`；淘汰与删除使依赖它的绑定一并失效。
- `GET`/`DELETE`/`cancel` 只对创建它的历史作用域可见；其余调用方得到与未知 id 相同的 404。
- 日志只有一套：续接与编码信息写进旧服务的请求日志、usage 记录与 RESP 输出，不另设每个 attempt 一行的独立日志（design §3“请求日志只有一套”行，§2.4）。
- 已有的 `slice_chat`（24 个）、`slice_route`（39 个）、`quota_cli` 与全部单元测试照常通过（它们验证的是最终产品的既有功能；其中断言独立 attempt 日志行的用例随日志合并改为断言请求日志的同名字段，断言内容不减）。
- 完成标准：§6.1 的端到端用例全部通过；§9 列为新增行为的部分先证明失败、实现后通过，并按 §6.4 逐项消融；直接迁移的部分以随迁的基线测试为准；§7 人工运行与整体验收在成品上一次完成（tasks.md 11.x）。

### owner 规则（原文引用，计划不重新解释）

- 完整兼容：“现在有的需要原样兼容，不要删除任何有的功能”（design §3，2026-11-17）；“首个 provider 与协议 现在有的需要原样兼容，不要删除任何有的功能”。
- 复用：“我希望尽可能复用现有的代码和优化，不要再自己写了”“我们只是做工程优化”；连同测试复制、文件头注明来源路径，重组而不重写。
- 网关模型：“模型本身其本质是传统网关的path”，“上游 provider 本质是多个服务主机”。
- key：“key 只用于数据控制，跟身份什么的没关系，身份这些应该是外置监控的事情”。
- 执行模型：首版“只用 Tokio 和官方自己的协程方案”，单进程；ID 使用 uint（design §10）。
- 不建共享 primitives crate；不因出现一个名称就新建 crate。
- 层任务在完整范围完成前不勾选；“Only mark a task `- [x]` when its specified behavior is fully implemented”；“When a task needs work beyond what the spec describes, surface the added scope and pause - never silently narrow, defer, or simplify away specified behavior”。
- 额度：“我们内置不包括 tokenize”，“如果上游没有返回，那说明没消耗，乐观处理”，“如果一个 key 的额度扣为 <=0 那么就在开始检查的时候就会失败”；响应不等保存（design §3 2026-11-17 各行）。本说明不改额度规则：每个 attempt 只结算一次上游报告的 usage，余额饱和于 0，已准入请求的后续 attempt 照常继续（slice-2-plan §5.2）。
- 内存与延迟：“内存和延迟是一定要优化的，对于网关来说”。
- 不做渐进重构：“我不需要所谓的渐进重构，因为这个项目本身从来没有上过线”，“你只需要给我一个完成的版本在最后即可”（design §3“不做渐进重构”行）；中间状态不必可运行或兼容，不留过渡闸门、过渡视图或旧新两套类型，既有功能完整兼容的要求不变。
- 参考实现：“说实话你可以参考我们给 pi-agent 写的 ~/Code/ai/openai-api-pi-extension/”（design §3“OpenAI-compatible 的 Responses 线路”行）；移植其规则，不另创规则。
- 切片 2 的决定（design §3 2026-11-19 各行）继续有效，尤其：控制 key 的 session/LCP 作用域用 `ref`、旧 `api-keys` 用 key 值；未设置 `routing.strategy` 为随机、`session-affinity` 为开启；`load-balancers` 细则；四处拆分与 `Selector` → `Upstream` 锁序；任务 2.1 只抽控制边界接缝。

### 纳入

- 入口：`POST /v1/responses`（JSON 与 SSE；zstd/gzip 解码与 body 上限沿用切片 1 的 `read_body`/`body::decode_body`，`crates/ck-server/src/flow.rs:226-262`）；`GET`/`DELETE /v1/responses/{response_id}` 与 `POST /v1/responses/{response_id}/cancel`。
- background：`Pending`、`Background` 槽位与 `Phase`、`Index::start`/`background`、`background`、`pending_turn`、`Pending::spawn`、`withdraw_background`、`cancel` 与 `pending` 渲染（`responses_state.rs:119-152`、`:208-228`、`:723-742`、`:801-876`、`:887-894`、`:941-962@546ca49d`）；任务由服务的 `TaskTracker` 持有（`crates/ck-server/src/flow.rs:81`）。
- ck-translate（新 crate）：入口/出口协议选择与转换链编排（§2）。
- Responses codec，按方向拆开（§2、§2.1）：客户端一侧——请求 ingress（客户端 → 规范化）与客户端 egress（规范化 → 客户端）——复制到 ck-translate；上游一侧——请求 egress（规范化 → 上游）与响应 ingress（上游 → 规范化）——以及两侧共用的语法（`content`、`audio`、`image`、`opaque`、`snapshot`、`usage`、`request/write.rs` 的 `write_echo`、`response.rs` 的 `append_fragment`、`boundary.rs` 其余函数）复制到 ck-provider。
- 本地历史（客户端一侧，进 ck-translate）：`responses/history.rs`、`history/expand.rs`、`history/splice.rs` 与 `history_tests.rs`（6 个用例）；基线里只有 `ck-server/src/inference/responses_state.rs` 与测试调用它们（`grep` 于 546ca49d），没有任何执行器调用；`codec/provenance.rs` 与 `provenance/admit.rs` 已由切片 1 迁入（`crates/ck-provider/src/codec/provenance.rs:1`、`crates/ck-provider/src/codec/provenance/admit.rs:30`、`:47`），本说明只接线。
- 保留索引：旧 `responses_state.rs` 中除 WebSocket 之外的部分——`ResponseId`、`Turn`、`Index`（`reserve`、`fill`、`release`、`resource`、`lookup`、`Slots::insert`）、`Entry`、`Publication`、`passed`、`Refused`、`Keep`（只有 `ignore_store_false`）、`begin`、`previous`、`conversation`、`asks_background`、`retrieve`/`delete`/`answer`/`not_found`（§2.1）。
- OpenAI-compatible 的 Responses 线路：`/responses` 优先，端点不存在时同一 attempt 改发 `/chat/completions` 并记住（design §3“OpenAI-compatible 的 Responses 线路”行）；复用基线 compact 路径的 Responses egress/ingress（`ck-exec/src/openai_compat_exec.rs:195-231@546ca49d`）与端点不存在的判定（`crates/ck-provider/src/classify.rs:268-269`，`compact_class` 的 404/405/501）。
- 原生续接：照搬参考扩展的存储请求、引用取得、引用失败识别、一次完整历史修复与验证冷却（§5.2）；请求 egress 写出 `previous_response_id` 与 `store`（`ck-translate/src/responses/request/write.rs:123@546ca49d`）；每个已发布的轮携带 0..N 条绑定，目标确定后按 `(provider, 帐号, 端点, 实际模型)` 查绑定。参与的上游：OpenAI-compatible 的 `/responses` 线路与 xAI 的 HTTP 生成（xAI 各基线路径在开关开/关时的行为见 §5.3）。
- 配置：旧键 `responses.ignore-client-store-false`（`docs/CONFIGURATION.md@546ca49d:391-395`）；新增原生续接开关 `responses.native-continuation-exclude`（全局与按 provider/模型）和上游条目字段 `native-continuation`（§4）。
- 日志只有一套（design §3“请求日志只有一套”行）：旧服务的请求日志、usage 记录与 RESP 输出增加 attempt 序号、公开路由、实际目标、编码方式（`full`、`stored`、`native`、`repair`）与实际上游路径字段，不写原生引用原文；cooker-next 的独立 attempt 行（`crates/ck-server/src/log.rs`）删除（§2.4）。

### 不纳入（各自归属其他任务与迁移图的对应 lane）

- `/v1/streams` 流续传与续传时的发布门（7.4 其余部分）。
- Responses WebSocket、`store: false` 轮绑定到 socket（`SocketKey`、`unpin`、`pinned_by`）、Codex/xAI 上游 WS 轮（7.5）。因此 HTTP 上的 `store: false` 轮不入索引（与旧服务对 HTTP 的行为相同，`responses_state.rs:24-28@546ca49d`），除非打开 `ignore-client-store-false`。
- `/backend-api/codex/responses` 别名、`ck-wire/src/codex_client.rs:63@546ca49d` `prepare_responses_request`（多 agent 与孤立委托改写，读 `client.codex.*`、`upstream.codex.*`，`:46-58@546ca49d`）、临时 key 的 `sess_` 作用域（`Owner.scope`，`ck-server/src/inference/streams.rs:79-83@546ca49d`）（6.3、7.1）。
- `/v1/responses/compact`（原生 compact）、`/v1/responses/input_tokens`（上游计数，acceptance T4）与 `responses/count.rs`（6.x、7.x）。
- Anthropic、Gemini 客户端协议与其余协议对（2.2、§15 第 6 步）：由迁移图的协议转换 lane 按同一方向规则迁入；本说明只涉及 Chat → Chat、Responses → Chat 与 Responses → Responses。已在 ck-provider 的 Chat 客户端两侧（`crates/ck-provider/src/codec/chat/` 中的请求 ingress 与 `egress.rs`）按同一规则迁到 ck-translate，也归协议转换 lane。
- Codex、xAI 的 provider 本身（6.3、6.7）：由各自的 provider lane 迁入。xAI 接入原生续接的方式由本说明规定（§5.3），其中的新增行为按 §9 的新增行为规则验证；Codex 保持 `store: false` 与完整历史（design §3“xAI 加入原生续接与开关”行），按取得规则也永远不会取得引用。
- 沿链回溯更早一轮的引用：owner 已定不做（design §3“续接的其余规则”行）。
- 历史与绑定跨重启：旧服务没有，design §11 写明“不擅自承诺重启续接”（§5.1）。
- 续接相关的完整观测（10.1）、管理 API（9.x）。

### 触及的 tasks.md 与 acceptance.md 行

tasks.md 的 2.2（本说明只含 Responses codec 与 `boundary` 其余函数）、3.3（发布屏障与“失效重建”重试种类）、3.4（客户端断开后照常发布）、7.1（`/v1/responses` 与其资源路径）、7.4（不含流续传）、8.1（不含 7.5 的 socket 绑定保留）、8.2（OpenAI-compatible 与 xAI）、8.3 只在各自完整范围实现并验证后勾选，在 verification.md 记录本说明覆盖的部分。acceptance.md 的第 24 行（`responses_state.rs:605-687` 展开）、T2（只有 `/v1/responses`）、S1（不含流续传）、N1/N2（只有 Responses ↔ 规范化与 provenance 的相关用例）保持 `[ ]`。

## 2. 模块、crate 与依赖边

> 放置以实际迁移为准（2026-11-20，L1 审查 READY）：Responses codec 各项的 crate 归属，以 verification.md “通道 L1”中按编译器可达性核对的结果为准。与本节及 §2.1 的表不同之处：`write_echo`、`boundary::end_request`、`publish_fields` 等只被客户端侧调用的项归 ck-translate（L4 从基线带入）；`responses/request/{validate,native,reasoning}.rs` 与两个 `request_schema.rs` 被上游编码使用，留在 ck-provider。

新建一个 crate：ck-translate（design §3“ck-translate”行）。按 design §3“协议转换代码按方向划分”行，它负责客户端协议 ↔ 内部格式：解析客户端请求（请求 ingress）、把响应写回客户端（客户端 egress）、选择转换链；ck-provider 负责内部格式 ↔ 上游协议：组装上游请求（请求 egress）、标准化上游响应（响应 ingress），以及登录、套餐与默认值。同一协议两侧共用的语法代码只有一个所有者 ck-provider，ck-translate 调用它；ck-provider 不依赖 ck-translate（design.md:140-141）。ck-translate 不负责“provider 规则的第二份实现、载荷保留、余额扣减、重试决定”（design.md:140）。cooker-next 的 ck-server `flow.rs` 里的协议编排（Chat ingress 的创建 `crates/ck-server/src/flow.rs:357`、客户端 egress 的创建 `:766`、每个 attempt 的请求重建 `rebuild` `:967-979`）整体移入 ck-translate，不在 ck-server 留一份 Chat 专用路径（design §3“不做渐进重构”行）。

Responses ↔ Chat 的转换经内部格式完成：Responses 请求 ingress 把客户端请求写成规范化文档，Chat 请求 egress 从规范化文档写出上游请求；回程是 Chat 响应 ingress 写成规范化事件，Responses 客户端 egress 写回客户端。本说明不使用基线的直接协议对文件（`ck-translate/src/*_responses*.rs`、`openai_*` 等）：design §3“直接协议对转换”行定了新工程不保留直接协议对。已核对：本说明依赖的基线文件全部在 `ck-translate/src/responses/`、`ck-translate/src/boundary.rs` 与 `ck-wire/src/signature/` 之下，没有一个是协议对文件；基线 `dispatch/exchange.rs:137-250` 与 `dispatch/attempt.rs:104-145` 为 Responses 客户端选择 ingress/egress 时走的也是规范化 codec（`codec` 的 Responses 分支），不是协议对。

旧 `responses_state.rs` 按 design §4 拆为两处：保留与续接的**决定与状态**（谁能读、哪条绑定可用、何时失效、本 attempt 用哪种编码、学到的上游事实，§5.2）进 ck-data-control 的新模块 `continuation`；需要流句柄与客户端交付的部分（发布屏障、background 任务、错误回答、路由处理函数）留在 ck-server；历史展开属客户端一侧，进 ck-translate。ck-data-control 仍不依赖 ck-provider、ck-stream 与 ck-translate（`crates/ck-data-control/src/lib.rs:23-24` 的模块注释）：索引对流句柄泛型，由 ck-server 提供。

| crate | 新增 | 来源@546ca49d | 迁移方式 | 理由 |
| --- | --- | --- | --- | --- |
| `ck-provider`（内部 ↔ 上游与共用语法） | ① `responses` 模块的上游一侧：请求 egress（`Egress`、`publish_fields`、`request/write.rs`、`fields.rs`、`meta.rs`、`results.rs`）、响应 ingress（`response.rs` 与 `response/*.rs`）、`ResponsesCapability`；② 两侧共用的语法：`content`、`audio`、`image`、`opaque`、`snapshot`、`usage`、`mod.rs` 的 `move_field`/`merge`/`Table`/`is`/`object`/`string`，以及客户端 egress 调用的 `write_echo`（`request.rs:21`）与 `append_fragment`（`response.rs:489`）；③ `boundary.rs` 其余函数；④ `signature` 模块（请求 egress 判断 Claude 签名所需）；⑤ OpenAI-compatible 的 Responses 线协议生成分支与 `RelayIngress`；⑥ xAI 的原生续接接入点（§5.3，随 xAI provider 迁入）；⑦ 标准化原因“引用被拒”与“端点不存在”；⑧ 上游 response id、`store` 与 `previous_response_id` 回显的取得；⑨ `native::prepare`/`envelope` | ① `ck-translate/src/responses/request.rs:199-209`、`:298-396`、`request/{write,fields,meta,results}.rs`、`response.rs`、`response/*.rs`；② `ck-translate/src/responses/{content,audio,image,opaque,snapshot,usage,mod}.rs`；③ `ck-translate/src/boundary.rs:15-186`；④ `ck-wire/src/signature/`（10 个文件，3,093 行，含 353 行测试）；⑤ `ck-exec/src/openai_compat_exec.rs:110-152`、`:195-231`；⑥ `ck-exec/src/xai_shape.rs:137-172`、`xai_replay.rs:48-62`；⑦ `ck-exec/src/codex_response.rs:83-88` 与参考扩展 `src/responses-websocket-fetch.ts:289-334`；⑧ `ck-translate/src/responses/response.rs:273-309` 与参考扩展 `src/response-checkpoints.ts:293-307`；⑨ 参考扩展 `src/response-checkpoints.ts:97-111`、`:376` | 见 §2.1 | design §3“协议转换代码按方向划分”行；design §4：上游错误标准化与 provider 规则属 ck-provider |
| `ck-translate`（新 crate，客户端 ↔ 内部） | ① `responses` 模块的客户端一侧：请求 ingress（`Ingress`、`bindings`、`request/{normalize,validate,input,native,reasoning}.rs`）与客户端 egress（`egress.rs`、`egress/*.rs`）；② `responses::history`（`project`、`truncate`、`expand`、`splice`）；③ `ingress`：按客户端协议选择请求 ingress（Chat、Responses）；④ `rebuild`：每个 attempt 从请求流重建规范化文档；⑤ `wire`：按 provider 能力与学到的 `wire` 选择出口线协议，`/responses` 的 404/405/501 在同一 attempt 内改发 `/chat/completions`；⑥ `egress`：按客户端协议选择客户端 egress；⑦ `expand`：续接时写出完整请求、按 `Encoding` 写出增量或完整历史；⑧ `withdraw_background` | ① `ck-translate/src/responses/request.rs:24-197`、`request/{normalize,validate,input,native,reasoning}.rs`、`egress.rs`、`egress/*.rs`（1,849 行）；② `responses/history.rs`（491 行）、`history/expand.rs`（323 行）、`history/splice.rs`（362 行）；③–⑦ `ck-server/src/inference/dispatch/exchange.rs:137-250`、`dispatch/attempt.rs:104-145`、`:564-579`、`responses_state.rs:605-698`；cooker-next `crates/ck-server/src/flow.rs:357`、`:766`、`:967-979`；⑧ `responses_state.rs:723-751` | 复制并移动；源路径头注 | design §3“ck-translate”行与“协议转换代码按方向划分”行；design §4 的 ck-translate 行 |
| `ck-data-control` | `continuation` 模块：`ResponseId`、`Turn`、`HistoryScope`、`Index<H>`（含 background 槽位与 `Phase`）、`Entry<H>`、`Found<H>`、`Binding`、`LearnKey`、`Learned`（§5.2）、`Encoding`、`Action`/`Resource<H>`、`Retained` trait；`RequestContext` 的续接字段；`Attempt` 的编码字段；重试种类“引用修复” | `ck-server/src/inference/responses_state.rs:50-99`、`:100-152`、`:154-183`、`:185-228`、`:230-245`、`:255-346`、`:349-366`、`:777-799`；参考扩展 `src/responses-websocket-fetch.ts:26-29`、`:109-117`、`:558-585` | 见 §2.1 | design §4：ck-data-control 拥有“续接与重建”的决定；design §9：key 与数据访问检查在历史、绑定查询之前 |
| `ck-server` | 新模块 `responses`：`POST /v1/responses`、`GET`/`DELETE /v1/responses/{id}`、`POST …/cancel` 处理函数、`Publication`、`Refused`、`Keep`、`Pending`（background 任务）、流句柄对 `Retained` 的实现、初始流式错误的脱敏；`flow` 的发布门与修复 attempt 的执行；`flow` 里的协议编排移出到 ck-translate；独立 attempt 日志行删除，字段并入请求日志（§2.4） | `responses_state.rs:372-484`、`:486-570`、`:573-603`、`:700-721`、`:744-775`、`:801-876`、`:878-885`、`:887-894`、`:896-962`、`:963-970`；`ck-server/src/inference/openai.rs:224-298`、`:300-397`；`dispatch/exchange.rs:217-247`；`dispatch/attempt.rs:301-302`、`:489-497`；`streams/resume.rs:249`、`:267-269`、`:338`；`streams/protocol.rs:13-40` | 见 §2.1 | 接入边界驱动流程，拥有流存储（slice-2-plan D6） |
| `ck-config` | `responses.ignore-client-store-false`、`responses.native-continuation-exclude`、上游条目的 `native-continuation`（§4） | `responses_state.rs:586-597`（旧键读法）；`docs/CONFIGURATION.md@546ca49d:391-395`；参考扩展 `docs/response-checkpoints.md:35-61`（排除列表） | 在 L2 迁入的基线 schema 中新增两个键；`ignore-client-store-false` 按基线文档读取 | 配置结构 owner |
| `cooker` | 无代码改动；示例 `docs/examples/responses.yaml` | 无 | 新写 | — |

ck-quota、ck-stream、ck-utils 不改。工作区成员是 `crates/*`（`Cargo.toml:3`），ck-translate 建立即加入。

### 2.1 旧实现的逐函数去向

方式：**照搬**＝函数体不改，只改 `use`、可见性与类型路径；**改签名**＝函数体保留，输入/输出类型替换；**改写**＝控制流重新组织，原分支体尽量复制；**不迁**＝不在本说明内，由括号内任务所属的 lane 迁入（成品里仍然存在）。所有“改写”行风险为 High（§9）。行号是 `ck-server/src/inference/responses_state.rs@546ca49d`，另注明者除外。

保留索引与续接决定：

| 基线 | 内容 | 去向 | 方式 | 随迁测试 |
| --- | --- | --- | --- | --- |
| `:50-76` | `ResponseId`（`random`、`text`、`parse`） | ck-data-control `continuation::ResponseId` | 改签名：`random` 用 `getrandom::fill`（0.4，见 §2.3）；`text`/`parse` 不再借 `streams::StreamId`，直接写 32 位小写十六进制（输出与旧 `resp_` + 32 hex 相同） | `every_miss_is_the_same_not_found`（`tests/responses_state.rs:709`，Unknown 一行）；新增 `response_id_round_trips`（§6.3） |
| `:78` | `SocketKey` | 不迁（7.5） | — | — |
| `:82-99` | `Turn`、`indexed` | ck-data-control `continuation::Turn` | 改签名：去掉 `socket`（7.5）；`indexed` 即 `stored` | 经 §6.1 覆盖 |
| `:100-118` | `Index`、`Slots`、`Slot` | ck-data-control `continuation::Index<H>` | 改签名：对流句柄 `H: Retained` 泛型；`Slot::Background` 随迁 | `eviction_keeps_room_in_the_index`（`:886`） |
| `:119-152` | `Background`、`Phase` | 同上 | 照搬 | `a_background_turn_answers_at_once_and_shows_its_outcome`（`:1036`） |
| `:154-176` | `Entry`、`gone` | ck-data-control `continuation::Entry<H>` | 改签名：`owner` → `HistoryScope`；`request`/`response` → `H`；`gone` 委托 `H::gone`，ck-server 的实现保留旧检查 `allocator().reserve_metadata(0).is_err()`（`:172-175`）；`socket` 不迁；**新增** `bindings: Vec<Binding>` | `an_idle_turn_expires_after_an_hour`（`:852`） |
| `:178-183` | `Found` | ck-data-control `continuation::Found<H>` | 改签名：增加该轮的绑定快照（只供日志与测试；发送前另查，见 `native`） | 经 §6.1 覆盖 |
| `:185-196` | `Index::slots` | 同上 | 照搬 | — |
| `:198-206` | `Index::reserve` | 同上 | 照搬（含 `pending`） | `a_buffered_body_waits_for_its_publication`（`:675`） |
| `:208-228` | `start`、`background` | 同上 | 改签名：`owner` → `HistoryScope` | `a_background_turn_answers_at_once_and_shows_its_outcome` |
| `:230-245` | `Index::fill` | 同上 | 改签名：去掉 socket 分支（7.5）；`Entry` 带绑定写入 | `completed_turns_keep_request_fields_and_are_available_for_continuation`（`:612`） |
| `:247-253` | `unpin` | 不迁（7.5） | — | — |
| `:255-269` | `Index::release` | 同上 | 照搬 | `every_miss_is_the_same_not_found` 的 Failed 行 |
| `:272-327` | `Index::resource` | 同上，返回 `Resource<H>`；渲染留在 ck-server | 改签名：`Resource::Stored` 只带句柄与展示字段，`Attached` 的构造移到 ck-server；`Action::Cancel` 与 `Slot::Background` 分支随迁 | `a_stored_response_is_served_to_its_owner_only`（`:983`） |
| `:330-346` | `Index::lookup` | 同上 | 改签名：`owner` → `HistoryScope`，去掉 `socket` | `every_miss_is_the_same_not_found` |
| — | **新增** `Index::native`、`Index::bind`、`Index::invalidate` | 同上 | 新写：`native(scope, id, &LearnKey, envelope)` 在目标确定后取该轮、该 key 的引用，条目已 `gone` 或信封不同时为 `None`；`bind` 在取得时加一条（同一 key 只留最新）；`invalidate(id, &LearnKey, reference)` 只删除引用相同的那条 | §6.3 `bindings_*` |
| — | **新增** `Learned`（§5.2） | ck-data-control `continuation::Learned` | 移植：参考扩展 `src/responses-websocket-fetch.ts:26-29`、`:109-117`、`:558-585`、`:1056-1062` 的冷却状态机，加 `wire` 与 `ignores` | §6.3 `learned_*`，对应扩展 `tests/checkpoint-cooldown.test.ts` |
| `:349-366` | `Slots::insert` | 同上 | 照搬 | `eviction_keeps_room_in_the_index` |
| `:368-370` | `pinned_by` | 不迁（7.5） | — | — |
| `:723-751` | `withdraw_background`（首次解码与每次 `rebuild` 后从请求文档去掉 `background`，`dispatch/exchange.rs:239`、`dispatch/attempt.rs:571@546ca49d`）、`asks_background` | ck-translate `responses`（`rebuild` 在 ck-translate，需要调用它） | 照搬 | `a_background_turn_answers_at_once_and_shows_its_outcome` |
| `:777-799` | `Action`、`Resource` | 同上 | 照搬（含 `Cancel`、`Pending`、`NotBackground`） | `a_stored_response_is_served_to_its_owner_only` |

发布屏障、展开与路由处理（ck-server `responses` 模块）：

| 基线 | 内容 | 去向 | 方式 | 随迁测试 |
| --- | --- | --- | --- | --- |
| `:372-470` | `Publication`、`Progress`、`new`、`gate`、`reserve`、`ended`、`settle` | ck-server `responses::Publication` | 改签名：持有 `Arc<Index<Streams>>`；`new` 从 `Turn`、`HistoryScope`、`Producer` 与两个流句柄构造 `Entry`（旧 `:396-426` 读 `exchange`）；`pending` 对 background 轮 为真（照旧）；`ended(done, binding)` 在 `done` 时把绑定一并填入（§3 R10） | `completed_turns_keep_request_fields_and_are_available_for_continuation`、`a_buffered_body_waits_for_its_publication` |
| `:471-478` | `Drop for Publication` | 同上 | 照搬 | 经 §6.4 第 11 项 |
| `:481-485` | `passed` | 已在 `crates/ck-server/src/flow.rs:1358`（切片 1 照搬） | 不变；`Delivery` 改为等两个门 | — |
| `:486-570` | `Refused`、`response`、`error`、`parts` | ck-server `responses::Refused` | 照搬（`Conversation`、`NotFound`、`Background`、`Unsupported`、`Storage`、`Defect` 的状态码与 JSON 成员顺序逐字保留）；`response` 改用 cooker-next 的 JSON 回答函数（`crates/ck-server/src/errors.rs:112-127`） | `every_miss_is_the_same_not_found`、`a_conversation_is_refused`（`:936`）、`a_history_over_the_metadata_quota_is_refused`（`:902`） |
| `:573-603` | `Keep`、`Keep::new` | ck-config 读出 `ignore_store_false`，ck-server `responses::Keep` | 改签名：去掉 `socket`；从 ck-config 视图读取而非 YAML 文档路径 | §6.1 `ignore_client_store_false_stores_the_turn` |
| `:605-689` | `begin` | ck-server `responses::begin`；其中展开一步（`:657-679`，`expand` → `read_request`）移入 ck-translate `expand::full` | **改写**：顺序与分支体保留（`conversation` → `store` → `Turn` → `previous` → `lookup` → 新建流 → `expand` → `read_request`）；改动有三：`lookup` 走 ck-data-control 并传 `HistoryScope`；展开由 ck-translate 执行；客户端自己的请求流不再在展开后立即 `finish(Gone)`（`:675`），而是作为原生增量的来源保留到请求结束（§5） | `a_continuation_fails_over_with_the_stored_turn_under_one_id`（`:579`）、`every_miss_is_the_same_not_found` |
| `:691-698` | `stored_error` | 同上 | 照搬 | `an_idle_turn_expires_after_an_hour` |
| `:700-721` | `responses_parameter`、`conversation` | 同上 | 照搬 | `a_conversation_is_refused` |
| `:753-775` | `previous` | 同上 | 照搬 | `every_miss_is_the_same_not_found`（Unknown 行用 64 字符以上的 id 另测） |
| `:801-876` | `Pending`、`background`、`pending_turn`、`spawn` | ck-server `responses::Pending` | 改签名：`Registry`/`Runtime` → cooker-next 的 `Server`；任务交给服务的 `TaskTracker`（`crates/ck-server/src/flow.rs:81`），与前台请求走同一个选择与 attempt 循环；在 `select` 之前调用，与 `dispatch/exchange.rs:39-45` 相同 | `a_background_turn_answers_at_once_and_shows_its_outcome` |
| `:878-885`、`:887-894`、`:896-902`、`:904-939` | `retrieve`、`cancel`、`delete`、`answer` | 同上 | 改签名：`Caller` → 新的认证结果（`HistoryScope`）；`Resource::Stored` 用 Responses egress 从两个流渲染；`Pending`、`NotBackground`、`Deleted` 分支照搬 | `a_stored_response_is_served_to_its_owner_only`、`a_background_turn_answers_at_once_and_shows_its_outcome` |
| `:941-962` | `pending` | 同上 | 照搬（`background: true`、失败时 `server_error`/`Response failed`） | 同上 |
| `:963-970` | `not_found`、`error` | 同上 | 照搬（JSON 文本逐字） | 同上 |
| `ck-server/src/inference/openai.rs:224-298` | `responses` 处理函数 | ck-server `responses::create`，共用切片 1 `chat_completions` 的认证、准入与读 body 步骤（`crates/ck-server/src/flow.rs:137-213`） | 改签名：不调用 `codex_client::prepare_responses_request`（`:241-250`；6.3）；`Output` 改为本说明的 Responses egress 选择 | §6.1 全部 |
| `openai.rs:300-397` | `sanitize_error_text`、`sensitive_key`、`sanitize_node`、`redact`、`truncate` | 同上 | 照搬（流式请求在提交前失败时脱敏，`:271-282`） | §6.1 `streaming_initial_error_is_sanitized` |
| `dispatch/exchange.rs:217-247` | `codec` 的 Responses 分支 | ck-translate `ingress`，由 ck-server `flow::serve` 调用 | 改签名：在客户端 fence 之后调用 `responses::begin`，结果写入 `RequestContext` | `a_continuation_fails_over_with_the_stored_turn_under_one_id` |
| `dispatch/attempt.rs:301-302`、`:489-497` | 建 `Publication`；finalizer 在读 usage 之前 `publication.ended(done)` | ck-server `flow::Run::attempt` 与 `flow::Finalizer::run`（`crates/ck-server/src/flow.rs:692-860`、`:1141-1226`） | 改签名：`ended` 同时交出该 attempt 的绑定；顺序保持“producer 结束 → 发布 → 读 usage → 结算” | `completed_turns_keep_request_fields_and_are_available_for_continuation` |
| `streams/resume.rs:249`、`:267-269`、`:338` | 交付在提交时 `publication.reserve()`，终态前 `passed(gate)` | ck-server `flow::Delivery`（`crates/ck-server/src/flow.rs:1227-1346`） | 改签名：`Delivery` 已有结算门（切片 1 D1–D3），再加发布门；两个门都打开后才编码终态 | `a_buffered_body_waits_for_its_publication`；切片 1 `the_client_finishes_only_after_the_in_memory_debit` |
| `streams/protocol.rs:13-40` | `ProtocolEgress` 的 `Responses` 变体与 `(id, model, stored, background)` 展示参数 | ck-translate `egress` | 改签名：本说明涉及 `Chat`、`Responses` 两个变体（Anthropic、Gemini 随协议转换 lane） | §6.1 全部 |

协议 codec（按方向：客户端一侧进 ck-translate，上游一侧与共用语法进 ck-provider）：

| 基线 | 内容 | 去向 | 方式 | 随迁测试 |
| --- | --- | --- | --- | --- |
| `ck-translate/src/responses/mod.rs:1-53` | 模块表、`move_field`、`merge` | ck-provider `responses/mod.rs`（共用） | 照搬（不含 `count`、`egress`、`history` 与请求 ingress 的模块项，它们在 ck-translate） | `tests/responses/*.rs`（下） |
| `ck-translate/src/responses/request.rs:24-197` 与 `request/{normalize,validate,input,native,reasoning}.rs` | 请求 ingress（客户端 → 规范化）、`bindings` | ck-translate `responses/request*` | 照搬；移动时以编译器为准核对归属：上游一侧任何代码引用到的文件改放 ck-provider（共用语法只有一个所有者），结果写入 verification.md | `tests/responses/request.rs` 等 |
| `ck-translate/src/responses/request.rs:199-209`、`:298-396` 与 `request/{write,fields,meta,results}.rs` | `ResponsesCapability`、请求 egress（规范化 → 上游）、`publish_fields`、写出；`write_echo` 与 `validate_meta` 也被客户端 egress 调用 | ck-provider `responses/request*` | 照搬；`AntigravityCapability`（`:211`）、`validate_xai`（`:257`）、`CodexCapability`（`:288`）随各自 provider lane 迁入 | `tests/responses/request.rs` 等 |
| `ck-translate/src/responses/response.rs` 与 `response/*.rs`（7 个文件，2,567 行） | 上游 Responses 响应 ingress（上游 → 规范化）；`append_fragment` 也被客户端 egress 调用 | ck-provider `responses/response*` | 照搬，另加一处：`State::start`（`response.rs:273-309`）写出上游 `id` 时，把同一字节串、`store` 与 `previous_response_id` 的回显存入本 attempt 的 `Echo`（§2.2），只在 ingress 由参与原生续接的线路（OpenAI-compatible `/responses`、xAI）构造时提供 | `tests/responses/events.rs`、`final_events.rs` 等；新增 `echo_is_taken_from_the_created_and_completed_events`（§6.3） |
| `ck-translate/src/responses/egress.rs` 与 `egress/*.rs`（6 个文件，1,849 行） | 客户端 Responses egress（规范化 → 客户端） | ck-translate `responses/egress*` | 照搬；对 ck-provider 的 `write_echo`、`append_fragment`、`Table`、`is` 改为跨 crate 调用（可见性放宽为 `pub`） | `tests/responses/golden.rs`、`finish.rs` 等 |
| `ck-translate/src/responses/{content,audio,image,opaque,snapshot,usage}.rs`（1,293 行） | 两侧共用的子模块 | ck-provider `responses/` | 照搬 | 同上 |
| `ck-translate/src/responses/count.rs` | `CountEgress` | 不迁（上游计数所属 lane；属客户端一侧，届时进 ck-translate） | — | — |
| `ck-translate/src/responses/history.rs:103`、`:129`、`:153-491` | `project`、`truncate` 与辅助函数 | ck-translate `responses/history.rs` | 照搬 | `history_tests.rs` 的 6 个用例（`:465`、`:524`、`:810`、`:900`、`:931`、`:1035`） |
| `history/expand.rs:24`、`:37-323` | `Stored`、`expand` 与辅助函数 | ck-translate `responses/history/expand.rs` | 照搬 | `expansion_puts_the_stored_turn_before_the_new_input`（`:931`） |
| `history/splice.rs`（362 行） | 回复写成输入消息与 replay 条目 | ck-translate `responses/history/splice.rs` | 照搬 | `history_returns_to_its_producer_unchanged`（`:465`） |
| `ck-translate/src/boundary.rs:15-52`、`:65-186` | `mapped`、`failure`、`reported`、`end_request`、`string`、`is`、`chat_effort`、`member`、`object`、`original`、`named` | ck-provider `boundary.rs`（`enter` 已在；两侧共用） | 照搬 | 经 Responses codec 用例覆盖 |
| `ck-wire/src/signature/`（10 个文件） | 签名来源识别 | ck-provider `signature/` | 照搬（依赖的 `json`、`gostr` 已在 ck-provider） | `signature/tests.rs`（353 行） |

上游（ck-provider）：

| 基线 | 内容 | 去向 | 方式 | 随迁测试 |
| --- | --- | --- | --- | --- |
| `ck-exec/src/openai_compat_exec.rs:110-152` | `RelayIngress`（Chat、Responses） | ck-provider `openai_compat_exec.rs` | 照搬（`Media` 变体随媒体 lane） | 经 §6.1 覆盖 |
| `ck-exec/src/openai_compat_exec.rs:195-231` | compact 的 Responses egress/ingress 与发送 | ck-provider `openai_compat_exec.rs` 的 Responses 线路分支 `responses` | 改签名：路径 `/responses`（compact 用 `:36` 的 `/responses/compact`），`upstream_stream` 随客户端 `stream`，ingress 的操作为 `Generate`，`BodyMode` 随客户端；携带 `Echo`；404/405/501 以标准化原因“端点不存在”返回（判定同 `crates/ck-provider/src/classify.rs:268-269`），由 ck-translate 改发 Chat；compact 本身随 compact 所属 lane | §6.1 线路组与原生组；新增 `responses_branch_targets_the_responses_path`（§6.3） |
| `ck-exec/src/xai_shape.rs:137-172`（`shape`，`:167-169` 删除 `previous_response_id`）、`xai_exec.rs:325-352`（`required_members` 强制 `store: false`）、`xai_replay.rs:48-62` | xAI 生成的整形；reasoning replay 的作用域 | ck-provider xAI 模块（随 xAI provider lane 迁入） | 改写三处，都按本 attempt 的 `Encoding` 分支：`Native` 时保留 `previous_response_id`；`Stored`/`Native` 时写 `store: true`；`Native` 时不插入 replay。`Full`/`Repair` 与开关关闭时三处与基线逐字节相同（§5.3）。compact（`xai.rs:502-530`、`xai_exec.rs:147-160`、`xai_shape.rs:199-211`）不变 | §6.1 xAI 组；§6.3 `xai_shape_follows_the_encoding` |
| `ck-exec/src/codex_response.rs:83-88`；参考扩展 `src/responses-websocket-fetch.ts:289-334` | `previous_response_not_found` 的识别；扩展的四种引用失败信号与栅栏（§5.2） | ck-provider `classify::reference_rejected` | 移植：扩展的判断写成 Rust，输入为 `&ExecError`（`crates/ck-provider/src/classify.rs:22` `error_text`、`:52` `go_status` 已在）；只在发送了 `store: true` 或引用的 attempt 上调用 | §6.3 `reference_rejection_matches_the_extension_signals`；§6.1 失效组 |

### 2.2 接口

下列签名是计划层面的形状，实施时可调整命名，不改变归属与方向。

ck-data-control `continuation`（不含任何 ck-stream 或 ck-provider 类型）：

```rust
pub struct ResponseId([u8; 16]);           // random() / text() -> "resp_" + 32 hex / parse(&str)
pub enum HistoryScope {                     // 技术作用域，不是身份（design §3“续接的其余规则”行）
    Open,                                   // 未配置 key
    Legacy { key: Box<[u8]>, source: &'static str },   // access.api-keys：旧 Caller 的相等规则
    Control(Box<str>),                      // access.control-keys：按 ref
}
pub struct Turn { pub id: ResponseId, pub stored: bool }
pub trait Retained: Clone { fn gone(&self) -> bool; }       // ck-server 为两个流句柄实现
pub struct Producer { pub provider: Box<str>, pub credential: Box<str> }
pub struct LearnKey {                       // 绑定与学到的事实的分区（§5.2）
    pub provider: Box<str>,                 // 条目的 provider 键（旧 openai_compat_provider 名）
    pub credential: Box<str>,               // 帐号：凭据 id（同条目两个 key 是两个帐号）
    pub endpoint: Box<str>,                 // base-url
    pub upstream_model: Box<str>,           // 实际上游模型（去前缀、别名解析后）
}
pub struct Binding { pub key: LearnKey, pub reference: Box<str>, pub envelope: [u8; 32] }  // 信封 SHA-256
pub struct Entry<H> { scope: HistoryScope, request: H, response: H, producer: Producer,
                      model: Option<Arc<str>>, bindings: Vec<Binding> }
pub struct Index<H> { /* Mutex<Option<Slots<H>>>，同旧 */ }
impl<H: Retained> Index<H> {
    pub fn reserve(&self, capacity: usize, id: ResponseId) -> bool;
    pub fn fill(&self, id: ResponseId, entry: Entry<H>);
    pub fn release(&self, id: ResponseId);
    pub fn lookup(&self, scope: &HistoryScope, id: ResponseId) -> Option<Found<H>>;
    pub fn start(&self, capacity: usize, id: ResponseId, scope: HistoryScope, model: &str) -> bool;  // background
    pub fn native(&self, scope: &HistoryScope, id: ResponseId, key: &LearnKey, envelope: &[u8; 32]) -> Option<Box<str>>;
    pub fn bind(&self, id: ResponseId, binding: Binding);
    pub fn invalidate(&self, id: ResponseId, key: &LearnKey, reference: &str) -> bool;
    pub fn resource(&self, scope: &HistoryScope, id: ResponseId, action: Action) -> Option<Resource<H>>;
}
pub struct Learned { /* Mutex<HashMap<LearnKey, Facts>>，§5.2 */ }
impl Learned {
    pub fn wire_is_chat(&self, key: &LearnKey) -> bool;
    pub fn remember_chat(&self, key: &LearnKey);
    pub fn claim(&self, key: &LearnKey, now: Instant) -> Storage;  // 冷却期内 Off；到期后只给一个 Probe
    pub fn rejected(&self, key: &LearnKey, probe: Option<&Probe>, now: Instant);   // 开启/续期/递增
    pub fn captured(&self, key: &LearnKey, probe: Option<Probe>);                // 复位；只有持有者清除
    pub fn empty(&self, key: &LearnKey, probe: Probe, now: Instant);             // 完成但未取得：续期
    pub fn release(&self, probe: Probe);                                        // 中止或未发送
    pub fn ignore(&self, key: &LearnKey);
}
pub enum Storage { Store, Probe(Probe), Off }    // Probe 是可移动的持有凭证，Drop 时释放
pub enum Encoding { Full, Stored, Native { reference: Box<str> }, Repair }
pub fn encoding(continues: bool, capable: bool, storage: &Storage, binding: Option<Box<str>>,
                repairing: bool) -> Encoding;
```

`encoding` 是纯函数：本请求已对该候选收到过一次引用失败或回显不符 → `Repair`（完整历史，不带 `store` 与 `previous_response_id`）；线路不能携带存储、本轮不保留、或 `storage` 为 `Off` → `Full`；续接且有绑定且 `storage` 为 `Store` → `Native`（增量、`store: true`）；否则 `Stored`（完整历史、`store: true`；探测一律是完整历史，`docs/response-checkpoints.md:110-112`）。`capable` 已经扣除了 `wire = Chat`、`ignores` 与原生续接开关（目标的 `native_allowed` 为假时 `capable` 恒为假，结果只可能是 `Full`，§4）。`RequestContext`（`crates/ck-data-control/src/lib.rs:82-91`）增加 `continuation: Option<Continuation>`（§5），`Attempt`（`:141-153`）增加 `encoding: Encoding` 与实际上游路径。`Index` 的实例由 ck-server 的 `Inner` 持有（`H` 是 ck-server 的类型），容量取流存储的 `header_slots`（旧 `:403`、`:816`）；`Learned` 也由 `Inner` 持有。两者的锁都是 `std::sync::Mutex`，所有方法同步、不跨 `.await`，与 `Selector`/`Upstream` 两把锁没有嵌套（不在持有其一时取另一把）。

ck-provider：

```rust
pub struct Echo {                               // 响应 ingress 填入，每个 attempt 一份
    pub created: OnceLock<Option<Box<str>>>,    // response.created 的 previous_response_id 回显（非流式取响应体）
    pub completed: OnceLock<(Box<str>, Option<bool>)>,  // 已完成响应的 id 与 store（扩展 responseEventOutput）
}
pub enum Wire { Chat, Responses }               // 每个 attempt 的出口线协议
pub fn carries_storage(provider: ProviderKind, wire: Wire) -> bool;
    // provider 能力：线路能否携带 store 与 previous_response_id。
    // OpenAI-compatible + Responses 与 xAI 为真；Chat 线协议与 Codex 为假
// BoundTarget 新增 native_allowed: bool，由 ck-provider 在候选合并时从配置算出（§4）：
// 条目的 native-continuation 不为 false，且 responses.native-continuation-exclude 无一项匹配
// provider 键、实际模型或 provider/模型（匹配用 crates/ck-provider/src/registry.rs:300 `wildcard`）
pub mod responses::native {
    // 在 attempt 的文档副本上写入 x_ck.session.previous_response_id 与 store，由请求 egress 写出
    pub fn prepare(doc: &mut Document, reference: Option<&str>, store: bool) -> codec::Result<()>;
    pub fn envelope(doc: &Document) -> [u8; 32];  // 扩展 requestEnvelopeHash 的移植
}
pub fn classify::reference_rejected(e: &ExecError) -> bool;   // §5.2 的四种信号
pub fn classify::endpoint_absent(e: &ExecError) -> bool;      // 404/405/501
```

`types::Attempt`（`crates/ck-provider/src/types.rs:56-65` 一带）增加 `wire: Wire`、`encoding` 与 `echo: Option<Arc<Echo>>`；`Execute::execute`（`types.rs:177`）签名不变，OpenAI-compatible 的实现按 `attempt.wire` 分支，xAI 的整形按 `attempt.encoding` 决定是否保留 `previous_response_id` 与写 `store`（§5.3）。`RelayCapability::validate`（`crates/ck-provider/src/openai_compat_exec.rs:44-49`）对 `Wire::Responses` 用 `ResponsesCapability`。ck-provider 的客户端协议枚举沿用 codec 已有的 `x_ck.original_protocol`（旧 `ck-exec/src/openai_compat_exec.rs:577-591` `source`）。

ck-translate：

```rust
pub enum Protocol { Chat, Responses }           // 入口协议；Anthropic、Gemini 随协议转换 lane
pub enum Ingress { Chat(chat::request::Ingress), Responses(responses::request::Ingress) }
    // 两者都是 ck-translate 自己的客户端一侧模块（Chat 的两侧由协议转换 lane 从 ck-provider 移入）；
    // 它们实现 ck-provider codec 框架的 RequestIngress trait
pub fn ingress(protocol: Protocol, upload: &mut Writer, store: &Store, identity: Identity,
               limit: Option<u64>) -> codec::Result<Ingress>;
pub fn rebuild(store: &Store, source: &Writer, protocol: Protocol) -> codec::Result<OwnedRequest>;
pub mod expand { pub fn full(store: &Store, client: &Writer, stored: Stored<'_>, identity: Identity)
                     -> codec::Result<(Writer, OwnedRequest)>; }
pub fn wire(protocol: Protocol, credential: &Credential, learned_chat: bool) -> Wire;
pub enum Sent { Done(Upstream), ResendAsChat }  // ResendAsChat：/responses 报端点不存在，同一 attempt 改发
pub enum Egress { Chat(chat::egress::Egress), Responses(responses::egress::Egress) }
pub fn egress(protocol: Protocol, shown: Shown<'_>) -> Egress;   // Shown：resp_ id、model、stored、background
```

`wire` 对 Chat 客户端总是 `Chat`（与切片 1/2 相同）；对 Responses 客户端，在 OpenAI-compatible 条目上未学到 Chat 时是 `Responses`。改发 Chat 只在完整历史请求上发生：增量只会在同一 key 的 `/responses` 已经成功取得之后发送，它收到的 404 按“任意 404 不算引用失败”由既有策略处理（§3 R7′）。

ck-server `responses`：

```rust
pub(crate) fn begin(store: &Store, index: &Index<Streams>, scope: &HistoryScope, client: OwnedRequest,
                    upload: &Writer, keep: Keep, request_id: LocalId) -> Result<Begun, Refused>;
pub(crate) fn background(server: &Server, scope: &HistoryScope, model: &str) -> Result<Option<Pending>, Refused>;
pub(crate) struct Pending { /* 同旧 :801-806 */ }
impl Pending { pub(crate) fn spawn<F>(self, tracker: &TaskTracker, turn: F) -> Response; }
pub(crate) struct Begun { turn: Option<Turn>, expanded: Option<(Writer, OwnedRequest)>, previous: Option<ResponseId> }
pub(crate) struct Publication { /* 同旧，持有 Arc<Index<Streams>> */ }
impl Publication {
    pub(crate) fn gate(&self) -> watch::Receiver<bool>;
    pub(crate) fn reserve(&self);
    pub(crate) fn ended(&self, done: bool, binding: Option<Binding>);
}
```

### 2.3 依赖边

现有边：ck-server → {ck-data-control, ck-provider, ck-stream, ck-config, ck-quota}，ck-provider → {ck-data-control, ck-quota, ck-stream, ck-config}，ck-data-control → {ck-config, ck-quota}（各 `Cargo.toml` 的 `[dependencies]`）。本说明新增的边只有 ck-translate 的：

- ck-translate → {ck-provider, ck-data-control, ck-stream, ck-config}；
- ck-server → ck-translate；
- ck-provider 与 ck-data-control 不依赖 ck-translate（design §4：ck-translate 调用 ck-provider，反向会成环，design.md:489）。

ck-server 保留对 ck-provider 的直接依赖：候选、凭据、错误分类与执行器注册（`crates/ck-server/src/flow.rs:47-56`）不属于协议编排。第三方依赖：

- ck-data-control 新增直接依赖 `getrandom = "0.4"`（`ResponseId::random`）。`getrandom 0.4.3` 已在 cooker-next 的 `Cargo.lock`（经 uuid），也在 546ca49d 的 `Cargo.lock`；不增加新包。旧 ck-server 用的是 `getrandom = "0.3"`（`ck-server/Cargo.toml:49@546ca49d`），引入它会在 cooker-next 的锁里新增 `getrandom 0.3.4`；`fill` 的语义两版相同，所以选 0.4。不用 `uuid::Uuid::new_v4` 的字节：它只有 122 位随机且固定版本位，会改变旧 id 的 128 位随机性。
- ck-provider：Responses 的上游一侧、共用语法与 `signature` 只用已在的 `serde_json`、`base64`、`memchr`、`ryu` 与本 crate 的 `json`、`gostr`（旧文件的 `use` 除 `crate::`、`super::`、`std` 外只有 `ck_stream`、`ck_wire::json`、`ck_wire::signature`）。实施时若发现其他依赖，版本必须与 546ca49d 的 `Cargo.lock` 相同，并在 verification.md 记录。
- ck-translate 的第三方依赖只有客户端一侧 codec 文件与从 ck-server 移来的编排所需（`bytes`、`serde_json`，以及复制文件 `use` 到的、已在 ck-provider 依赖里的包），版本取工作区已有的；codec 框架（`codec::{RequestIngress, Document, encode, event}`）留在 ck-provider，ck-translate 经依赖使用。
- `tools/check-crate-deps.sh` 断言扩大（§6.3）：原有的“ck-quota 不含任何 workspace crate”与“ck-data-control 不含 ck-provider 与 ck-stream”（`tools/check-crate-deps.sh:20-26`）之外，增加“ck-provider 与 ck-data-control 的依赖树（任意深度）不含 ck-translate”。

方向的理由：客户端协议 ↔ 内部格式在 ck-translate、内部格式 ↔ 上游协议在 ck-provider（design §3“协议转换代码按方向划分”行）；续接决定（谁能读、哪条绑定、本 attempt 的编码、是否修复）与学到的事实在 ck-data-control，它只看到 `LearnKey` 这样的纯数据；ck-provider 提供“线路能否携带存储”“本次拒绝是否属于引用失败”“端点是否不存在”与回显这些标准化答案（design §6：“ck-data-control 决定重建/重试，provider 返回标准化原因”）；ck-translate 按决定选择线路并写出编码；ck-server 驱动流程并持有流句柄。不采用：把 `Index` 放在 ck-server（即旧位置）。那样实现最省事，但会让访问检查与绑定规则留在接入边界，与 design §4 的归属相反。

### 2.4 已有代码需要改动的接缝

按“不做渐进重构”（design §3“不做渐进重构”行），本路径上不引入过渡门、过渡视图或旧新两套类型：协议编排搬进 ck-translate 后，ck-server 里的 Chat 专用实现直接删除；Responses 与 Chat 共用同一个 `Attempt`、同一个选择与 attempt 循环。已检查切片 1/2 在这条路径上的类型：ck-provider 只有一个 `Credential`（`crates/ck-provider/src/credential.rs:26`），没有瘦身的副本；`Selector::upstream()`（`crates/ck-data-control/src/select.rs:237-239`）只是唯一一份 ck-quota 状态的访问器，只有测试调用（`crates/ck-server/tests/selection.rs:115`、`:210`、`:819`），不是过渡视图。因此没有需要删除的重复类型。配置里的“not part of this slice”拒绝（`crates/ck-config/src/lib.rs:347`）在成品里只拒绝真正未知的键（§8 已定第 16 条）；独立 attempt 日志行（`crates/ck-server/src/log.rs`）按“请求日志只有一套”删除（下表）。

| 位置 | 现状 | 改动 |
| --- | --- | --- |
| `crates/ck-server/src/flow.rs:112-116` `router` | 只有 `POST /v1/chat/completions` | 增加 `POST /v1/responses`、`GET`/`DELETE /v1/responses/{response_id}`、`POST /v1/responses/{response_id}/cancel` |
| `crates/ck-server/src/flow.rs:137-213` `chat_completions` | 认证、准入、读 body、`peek` 写在 Chat 处理函数内 | 抽成两个入口共用的函数；Chat 的行为与错误文本不变；认证结果同时产出 `HistoryScope`（`:158-169` 已算出 `reference` 与 session 作用域 `caller`） |
| `crates/ck-server/src/flow.rs:334-451` `serve` | Chat ingress（`:357`）、`request.input`（`:371-377`）、`session::resolve(Format::OpenAI, ..)`（`:381`）、`lcp_request(Format::OpenAI..)`（`:408`） | 由 `ck_translate::ingress` 按入口选 ingress（`:357` 的 Chat 专用调用删除）；客户端 fence 后对 Responses 调用 `responses::begin`，background 请求在选择前调用 `responses::background`；`request.input` 指向展开后的请求流（续接时）或客户端流；session/LCP 用入口格式（旧 `dispatch.rs:1018-1022@546ca49d` 传 `call.entry`） |
| `crates/ck-server/src/flow.rs:453-469` `Run` | `owned` 只有一份文档 | 增加增量文档与“已修复候选”集合；`owned` 是完整（展开后）文档 |
| `crates/ck-server/src/flow.rs:495-637` `attempts` | `Ran::{Committed, Failed, Stop, Skip}` | 增加 `Ran::Repair`：同一候选、同一实际模型上立即以 `Encoding::Repair` 再发一个 attempt，不重新选择、不计入 `request-retry` 轮次与 `max-retry-credentials`、不冷却帐号、不释放 session 绑定；每个候选至多一次 |
| `crates/ck-server/src/flow.rs:692-860` `attempt` | Chat egress（`:766`）、`control.attempt`（`:793`）、`Delivery`（`:836-843`） | 目标确定后算 `LearnKey`、`Storage` 与 `Encoding`（§3 R6′）；由 ck-translate 选线路、写出增量或完整文档；`Sent::ResendAsChat` 时在同一 attempt 内改发（§3 R7′）；增量的回显在提交前核对；客户端 egress 由 `ck_translate::egress` 选择（`:766` 的 Chat 专用构造删除）；建 `Publication`，提交时 `reserve` |
| `crates/ck-server/src/flow.rs:967-979` `rebuild` | 从请求流重建 Chat 文档 | 删除，改调 `ck_translate::rebuild`（按编码从展开流或客户端流重建） |
| `crates/ck-server/src/flow.rs:1141-1226` `Finalizer::run` | producer 结束 → 读 usage → `complete`（`:1201`）→ 打开结算门（`:1204`） | producer 结束后先 `publication.ended(done, binding)`（旧顺序），再读 usage 与结算；取得条件与绑定取自 `Echo`（§5.2）；探测的结局交给 `Learned` |
| `crates/ck-server/src/flow.rs:1227-1346` `Delivery` | 一个结算门 `gate` | 增加发布门；两个门都打开后才编码终态；Chat 路径无发布门，行为不变 |
| `crates/ck-server/src/log.rs`（79 行，`Line` `:16-24`、`settled` `:54`） | 每个 attempt 一行的独立日志 | 删除（design §3“请求日志只有一套”行）。其字段（attempt 序号、公开路由、实际目标、`charged`）连同本说明新增的编码方式（`full`、`stored`、`native`、`repair`）与实际上游路径，成为基线请求日志与 usage 记录的字段（`ck-server/src/observability/request_logging.rs`、`usage_record.rs@546ca49d`，由迁移图的观测 lane 迁入）；不写上游引用与 cooker `resp_` id。断言独立行的已有用例（`slice_chat`、`slice_route` 的日志断言）改为断言请求日志的同名字段，断言内容不减 |
| `crates/ck-data-control/src/lib.rs:82-91`、`:141-153` | `RequestContext`、`Attempt` | 如 §2.2；新增 `continuation` 模块 |
| `crates/ck-provider/src/openai_compat_exec.rs:29-50`、`:52` | 只有 `CHAT_PATH`、只认 Chat | 增加 `RESPONSES_PATH` 与 `Wire::Responses` 分支、`RelayIngress` |
| `crates/ck-provider/src/types.rs:56-65`、`:177` | `Attempt` 无线协议信息 | 如 §2.2 |
| `crates/ck-provider/src/classify.rs` | `previous_response_not_found` 只是请求错误码（`:97-106`）；404/405/501 只在 `compact_class` 里判为不支持（`:268-269`） | 新增 `reference_rejected` 与 `endpoint_absent`；旧分类不改 |
| ck-config 的配置加载（L2 迁入基线 `Config`） | 切片期的 `SETTINGS` 白名单与 “(not part of this slice)” 拒绝已由 L2 删除 | L2 在 ck-config schema 中加入 `responses.native-continuation-exclude` 与 `api-keys.{openai-compatibility,xai}[].native-continuation`；`responses.ignore-client-store-false` 保持基线读法（按文档读取，不入 schema）。L2 合并后，ck-config 的 schema 是开关的唯一权威，本说明引用它（§4） |
| `crates/ck-server/src/flow.rs` 的协议编排 | Chat 专用的 ingress、egress、`rebuild` | 移入 ck-translate 后从 ck-server 删除，不留包装或旧新两套路径 |
| `crates/cooker/tests/slice_chat/mock.rs`（189 行） | 只有 Chat mock | 不改；另写 Responses mock（§6） |
| `crates/ck-server/src/flow.rs:316-326` `Upload` 与 `:1104-1117` `Streams` | 最后一个持有者释放时一律 `finish(Terminal::Gone)`；`Gone` 即使在 `Done` 之后也会作废流（`crates/ck-stream/src/publication.rs:485-489`） | 已发布的轮 不得被丢弃：提交时请求流（续接时为展开流）以 `Done` 结束并由索引条目持有句柄（旧 `ck-server/src/inference/streams.rs:180`、`:199-205@546ca49d` 的“Commitment keeps both”）；`Publication` 填入成功时置位共享的“已保留”标记，`Upload` 与已提交 attempt 的 `Streams` 在 `Drop` 时看到它就不再 `finish(Gone)`，流按缓存规则到期或被淘汰。未发布的轮、Chat 请求、客户端自己的增量流与失败 attempt 的流仍如现在一样丢弃 |

## 3. 单个请求的数据流

切片 1 的步 1–4（取 key、分配 `RequestId`、早期准入、读 body）不变；认证结果同时得出 `HistoryScope`。切片 2 的 R1–R5（session、路由、候选、选择、实际模型）不变，只是 session/LCP 按 Responses 格式提取。下表列出 Responses 请求新增或改变的步骤。

| 步 | 动作 | owner | 来源/要点 |
| --- | --- | --- | --- |
| C1 | 客户端 fence：Responses 请求 ingress 把 body 写入请求流（客户端流），`ClientCapability` 校验 | ck-translate（选择）、ck-provider（codec）、ck-server（流） | 旧 `dispatch/exchange.rs:215-226`；取代 `crates/ck-server/src/flow.rs:357` 的 Chat 专用调用 |
| C2 | `conversation` → 400 `unsupported_parameter`；`background: true` 且缓冲 → `responses::background` 先在索引里占位（无位即 503 `Refused::Storage`），`withdraw_background` 从发往上游的文档去掉 `background`，请求交给 `TaskTracker` 上的任务、立即回答 `queued`；流式 background 照旧当作前台交付（`responses_state.rs:812-841@546ca49d`）；读 `store`（缺省为真），`ignore-client-store-false` 打开时视为真；签发 `Turn { id: ResponseId::random(), stored }` | ck-server `responses::begin` | `responses_state.rs:612-638@546ca49d`。`ResponseId` 与 `RequestId` 无关（design §10） |
| C3 | 无 `previous_response_id`：不是续接，`request.input` 指向客户端流。有：先 `previous`（超长或非 `resp_` 格式即未知），再 `Index::lookup(scope, id)`——作用域检查在任何历史读取之前；未命中（未知、另一作用域、仍在运行、失败、已删除、已过期或淘汰）一律 400 `previous_response_not_found`，不联系上游 | ck-data-control（访问与存在）、ck-server | `responses_state.rs:639-645`、`:330-346@546ca49d`；design §9“key 有效性与数据访问检查在历史、绑定和 cursor 查询之前完成” |
| C4 | 展开：新建展开流，`history::expand` 把已存轮 的请求（它本身已是展开后的完整历史）、已存响应的输出与新输入写成可信规范化记录，`read_request` 读回；错误按旧映射（读时过期 → `NotFound`；存储耗尽 → 503；`Unsupported`/`Schema` → 400 `unsupported_value`）。展开流成为本请求的 `input`（完整编码用它）；客户端流保留为 `continuation.delta`（原生编码用它），请求结束时丢弃 | ck-server（流）、ck-translate（`expand::full`）、ck-provider（`expand`） | `responses_state.rs:646-689@546ca49d`、`history/expand.rs:1-11@546ca49d`（展开结果不带 `previous_response_id`、`store: false`）。展开在选择目标之前完成，所以任何后续 attempt（包括修复）都不再依赖已存的轮是否还在（§8 P3） |
| R6′ | 目标确定后：由 `BoundTarget` 算 `LearnKey`（provider 键、凭据 id、base-url、实际上游模型）；`ck_translate::wire` 按入口、条目与 `Learned::wire_is_chat` 得出 `Wire`；目标的 `native_allowed` 为真（开关，§4）、线路能携带存储（`carries_storage`：OpenAI-compatible 的 `/responses` 与 xAI）且 key 没有 `ignores` 时 `Learned::claim` 得出 `Storage`（§5.2），否则 `Storage::Off`；`Storage::Store` 且是续接时才 `Index::native(scope, previous, key, envelope)`（再次检查作用域、条目仍在与信封相同）；`encoding(..)` 得出 `Full`、`Stored`、`Native` 或 `Repair` | ck-data-control（决定与学到的事实）、ck-translate（`wire`）、ck-provider（`carries_storage`） | design §6“原生续接绑定在目标确定后查找，不能拿上一个帐号的引用给新帐号使用”；每个 attempt 重新计算，failover 到另一帐号时自然取不到前一帐号的引用 |
| R7′ | 编码与发送：`Native` → 从客户端流重建文档，`native::prepare(引用, store = true)`，请求 egress 写出 `previous_response_id` 与只含新输入的 `input`；`Stored` → 展开文档加 `native::prepare(None, true)`；`Full`/`Repair` 且 `Wire::Responses` → 展开文档，不写 `previous_response_id`，`store` 只在客户端显式发了 `false` 时照发（§5.2）；`Wire::Chat` → 展开文档经 Chat egress（与旧服务相同）。xAI 的整形按同一 `Encoding` 保留或删除 `previous_response_id` 并写 `store`（§5.3）。`/responses` 对完整历史请求回答 404/405/501 → `Learned::remember_chat`，同一 attempt（同一序号、同一 `Completion`）改发 `/chat/completions`，不计重试、不冷却帐号（design §3“OpenAI-compatible 的 Responses 线路”行；端点不存在即未执行，没有 usage 可扣）。provenance 恢复由请求 egress 的 `admit` 做，不属于该帐号的 replay 条目不发送 | ck-translate（选择、改发）、ck-provider（codec、发送） | `crates/ck-provider/src/codec/provenance/admit.rs:47`；`ck-translate/src/responses/history.rs:1-12@546ca49d`（“`codec::provenance::admit` restores it only to that upstream account”） |
| R8′ | attempt 结果：`Native` 的回显在提交前核对（流式 `response.created`，非流式响应体），不符 → 终止该上游响应、`Learned::ignore`、按下文修复。提交（首个可交付字节）→ `Publication::reserve`。提交前失败、本 attempt 发送了 `store: true` 或引用、且 `reference_rejected` 为真 → `Index::invalidate`（`Native` 时）、`Learned::rejected`，该 attempt 不记帐号冷却、不释放 session 绑定，在同一候选、同一实际模型上以 `Repair` 发下一个 attempt（新序号、新 `Completion`）；同一请求对同一候选至多一次。`Repair` 本身的失败不再修复，按切片 2 的错误策略处理（§5.2“一次修复与重试栅栏”）。其他一切失败（超时、断连、任意 404、非 400、未发送存储或引用时的 `previous_response_not_found`）→ 切片 2 的错误策略，绑定不动。提交后不 failover、不修复 | ck-provider（标准化原因、回显）、ck-data-control（失效、冷却与决定）、ck-server（循环） | spec “Reconstruct retained history after a recognized invalid reference”与“Do not reinterpret uncertain upstream failures as cache misses”；提交点沿用 `crates/ck-server/src/flow.rs:1246` `Delivery::first` |
| R9 | 结算：不变。每个 attempt（含被拒或回显不符而丢弃的 attempt 与修复 attempt）各自由 finalizer 结算一次上游报告的 usage；改发 Chat 仍是同一个 attempt，只结算一次 | ck-server、ck-quota | slice-2-plan §3 R9、§5.2 |
| R10 | 发布：finalizer 在 producer 结束后、读 usage 之前调用 `Publication::ended(done, binding)`：`done` 且槽位已预留 → 填入条目（本请求的完整请求流、提交 attempt 的响应流、产生者帐号、展示的模型名），若本 attempt 发送了 `store: true` 且 `Echo` 满足 §5.2 的取得条件，则带上 `Binding { key, reference, envelope }`（探测时同时 `Learned::captured`；探测完成却未取得则 `Learned::empty`）；否则释放槽位。background 轮 的槽位在未发布时转为 `failed` 或 `cancelled`（照旧）。发布门打开后再读 usage、结算、打开结算门；客户端终态等两个门 | ck-server（`Publication`、门）、ck-data-control（`fill`） | `responses_state.rs:12-17`、`:433-469`、`dispatch/attempt.rs:489-497@546ca49d`；design §9“发布新的绑定只指向已确认的对应历史版本，不从半条失败响应构造可继续历史” |
| R11 | `GET`/`DELETE`/`cancel`：认证 → `HistoryScope` → `Index::resource`；未知、另一作用域、前台运行中、已过期一律 404（`not_found`）；background 轮 的 `GET` 照旧回答 `queued`/`in_progress`/`failed`/`cancelled`，完成后用 Responses egress 从两个流渲染；`cancel` 只对运行中的 background 轮 有效，对非 background 的轮 回答 400；`DELETE` 删除条目，其绑定随之消失，流按缓存规则到期；不联系上游（包括不删除上游保存的响应，design §3“续接的其余规则”行） | ck-server、ck-data-control | `responses_state.rs:272-327`、`:878-962`、`lib.rs:95-99@546ca49d`（“Local state only: an id is never looked up upstream”） |
| E | 淘汰：流存储把一小时未读或池内最久未读的流作废（`crates/ck-stream/src/limits.rs:42` 的 `cache_ttl`）。条目的 `gone` 为真后，`lookup`、`native`、`resource` 都当作不存在并移除条目，绑定随条目一起失效；索引满时 `Slots::insert` 先清除已 `gone` 的条目 | ck-stream、ck-data-control | `responses_state.rs:6-10`、`:169-176`、`:349-366@546ca49d`；design §6“历史淘汰同时使依赖它的本地重建与绑定失效” |

请求内的标识与数据引用的关系见 §5。重启后索引为空（§5.1）。

## 4. 配置

沿用旧工程 v8 YAML 键名与 546ca49d 的读法。已有的键与默认值不变。本说明涉及三个键：旧键 `responses.ignore-client-store-false`，以及 owner 要求的原生续接开关（design §3“xAI 加入原生续接与开关”行：“是用户可以在设置里为某个 provider 或者默认关闭的，然后关闭后就只能每次都传全量了”，随后选择“On by default, can be disabled”）。开关以参考扩展的 `responseCheckpointExclude` 为模型（`docs/response-checkpoints.md:35-61`：缺省与 `[]` 都允许，`["*"]` 全部排除，任何一项匹配即排除，顺序不构成例外），另加一个上游条目字段。OpenAI-compatible 的线路选择不设配置键（design §3“OpenAI-compatible 的 Responses 线路”行）。

```yaml
responses:
  ignore-client-store-false: false        # 旧键，语义不变（docs/CONFIGURATION.md@546ca49d:391-395）
  native-continuation-exclude: []         # 缺省或 [] = 全部允许；["*"] = 全局关闭
  # 例：["xai"] 关闭 xAI；["up-b/*"] 关闭条目 up-b 的全部模型；["*/model-a"] 关闭任何 provider 上的 model-a
api-keys:
  openai-compatibility:
    - name: up-a
      base-url: http://127.0.0.1:18081/v1
      native-continuation: false          # 只关闭这个条目；缺省为 true
  xai:
    - api-key: xai-...
      native-continuation: false          # 只关闭这个 xAI key 条目
```

| 键 | 类型/默认 | 语义 | 来源 |
| --- | --- | --- | --- |
| `responses.ignore-client-store-false` | bool，false | 客户端发 `store: false` 的轮 也入索引供 `previous_response_id` 续接，响应显示 `store: true`；这样的轮也算“需要保留”，可以向上游请求存储（§5.2）。旧服务另有“只在产生它的 WebSocket 上续接”的分支，属 7.5 | 旧读法 `responses_state.rs:586-597@546ca49d`：取 YAML 布尔，非布尔按 false。非布尔值以 546ca49d 服务的实际行为为准：实现时在构建好的基线服务上观测并照做，记入 verification.md（§8 已定第 17 条） |
| `responses.native-continuation-exclude` | 字符串列表，缺省（等同 `[]`） | 每一项与目标的 provider 键（OpenAI-compatible 条目名、`xai`）、实际上游模型、`provider/模型` 三者比较，任何一项匹配任何一个即对该目标关闭原生续接。比较前两侧都转小写（扩展 `{ nocase: true }`），用已迁入的 Go `matchWildcard`（`crates/ck-provider/src/registry.rs:300` `wildcard`，546ca49d `ck-core/src/registry/dynamic.rs:511-545`）：`*` 匹配任意串，字面 `"*"` 匹配一切 | 参考扩展 `docs/response-checkpoints.md:35-61`；与扩展的不同：用网关已有的 `*` 通配而不是 minimatch（不新增依赖；扩展的 `**`、花括号与字符类不支持），名字是网关的 provider 键与实际模型而不是扩展的 provider ID |
| `api-keys.openai-compatibility[].native-continuation`、`api-keys.xai[].native-continuation` | bool，true | `false` 时关闭该条目全部帐号与模型的原生续接 | design §3“xAI 加入原生续接与开关”行的“按 provider/上游条目关闭” |

关闭的效果（以下对 `native_allowed` 为假的目标成立，`native_allowed` 由 ck-provider 在候选合并时算出，§2.2）：网关不发 `store: true` 与 `previous_response_id`，每次发送完整历史；不取得绑定、不探测、不进入验证冷却；客户端显式的 `store: false` 照发（与扩展保留显式否决相同，`docs/response-checkpoints.md:109-110`）。线路选择不受开关影响：OpenAI-compatible 上的 Responses 客户端仍先试 `/responses`，404/405/501 时改发 Chat。开关只关原生续接，不影响本地续接：网关自己的历史、`previous_response_id` 的本地展开、`GET`/`DELETE` 照常。配置在运行中改变后（管理 API 迁入后），新值对之后的 attempt 生效；已有绑定在 `native_allowed` 为假时不会被使用，不必另行清除。

校验（启动时拒绝并给出字段路径，与已有的字段类型检查一致）：

- 条目级 `native-continuation`：只接受布尔与 546ca49d 读法接受的 YAML 1.1 拼写（`yes`、`on`、`N` 等）；其他值在启动时报 `api-keys.xai[0].native-continuation: must be a boolean` 一类错误（新键，没有基线读法）。`responses.ignore-client-store-false` 保持基线读法：非布尔值按 false 读取、不拒绝（`responses_state.rs:586-597@546ca49d`，L2 已在旧服务上核对）。
- `responses.native-continuation-exclude`：必须是列表，成员必须是非空字符串；`null` 等同缺省。不是列表或成员不是字符串时报 `responses.native-continuation-exclude[1]: must be a string` 一类错误。与扩展不同：扩展对格式错误的值“disable checkpoints”（`docs/response-checkpoints.md:55-56`），网关在启动时拒绝，理由是网关的配置错误应当可见，而不是静默改变上游是否保存对话。YAML 1.1 下未加引号的 `no`、`off` 成员会被读成布尔，因此按“成员不是字符串”拒绝，提示加引号。
- 未知键与 546ca49d 相同：加载时忽略（`schema::validate(.., false)`，`ck-core/src/config.rs:576@546ca49d`），只有管理 API 的 strict 写入拒绝；`responses.ignore-client-store-false` 不进 schema，管理 strict 写入照旧拒绝它（与基线相同）。

不新增流存储容量、TTL 的配置：旧服务只提供目录（`ck-server/src/inference/streams.rs:330-337@546ca49d` 只调用 `ck_stream::Config::new` 或 `from_environment`），`header_slots` 4096、`cache_ttl` 1 小时为代码默认值（`crates/ck-stream/src/limits.rs:32-45`）；淘汰的端到端用例因此在进程内通过 HTTP 驱动（§6.1 第二组，§8 P1）。验证冷却的 2/3/4/5 分钟是移植来的常量（§5.2），不做成配置；测试通过注入时钟驱动。

行为变化（相对 546ca49d，均来自 owner 2026-11-20 的决定）：

- Responses 客户端在 OpenAI-compatible 条目上先走 `{base-url}/responses`；上游没有这个端点（404/405/501）时同一 attempt 改走 `/chat/completions` 并记住（design §3“OpenAI-compatible 的 Responses 线路”行）。旧服务对这类客户端只走 Chat。
- 原生续接默认开启：需要保留的轮在 OpenAI-compatible 的 `/responses` 与 xAI 上发 `store: true`，上游因此可能保存对话。这与扩展的默认行为相同，扩展在文档里提醒“Confirm the service's retention policy”（`docs/response-checkpoints.md:9-12`）；示例配置 `docs/examples/responses.yaml` 的注释与 README 写明这一点与关闭方法。网关不删除上游保存的内容（design §3“续接的其余规则”行）。旧服务的 xAI 生成从不发 `previous_response_id`，并强制 `store: false`（`ck-exec/src/xai_shape.rs:167-169`、`xai_exec.rs:325-352@546ca49d` `required_members`）；对 xAI 设 `native-continuation-exclude: ["xai"]` 即回到旧行为（§5.3）。
- 不读、不写任何新的磁盘状态；学到的事实只在内存（§5.2）；额度 JSON 与之前相同。

## 5. 数据结构

**一轮的记录。** 一条已发布条目 `Entry<H>` 就是一轮：它持有该轮的请求流（续接时是展开后的完整历史，否则是客户端请求）与提交 attempt 的响应流，产生者帐号（provider、凭据），展示的模型名，创建它的 `HistoryScope`，以及 0..N 条原生绑定。载荷只在流里，索引不复制历史（design §5“不包含…复制的历史”）。对应旧 `Entry`（`responses_state.rs:154-167@546ca49d`），去掉 `socket`，加 `bindings`。

**轮与链。** design §9 的键 `(control_key_scope, local_history_key, revision)` 在旧实现里已经是 `(HistoryScope, ResponseId)`：每一轮发布一个新的 `ResponseId`，不原地修改旧条目；从同一轮续接两次得到两个独立条目（分支），彼此不覆盖。“一份本地历史”是从某一轮沿 `previous_response_id` 回溯的链，但链不单独存储：每一轮的请求流已包含完整历史，所以续接只需要被续接的那一个条目（`ck-server/tests/responses_state.rs:603-605@546ca49d`：“A third turn continues the second, which holds the first”）。

**绑定键与生命周期。** `Binding { key: LearnKey, reference, envelope }` 挂在它所表示的那一轮的条目上，`reference` 是上游该帐号为这一轮保存的 response id。查找键是 `(HistoryScope, ResponseId, LearnKey)`，`LearnKey` 包括 provider 键、凭据 id（帐号；同一条目的两个 key 是两个帐号）、base-url 与实际上游模型（§5.2）。绑定只在四种情况下消失：条目被删除或淘汰（绑定不独立存在，历史淘汰必然使其失效）、上游以可识别的引用失败拒绝它或回显不符（`invalidate`）、同一 key 的新取得替换它、进程退出。一轮的绑定只由产生这一轮的那个 attempt 写入（上游的 response id 只在那一次发送中产生），而且绑定只用于它所属的那一轮、不沿链回溯（design §3“续接的其余规则”行），因此单轮通常只有 0 或 1 条绑定；一份历史（链与其分支）在多个帐号上各有绑定，就是 design §9 图中的 1:N。例：T1 在 A 产生（A:a1），T2 续接 T1 却落到 B（B 收到完整历史，得 B:b2）；之后续接 T2 落到 B 时发 `b2` 加新输入，落到 A 时 A 只有表示 T1 的 `a1`，不属于 T2，发完整历史（并请求存储，A 由此取得 T3 的绑定）。`Vec<Binding>` 保留 N 条的形状，供以后的 provider 为同一轮写入多条。

**编码与展示的 id。** 客户端只看到 cooker 的 `resp_` id（egress 的展示参数覆盖上游 id，旧 `streams/protocol.rs:29-40@546ca49d`）；上游引用只出现在绑定与发往同一帐号的请求里，不写日志、不进入客户端响应。

**标识与数据引用的关系。** design §10 要求各类 ID 不混用：

| 标识 | 类型 | 范围与生命周期 | 与其他标识的关系 |
| --- | --- | --- | --- |
| `RequestId` | u64，回绕，容量 65536（design §3 2026-11-19） | 一个下游请求，最后一个持有者释放时归还 | 不是历史键，不出现在索引里；已发布的条目不持有它，所以保留历史不占用在途请求容量 |
| attempt 序号 | u32，从 1 | 同一 `RequestId` 下每次上游发送加一，修复也是一次发送；改发 Chat 不加一（同一 attempt） | 每个 attempt 一个 `Completion`、一个输出 `DataRef`、一个 `Encoding` |
| `ResponseId` | 128 位随机，对外 `resp_` + 32 hex | 一轮开始时签发；发布后是这一轮的键，流失效、删除或重启时消失 | failover、修复不改变它；不是访问凭据，访问仍验 `HistoryScope` |
| 流 id | ck-stream 的内部 id | 流存储的缓存规则 | `DataRef.source`；对客户端不可见（流续传属 7.4 其余部分） |
| 原生引用 | 上游字符串，原样保存（design §10“外部协议要求的字符串 ID…保留其语义”） | 绑定的生命周期 | 只属于一个 `LearnKey` 上的一轮 |
| `HistoryScope` | 控制 key 的 `ref`、旧 key 值与来源、或开放 | 配置生命周期 | 不是身份；控制 key 按 `ref`、旧 `api-keys` 按 key 值加来源头、开放访问共用一个（design §3“续接的其余规则”行） |

一个续接请求里的 `DataRef`（`crates/ck-data-control/src/lib.rs:94-127`，`Purpose::History` 已定义但尚未使用）：

```text
RequestContext (RequestId r)
  input        = DataRef{Document, Input, source = 展开流}        # 完整编码、发布的请求流
  continuation = Continuation {
      previous: ResponseId,                                          # 被续接的那一轮
      history:  [DataRef{Document, History, 已存请求流}, DataRef{Document, History, 已存响应流}],
                                                                     # 只在 C4 展开时读，之后不再使用
      delta:    DataRef{Document, Input, source = 客户端流},         # 原生编码的来源，请求结束时丢弃
      repaired: 已修复过的候选集合 }
  turn         = Turn { id: ResponseId n, stored }
  |
  +--> Attempt #1 (r, 1, BoundTarget A, encoding Native{a1}) --> output DataRef #1
  |      上游以 previous_response_not_found 拒绝 a1（未提交）
  |      -> Index::invalidate(previous, A, a1); Learned::rejected(A)   # A 进入 2 分钟冷却
  +--> Attempt #2 (r, 2, BoundTarget A, encoding Repair)     --> output DataRef #2  提交
         finalizer: Publication::ended(done, None)            # 修复不带 store，不取得
         -> Index::fill(n, Entry{request = input 的流, response = output #2 的流, bindings = []})
```

每个 attempt 仍是切片 2 的形状：同一 `RequestHold` 的另一个持有者、自己的 `Completion`，首个可交付字节之后不再有新的 attempt。

### 5.1 持久化与重启

与基线相同：历史、索引与绑定都不跨重启。

- 索引是进程内的 `Mutex<Option<Slots>>`（`responses_state.rs:100-110@546ca49d`），没有保存与恢复路径。
- 载荷在流存储里：池文件以 `O_TMPFILE` 打开，或创建后立即 `unlinkat`（`ck-stream/src/pool/os.rs:89`、`:139@546ca49d`；cooker-next 的 ck-stream 整体来自同一基线，`crates/ck-stream/src/pool/os.rs:90`、`:134-147`），进程退出后不可重新打开。
- design §11 的存储表：“续接绑定/会话索引 | 有界内存元数据 | 生命周期依赖其历史数据；不擅自承诺重启续接”。
- 因此重启后续接任何旧 id 都得到 400 `previous_response_not_found`，`GET`/`DELETE` 得到 404，不联系上游；上游仍保存的响应不再被引用（§6.1 `history_does_not_survive_restart`）。上游保存的内容由上游自己的保留期决定，网关不代为删除（design §3“续接的其余规则”行）。
- §5.2 学到的事实（`wire = Chat`、验证冷却、`ignores`）同样不保存：扩展明确“No background probes or persisted cooldown”（`docs/response-checkpoints.md:120`）。重启后第一次请求重新从 `/responses` 与 `store: true` 开始。
- 内存上界：条目数不超过 `header_slots`（4096）；每个条目只有两个句柄与少量字符串，绑定通常不超过一条。展开本身的代价（每次续接把完整历史重写进一个新流）与旧服务相同；原生编码下展开仍要做，因为发布的条目必须持有完整历史供以后换帐号时使用（§8 P3）。

### 5.2 原生续接的探测、学到的事实与验证冷却

规则来自 owner 指定的参考实现 `~/Code/ai/openai-api-pi-extension`（下称“扩展”，只读），按其文档、源码与测试移植；只在网关与单用户客户端不同的地方改动，并逐条写明原因。未加前缀的 `docs/`、`src/`、`tests/` 路径都指扩展。

**基线与能力表。** 546ca49d 没有原生续接能力表，也没有任何生成路径向上游发送 `previous_response_id`（§1）。本说明也不建立按主机、按模型的静态表。“provider 能力”只是适配器的线协议事实（`carries_storage`，§2.2）：这条线路能否携带 `store` 与 `previous_response_id`。Chat 线协议不能；OpenAI-compatible 的 `/responses` 与 xAI 的 Responses 生成能（design §3“xAI 加入原生续接与开关”行）；Codex 不参与（同一行：“Codex 保持 `store: false` 与完整历史”；其后端也强制 `store: false`，`ck-exec/src/codex_upload.rs:17@546ca49d`）。是否真的支持只由运行时信号决定；配置可以关闭（§4）。

**学到的事实与它们的 key。** 全部按 `LearnKey = (provider, 帐号, 端点, 实际模型)` 分区：

| 事实 | 何时写入 | 作用 |
| --- | --- | --- |
| `wire = Chat` | `/responses` 对完整历史请求回答 404/405/501 | 以后的 Responses 客户端直接走 `/chat/completions`（design §3“OpenAI-compatible 的 Responses 线路”行） |
| 验证冷却 `{retry_at, cooldown, next_cooldown, probing}` | 可识别的引用失败、失败或无所获的探测 | 冷却期内只发完整历史且不带 `store`（扩展 `src/responses-websocket-fetch.ts:109-117`） |
| `ignores` | 增量请求的响应没有回显所发的 `previous_response_id` | 该 key 不再发送增量（见下文“确认”） |

绑定本身（某一轮在某个 `LearnKey` 上的上游 response id）挂在该轮的索引条目上（§5），不在这张表里。

**位置。** 这张表放在 ck-data-control 的续接模块（`continuation::Learned`），不放在 ck-quota 的上游凭据状态。design §4 把“续接与重建”划给 ck-data-control（design.md:138），把“配额窗口、观察值、冷却/可用性和并发限制”划给 ck-quota（design.md:308）；后者是准入与选择的输入。这里的事实只决定“目标已选定后如何编码”，不影响选择：旧 owner 裁定 `previous_response_id` 从不跳过候选（`docs/OPEN-QUESTIONS.md:64@546ca49d`），design §3“续接的其余规则”行也定了重建不冷却帐号。验证冷却因此与 ck-quota 的帐号冷却是两回事，互不推进（扩展的 checkpoint 与 transport 冷却也各自独立，`docs/response-checkpoints.md:119-120`）。ck-provider 只接收每个 attempt 的编码决定（`Attempt` 新增字段，§2.2），不持有学到的状态。

**生命周期。** 只在进程内存，不保存、不跨重启（扩展：“No background probes or persisted cooldown”，`docs/response-checkpoints.md:120`）。条目数不超过配置里的帐号与实际模型的组合数；冷却到期且探测取得引用后删除该条目（扩展 `src/responses-websocket-fetch.ts:1058-1061`）。`wire = Chat` 与 `ignores` 保持到进程结束。不做后台探测。

**何时请求存储。** 在能携带存储的线路上，一个完整历史请求在四个条件同时成立时写 `store: true`：目标的 `native_allowed` 为真（开关，§4）；本轮会被保留（design §3“续接的其余规则”行；HTTP 上客户端 `store: false` 的轮不保留，除非打开 `ignore-client-store-false`）；`LearnKey` 没有 `ignores`；不在冷却期内，或本请求拿到了唯一的探测权。这对应扩展的默认模式 `always`（`docs/response-checkpoints.md:24`）：对合格端点直接请求存储，靠冷却限制猜错的代价（`:70-71`）。扩展的排除列表 `responseCheckpointExclude` 按 §4 移植为 `responses.native-continuation-exclude`；`auto`/`declared` 模式与 `compat.supportsResponseCheckpoints` 声明不移植：owner 定的是“默认开启，可关闭”，没有“只对声明过的端点开启”这一档（design §3“xAI 加入原生续接与开关”行）。客户端自己的 `store: true` 不原样转发：本地续接的语义由网关持有（`responses_state.rs:1-4@546ca49d`）。不请求存储时（开关关闭、冷却期内、修复、本轮不保留），OpenAI-compatible 不写 `store`、客户端显式的 `store: false` 照发（与扩展保留显式否决相同，`docs/response-checkpoints.md:109-110`、`:247-248`）；xAI 照旧强制 `store: false`（§5.3）。

**取得（可能支持）。** 只从一个有效的已存储响应取得绑定：本 attempt 发送了 `store: true` 且是完整历史；上游响应 `status` 为 `completed`、没有 `error` 与 `incomplete_details`、`id` 非空；响应里 `store` 为 `true`。上游回 `store: false` 或不回 `store` 都不取得。移植自 `src/response-checkpoints.ts:189-190`（`captureCheckpoint` 要求 `completed`、`stored`、`fullHistory`）、`:293-307`（`responseEventOutput`）与 `src/responses-websocket-fetch.ts:1064-1066`（`sentStore === true && completed?.store === true`）；文档原文“server `store: false` prevents capture”（`docs/response-checkpoints.md:94-95`）。本轮已发布时把 `(LearnKey, 上游 id)` 加进该轮的绑定；未发布（失败、取消）时丢弃。

**确认（支持）。** 取得只说明“可能支持”：一个保存了响应却忽略 `previous_response_id` 的上游会让增量请求丢失上下文。owner 把“上游传回 previous_response_id”定为支持的信号（design §3“原生续接的启用方式”行），并选择非流式请求也直接尝试增量（design §3“非流式请求也探测”行）。因此每个增量请求都核对回显：流式核对 `response.created` 里的 `response.previous_response_id`，它在任何可交付字节之前到达；非流式在把响应交给客户端之前核对响应体的同名字段（非流式响应在完整收到前不提交，`crates/ck-server/src/flow.rs:1246-1252` `Delivery::first`：“A buffered body commits at its `done`, after the debit”）。回显缺失或不等于所发的引用时：不提交、丢弃该上游响应（流式在 `response.created` 处终止），给 `LearnKey` 记 `ignores`，然后按下文的修复规则用完整历史重新生成一次。扩展没有回显核对（它只对接已知的 OpenAI 式服务），这一步来自 owner 的信号定义；`ignores` 对整个 key 在进程内永久生效，对应扩展对被拒续接作用域的处理“Further requests on that scope keep full input instead of repeating the same rejected-anchor class every turn”（`src/responses-websocket-fetch.ts:104-108`）。

确认的代价（owner 已接受，design §3“非流式请求也探测”行）：流式在 `response.created` 处终止，上游若报告 usage 则按报告扣减，否则按乐观规则扣零（design.md:314）。非流式要等整个生成结束才能核对：被丢弃的生成按上游报告的 usage 扣减一次（每个 attempt 至多扣一次，重新生成是另一个 attempt），客户端的延迟约为两次生成。由于 `ignores` 在进程内永久生效，这一代价每个 `LearnKey`（帐号加模型，含 provider 与端点）在每个进程里至多发生一次，之后该 key 只发完整历史。

**可识别的引用失败。** 从 `src/responses-websocket-fetch.ts:289-334` 复制到 ck-provider 的标准化原因“引用被拒”：先过栅栏——任何位置的 status 不是 400、type 不是 `invalid_request_error`、多个不一致的 code 或 param，都不算；然后 `unsupported_parameter`/`unknown_parameter` 且 param 为 `store` 或 `previous_response_id`、code 为 `previous_response_not_found`、或无 code 但确有 400/invalid-request 且消息匹配 `REFERENCE_UNAVAILABLE`（如 Sub2API 的 “previous_response_id is not available”）或“`store`/`previous_response_id` + 拒绝措辞”。它只在本 attempt 确实发送了 `store: true` 或引用时生效；否则保留已有分类（`crates/ck-provider/src/classify.rs:97-106` 的 `REQUEST_FAULT_CODES` 已含该码；基线 Codex 的识别在 `ck-exec/src/codex_response.rs:83-88@546ca49d`）。拒绝 `store` 的完整历史请求同样触发修复与冷却，只是没有绑定可废。

**一次修复与重试栅栏。** 可识别的引用失败或回显不符发生在提交之前时：废弃本轮在该 `LearnKey` 上的绑定，在同一候选上发一次完整历史、不带 `store` 与 `previous_response_id` 的修复（`docs/response-checkpoints.md:102-104`）。修复是新的 attempt（design §5 每次上游发送建立 AttemptContext），但不计重试、不冷却帐号、不释放 session 绑定（design §3“续接的其余规则”行）。失败的修复不再触发修复、增量或同候选重发（“A failed repair cannot trigger another provider-local retry”，`docs/response-checkpoints.md:229-230`；测试 `tests/cross-connection-continuation.test.ts:316`）。与扩展不同的一点：扩展只有一个端点，网关有 failover。修复本身是普通的完整历史请求，它在提交前的失败按切片 2 的既有错误策略分类，可以转到下一个候选（下一个候选自己查自己的绑定）；否则一次引用失败会让没有引用也会失败切换的请求失去 failover，违反完整兼容。提交之后不修复。非信号的拒绝（401、429、500、其他 code）不修复、不开冷却（`tests/checkpoint-cooldown.test.ts:303`、`:419`）。

**验证冷却。** 从 `src/responses-websocket-fetch.ts:26-29`、`:558-585`、`:1056-1062` 与 `docs/response-checkpoints.md:100-120` 移植：

- 第一次引用失败开启 2 分钟冷却；冷却期内该 `LearnKey` 的请求发完整历史且不带 `store`。
- 到期后只有一个真实请求拿到探测权，以 `store: true` 与完整历史发送；重叠的请求仍不带存储（`tests/checkpoint-cooldown.test.ts:147`、`:245`）。
- 已发送的探测失败时冷却按 3、4、最多 5 分钟递增（`:582`：`min(cooldown + 60s, 5min)`）；一次拒绝与它失败的修复算一次逻辑探测，只续期不重复递增（`:577-583`）。
- 完成但没有取得绑定的探测也续期（`:1062`；`tests/checkpoint-cooldown.test.ts:519`）；非信号的探测失败只续期不重发（`:326`）。
- 只有探测自己取得有效绑定才清除冷却并把递增复位到 2 分钟（`:1058-1061`）。
- 中止或未发送的探测只释放探测权，不续期（`tests/checkpoint-cooldown.test.ts:489`）。
- 冷却按帐号分区（`tests/checkpoint-cooldown.test.ts:542`）。

探测与 `ignores` 的关系：已记 `ignores` 的 key 不再请求存储，因此也不再探测；否则忽略引用的上游每次探测都会取得，下一个增量又要付一次确认代价。

**身份映射。** 扩展的冷却 key 是 `baseUrl \0 sessionId` 加上生效请求头的 SHA-256（`src/responses-websocket-fetch.ts:119-121`、`:526-541`），引用作用域哈希另含请求 URL、协议与 Authorization（`:336-348`）。对应到 `LearnKey`：

| 扩展 | 本计划 | 不同之处与原因 |
| --- | --- | --- |
| `baseUrl` + 请求 URL | `provider` + 端点（base URL 与实际路径 `/responses`） | 相同 |
| 生效请求头（含 Authorization） | 帐号 | 扩展允许用户按模型或请求覆盖请求头，只能哈希实际发出的头；网关向上游发送的凭据只由配置里的帐号决定，帐号即上游身份 |
| `sessionId` | 无 | 扩展是单用户客户端，session 就是一条对话与一条 socket；网关里上游支持与否是帐号与主机的属性，按客户端 session 分区会让每个客户端各自探测并各付代价；且 key 只用于数据控制，身份是外置监控的事 |
| 无（冷却不按模型） | 实际模型 | owner 要求能力不跨模型共享；一个兼容端点背后不同模型可能由不同后端服务 |

请求信封按扩展移植：绑定记录取得时请求信封的哈希（除 `input`、`previous_response_id`、`stream`、`type` 外的全部参数，`src/response-checkpoints.ts:97-111`），续接时信封不同就发完整历史（`docs/response-checkpoints.md:163-167`）。前缀哈希不移植：网关的绑定只用于它所属的那一轮（design §3“续接的其余规则”行），前缀就是该轮已发布、不可改写的历史，不存在扩展那种“本地历史被编辑”的情况。增量请求是同一信封、`previous_response_id` 加只有新输入（`src/response-checkpoints.ts:376`）。

### 5.3 xAI 的原生续接

owner 定了 xAI 与 OpenAI-compatible 的 `/responses` 一样参与自动探测，取得、确认、修复与验证冷却的规则完全相同（§5.2），只在本轮需要保留时发 `store: true`（design §3“xAI 加入原生续接与开关”行）。xAI provider 本身由迁移图的 xAI lane 迁入；本节规定它迁入时各基线路径在原生续接**生效**（目标 `native_allowed` 为真，且本 attempt 的 `Encoding` 是 `Stored` 或 `Native`）与**不生效**（开关关闭，或 `Encoding` 是 `Full`/`Repair`）时的行为。不生效时与 546ca49d 逐字节相同，因此 `native-continuation-exclude: ["xai"]` 就是旧行为。

旧 owner 曾裁定“Responses state ends at cooker”（`docs/OPEN-QUESTIONS.md:64@546ca49d`，Settled 54），并去掉了 Go 版 xAI WS 的 transcript/id 表（`docs/STREAM-GOLDEN-CHANGES.md:16@546ca49d`）。owner 2026-11-20 的决定改变了前一条在 xAI HTTP 生成上的结论；这是有意的行为变化，记入 verification.md。

| 基线路径@546ca49d | 现在做什么 | 原生续接生效时 | 不生效时 |
| --- | --- | --- | --- |
| `ck-exec/src/xai_shape.rs:137-172` `shape`，其中 `:167-169` 删除 `previous_response_id`、`prompt_cache_retention`、`stream_options` | 生成请求的整形 | `Native`：保留 ck-translate 写入的 `previous_response_id`（只在这一种编码下存在）；`prompt_cache_retention`、`stream_options` 照旧删除。`Stored`：没有 `previous_response_id`，与旧相同 | 照旧删除（请求里本来也不会有：展开后的完整历史不带 `previous_response_id`，`ck-translate/src/responses/history/expand.rs:6-7@546ca49d`） |
| `ck-exec/src/xai_exec.rs:325-352` `required_members`：`store` 不是 `false` 时强制写 `false`，补 `parallel_tool_calls`，请求加密 reasoning（`include`） | 关闭上游存储，为 replay 取得加密 reasoning | `Stored`/`Native`：写 `store: true`；`parallel_tool_calls` 与 `include` 照旧 | 照旧强制 `store: false`（`Full`、`Repair` 与开关关闭都是这条路径） |
| `ck-exec/src/xai_replay.rs:48-62` `scope` 与 replay 插入（`:1-8` 模块说明：把缓存的 reasoning、助手消息与工具调用插回缺少它们的下一轮输入） | 让不保存服务端状态的客户端也能把加密 reasoning 带回下一轮 | `Native`：不插入。上游已持有被引用那一轮的全部输出，增量 `input` 只有新输入；再插入会与上游状态重复。这与旧代码对“延续上游状态的下游 WS 轮”不做 replay 的规则同理（`:54-56`）。`Stored`：完整历史，照旧插入 | 照旧插入 |
| `ck-exec/src/xai_ws.rs:1-20`：下游 Responses WS 的一轮在上游 WS 上发 `response.create`，帧是 HTTP 生成会发的同一个 upload（不带 `previous_response_id`、`store: false`），连接不保存 transcript 与 response id 表 | 上游 WS 轮（任务 7.5） | 不参与：WS 轮的编码恒为 `Full`，帧与旧相同。理由：旧设计有意让 socket 不持有 id 表（`xai_ws.rs:5-8`），WS 上的原生续接需要另一套按 socket 的绑定，不在 owner 这次的决定里；见 §8 待确认 O5 | 与旧相同 |
| `ck-exec/src/xai.rs:502-530` `compact_request`、`xai_exec.rs:147-160` `compact`、`xai_shape.rs:199-211` `compact_body`：读请求里的 `previous_response_id`（`xai.rs:522`、`xai_exec.rs:154`）并原样写入 `/responses/compact` 的 body | 原生 compact（不属本说明，随 compact 所属 lane） | 不变 | 不变。这里转发的是请求自身携带的字段，不是网关的绑定；开关只约束网关自己发起的 `store: true` 与 `previous_response_id`，不改写这条既有路径 |

xAI 的 `LearnKey` 是 `(xai, 凭据 id, base-url, 实际模型)`，与 OpenAI-compatible 相同的分区规则（§5.2“身份映射”）。xAI 拒绝未知引用的形状以 §5.2 的四种信号识别；xAI 是否回显 `previous_response_id` 与 `store` 由运行时确认，不预设。端到端用 xAI mock 验证（§6.1 xAI 组），不访问真实 xAI。

## 6. 测试计划

### 6.1 端到端测试

网络只用本地 mock，不测真实 provider。§9 列为新增行为的用例（原生续接的探测、确认、修复、冷却、开关、OpenAI-compatible 线路与 xAI 原生路径）先在没有该行为的代码上证明失败、实现后通过；其余用例验证直接迁移的基线行为，以通过为准。两组用例：

- **子进程组** `crates/cooker/tests/responses.rs`：服务作为子进程运行，只经 HTTP、日志与文件观察（沿用已有的 `slice_chat/service.rs` 与 `http.rs`）。新 mock `crates/cooker/tests/responses/mock.rs` 是一个 OpenAI-compatible 主机，同时服务 `POST {base}/responses` 与 `POST {base}/chat/completions`，记录路径、鉴权与 body。默认行为照 OpenAI Responses：对 `store: true` 的请求签发可区分的 id（`resp_up-a_1`、`resp_up-b_1`…）、记住它并在响应里回显 `store: true`；对带 `previous_response_id` 的请求在 `response.created` 与最终响应里回显它；收到不认识的引用时回答 400 `{"error":{"message":"Previous response with id '…' not found.","type":"invalid_request_error","param":"previous_response_id","code":"previous_response_not_found"}}`。可按脚本切换为：`/responses` 回答 404/405/501（只有 Chat 的主机）；回显 `store: false` 或不回显 `store`；保存但忽略引用（不回显 `previous_response_id`，按完整输入之外的内容作答）；以扩展的另外三种信号拒绝（无 code 的 “previous_response_id is not available”、`unsupported_parameter`/`param: store`、`unknown_parameter`/`param: previous_response_id`）；忘记某个 id、推迟响应头、回答任意状态与 body、在内容后发错误事件、返回带 `encrypted_content` 的 reasoning 项与指定 usage。除非另有说明，配置有三个 OpenAI-compatible 条目：`up-a`（mock A，实际模型 `model-a`）、`up-b`（mock B，`model-b`）、`up-c`（mock C，`/responses` 回答 404，即只有 Chat，`model-c`），公开名都是 `fast`，`routing.providers.order: [up-a, up-b, up-c]`；控制 key `k1`（ref `r1`）与 `k2`（ref `r2`），余额各 1000。缺省不写原生续接的开关（即开启，§4）。xAI 组另配一个 `api-keys.xai` 条目，`base-url` 指向同一 mock 的第四个实例 X（xAI 的 `base_url` 属性与基线 `crates/ck-exec/tests/exec_xai.rs:68-79@546ca49d` 的做法相同），实际模型 `grok-x`，公开名 `grok`；X 照 xAI Responses 的形状回答，脚本开关与上相同。
- **进程内 HTTP 组** `crates/ck-server/tests/responses_retention.rs`：淘汰、过期、发布中途的取消与删除、验证冷却的时间推进无法在子进程里按真实时间或默认容量驱动（`header_slots` 4096、`cache_ttl` 1 小时为代码默认值，`crates/ck-stream/src/limits.rs:32-45`，且没有配置项，§4）。这一组用 `Store::with_clock`（`crates/ck-stream/src/cache.rs:334`）打开 `header_slots = 4` 的流存储与 `ManualClock`，交给 `Server::new`（`crates/ck-server/src/flow.rs:89`），`Learned` 用同一时钟；在本机端口上监听 `router()`，经真实 HTTP 请求与同一个 mock 交互。缝仍是 HTTP，只有流存储参数、时钟与基线已有的 `Hold` 钩子（`ck-server/src/testing.rs:561-591@546ca49d`，`testing` feature）由测试注入（与旧 `tests/responses_state.rs:333` `fixture`、`:852`、`:886`、`:1036` 的做法相同）。

新增行为用例的失败输出记入 verification.md（例如 `/v1/responses` 未注册时 axum 返回 404，或 Responses 客户端只到 `/chat/completions`）。

基本一轮与发布：

| 用例 | 断言 |
| --- | --- |
| `responses_turn_shows_one_cooker_id` | 流式与非流式各一次：响应的 `id` 是 `resp_` 加 32 位小写十六进制，`store: true`；mock A 收到的是 `/v1/responses`、完整输入与 `store: true`，客户端从不看到 `resp_up-a_*`；mock 收到自己的上游 key，从不收到 `k1` |
| `one_response_id_across_failover` | A 返回 429：同一请求提交前换到 B 并成功；客户端看到的 id 与日志里该请求的 id 一致且只有一个；之后续接它得到完整语义（对应旧 `tests/responses_state.rs:579`） |
| `a_completed_turn_is_continuable_at_once` | 连续 50 次：读完客户端终态（`response.completed` 事件或 JSON body）后立即续接，从未得到 `previous_response_not_found`（发布屏障：客户端终态等发布决定，旧 `responses_state.rs:12-17`） |
| `client_disconnect_still_publishes` | 客户端读到第一个事件后断开，mock 随后正常结束：1 秒内 `GET /v1/responses/{id}` 得到 200，续接成功；日志显示该 attempt 照常结算 |
| `a_failed_turn_is_not_published` | mock 在内容后发错误事件：客户端以错误结束；续接该 id 得到 400 `previous_response_not_found`，`GET` 得到 404；A 不因这一轮取得绑定 |
| `conversation_is_refused` | 带 `conversation`：400 `unsupported_parameter`、`param: conversation`，与旧 `Refused::Conversation` 逐字节相同；三个 mock 都未收到请求 |
| `store_false_is_not_continuable_over_http` | `store: false` 的一轮：响应显示 `store: false`；续接它得到 400 `previous_response_not_found`；A 收到的请求 `store` 为 false（显式否决照发），没有取得绑定 |
| `ignore_client_store_false_stores_the_turn` | 配置 `responses.ignore-client-store-false: true`：同样的请求显示 `store: true` 并可续接；A 收到 `store: true` |
| `streaming_initial_error_is_sanitized` | 三个目标都返回带敏感字段（如 `api_key`）的 500：流式请求得到的错误文本经 `sanitize_error_text` 处理，不含该值（旧 `openai.rs:271-282`） |
| `chat_requests_are_unchanged` | 同一配置下 `POST /v1/chat/completions` 照常服务且只到 `/chat/completions`，从不访问 `/responses`；`slice_chat` 24 个、`slice_route` 39 个用例另行全部通过 |

background 与 cancel（对应旧 `tests/responses_state.rs:1036` 的表；需要 `Hold` 的两行在进程内组）：

| 用例 | 断言 |
| --- | --- |
| `background_turn_answers_queued_and_shows_its_outcome` | 表驱动，非流式 `background: true`：立即得到 `status: queued`、`background: true`，此时 A 尚未回答；`GET` 依次看到 `in_progress` 与终态。行：正常完成 → `completed` 且可续接；内容后出错 → `failed`（`error.code: server_error`、`message: Response failed`）且续接得到 400 not found；运行中 `POST …/cancel` → `cancelled`；运行中 `DELETE` → 删除对象，之后 `GET` 404；客户端读到 `queued` 后立即关闭连接 → 任务照常完成并 `completed` |
| `background_is_never_refused_by_policy` | 连续 3 个 background 请求都得到 `queued`；只有索引无位时得到旧服务的 503 `Refused::Storage`（进程内组，`header_slots = 4`） |
| `a_foreground_turn_cannot_be_cancelled` | 对已完成的前台轮 `POST …/cancel`：400 `Only a background response can be cancelled.`，与旧 `answer` 逐字节相同 |
| `another_scope_cannot_poll_or_cancel_a_background_turn` | `k2` 的 `GET`、`cancel`、`DELETE` 都得到 `The response was not found.` 的 404；`k1` 之后仍看到原状态 |
| `streamed_background_is_delivered_live` | 流式 `background: true`：照旧当作前台流式交付（`responses_state.rs:836-841@546ca49d`），发布后可续接 |
| `background_upstream_never_sees_the_background_field` | A 收到的 body 不含 `background`（`withdraw_background`） |

OpenAI-compatible 线路（design §3“OpenAI-compatible 的 Responses 线路”行）：

| 用例 | 断言 |
| --- | --- |
| `missing_responses_endpoint_falls_back_to_chat_in_the_same_attempt` | 表驱动 404、405、501，`order: [up-c]`、`request-retry: 0`：C 先收到 `/responses`、再收到 `/chat/completions`，客户端 200；日志只有一个 attempt（同一序号），路径 `/chat/completions`；usage 只结算一次；帐号没有冷却（之后立即可选） |
| `chat_is_remembered_per_account_and_model` | 接上例：同一 key、同一实际模型的下一个 Responses 请求只到 `/chat/completions`；`up-c` 第二个 key 或经另一个别名的实际模型 `model-c2` 的请求仍先试 `/responses` |
| `other_failures_do_not_fall_back_to_chat` | `/responses` 回答 400（非引用信号）、500、429：按切片 2 的错误策略处理，C 从未收到 `/chat/completions` |
| `chat_target_receives_full_history_and_no_reference` | `order: [up-c]`：T1 后续接 T1，C 收到 `/chat/completions`，messages 为 `user hi`、`assistant hello`、`user more`，body 中没有 `previous_response_id`（旧 `tests/responses_state.rs:597-600`）；第三轮续接第二轮时含 5 条消息 |

原生续接的探测（§5.2）：

| 用例 | 断言 |
| --- | --- |
| `same_account_and_model_reuse_the_native_reference` | 流式与非流式各一行（非流式也直接尝试增量，design §3“非流式请求也探测”行）：T1 在 A（A 收到完整输入与 `store: true`，回显 `store: true`，签发 `resp_up-a_1`）；续接 T1 仍到 A：A 收到 `previous_response_id: resp_up-a_1`、只有新的 `user more` 与 `store: true`；日志 attempt 依次 `encoding=stored`、`encoding=native` |
| `never_a_delta_before_a_capture` | 新进程的第一个续接请求（T1 在 A 未取得绑定的情形：A 对 T1 回显 `store: false`）：续接 T1 时 A 收到完整历史、`store: true`，没有 `previous_response_id`；整个用例中任何 mock 收到的第一个带引用的请求之前，同一 key 一定有一个已回显 `store: true` 的完整历史响应 |
| `capture_needs_a_stored_completed_response` | 表驱动：A 回显 `store: false`；A 不回显 `store`；A 的响应 `status: incomplete`；A 在内容后出错：每行之后续接都发完整历史，A 从未收到 `previous_response_id`（`src/response-checkpoints.ts:189-190`、`:293-307`） |
| `a_target_that_ignores_the_reference_is_never_supporting` | 流式与非流式各一行：mock A 保存并回显 `store: true`，但忽略引用、不回显 `previous_response_id`。续接 T1：A 收到带 `a1` 的增量后，网关在提交前终止它，紧接着在 A 上发一次完整历史、不带 `store` 的修复；客户端只看到修复的输出、一个 cooker id；之后对 A 的所有续接都是完整历史且不带 `store`，A 再也收不到 `previous_response_id`；非流式行的余额同时扣掉被丢弃 attempt 报告的 usage（§5.2“确认的代价”，design §3“非流式请求也探测”行）；同一进程内再次续接到 A 不会再付这一代价 |
| `capability_is_not_shared_across_accounts_or_models` | `up-a` 两个 key（`strategy: round-robin`、`session-affinity: false`，`order: [up-a]`）与另一个别名 `fast2` → `model-a2`：key1 在 `model-a` 上取得并使用增量后，key2 与 `model-a2` 的第一次续接仍是完整历史、`store: true`；key1 被拒进入冷却时，key2 与 `model-a2` 照常请求存储 |
| `target_switch_never_sends_another_accounts_reference` | T1 在 A；A 之后返回 429：续接 T1 的请求换到 B，B 收到完整历史、`store: true`、没有 `previous_response_id`；B 在整个用例中从未收到任何 `resp_up-a_*` 字样；日志 attempt 1 在 A（`native`，被 429 拒绝）、attempt 2 在 B（`stored`） |
| `continuing_an_older_turn_sends_full_history` | T1 在 A（`a1`）；A 冷却期间 T2 续接 T1 到 B（完整，得 `b2`）；A 恢复后，T3 续接 T2 到 A：A 只有表示 T1 的 `a1`，不属于 T2，收到完整历史（含 T1、T2 两轮）、无引用（design §3“续接的其余规则”行：不沿链回溯） |
| `branches_keep_their_own_bindings` | T1 在 A；T2a、T2b 都续接 T1，都以 `a1` 原生发送并得到 `a2a`、`a2b`；T3 续接 T2a 发送 `a2a`，T3′ 续接 T2b 发送 `a2b`；两分支互不覆盖 |
| `a_changed_envelope_sends_full_history` | T1 在 A；续接 T1 时改了 `instructions`：A 收到完整历史、`store: true`、无引用（`docs/response-checkpoints.md:163-167`） |
| `foreign_reasoning_is_withheld_after_target_switch` | A 在 T1 返回带 `encrypted_content` 的 reasoning 项；A 返回 429 后续接 T1 到 B：B 收到的完整历史含文本但不含 A 的 `encrypted_content`；日志恰有一条 “reasoning from another account withheld”（对应旧 `tests/responses_state.rs:790-850`）；A 恢复后 T1 的另一分支续接到 A 时仍以 `a1` 原生发送 |

原生续接开关（§4；design §3“xAI 加入原生续接与开关”行）：

| 用例 | 断言 |
| --- | --- |
| `native_continuation_is_on_by_default` | 不写任何开关：T1 在 A 发 `store: true`，续接 T1 以 `previous_response_id` 增量发送（与 `same_account_and_model_reuse_the_native_reference` 同一配置，单独命名以固定“缺省即开启”） |
| `excluding_everything_sends_full_history` | `responses.native-continuation-exclude: ["*"]`：A、B、X 收到的所有请求都没有 `previous_response_id`；OpenAI-compatible 的请求没有 `store` 字段（客户端显式 `store: false` 时照发 false），X 收到 `store: false`；续接仍由网关本地展开并成功；C 照旧先试 `/responses` 再改发 Chat（线路不受开关影响）；进程内组另断言 `Learned` 没有任何条目 |
| `excluding_one_provider_or_model` | 表驱动：`["up-a"]` → A 完整历史、无 `store`，B 照常原生；`["*/model-b"]` → B 关闭、A 照常；`["UP-A"]` → 与 `["up-a"]` 相同（不区分大小写）；`["xai"]` → X 收到的与旧服务相同（`store: false`、无引用）；`[]` 与缺省 → 全部开启 |
| `an_upstream_entry_can_turn_it_off` | `up-a` 条目写 `native-continuation: false`、`up-b` 不写：A 关闭、B 开启；`api-keys.xai[0].native-continuation: false` 同理；YAML 1.1 的 `no`、`off`、`N` 与 `false` 效果相同 |
| `switch_values_are_validated` | 表驱动，服务拒绝启动并在 stderr 给出字段路径：`native-continuation-exclude: "xai"`（不是列表）、`[1]`、`[no]`（未加引号读成布尔）、`[""]`；条目的 `native-continuation: maybe`；未知子键 `responses.native-continuations` |
| `turning_it_off_ignores_existing_bindings` | 进程内组：T1 在 A 取得 `a1` 后把 A 的条目改为关闭（重建 `Server` 视图，同一索引）：续接 T1 发完整历史、无引用；`Index` 里的 `a1` 未被使用 |

xAI 原生路径（§5.3；mock X 照 xAI Responses 回答）：

| 用例 | 断言 |
| --- | --- |
| `xai_learns_and_reuses_the_native_reference` | T1 在 X：X 收到完整历史与 `store: true`（不再是基线的 `store: false`），回显 `store: true`，签发 `resp_x_1`；续接 T1：X 收到 `previous_response_id: resp_x_1`、只有新输入与 `store: true`；`include` 仍含 `reasoning.encrypted_content`，`prompt_cache_retention`、`stream_options` 仍被删除 |
| `xai_native_turn_gets_no_replay` | X 在 T1 返回带 `encrypted_content` 的 reasoning：`Native` 续接的 `input` 只有新输入、没有插入的 replay 条目；冷却期内（完整历史）的同一续接照旧插入 replay 条目（`xai_replay.rs:1-8@546ca49d`） |
| `xai_off_is_byte_identical_to_the_baseline` | `native-continuation-exclude: ["xai"]`：对同一组请求，X 收到的 body 与 546ca49d 服务在同一配置、同一 mock 下发出的 body 逐字节相同（用基线服务录制的期望，录制方法同已有的基线对照脚本 `/var/tmp/slice2M-probe/probe.py`，期望写成 fixture） |
| `xai_reference_failure_is_repaired_once` | X 以 `previous_response_not_found` 拒绝 `resp_x_1`：紧接着收到完整历史、`store: false` 的修复（xAI 的修复沿用基线强制的 `store: false`），客户端 200；X 进入验证冷却 |
| `xai_ignoring_the_reference_is_caught` | 流式与非流式各一行：X 保存但不回显引用：与 `a_target_that_ignores_the_reference_is_never_supporting` 相同的断言 |
| `codex_never_joins` | 单元层（Codex lane 迁入后）：`carries_storage(Codex, Responses)` 为假，Codex 的请求恒为 `store: false`、无引用（design §3“xAI 加入原生续接与开关”行） |

引用失败与一次修复：

| 用例 | 断言 |
| --- | --- |
| `a_recognized_reference_failure_is_repaired_once` | 表驱动扩展的四种信号（`previous_response_not_found`、无 code 的 “previous_response_id is not available”、`unsupported_parameter`/`param: store`、`unknown_parameter`/`param: previous_response_id`）：A 先收到带 `a1`（或 `store: true`）的请求并以该信号拒绝，紧接着收到完整历史、不带 `store` 与 `previous_response_id` 的修复并成功；B 未收到请求；客户端 200，只有一个 cooker id；日志两行（`native` 或 `stored`，然后 `repair`，同一 `request_id`）；帐号没有冷却、session 绑定不变 |
| `cooldown_sends_full_history_without_store` | 接上例，冷却期内（真实时间立即）对 A 的续接与新请求：完整历史、不带 `store`，A 收不到 `previous_response_id` |
| `a_rejected_reference_is_not_reused` | 从 T1 再开一个分支（冷却结束后，进程内组推进时钟）：A 收到完整历史与 `store: true` 的探测，没有 `a1` |
| `a_failed_repair_is_not_repaired_again` | A 拒绝 `a1`，且对修复也回答 400 `previous_response_not_found`：A 恰好收到 2 个请求；修复的失败按切片 2 的请求错误分类处理（400 不 failover，客户端得到旧请求错误形状）；日志 `native`、`repair`（扩展 `tests/cross-connection-continuation.test.ts:316`） |
| `no_repair_after_commitment` | A 对带引用的请求先发出一个内容事件，再发 `previous_response_not_found` 错误事件：客户端以错误帧结束；A 只收到 1 个请求，B 未收到；绑定不变 |
| `timeout_is_not_a_reference_failure` | `requests.upstream-timeouts.header-seconds: 1`，A 对带引用的请求推迟 2 秒才发响应头：按切片 2 的传输失败处理（提交前换到 B，B 收到完整历史）；A 未收到修复请求；A 没有进入验证冷却，之后另一分支续接 T1 到 A 时仍以 `a1` 原生发送 |
| `arbitrary_404_is_not_a_reference_failure` | A 对带引用的请求回答 404 `{"error":{"message":"Not found","type":"invalid_request_error"}}`：按切片 2 的错误策略处理，没有修复请求、没有改发 Chat；之后另一分支仍以 `a1` 原生发送 |
| `non_signal_rejections_are_not_repaired` | 表驱动 401、429、500 带 `previous_response_not_found` 字样，与 400 带无关 code：无修复、无冷却（扩展 `tests/checkpoint-cooldown.test.ts:303`、`:419`） |
| `rejection_without_storage_or_reference_is_a_request_error` | 冷却期内（未发送 `store` 与引用）的请求在 A 得到 400 `previous_response_not_found`：按旧请求错误处理（`crates/ck-provider/src/classify.rs:97-106`），没有第二个 attempt |

历史缺失、删除与技术作用域：

| 用例 | 断言 |
| --- | --- |
| `every_miss_is_the_same_not_found` | 表驱动：未知 id、65 个字符以上的 id、非 `resp_` 格式、另一个控制 key 的轮、另一个旧 `api-keys` key 的轮、`store: false` 的轮、失败的轮、已删除的轮：都得到 400，body 与 546ca49d 服务对未知 id 的回答逐字节相同（`code: previous_response_not_found`、`param: previous_response_id`，旧 `responses_state.rs:524-531`）；三个 mock 都未收到请求（对应旧 `tests/responses_state.rs:709` 中不依赖 7.4 的五种情况） |
| `another_control_key_cannot_read_or_continue` | `k1` 创建 T1；`k2` 的 `GET`、`DELETE` 都得到 404，与未知 id 的 404 逐字节相同；`k2` 续接得到 400 not found；之后 `k1` 仍可 `GET` 与续接（`k2` 的 `DELETE` 没有删除它）；mock 在 `k2` 的请求期间未收到任何请求 |
| `a_stored_response_is_served_to_its_owner_only` | `k1` 的 `GET` 用 Responses 形状返回 T1（含 `id`、`model`、`store: true`、输出文本）；`DELETE` 返回删除对象；第二次 `GET` 得到 404（对应旧 `tests/responses_state.rs:983` 的非 background 行） |
| `deleted_history_invalidates_the_binding` | T1 在 A；`k1` `DELETE` T1；续接 T1 得到 400 not found；A 未收到带 `a1` 的请求，也没有收到任何请求（也不收到删除请求，design §3“续接的其余规则”行） |
| `history_does_not_survive_restart` | T1 在 A；正常停止并重启服务：续接 T1 得到 400 not found，`GET` 404，mock 未收到请求；C 的 `wire = Chat` 也被忘记，重启后第一个 Responses 请求先试 `/responses` |
| `each_attempt_of_a_repair_is_charged_once` | 余额 100；A 拒绝引用时报告 usage total 3，修复报告 total 7：余额 90，日志各自 `charged=3`、`charged=7`，保存后的文件为 90 |
| `secrets_and_references_stay_out_of_logs` | 日志不含 `k1`、`k2`、上游 key、任何 `resp_up-*`/`resp_x_*` 原生引用；请求日志含 attempt 序号、公开路由、实际目标、`encoding` 与实际上游路径字段；没有独立的 attempt 行（design §3“请求日志只有一套”行） |

进程内 HTTP 组（`header_slots = 4`、`ManualClock`）：

| 用例 | 断言 |
| --- | --- |
| `evicted_history_fails_and_drops_its_binding` | T1 在 A（原生，绑定 `a1`）；再发出足以耗尽 4 个流头的无关轮：续接 T1 得到 400 not found，A 未收到带 `a1` 的请求；`GET` T1 得到 404 |
| `idle_history_expires_after_an_hour` | 时钟前进 59 分钟后续接 T1 成功（原生）；对新轮 再前进 61 分钟后续接得到 400 not found，A 未收到引用（对应旧 `tests/responses_state.rs:852`） |
| `eviction_keeps_room_in_the_index` | 十轮链式续接（C 目标）：每轮都成功，第 i 轮发往 C 的 messages 有 2i+1 条（对应旧 `:886`） |
| `a_history_over_the_metadata_quota_is_refused` | `max_metadata_bytes` 调小：超出的展开在发送前得到 503 `stream.storage_exhausted` 形状（对应旧 `:902`） |
| `background_cancel_and_delete_while_publishing` | 旧表的 `CancelsWhilePublishing`、`DeletesWhilePublishing` 两行：用 `Hold` 停在发布前，`cancel` 得到 `cancelled`、`DELETE` 得到删除对象，之后都不可续接（旧 `tests/responses_state.rs:1036`） |
| `verification_cooldown_steps_and_probes_once` | A 以 `previous_response_not_found` 拒绝 `a1` 并修复后：时钟推进 119 秒，对 A 的请求仍不带 `store`；推进到 120 秒后并发两个请求，恰有一个带 `store: true`（探测），另一个不带；探测再被拒 → 之后 3 分钟内不带 `store`，再拒 → 4 分钟、5 分钟、5 分钟（扩展 `src/responses-websocket-fetch.ts:582`；`tests/checkpoint-cooldown.test.ts:147`、`:245`） |
| `a_probe_that_captures_nothing_renews` | 冷却到期后的探测完成但 A 回显 `store: false`：冷却以同一时长续期，之后仍不带 `store`（扩展 `tests/checkpoint-cooldown.test.ts:519`） |
| `a_captured_probe_clears_the_cooldown` | 冷却到期后的探测取得绑定：冷却清除，下一次续接以增量发送；再次被拒时从 2 分钟重新开始 |

### 6.2 随迁移代码带来的旧测试

- `ck-translate/tests/responses_codec.rs@546ca49d` 及其 19 个子模块（`tests/responses/*.rs`，4,896 行，118 个用例）迁到 `crates/ck-translate/tests/responses_codec.rs` 与 `tests/responses/`（这些用例同时经过客户端一侧与上游一侧，ck-translate 依赖 ck-provider，放在 ck-translate 才能两侧都用到），连同它们引用的 `tests/fixtures/pairs/openai-response-*.json` 与 `interactions-openai-response.json`。注意：这些 fixture 目录名叫 `pairs`，但它们是 golden 输入输出，不是协议对转换代码；按 design §3“直接协议对转换”行，新工程不保留直接协议对，这些 goldens 仍是输出的准绳，由经内部格式的 codec 满足。这些测试文件不引用 `anthropic::`、`gemini::`、`images::` 等未迁 codec（`grep` 于 546ca49d）；`pairs` 中以 Claude、Gemini、Codex、Antigravity、Interactions 为另一端的用例需要对应协议经内部格式的 codec，随协议转换 lane 与各 provider lane 运行，逐个写入 verification.md，不改断言。`codex_options.rs`（5 个）若依赖 `CodexCapability`，随 Codex lane。
- `ck-translate/src/history_tests.rs@546ca49d` 的 6 个用例（`:465` `history_returns_to_its_producer_unchanged`、`:524` `provider_members_reach_only_their_producer`、`:810` `compaction_truncates_the_history_before_it`、`:900` `a_client_cannot_claim_a_producer`、`:931` `expansion_puts_the_stored_turn_before_the_new_input`、`:1035` `only_a_tagged_gemini_replay_entry_carries_a_signature`）随 `history` 模块迁入 ck-translate；其中用到未迁 codec（Anthropic/Gemini 请求 egress）的断言若不能运行，整个用例保留到对应 codec 迁入时运行，并记录。
- `ck-wire/src/signature/tests.rs@546ca49d`（353 行）随 `signature` 模块进 ck-provider。
- `ck-server/tests/responses_state.rs@546ca49d` 的 13 个用例依赖旧 `Runtime` 与注入的 `Fake` 执行器（`:157-511`），cooker-next 没有执行器注入点，因此改写为经 HTTP 与 mock 上游的用例，断言不改：

| 旧用例 | 去向 | 说明 |
| --- | --- | --- |
| `:579` `a_continuation_fails_over_with_the_stored_turn_under_one_id` | `one_response_id_across_failover` + `chat_target_receives_full_history_and_no_reference` | “续传显示同一 id”部分属 7.4（`/v1/streams`） |
| `:612` `completed_turns_keep_request_fields_and_are_available_for_continuation` | 进程内组同名用例 | 需要发布与 usage 的保持点：从 `ck-server/src/testing.rs:561-591@546ca49d` 复制 `Hold`/`Holds` 到 ck-server 的 `testing` feature（只在 dev-dependency 打开，与旧 `Cargo.toml:76-84` 相同）；续传部分属 7.4 |
| `:675` `a_buffered_body_waits_for_its_publication` | 进程内组同名用例 | 同上，用 `holds.publication` |
| `:709` `every_miss_is_the_same_not_found` | 子进程组同名用例 | `Running`（续接仍在运行的轮）与 `Cancelled`（已取消的 background 轮）在进程内组用 mock 的保持做；`AnotherScope`（`sess_` 临时 key）属 6.3 |
| `:790` `another_credential_continues_without_foreign_reasoning` | `foreign_reasoning_is_withheld_after_target_switch` | `background` 变体作为同一用例的一行 |
| `:852` `an_idle_turn_expires_after_an_hour` | `idle_history_expires_after_an_hour` | 加了绑定断言 |
| `:866` `a_count_reads_the_stored_turn_and_is_no_turn` | 随上游计数（`/v1/responses/input_tokens`）所属 lane | 依赖本说明的 `Index::lookup` 与展开，断言不改 |
| `:886` `eviction_keeps_room_in_the_index` | 同名 | — |
| `:902` `a_history_over_the_metadata_quota_is_refused` | 同名 | — |
| `:936` `a_conversation_is_refused` | `conversation_is_refused` | — |
| `:983` `a_stored_response_is_served_to_its_owner_only` | 同名 | 含 `background` 行 |
| `:1036` `a_background_turn_answers_at_once_and_shows_its_outcome` | `background_turn_answers_queued_and_shows_its_outcome` 与进程内 `background_cancel_and_delete_while_publishing` | 六行全部迁入 |
| `:1168` `compact_answers_in_the_request_whatever_background_says` | 随原生 compact 所属 lane | 依赖本说明的 background 判定，断言不改 |

- `ck-server/tests/routes.rs`、`gemini_routes.rs`、`openai_compat_routes.rs@546ca49d` 中涉及 `/v1/responses` 的用例（共 27 处引用）在实施时逐个分类：只依赖 OpenAI-compatible 条目与本说明入口的改写进子进程组，其余随各自 provider 任务；分类结果写入 verification.md。
- `ck-exec/src/codex_response.rs@546ca49d` 中 `classification` 的 `previous_response_not_found` 用例（若有）随 `reference_rejected` 改写。
- 参考扩展的测试按规则改写为 Rust（不复制 TypeScript）：`tests/checkpoint-cooldown.test.ts:101`、`:147`、`:203`、`:245`、`:303`、`:326`、`:419`、`:489`、`:519`、`:542` 对应 §6.3 `learned_*` 与 `reference_rejection_*`；`tests/response-checkpoints.test.ts:92`、`:165`、`:293` 对应取得条件、增量形状与作用域不符；`tests/cross-connection-continuation.test.ts:108`、`:316` 对应“请求 `store: false` 不取得”与“失败的修复不再重试”。WebSocket、session 祖先、摘要边界与 minimatch 排除（`tests/checkpoint-policy.test.ts`）不适用于网关，不移植（§5.2 的身份映射）。
- 已有的 `slice_chat`、`slice_route`、`flow_tests` 用例不改断言，只有两类改动：日志断言从独立 attempt 行改为请求日志的同名字段（内容不减，design §3“请求日志只有一套”行）；`flow_tests.rs` 中受 `Delivery` 双门影响与协议编排移入 ck-translate 影响的用例只改构造。

### 6.3 接缝与新增单元测试

- 依赖方向：`tools/check-crate-deps.sh` 继续断言 ck-data-control 不含 ck-provider 与 ck-stream、ck-quota 不含任何 workspace crate，并新增断言 ck-provider 与 ck-data-control 的依赖树不含 ck-translate（§2.3）；`Cargo.lock` 与 `8ecdd85` 相比只多 ck-translate 本身，不增加第三方包（`getrandom 0.4.3` 已在，§2.3）。
- ck-data-control `continuation`（用测试用 `H`，`gone` 可切换；时间用显式 `Instant`）：
  - `response_id_round_trips`：`parse(text(id)) == id`；`text` 恰为 37 个 ASCII 字节、小写；大写、缺前缀、长度不对的文本解析为 `None`；对固定字节的 `text` 与 546ca49d `ResponseId::text` 对同一字节的输出逐字相同（期望值由基线生成后写成字面量）。
  - `lookup_checks_scope_first`：另一 `HistoryScope` 的 `lookup`、`native`、`resource` 都是 `None`，且不移除条目、不调用 `H::gone` 之外的任何读取。
  - `legacy_scope_matches_the_old_caller_equality`：同一旧 key 经不同来源头是两个作用域，与旧 `Caller` 的派生相等一致（design §3“续接的其余规则”行）。
  - `bindings_match_the_whole_learn_key`：`LearnKey` 任一字段（provider、凭据、端点、实际模型）不同，或信封哈希不同，则 `native` 为 `None`。
  - `bindings_live_and_die_with_their_entry`：条目 `gone` 后 `native` 为 `None` 且条目被移除；`resource(Delete)` 后 `native` 为 `None`。
  - `invalidate_removes_only_the_rejected_reference`：引用不同（已被新绑定取代）时 `invalidate` 返回 false 且不删除。
  - `encoding_table`：`encoding` 的全部输入组合的输出（§2.2），含“`Probe` 时不发增量”“`Off` 时不请求存储”“`capable` 为假（开关关闭）时恒为 `Full`”。
  - `full_index_drops_gone_entries_first`：容量满时 `reserve` 先清除 `gone` 条目（旧 `:349-366`）。
  - `learned_cooldown_steps_two_three_four_five`：连续三次已发送的探测失败后冷却依次为 120、180、240、300、300 秒（扩展 `src/responses-websocket-fetch.ts:582`；`tests/checkpoint-cooldown.test.ts:203`）。
  - `learned_one_probe_at_a_time`：到期后第一个 `claim` 得到 `Probe`，持有期间其余得到 `Off`；`Probe` 被丢弃（中止或未发送）后下一个 `claim` 得到 `Probe`，冷却不续期（`tests/checkpoint-cooldown.test.ts:245`、`:489`）。
  - `learned_rejection_and_its_repair_are_one_probe`：同一探测的拒绝与其失败的修复只续期一次、不递增两次（扩展 `:577-583`）。
  - `learned_empty_probe_renews_and_capture_resets`：`empty` 以当前时长续期；`captured` 由持有者调用时删除条目，下一次拒绝从 120 秒开始；非持有者的 `captured` 只复位递增、不清除截止时间（扩展 `:1058-1061`；`tests/checkpoint-cooldown.test.ts:519`）。
  - `learned_is_partitioned_by_key`：一个 key 的冷却、`wire = Chat`、`ignores` 不影响只差凭据或只差模型的另一个 key（`tests/checkpoint-cooldown.test.ts:542`）。
- ck-provider：
  - `reference_rejection_matches_the_extension_signals`：扩展四种信号各一例为真（`src/responses-websocket-fetch.ts:289-334`），并含 Codex 的消息形状（`ck-exec/src/codex_response.rs:83-88@546ca49d`）；以下为假：非 400、`type` 不是 `invalid_request_error`、多个不一致的 code 或 param、`404 Not found`、传输超时、无 code 且没有 status/type 证据的消息（扩展 `tests/checkpoint-cooldown.test.ts:101`、`:303`、`:419`）。
  - `endpoint_absent_is_404_405_501_only`：只有这三个状态为真，与 `compact_class` 的判定相同（`crates/ck-provider/src/classify.rs:268-269`）。
  - `responses_branch_targets_the_responses_path`：`Wire::Responses` 的上传路径是 `{base}/responses`，`Wire::Chat` 仍是 `{base}/chat/completions`。
  - `prepare_writes_reference_and_store`：`native::prepare` 后请求 egress 写出的 body 含 `previous_response_id` 与 `store: true`，`input` 只是增量；`reference = None` 时没有 `previous_response_id`；不请求存储时没有 `store`，除非客户端显式 `false`。
  - `envelope_ignores_only_input_reference_stream_and_type`：只改 `input`、`previous_response_id`、`stream`、`type` 时信封哈希不变，改 `instructions`、`tools`、`model` 等任一参数时改变（扩展 `src/response-checkpoints.ts:97-111`）。
  - `echo_is_taken_from_the_created_and_completed_events`：流式与非流式上游响应各一例，`Echo.created` 等于回显的 `previous_response_id`，`Echo.completed` 只在 `status: completed`、无 `error`/`incomplete_details`、`id` 非空时填入，`store` 原样记录（扩展 `src/response-checkpoints.ts:293-307`）；客户端 egress 的展示 id 仍是 cooker 的。
  - `carries_storage_table`：OpenAI-compatible + `Wire::Responses` 与 xAI 为真；任何 `Wire::Chat` 与 Codex 为假（design §3“xAI 加入原生续接与开关”行）。
  - `native_allowed_follows_entry_and_exclude`：条目 `native-continuation: false` 时为假；排除列表任一项按小写后的 `wildcard` 匹配 provider 键、实际模型或 `provider/模型` 时为假；`"*"` 匹配一切；`[]` 与缺省为真（扩展 `docs/response-checkpoints.md:35-61` 的语义，§4）。
  - `xai_shape_follows_the_encoding`：同一请求分别以 `Full`、`Repair`、`Stored`、`Native` 整形：前两者的 body 与基线 `shape` + `required_members` 的输出逐字节相同（期望由基线生成后写成字面量）；`Stored` 只把 `store` 改为 `true`；`Native` 另保留 `previous_response_id` 且不插入 replay 条目（§5.3）。
- ck-config：
  - `native_continuation_switches_parse_like_546ca49d`：`responses.native-continuation-exclude` 的缺省、`null`、`[]`、`["*"]`、多项；两处 `native-continuation` 的 `true`/`false` 与 YAML 1.1 拼写；§4 列出的每种错误值各自的错误文本与字段路径。
  - `unknown_settings_are_refused_without_slice_wording`：未知键的拒绝文本不含 “slice”（§8 已定第 16 条；在全部配置键迁入后的成品上运行）。
- ck-translate：
  - `wire_choice_table`：Chat 客户端恒为 `Chat`；Responses 客户端在 OpenAI-compatible 条目上未学到 Chat 时为 `Responses`、学到后为 `Chat`。
  - `resend_as_chat_only_on_full_history`：`Sent::ResendAsChat` 只对完整历史的发送产生；增量发送的 404 原样作为失败返回。
  - `rebuild_withdraws_background`：从请求流重建的文档不含 `background`（旧 `dispatch/attempt.rs:571@546ca49d`）。
- ck-server：
  - `publication_waits_for_both_gates`（进程内，用 `testing` holds）：发布门未开时客户端不得到终态；结算门未开时亦然（切片 1 D1–D3 不退化）。
  - `published_streams_are_not_discarded`：已发布轮的请求/响应流在请求结束后仍可读；未发布的轮与 Chat 请求的流在结束后为 `Gone`（§2.4 `Upload`/`Streams` 一行）。
  - `repair_does_not_count_as_a_retry_round`：`request-retry: 0`、`max-retry-credentials: 1` 时修复仍发生一次（design §3“续接的其余规则”行）。
  - `rejected_attempt_keeps_cooldown_and_session`：被拒的 attempt 不写帐号冷却、不释放 session 绑定（design §3“续接的其余规则”行）。
  - `echo_mismatch_aborts_before_commit`：流式与非流式各一例，增量 attempt 的回显不符时客户端没有收到任何字节，随后的完整历史 attempt 提交；非流式例中被丢弃的 attempt 按报告的 usage 结算一次（design §3“非流式请求也探测”行）。
- `clippy::await_holding_lock = "deny"` 覆盖 ck-data-control 的 `continuation`（沿用切片 2 的设置）。

### 6.4 行为 hunk 的逐一消融

消融只用于 §9 列为新增行为的部分与按 High 处理的迁移项（发布屏障、双门、流保留）；直接迁移的其余部分以随迁基线测试为准。每项单独回退后至少一个列出的测试必须失败，结果记入 verification.md。标 High 的是金钱路径、提交语义或跨帐号泄露。

入口与发布：

1. 不注册 `POST /v1/responses` 或仍用 Chat ingress → `responses_turn_shows_one_cooker_id`。
2. 客户端看到上游 id（egress 不覆盖展示 id）→ `responses_turn_shows_one_cooker_id`、`secrets_and_references_stay_out_of_logs`。
3. failover 时重新签发 `ResponseId` → `one_response_id_across_failover`。
4. （High）客户端终态不等发布门 → `a_completed_turn_is_continuable_at_once`、`publication_waits_for_both_gates`、`a_buffered_body_waits_for_its_publication`。
5. （High）发布门取代而不是增加结算门 → `publication_waits_for_both_gates` 与切片 1 的 `the_client_finishes_only_after_the_in_memory_debit`。
6. 发布放在客户端任务上（客户端断开则不发布）→ `client_disconnect_still_publishes`。
7. 失败的轮 也发布（`ended` 不看 `done`）→ `a_failed_turn_is_not_published`。
8. 已发布的流仍在请求结束时 `finish(Gone)` → `published_streams_are_not_discarded`、`chat_target_receives_full_history_and_no_reference`。
9. 未发布的流不再丢弃（保留标记恒为真）→ `published_streams_are_not_discarded`。
10. `conversation` 不拒绝 → `conversation_is_refused`。
11. `Publication` 的 `Drop` 不释放预留槽位 → `full_index_drops_gone_entries_first` 的变体与 `eviction_keeps_room_in_the_index`。
12. `store: false` 也入索引，或忽略 `ignore-client-store-false` → `store_false_is_not_continuable_over_http`、`ignore_client_store_false_stores_the_turn`。
13. 流式初始错误不脱敏 → `streaming_initial_error_is_sanitized`。

展开与编码：

14. 不展开，把 `previous_response_id` 原样转给 Chat 目标 → `chat_target_receives_full_history_and_no_reference`。
15. 展开顺序错误（新输入在历史之前）→ `expansion_puts_the_stored_turn_before_the_new_input` 与同一端到端用例。
16. 发布的条目持有客户端流而不是展开流 → `chat_target_receives_full_history_and_no_reference`（第三轮 5 条消息）、`continuing_an_older_turn_sends_full_history`。
17. （High）绑定在选择目标之前查，或按请求而非按 attempt 计算 → `target_switch_never_sends_another_accounts_reference`。
18. （High）`LearnKey` 不含凭据 id（按条目匹配）→ `capability_is_not_shared_across_accounts_or_models`、`bindings_match_the_whole_learn_key`、`learned_is_partitioned_by_key`。
19. `LearnKey` 不含实际模型 → `capability_is_not_shared_across_accounts_or_models`。
20. 用较早一轮的绑定（沿链回溯找绑定）→ `continuing_an_older_turn_sends_full_history`。
21. 新一轮覆盖旧一轮的绑定（按历史根而不是按轮存）→ `branches_keep_their_own_bindings`。
22. 增量形状错误（发送完整历史而非增量，或不写 `store: true`）→ `same_account_and_model_reuse_the_native_reference`、`prepare_writes_reference_and_store`。
23. 信封不同仍发增量 → `a_changed_envelope_sends_full_history`、`envelope_ignores_only_input_reference_stream_and_type`。
24. （High）换帐号时不按 provenance 扣留对方的加密 reasoning → `foreign_reasoning_is_withheld_after_target_switch`、`provider_members_reach_only_their_producer`。

线路：

25. Responses 客户端仍只走 Chat（不先试 `/responses`）→ `responses_turn_shows_one_cooker_id`、`wire_choice_table`。
26. 404/405/501 不改发 Chat → `missing_responses_endpoint_falls_back_to_chat_in_the_same_attempt`。
27. （High）改发 Chat 作为新的 attempt（计入重试、重复结算或冷却帐号）→ `missing_responses_endpoint_falls_back_to_chat_in_the_same_attempt`（`request-retry: 0` 行与单次结算断言）。
28. 不记住 Chat，或记住的范围超出帐号与模型 → `chat_is_remembered_per_account_and_model`、`learned_is_partitioned_by_key`。
29. 其他状态也改发 Chat → `other_failures_do_not_fall_back_to_chat`、`endpoint_absent_is_404_405_501_only`。
30. Chat 客户端也访问 `/responses` → `chat_requests_are_unchanged`。

探测（§5.2）：

31. （High）在取得之前发送增量（例如按条目或 provider 假定支持）→ `never_a_delta_before_a_capture`。
32. （High）从上游回显 `store: false`、不回显 `store`、未完成或失败的响应取得 → `capture_needs_a_stored_completed_response`、`echo_is_taken_from_the_created_and_completed_events`。
33. （High）不核对 `previous_response_id` 回显 → `a_target_that_ignores_the_reference_is_never_supporting`。
34. （High）回显不符时把已生成的内容交给客户端（提交后才核对）→ `echo_mismatch_aborts_before_commit`、`a_target_that_ignores_the_reference_is_never_supporting`。
35. 回显不符后不记 `ignores`（下一次续接又发增量）→ `a_target_that_ignores_the_reference_is_never_supporting`（之后不再收到引用）。
36. 学到的事实按条目或 provider 共享 → `capability_is_not_shared_across_accounts_or_models`。

引用失败、修复与冷却：

37. 不修复，直接把拒绝交给客户端 → `a_recognized_reference_failure_is_repaired_once`。
38. 修复时重新选择候选（可能换到 B）→ `a_recognized_reference_failure_is_repaired_once`（B 未收到请求）。
39. 修复仍带 `store` 或 `previous_response_id` → `a_recognized_reference_failure_is_repaired_once`。
40. （High）修复不限次数（修复失败后再修复）→ `a_failed_repair_is_not_repaired_again`。
41. 拒绝后不删除绑定 → `a_rejected_reference_is_not_reused`。
42. （High）提交后仍修复 → `no_repair_after_commitment`。
43. （High）传输超时被当作引用失败 → `timeout_is_not_a_reference_failure`。
44. （High）任意 404 被当作引用失败 → `arbitrary_404_is_not_a_reference_failure`、`reference_rejection_matches_the_extension_signals`。
45. 去掉信号识别的栅栏（非 400、非 invalid-request 也算）→ `non_signal_rejections_are_not_repaired`、`reference_rejection_matches_the_extension_signals`。
46. 未发送存储或引用的 attempt 也触发修复 → `rejection_without_storage_or_reference_is_a_request_error`。
47. （High）被拒 attempt、回显不符而丢弃的 attempt 或修复 attempt 的 usage 不结算或结算两次（共用 `Completion`）→ `each_attempt_of_a_repair_is_charged_once`、`a_target_that_ignores_the_reference_is_never_supporting`（非流式行）。
48. 修复计入重试轮次，或被拒 attempt 写帐号冷却、释放 session → `repair_does_not_count_as_a_retry_round`、`rejected_attempt_keeps_cooldown_and_session`。
49. 引用失败后不开验证冷却 → `cooldown_sends_full_history_without_store`。
50. 冷却不递增或不封顶 5 分钟 → `verification_cooldown_steps_and_probes_once`、`learned_cooldown_steps_two_three_four_five`。
51. 到期后多个请求同时探测 → `verification_cooldown_steps_and_probes_once`、`learned_one_probe_at_a_time`。
52. 拒绝与其修复递增两次 → `learned_rejection_and_its_repair_are_one_probe`。
53. 无所获的探测不续期 → `a_probe_that_captures_nothing_renews`、`learned_empty_probe_renews_and_capture_resets`。
54. 中止的探测续期或不释放 → `learned_one_probe_at_a_time`。

background 与 cancel：

55. background 请求不立即回答 `queued`（等上游）→ `background_turn_answers_queued_and_shows_its_outcome`。
56. background 任务挂在请求任务上而不是 `TaskTracker`（客户端断开即停止）→ `background_turn_answers_queued_and_shows_its_outcome`（客户端读到 `queued` 即关闭连接的行）。
57. `cancel` 不停止任务或对前台轮不回答 400 → `background_turn_answers_queued_and_shows_its_outcome`、`a_foreground_turn_cannot_be_cancelled`。
58. （High）`GET`/`cancel` 不查作用域 → `another_scope_cannot_poll_or_cancel_a_background_turn`。
59. 发往上游的 body 保留 `background` → `background_upstream_never_sees_the_background_field`、`rebuild_withdraws_background`。
60. 发布中途的取消或删除仍发布 → `background_cancel_and_delete_while_publishing`。

历史缺失与作用域：

61. （High）`lookup` 不查作用域 → `another_control_key_cannot_read_or_continue`、`every_miss_is_the_same_not_found`。
62. （High）`resource` 不查作用域（`GET`/`DELETE` 跨 key）→ `another_control_key_cannot_read_or_continue`。
63. （High）`native` 不查作用域 → `lookup_checks_scope_first`。
64. 未命中时的状态码或 body 与旧服务不同（或各种未命中的回答不同）→ `every_miss_is_the_same_not_found`。
65. （High）历史缺失时发送增量或联系上游 → `deleted_history_invalidates_the_binding`、`evicted_history_fails_and_drops_its_binding`。
66. 删除不移除条目或绑定 → `deleted_history_invalidates_the_binding`、`bindings_live_and_die_with_their_entry`。
67. `gone` 不查流是否仍在 → `idle_history_expires_after_an_hour`、`evicted_history_fails_and_drops_its_binding`。
68. 索引满时不清除 `gone` 条目 → `eviction_keeps_room_in_the_index`。
69. 展开超出元数据限额时回退堆内存 → `a_history_over_the_metadata_quota_is_refused`。
70. 日志写出原生引用 → `secrets_and_references_stay_out_of_logs`。
71. ck-data-control 引入 ck-stream 或 ck-provider 类型，或 ck-provider/ck-data-control 依赖 ck-translate → `tools/check-crate-deps.sh`。

开关、xAI 与日志：

72. 开关被忽略（排除列表或条目字段不生效）→ `excluding_everything_sends_full_history`、`excluding_one_provider_or_model`、`an_upstream_entry_can_turn_it_off`、`native_allowed_follows_entry_and_exclude`。
73. 缺省为关闭 → `native_continuation_is_on_by_default`。
74. 匹配区分大小写，或只与 provider 键比较 → `excluding_one_provider_or_model`、`native_allowed_follows_entry_and_exclude`。
75. 关闭时仍请求存储、取得绑定或进入冷却（只是不发增量）→ `excluding_everything_sends_full_history`。
76. 开关也关掉了 OpenAI-compatible 的线路选择 → `excluding_everything_sends_full_history`（C 仍先试 `/responses`）。
77. 开关关闭后仍使用已有绑定 → `turning_it_off_ignores_existing_bindings`。
78. 格式错误的开关值被静默接受或按关闭处理 → `switch_values_are_validated`、`native_continuation_switches_parse_like_546ca49d`。
79. （High）xAI 在原生续接不生效时与基线不同（`Full`/`Repair` 写 `store: true`、保留引用或不插入 replay）→ `xai_off_is_byte_identical_to_the_baseline`、`xai_shape_follows_the_encoding`。
80. xAI 不参与（仍恒为 `store: false` 并删除引用）→ `xai_learns_and_reuses_the_native_reference`。
81. xAI 的 `Native` 轮仍插入 replay → `xai_native_turn_gets_no_replay`。
82. xAI 的修复带 `store: true` 或引用 → `xai_reference_failure_is_repaired_once`。
83. Codex 参与原生续接 → `codex_never_joins`。
84. （High）非流式回显不符时把该回答交给客户端 → `echo_mismatch_aborts_before_commit`（非流式例）、`a_target_that_ignores_the_reference_is_never_supporting`（非流式行）。
85. 非流式请求从不发增量（只在流式上确认）→ `same_account_and_model_reuse_the_native_reference`（非流式行，design §3“非流式请求也探测”行）。
86. 保留独立的 attempt 日志行，或请求日志缺少 attempt 序号、公开路由、实际目标、`encoding`、上游路径字段 → `secrets_and_references_stay_out_of_logs`。

## 7. 人工运行

在成品上与整体验收（tasks.md 11.x）一起运行一次。

`tools/mock-openai.py`（93 行，只服务 `/v1/chat/completions`，`:38-39`）增加 `POST /v1/responses`：只用标准库、只监听 127.0.0.1，为 `store: true` 的请求签发 `resp_<port>_<n>`、记住并回显 `store: true`，在 `response.created` 与最终响应里回显 `previous_response_id`，收到不认识的引用时回答 400 `previous_response_not_found`；新参数 `--forget-after N`（第 N 个响应后忘记全部已存 id）、`--no-responses`（`/v1/responses` 回答 404）、`--ignore-reference`（保存但不回显引用）。三个实例分别在 18081、18082、18083 上。

```sh
cd /home/xz/Code/ai/cooker-next
cargo build --release --locked
mkdir -m 700 -p /var/tmp/cooker-responses/data
cp docs/examples/responses.yaml /var/tmp/cooker-responses/config.yaml   # up-a、up-b、up-c，order [up-a, up-b, up-c]；原生续接缺省开启
python3 tools/mock-openai.py 18081 --model model-a &
python3 tools/mock-openai.py 18082 --model model-b &
python3 tools/mock-openai.py 18083 --model model-c --no-responses &
target/release/cooker quota init --config /var/tmp/cooker-responses/config.yaml --ref demo --tokens 1000
target/release/cooker --config /var/tmp/cooker-responses/config.yaml &
ask() { curl -s http://127.0.0.1:9100/v1/responses -H 'Authorization: Bearer demo-key' \
  -H 'Content-Type: application/json' -d "$1"; }
r1=$(ask '{"model":"fast","input":"hi"}' | jq -r .id)
r2=$(ask "{\"model\":\"fast\",\"input\":\"more\",\"previous_response_id\":\"$r1\"}" | jq -r .id)
curl -s http://127.0.0.1:9100/v1/responses/$r2 -H 'Authorization: Bearer demo-key' | jq .id
b1=$(ask '{"model":"fast","input":"slow","background":true}' | jq -r '.id + " " + .status')
curl -s http://127.0.0.1:9100/v1/responses/${b1%% *} -H 'Authorization: Bearer demo-key' | jq .status
curl -s -X DELETE http://127.0.0.1:9100/v1/responses/$r1 -H 'Authorization: Bearer demo-key'
ask "{\"model\":\"fast\",\"input\":\"again\",\"previous_response_id\":\"$r1\"}"
```

预期与记录项：

- `r1`、`r2` 都是 `resp_` 加 32 位十六进制；18081 的 stderr 显示第一个请求是完整输入加 `store: true`，第二个请求带 `previous_response_id: resp_18081_1`、`input` 只有 `more`；请求日志 `encoding=stored`、`encoding=native`。
- `GET` 返回 `r2`；background 请求立即得到 `queued`，随后的 `GET` 得到 `in_progress` 或 `completed`；`DELETE` 返回删除对象；对已删除的 `r1` 续接得到 400 `previous_response_not_found`，三个 mock 都没有新请求。
- 以 `--status 429` 重启 18081 与 18082 后续接 `r2`：请求到 18083，先 `/v1/responses` 得 404，同一 attempt 改发 `/v1/chat/completions`，messages 含完整历史，body 中没有任何 `resp_18081_*`；再发一次时 18083 只收到 `/v1/chat/completions`。
- 以 `--forget-after 1` 重启 18081（并重新创建一轮），再续接：18081 先收到带引用的请求并拒绝，紧接着收到完整历史、不带 `store` 的请求；请求日志两行 `encoding=native`、`encoding=repair`；2 分钟内再续接仍是完整历史、不带 `store`。
- 以 `--ignore-reference` 重启 18081（并重新创建一轮），再续接：18081 收到一次带引用的增量与一次完整历史的修复，客户端只得到一个回答；此后对 18081 不再发送引用。
- 请求日志不含 key 与 `resp_18081_*`；`quota.json` 按各 attempt 的 usage 扣减。
- 在配置里加 `responses.native-continuation-exclude: ["*"]` 后重启并重新创建一轮、续接：18081 收到的两次请求都是完整历史，都没有 `store` 与 `previous_response_id`；改为 `["up-b"]` 后 18081 恢复原生续接。
- `kill -TERM` 后退出码 0；重启后续接 `r2` 得到 400 `previous_response_not_found`。

verification.md 记录上述命令的实际输出。

## 8. 风险、已定事项与待确认问题

### 已定（沿用，不重议）

1. `slice-1-plan.md` §7 的决定与 design §3 的 2026-11-19 决定继续有效：请求 ID 用尽 503 `server_busy`、容量 65536；控制 key 的 session/LCP 作用域用 `ref`；`Selector` → `Upstream` 锁序；Responses codec 用 ck-stream 的逻辑 append/lease 接口（slice-2-plan D6）。
2. 每个 Responses exchange 只展示一个 cooker 签发的 id，failover 与重建不改变它（`responses_state.rs:1-4@546ca49d`，旧 owner 裁定 Q-E）。
3. 每种未命中都是同一个 `previous_response_not_found`（`responses_state.rs:9-10@546ca49d`）；索引装不下的轮 照常完成，之后的续接得到同一个未命中（同 `:16-17`，owner 2026-11-15）。
4. 保留期：两个流都在时条目才在，一小时未读或池内最久未读先淘汰（同 `:6-9`，旧 owner 裁定 Q-A）。
5. `GET`/`DELETE` 只用本地状态，不向上游查询（`ck-server/src/lib.rs:95@546ca49d`）。
6. 续接状态不跨重启（design §11），每个 attempt 只结算一次上游报告的 usage（design §7、slice-2-plan §5.2）。
7. 不做渐进重构（design §3“不做渐进重构”行）：工作划分只是内部分工，中间状态不必可运行或兼容；不留过渡门、过渡视图、旧新两套类型；只与用户确认架构与功能细节，最后交付完整版本；成品的完整兼容不变。
8. 原生续接按 provider 能力加运行时探测自动启用；探测不得以丢失上下文为代价（design §3“原生续接的启用方式”行，原 Q1）。默认开启、可全局或按 provider/模型/上游条目关闭，见第 20 条。
9. OpenAI-compatible 的 Responses 线路：`/responses` 优先，404/405/501 时同一 attempt 改发 `/chat/completions` 并按帐号/端点/模型记住；`/responses` 可用时按响应学习原生续接；规则移植自参考扩展（design §3“OpenAI-compatible 的 Responses 线路”行，原 Q1 的追问）。
10. Responses 范围：`POST /v1/responses`、`GET`/`DELETE /v1/responses/{id}`、完整 Responses codec、background 与 cancel 生命周期；2.2、7.1、7.4 只在各自完整范围完成后勾选（design §3“第三个切片的 Responses 范围”行，原 Q2、Q3）。
11. 建立 ck-translate（design §3“ck-translate”行，原 Q5）。
12. 历史作用域：控制 key 按 `ref`，旧 `api-keys` 按 key 值加来源头（同旧服务），开放访问共用一个；绑定只用于它所属的那一轮，不沿链回溯；只在本轮需要保留时发 `store: true`；`DELETE` 只删本地历史与绑定；被拒引用后的那一次重建不计重试、不冷却帐号、不释放 session 绑定（design §3“续接的其余规则”行，原 Q4、Q6、Q7、Q9）。
13. 不引入版本号：“历史版本”在本变更里就是一轮，没有整形或格式版本字段（design §3“续接的其余规则”行）。
14. 各任务（含 8.3）只在完整范围实现并验证后勾选（原 Q8）。
15. 转换代码按方向划分：ck-translate 负责客户端协议 ↔ 内部格式，ck-provider 负责内部格式 ↔ 上游协议；两侧共用的语法只由 ck-provider 持有；ck-provider 不依赖 ck-translate（design §3“协议转换代码按方向划分”行）。
16. 配置加载与 546ca49d 相同（父代理决定，原 O2，随后由迁移图 §8“配置加载”取代）：加载时忽略未知键，只有原生 api-key 组与管理 strict 写入拒绝；切片期的白名单与 “(not part of this slice)” 文本已删除。最终检查对全工程 `grep -n 'slice' crates/*/src` 确认没有中间状态措辞。
17. `ignore-client-store-false` 的非布尔值以 546ca49d 为准（父代理决定，原 O3）：实现时在构建好的基线服务上观测并照做，记入 verification.md。理由：完整兼容的准绳是 546ca49d 的实际行为。
18. 失败的修复可以 failover（父代理决定，原 O1）：失败的修复不再修复、不在同一候选重发，但它在提交前的失败按既有错误策略分类，可以转到下一个候选（下一个候选自己查自己的绑定）。理由：修复本身是普通的完整历史请求；扩展只有一个端点，所以它的“不再重试”只约束同一端点；禁止 failover 会让一次引用过期剥夺请求原有的 failover，违反完整兼容。
19. 非流式请求也探测（owner 决定，design §3“非流式请求也探测”行，取代父代理此前“只在流式上确认”的写法）：非流式请求也直接尝试增量；上游未认出引用（回显缺失或不符）时丢弃该回答、用完整历史重新生成一次；被丢弃的生成按上游报告的 usage 计费；由于 `ignores` 在进程内永久生效，每个帐号加模型每个进程至多一次。流式仍在 `response.created`、任何可交付字节之前核对。
20. xAI 加入原生续接，Codex 不加入；原生续接默认开启，可全局、按 provider/模型或按上游条目关闭，关闭时不发 `store: true` 与 `previous_response_id`、每次发送完整历史（design §3“xAI 加入原生续接与开关”行；§4、§5.3）。
21. 请求日志只有一套：attempt 序号、公开路由、实际目标与编码字段加进基线的请求日志、usage 记录与 RESP 输出，独立 attempt 行删除（design §3“请求日志只有一套”行）。
22. 不保留直接协议对：Responses ↔ Chat 经内部格式转换，本说明不依赖任何基线协议对文件（design §3“直接协议对转换”行；§2 的核对）。

### 风险

- **P1 淘汰、过期与冷却的测试缝（Medium）**：子进程无法按真实时间或默认容量驱动淘汰与 2 分钟以上的冷却（§4），所以这几个用例在进程内经 HTTP 运行、注入时钟与小容量。缓解：同一 mock、同一 `router()`、只换流存储参数与时钟；子进程组另有 `deleted_history_invalidates_the_binding`、`history_does_not_survive_restart` 与 `cooldown_sends_full_history_without_store` 覆盖同一代码路径。
- **P2 已发布流不再被丢弃（High）**：切片 1/2 的 `Upload` 与 `Streams` 在最后一个持有者释放时一律 `finish(Gone)`（§2.4），本说明要让已发布轮的流留在缓存里。漏判会让续接立刻未命中，误判会让未发布的流留到过期、占住流头与内存，并可能改变切片 1 的 RequestId 归还顺序。缓解：`published_streams_are_not_discarded`、消融第 8–9 项；保留标记只由 `Publication` 填入成功时置位；独立审查重点检查。
- **P3 原生编码下仍要展开（Medium，内存与延迟）**：发布的条目必须持有完整历史，以后换帐号时才能完整编码（spec “Invalidate continuation when required history is gone”），所以即使本次发送增量，C4 的展开仍要做，代价与旧服务相同。不改成“只存增量加父指针”的链式存储：那会改变旧服务“每一轮自带完整历史”的结构与淘汰语义，属新设计。verification.md 记录展开耗时与流字节数，供以后决定。
- **P4 上游保存对话（Medium）**：需要保留的轮在 `/responses` 上发送 `store: true`，上游按自己的保留期保存内容；`DELETE` 只删本地（已定第 12 条）。示例配置与 verification.md 写明（§4）。
- **P5 引用失败的信号因上游而异（Medium）**：只认扩展的四种信号（§5.2）。某些实现对缺失的 response 回答 404 或其他文本，按 spec 这些不是失效，客户端会得到上游错误而不是修复。这是规格要求的保守方向；verification.md 记录。
- **P6 修复的重复执行风险（Low）**：可识别的引用失败是执行前的 400，重发不会重复消费；超时、断连、任意 404 与非 400 不修复（消融第 43–45 项）。回显不符的情形例外，见 P11。
- **P7 Responses 线协议的翻译差异（Medium）**：Responses 客户端在 OpenAI-compatible 条目上改走 Responses → Responses（旧服务只走 Responses → Chat），响应形状、工具与 usage 的细节由复制的 Responses codec 决定；迁入的 118 个 codec 用例与 §6.1 覆盖。只有 Chat 的主机经改发得到与旧服务相同的路径。
- **P8 范围蔓延（Medium）**：本说明涉及 2.2、3.3、3.4、7.1、7.4 的一部分、新 crate ck-translate 与 xAI 的原生路径（§1）。只做列出的部分；流续传、WS、compact、input_tokens、Codex 路径归各自 lane。
- **P9 锁与 `.await`（Low）**：`Index` 与 `Learned` 的方法同步、不跨 `.await`，与 `Selector`/`Upstream` 不嵌套；`clippy::await_holding_lock = "deny"`。锁中毒沿用 `unwrap_or_else(PoisonError::into_inner)`（`responses_state.rs:187@546ca49d`）。
- **P10 `Delivery` 双门（High）**：结算门（切片 1 D1–D3）与发布门都要在客户端终态前打开，顺序是 finalizer 先发布、再结算；任何一门漏等都会让客户端看到未结算或不可续接的完成。消融第 4–5 项。
- **P11 确认的代价（Medium，金钱与延迟；owner 已接受）**：一个保存响应却忽略 `previous_response_id` 的上游，在第一次增量时会生成一份没有上下文的回答。流式在 `response.created` 处终止，通常没有 usage；非流式要等生成结束才能核对，被丢弃的生成按上游报告的 usage 扣减，客户端延迟约为两次生成。owner 选择非流式也直接尝试增量并接受这一代价（design §3“非流式请求也探测”行）；`ignores` 在进程内永久生效，所以每个帐号加模型每个进程至多一次（§5.2）。缓解：消融第 33–35、84 项；`each_attempt_of_a_repair_is_charged_once` 与非流式行的余额断言。
- **P12 background 任务的生命周期（Medium）**：background 任务由服务的 `TaskTracker` 持有，客户端断开不停止它；关闭服务时与其他在途任务一样等待或终止（切片 1 的关闭规则）。消融第 55–56 项。
- **P13 ck-translate 的搬迁与按方向拆分（Medium）**：已审查的 Chat 编排移出 ck-server，Responses codec 按方向分到两个 crate（§2）。缓解：`slice_chat`、`slice_route` 全部保持通过；搬迁是复制加删除，不改函数体（§2.1 方式“照搬”或“改签名”）；共用语法的归属以编译器为准核对并记入 verification.md。
- **P14 xAI 的行为变化（Medium）**：原生续接生效时 xAI 会收到 `store: true` 与 `previous_response_id`，与旧服务（强制 `store: false`、删除引用）不同，上游因此保存对话（第 20 条）。不生效时逐字节等于旧服务（`xai_off_is_byte_identical_to_the_baseline`，消融第 79 项）；README 写明 `native-continuation-exclude: ["xai"]` 即回到旧行为。xAI 对未知引用的拒绝形状与是否回显未在真实服务上验证（不访问真实上游），回显核对与修复保证最坏情况只付一次 P11 的代价。
- **P15 开关的默认值（Medium，隐私）**：默认开启意味着未改配置的部署在升级后开始请求上游保存对话（P4、P14）。这是 owner 的选择（“On by default, can be disabled”）；示例配置与 README 把关闭方法写在显眼处。

### 待确认的问题

原 Q1–Q9 已由 owner 于 2026-11-20 回答，原 O1–O3 由父代理决定、O4 由 owner 决定（已定第 7–22 条）。O5 也已回答（design §3“2026-11-20：去掉旧执行臂”，用户选择“WS keeps full history”），保留原文供追溯：

- **O5 xAI 上游 WebSocket 轮是否也做原生续接（已定：不做，WS 轮照旧完整历史）。** 现在的写法（§5.3）：WS 轮的编码恒为 `Full`，帧与 546ca49d 相同（不带 `previous_response_id`、`store: false`）；原生续接只用于 xAI 的 HTTP 生成。理由：旧设计有意让 xAI 的上游 socket 不持有 transcript 与 response id 表（`ck-exec/src/xai_ws.rs:5-8@546ca49d`、`docs/STREAM-GOLDEN-CHANGES.md:16@546ca49d`）；WS 上的原生续接需要另一套按 socket 的绑定与失效规则，owner 这次的决定只说“xAI 加入自动探测”，没有说 WS。推荐：保持现在的写法，WS 轮完整历史；如需要，WS 的原生续接作为任务 7.5 内的单独决定。替代：WS 轮也按同一套规则取得与使用绑定（需新增 socket 级的绑定生命周期与断线处理）。

## 9. 实施归属

本说明由迁移图（`migration-map.md`）的 lane 实现：Responses/续接 lane 负责 §2 中 ck-data-control `continuation`、ck-server `responses` 模块与 `flow` 接缝、ck-translate 的编排与 Responses 客户端一侧；协议转换 lane 负责 Responses codec 的复制与按方向拆分（含已有 Chat codec 两侧的移动）；OpenAI-compatible 与 xAI 的 provider lane 各自负责 §2.1“上游”表中的行；配置 lane 负责 §4 的键；观测 lane 负责把 §2.4 的日志字段并入基线请求日志。各 lane 的划分、依赖次序与并行安排以迁移图为准；本说明只规定行为、归属与验证。每个复制文件头注明来源路径与 SHA（参考扩展的移植注明扩展路径与行号），函数体改动逐处记入 verification.md。

**新增行为（基线没有，保留先失败后通过的用例、§6.4 消融与 High 风险的独立审查）：**

| 部分 | 风险 | 理由 | 用例与消融 |
| --- | --- | --- | --- |
| 原生续接的取得、确认（流式与非流式）、`ignores` | High | 决定何时发增量；错了会丢失上下文或跨帐号共享能力；非流式的确认是金钱路径 | §6.1 探测组；消融 31–36、84–85 |
| 一次修复与重试栅栏、引用失败识别 | High | 新的重试种类；提交语义与每 attempt 一次结算 | §6.1 引用失败组；消融 37–48 |
| 验证冷却（`Learned`） | High | 移植扩展的状态机；探测权与递增 | §6.1 进程内组、§6.3 `learned_*`；消融 49–54 |
| xAI 的原生路径 | High | 改变 xAI 发往上游的 `store` 与引用；不生效时必须逐字节等于基线 | §6.1 xAI 组；消融 79–83 |
| OpenAI-compatible 的 `/responses` 优先与改发 Chat | Medium | 新的上游请求形状；改发必须是同一 attempt | §6.1 线路组；消融 25–30 |
| 原生续接开关 | Medium | 隐私面（上游是否保存对话）；默认开启 | §6.1 开关组、§6.3；消融 72–78 |
| 绑定（`Index::native`/`bind`/`invalidate`、`LearnKey`、信封） | High | 作用域与 `LearnKey` 匹配决定原生引用是否跨控制 key、跨帐号泄露 | §6.1 探测组与作用域组；消融 17–23、63 |
| 日志并入请求日志 | Low | 字段搬家；不写引用 | `secrets_and_references_stay_out_of_logs`；消融 70、86 |

High 部分各自写一页实施要点（输入、输出、改动的 hunk 列表）后再写代码，实施后逐 hunk 消融，并接受一次不同模型族（gpt-6.1-sol，核对实际服务的模型）的独立审查。

**直接迁移（以随迁的基线测试通过为准，不另做先失败与消融；接受一次全新上下文的 diff 审查）：**

| 部分 | 基线测试 | 风险 |
| --- | --- | --- |
| Responses codec 两侧、`boundary`、`signature`、`history`（expand/splice/project） | `responses_codec` 118 个、`history_tests` 6 个、`signature/tests.rs`（§6.2） | Medium：体量大但机械；风险在漏掉依赖或改动路径时悄悄改变协议细节 |
| 保留索引、发布屏障、`Refused`、`GET`/`DELETE`、background 与 cancel、`begin` | 旧 `tests/responses_state.rs` 13 个用例的改写（§6.2 表）与 §6.1 基本组、background 组、作用域组 | High（发布屏障、双门与流保留改变已审查的终态门与流生命周期，P2、P10）——这几项按 High 处理：消融 4–9 与独立审查；其余 Medium |
| ck-translate 搬迁 Chat 编排 | `slice_chat`、`slice_route`、`flow_tests` 不改断言 | Medium |
| `responses.ignore-client-store-false` | §6.1 `ignore_client_store_false_stores_the_turn`；非布尔值以基线观测为准 | Low |

整体验证（tasks.md 11.x）在成品上一次完成：全部随迁基线测试、§6.1 全部用例、§7 人工运行、与构建好的 546ca49d 服务的对照（错误体与 xAI 不生效时的上游 body）、全部门禁与 Docker 构建。涉及的任务（2.2、3.3、3.4、7.1、7.4、8.1、8.2、8.3）在完整范围实现并验证后勾选。
