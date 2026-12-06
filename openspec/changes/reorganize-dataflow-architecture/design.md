# 数据流优先的工程重组设计

## Context

本文定义新工程的数据组织与迁移边界，动机见 [proposal.md](proposal.md)。本次只保存设计，不创建 Cargo workspace，不修改现有运行代码。实现风险为 High。原草案已由 Opus 5.5 独立静态审查；本文按后续确认修订，不代表实现或高风险验证已完成。

### 1. 基线与证据范围

核查日期：2026-11-17。当前 HEAD、本地 `origin/master` 与远端 master 均为 `51de2d14871fb2590aaa985e4db6b9c9c5f4ac65`。下列源码位置均针对该基线；PR 状态是核查时的状态，不代表未来状态。2026-11-18 补记：PR #174 以 `03459f7d` squash 合入，决定 82 的记录以 #215 合入，master 现为 `546ca49d`。本节源码位置仍按 `51de2d14` 快照；任务 1.2 以不早于 `546ca49d` 的来源基线重新核对。

| 已核对的来源 | 状态与迁移意义 |
| --- | --- |
| [PR #39](https://github.com/prep-cook/cooker/pull/39) | 已合入且是 HEAD 祖先；内存配置状态、单 owner、完整 SQLite 镜像发布已经存在 |
| [PR #115](https://github.com/prep-cook/cooker/pull/115) | 已合入且是 HEAD 祖先；流续传、owner 鉴权、canonical usage reader |
| [PR #176](https://github.com/prep-cook/cooker/pull/176) | 已合入且是 HEAD 祖先；本地 Responses 历史、展开与跨凭据续接 |
| [PR #183](https://github.com/prep-cook/cooker/pull/183) | 已合入且是 HEAD 祖先；按 usage scope 记录、视频任务避免重复计量 |
| [PR #206](https://github.com/prep-cook/cooker/pull/206) | 已合入且是 HEAD 祖先；Responses 查询、删除、取消和后台执行 |
| [PR #210](https://github.com/prep-cook/cooker/pull/210) | 已合入；headers、idle、total 上游超时，旧执行路径与 live sessions 不在同一覆盖范围 |
| [PR #214](https://github.com/prep-cook/cooker/pull/214) | S1 汇总合入；PR 明确保留旧执行路径，scratch-direct upload 等仍待完成，未对汇总分支运行性能门禁 |
| [PR #174](https://github.com/prep-cook/cooker/pull/174) | 2026-11-17 关闭后同日重新打开，修复后 2026-11-18 以 squash 合入 master（`03459f7d`，head `fb3ac056`）；接受记录见 #215（`546ca49d`）。合入 16,384 字节帧（决定 81）、非对齐跨帧记录、批量分配、冷帧范围、doubling prefault 与按需求发布，以及 ck-exec 的按需求 flush、ck-server 客户端交付改用 egress reader、ck-translate 的 Anthropic/Gemini 请求内联媒体 flush 修复；这些不在 `51de2d14` 快照内，迁移须以含它们的来源基线为准 |

必须修正现状描述：`51de2d14` 快照中 `crates/ck-stream/src/lib.rs:21` 的 `FRAME_BYTES` 是 `50_000`；#174 合入后 master 为 16,384（决定 81，取代决定 57 的 4,096）。设计契约、代码事实、PR 描述和验证结果分别记录。

PR #174 处置：2026-11-17T10:25:55Z 曾因尺寸门禁失败和性能未达标关闭（[关闭说明](https://github.com/prep-cook/cooker/pull/174#issuecomment-6945355383)）；作者异议后同日重新打开并修复。修复提交为：尺寸拆分、16,384 字节帧（决定 81）、恢复 doubling prefault、帧状态映射 `MADV_NOHUGEPAGE`（被拒时降级）、在 cache 锁外分配 Stream。按决定 80 与 master pool 同机、绑核、交错对照：post-decay VmRSS −2.6%/−3.5%，TTFB p99 降低 30%–45%，small-64 req/s +28%。唯一剩余回退为并发 wall +3.0%/+4.3%（31 对），xz-dev 于 2026-11-18 接受（决定 82、`REQUIREMENTS.md` Exceptions，后续优化见 `docs/DEFERRED-OPTIONS.md`）。非 Claude 独立审查与 Zakkaus 第二轮审查均为 merge，`fb3ac056` 的 CI 全绿；2026-11-18T06:52:30Z 由 Zakkaus squash 合入为 `03459f7d`。

原列为复用候选的 `pool/cold.rs` 冷帧范围、`Pool::warm_cold_run` 批量 populate、批量 frame install、`Pinned::Run` 连续帧租约、decay bookkeeping 与按需求发布，已随 #174 成为 master 的 ck-stream 能力。新工程连同其测试一并复用，迁入时保持回归和同机对照，不再逐项评估是否采用。

`centralize-configuration-service` 的 OpenSpec 状态为 33/33 完成。已阅读其 configuration-service、configuration-persistence、managed-execution 三份规格。该状态不替代当前树的测试证据，也不意味着本次新增额度状态已经存在。

本次通过源码、现有测试内容、Git 历史及 GitHub PR 元数据核查，没有运行构建、测试、基准或真实上游请求。图索引对引用的关键文件未记录覆盖缺口，但这不构成全仓完整性证明。

模型目录参考 `xz-dev/AI-gateway` 的本地提交 `8fa23434d350515c764e8ccaaa0072f9031d59e3`。核查时远端 main 为 `6ec70234760be27e17e81d76710162afb7daf888`，领先的 5 个提交未改目录相关文件。目录服务是 TypeScript，`package.json` 的 `#core` 指向固定子模块中的 `metadata-core.ts`；复用规则、数据和测试不等于已有可直接链接的 Rust crate。

### 2. 当前实现与目标的差距

| 目标 | 当前证据 | 处理方式 |
| --- | --- | --- |
| 请求只携带小型元数据与数据引用 | `ck-exec/src/types.rs:23-38` 的 Attempt 仍携带具体 Store；上下文分散在 Exchange、Client、Runtime | 重组请求与 attempt 所有权，不重新实现 provider 协议 |
| 转换模块不负责具体存储 | `ck-translate/src/codec/mod.rs:342-391` 的接口直接使用 Writer、Lease、ScratchLease | 主要接口改造点；抽出转换所需的窄数据访问接缝 |
| 最早检查 key 和额度 | `ck-server/src/net/access.rs:20-84` 做入口鉴权；`runtime/state.rs:579-619` 在选凭据时使用观察到的上游配额窗口 | 保留鉴权和配额解析；新增独立额度模块，不把 cooldown 直接当客户端余额 |
| 客户端只发追加内容 | `inference/responses_state.rs:605-687` 已实现本地历史展开 | 直接复用并迁移测试 |
| 本地键到多个上游原生键 | 当前 Responses Entry 保存 owner、请求/响应流及单个生产来源；Codex WS 明确发送展开历史并删除 previous_response_id | 新增按目标与历史版本区分的绑定，不能宣称当前已具备通用 1:N 原生引用表 |
| 转换调度调用 provider | 当前依赖方向主要是 ck-exec 调 ck-translate；大量 provider 语义散布在两边 | 新工程采用 ck-translate 调 ck-provider；移动已有转换实现并调整依赖方向 |
| 配置逻辑独立于 SQL | encode/publish 已分文件；ConfigStore 仍直接持有 SQL 设施与管理层 HeldLogin | 保留完整状态与提交机制，隔离持久化效果和登录状态 |
| 对齐不进入控制逻辑 | pool/publication 已有 align(64/128)、租约与位置；#174 已合入 16 KiB 帧与非对齐记录 | 保留数据层实现，不新增全系统原语库 |
| 不内置 tokenizer | 当前执行契约存在本地 Counted::Local 和 tokenizer 路径 | 新工程显式不迁移本地计数回退，保留上游计数能力 |
| 额度异步保存与恢复 | 当前易失 usage 队列不是余额权威 | ck-quota 原子更新内存、后台串行保存 JSON；区分已扣减与已持久化 |
| 模型 path 与帐号前缀 | `ck-core/src/registry/dynamic.rs` 已有 credential_prefix、apply_prefix、execution_models | 抽取路由映射，不重新写前缀和别名算法 |
| 模型能力与目录 | registry.rs 的 ThinkingSupport、dynamic.rs 的 Spec 已含 thinking/context/模态；AI-gateway 已有来源合成 | ck-model-catalog 调 provider，用户覆盖最高、目录兜底；优先复用现有 Rust 类型与规则 |
| session 粘性 | scheduler.rs:1013-1038 的 pick_session 先查可用绑定；2372-2407 有恢复优先级不抢回会话的测试 | 直接迁移；随机只用于首次或重新选择，不能逐请求换目标 |

差距主要在生命周期、模块依赖和控制契约。没有测量依据给出代码复用百分比或性能提升比例。

## Goals / Non-Goals

**Goals:**

- 由控制模块决定做什么，由转换和 provider 模块解释数据，由各自适配器保存数据。
- 新工作区从空 Cargo workspace 开始，迁移既有代码、测试和优化；旧工程作为冻结的行为与性能参照。
- 完整交付覆盖全部现有 provider、协议和功能，唯一移除项是已确认的本地 tokenizer/计数回退。单 key/单目标仅用于内部验证共享路径，不是交付范围；未迁移项不能标为整体完成。
- 请求、attempt、续接历史、存储位置、usage scope 分别有明确标识与所有者；控制 key 不表示用户身份。
- 先复用 mmap 数据实现，转换接口不再要求它；不为证明可扩展性实现多种生产存储后端。

**Non-Goals:**

- 不新增加权、动态评分等未要求的负载均衡算法；只组合既有候选、粘性与明确的随机/有序选择规则。
- 不设计用户/租户身份系统、集群协调、xDS、插件注册框架或通用共享原语 crate。
- 首版不引入其他异步运行时、自制协程调度器、独立进程 worker 或为并行 I/O 建立进程间通信。
- 不新增本地 tokenizer、估算扣费、消费预留或严格不超额承诺。
- 不在此建设数据湖、可靠消息总线或通用账本。
- 不重写解析器、TLS、分配器或对齐算法来追求未经测量的优化。
- 不将“新建工作区”解释为部署、替换旧服务或删除旧功能。

## Decisions

### 3. 已确认的产品决定

以下决定来自本次讨论；旧工程行为不会因本文自动改变。

| 决定 | 记录 |
| --- | --- |
| 2026-11-17：两层额度 | 用户选择“客户端额度与上游凭据配额两层都需要” |
| 2026-11-17：ID 范围 | 用户选择“有效对象范围”；整数回绕允许，但不能重用当前仍占用的值，不要求跨重启唯一 |
| 2026-11-17：token 计量 | 用户：“我们内置不包括 tokenize”，“如果上游没有返回，那说明没消耗，乐观处理” |
| 2026-11-17：额度耗尽 | 用户：“如果一个 key 的额度扣为 <=0 那么就在开始检查的时候就会失败” |
| 2026-11-17：转换归属 | 用户指定 ck-translate 调用 ck-provider；provider 包含登录套餐、返回值标准化、默认并发等参数及内部数据到上游协议的转换 |
| 2026-11-17：额度恢复 | 用户选择“跨重启保留” |
| 2026-11-17：额度存储 | 用户指定独立额度模块负责算法、保存和并发安全；技术存储放在 ck-utils；第一版“json 加整体替换” |
| 2026-11-17：对齐边界 | 用户要求对齐在数据层处理，“禁止体现在逻辑中” |
| 2026-11-17：执行模型 | 用户要求首版使用 Tokio 和 Rust 自身的异步能力；I/O 繁重程序采用协程而非多进程 |
| 2026-11-17：网关模型 | 用户：“模型本身其本质是传统网关的path”，“上游 provider 本质是多个服务主机” |
| 2026-11-17：目录权威 | 用户指定 ck-model-catalog 调 ck-provider，目录兜底，“用户自定义配置优先级最高” |
| 2026-11-17：默认分发 | 用户要求合并候选、随机分发，并补充“随机我们也需要session粘性”，复用已有实现 |
| 2026-11-17：显式优先级 | 用户确认 A 是对外路由名，后续项是具体目标，目标列表“从左到右优先” |
| 2026-11-17：响应与保存 | 用户选择“响应不等保存”；正常关闭排空，异常崩溃可能丢失未保存扣减 |
| 2026-11-17：保存期间准入 | 用户选择“仅失败时暂停”；正常保存期间检查最新内存余额 |
| 2026-11-17：额度记录 | 用户选择删除重加和换 key 保留余额，充值/重置需显式操作；随后明确“key 只用于数据控制，跟身份什么的没关系” |
| 2026-11-17：身份边界 | 用户：“身份这些应该是外置监控的事情”；网关只保留技术控制引用，不管理人的身份 |
| 2026-11-17：完整兼容 | 用户：“现在有的需要原样兼容，不要删除任何有的功能”；随后确认继续当前变更并“保留此前排除项”，即不内置 tokenizer |
| 2026-11-17：PR #174 收尾 | 用户允许合并、参考代码或 rebase，要求最终 close 或合并；不等于批准性能回退例外，也不构成新架构实施授权 |
| 2026-11-17/18：PR #174 重新打开并合入 | 用户要求恢复 PR 后修复（「你关闭PR后作者生气了，你先假合并然后修吧」），并在 GitHub 上真实合并（「GitHub 上的合并操作」）；性能门槛与例外按决定 80–82；不构成新架构实施授权 |
| 2026-11-18：实施顺序 | 用户选择“Vertical slice first (Recommended)”：先实现 §15 第 3 步的首个纵向切片（任务 1.4），各层任务在完整范围完成前不勾选 |
| 2026-11-18：生成路径的本地估算（acceptance.md E1） | 用户选择“Remove; use the upstream's early count, else 0 (Recommended)”：Claude 客户端经非 Claude 上游时，`message_start` 的 `input_tokens` 取上游首块已报告的输入 token（如 Gemini `usageMetadata.promptTokenCount`），否则为 0；最终 usage 仍取上游回报；新工程不含 `tiktoken-rs` |
| 2026-11-18：控制 key 配置 | 用户选择“New control-keys list (Recommended)”：受额度控制的 key 写在新的 `access.control-keys: [{ref, key}]`，余额按 `ref` 归档，key 值可更换；旧 `access.api-keys` 原样保留且不受额度限制 |
| 2026-11-18：额度拒绝状态码 | 用户选择“429 / 503 / 403 (Recommended)”：余额用尽 429 `insufficient_quota`，保存失败 503 `quota_storage_unavailable`，key 尚无额度记录 403 `quota_not_initialized`；沿用 OpenAI 错误信封，既有认证与上游错误不变 |
| 2026-11-18：数据控制 crate 名 | 按“crate 沿用 `ck-` 前缀”的决定，§4 的 `cf-data-control` 改为 `ck-data-control` |
| 2026-11-19：请求 ID 用尽 | 用户选择“503 server_busy (Recommended)”：在途请求 ID 集合满时返回 503 OpenAI 信封，`type: server_error`、`code: server_busy`，与额度拒绝区分 |
| 2026-11-19：`quota init` 未知 ref | 用户选择“Refuse (Recommended)”：`--ref` 不在 `access.control-keys` 中时拒绝，先改配置再初始化余额 |
| 2026-11-19：在途请求上限 | 用户选择“Keep 65536 (Recommended)”：请求 ID 集合容量固定为 65536，不做配置项 |
| 2026-11-19：provider 名小写 | 用户选择“Record now, fix later (Recommended)”：ck-config 暂用 Rust 小写，与 Go `go_lower` 只在个别非 ASCII 名称上不同；在任务 2.x/6.1 扩展 provider 配置时改为共用 gostr |
| 2026-11-19：默认分发的未设置值 | 用户选择“Unset → random + sticky (Recommended)”：未设置 `routing.strategy` 时为随机，未设置 `session-affinity` 时为开启；显式配置的 round-robin、fill-first、weighted-round-robin、soonest-reset 与 `session-affinity: false` 保持旧行为。两者都未设置的旧配置行为随之改变 |
| 2026-11-19：显式优先级的配置形式 | 用户选择“Per-route YAML list (Recommended)”：新增按路由的 YAML 列表，例如 `load-balancers: [{name: A, targets: [provider/A, provider2/A, provider3/B]}]`；每个目标一档、从左到右，档内帐号随机且粘性；`provider/*` 只表示该 provider 下与路由同名的模型。没有 `load-balancers` 条目的路由用默认分发，旧 `routing.providers.order` 保留为全局回退 |
| 2026-11-19：旧 scheduling 的拆分 | 用户选择“Split it four ways now”：第二个切片就按 §4/§7 把旧 scheduler 拆到 ck-provider（候选合并与分发接口）、负载均衡策略（显式顺序）、ck-quota（上游凭据状态：冷却、并发；档内分发策略实现见下一行）与 ck-data-control（选择编排与 session 绑定），不先整体复制。各部分仍尽量照搬 546ca49d 的函数体与测试，按职责重新归属 |
| 2026-11-19：load-balancers 细则 | 用户选择：同一条目中同一 provider 出现在两个目标时本切片启动拒绝；条目名可与已暴露的裸模型名相同，由该条目接管该路由名，未列入的条目不再服务该名；全局 `routing.providers.exclude` 同样作用于其目标 |
| 2026-11-19：档内分发策略的位置 | 用户回答“逻辑实现都放在 ck-quota，但是 ck-provider 提供接口”，并确认包括默认随机：随机与旧 round-robin、fill-first、weighted-round-robin、soonest-reset 的实现都在 ck-quota，ck-provider 提供接口与候选数据，候选合并仍在 ck-provider；§4 表已按此更新 |
| 2026-11-19：第二个切片的范围 | 用户接受：目录三来源合成与 AI-gateway fixtures 留给 5.2（随第一个带内置目录的 provider），本切片只携带用户配置的能力并区分未知与 0/false；控制 key 的 session/LCP 作用域用其 `ref`，旧 `api-keys` 仍用 key 值；任务 2.1 本切片只抽控制边界接缝（DataRef、attempt 不再携带 `Store`），codec trait 收窄留给 2.1 其余范围。涉及的任务均不勾选 |
| 2026-11-20：不做渐进重构 | 用户：“我不需要了解所谓的切片，你来完成任务就行……我只关心架构和功能实现本身……你只需要给我一个完成的版本在最后即可，我不需要所谓的渐进重构，因为这个项目本身从来没有上过线”。中间状态不再需要可运行或兼容：切片只作内部工作划分，不再为中间状态保留过渡闸门、过渡视图或旧新两套类型；只就架构与功能细节向用户确认，最后交付完整版本。既有功能完整兼容的要求不变 |
| 2026-11-20：原生续接的启用方式 | 用户选择“Auto-detect per provider”，并补充“同时也尝试进行自动探测，因为支持的上游它传回会有 previous_response_id 这种数据”：原生续接不靠逐条目开关，由 provider 能力加运行时自动探测决定；上游返回的响应携带 `previous_response_id` 这类状态字段时视为支持。探测不得以丢失上下文的增量请求为代价 |
| 2026-11-20：OpenAI-compatible 的 Responses 线路 | 用户选择“Try /responses first”，并补充“说实话你可以参考我们给 pi-agent 写的 ~/Code/ai/openai-api-pi-extension/”：Responses 客户端请求 OpenAI-compatible 上游时先把完整历史发到 `/responses`；404/405/501 表示端点不存在且未执行，同一请求内改发 `/chat/completions`（不计重试）并按帐号与模型记住；`/responses` 可用时按响应学习原生续接。存储请求、引用被拒的识别、一次完整历史修复、验证冷却与探测规则参照该扩展的 response checkpoints 与 transports 文档及其测试 |
| 2026-11-20：协议转换代码按方向划分 | 用户选择“Split by direction”：ck-translate 负责客户端协议 ↔ 内部格式（解析客户端请求、把响应写回客户端、选择转换链）；ck-provider 负责内部格式 ↔ 上游协议（组装上游请求、标准化上游响应）及登录、套餐、默认值。同一协议两侧共用的语法代码只有一个所有者（ck-provider），ck-translate 调用它；ck-provider 不依赖 ck-translate |
| 2026-11-20：xAI 加入原生续接与开关 | 用户选择“xAI joins too”，并补充“这个功能因为涉及到 store: true 所以，是用户可以在设置里为某个 provider 或者默认关闭的，然后关闭后就只能每次都传全量了”；随后选择“On by default, can be disabled”。xAI 与 OpenAI-compatible `/responses` 一样参与自动探测（本轮需要保留时发 `store: true`）；Codex 保持 `store: false` 与完整历史。原生续接默认开启，配置可全局关闭或按 provider/上游条目关闭；关闭时不发 `store: true` 与 `previous_response_id`，每次发送完整历史 |
| 2026-11-20：直接协议对转换 | 问及基线 48 个不经内部格式、从客户端协议直接转到上游协议的协议对转换（约 4.2 万行）如何放置时，用户回答：“这个还需要吗，如果不需要我们删了，如果一定需要，那我们就用一个通用的内部协议对接即可，也就是 Rewrite onto internal format”。新工程不保留直接协议对：已由经内部格式的 codec 覆盖或不可达的删去；仍独立服务某条客户端/上游组合的，改为经通用内部协议按方向对接。既有功能完整兼容不变：每条组合的输出以 546ca49d 的既有 goldens 与对照为准 |
| 2026-11-20：非流式请求也探测 | 用户选择“Non-streaming probes too”：非流式请求也直接尝试增量；上游未认出引用时丢弃该回答、用完整历史重生成一次，被丢弃的生成按上游报告的 usage 计费；每个帐号加模型每个进程至多一次 |
| 2026-11-20：去掉旧执行臂 | 协议对审计（`pairs-audit.md`）后用户确认：新工程完成基线自身从旧执行臂（`Executors::execute`）到契约臂的迁移，不迁移旧臂。Antigravity 选择“Keep, as provider internals”：其重编码后运行的 CLIProxyAPI 协议对转换作为 Antigravity 自己的上游实现，封在 ck-provider 的 Antigravity 适配器内、不作为通用协议对暴露，字节级 goldens 继续适用，是“不保留直接协议对”的唯一例外。从协议对移到 codec 的路径（force-mapped 别名、Kimi 计数、Meta apply_patch、重建的 Interactions 上游）选择“Semantic equivalence”：语义与旧输出一致（id/时间戳屏蔽），别名正确改写模型名，不要求与 Go 字节一致。Devin、AI Studio、gemini-interactions 选择“Allow”：移到契约臂后也服务 Responses 客户端。xAI 上游 WebSocket turn 选择“WS keeps full history”：仅 HTTP turn 参与原生续接，WS turn 照旧 `store: false` 加完整历史 |
| 2026-11-22：AI Studio 流式事件完整返回 | 用户选择“完整返回（推荐）”：同一个中继数据块内的每条有效 SSE 事件都交付给 Chat 客户端。`stream_openai_two_events_one_chunk` 中，旧服务只返回 `he`，丢掉结束信号且未记录用量；新服务返回 `hello` 和正常结束信号，按上游报告的总量扣 5 个 token。畸形调用的错误行为不变 |
| 2026-11-21：输出 token 统一包含思考 token | 用户选择“统一为包含思考”：规范内部格式的输出 token 包含思考 token，Chat 客户端的 `completion_tokens` 含 `completion_tokens_details.reasoning_tokens`（OpenAI 定义，与其他 Gemini 路径一致）；Interactions 上游（gemini-interactions、Devin）在 Chat 客户端上的 `completion_tokens` 因此大于 546ca49d（如 22→26），总 token 数与额度扣费不变，不为单一来源保留例外 |
| 2026-11-20：目录兜底默认开启 | 用户选择“On by default”：ck-model-catalog 的目录兜底（用构建时打包的 models.dev/modelparams 数据补齐 provider 未描述的上下文长度、最大输出、输入/输出模态与 thinking 档位）默认开启，只在 `/v1/models` 列表与 Codex 客户端目录中补齐旧服务未返回的字段，已返回的字段不变，不影响实际请求；配置 `model-catalog-chain: []` 关闭后输出与 546ca49d 相同 |
| 2026-11-20：请求日志只有一套 | 用户选择“One set”：保留旧服务的请求日志、usage 记录与 RESP 输出，把 attempt 序号、公开路由、实际目标等字段加入其中，不另设每个 attempt 一行的独立日志 |
| 2026-11-20：第三个切片的 Responses 范围 | 用户选择“Pull in, background too”：第三个切片迁入 `POST /v1/responses`、`GET`/`DELETE /v1/responses/{id}`、完整 Responses codec，以及 background 与 cancel 生命周期；涉及的 2.2、7.1、7.4 等任务不勾选 |
| 2026-11-20：ck-translate | 用户选择“Create it in this slice”：第三个切片建立 ck-translate，负责选择入口/出口协议与转换链编排并调用 ck-provider（design §4） |
| 2026-11-20：续接的其余规则 | 用户接受：历史访问作用域——控制 key 按 `ref`，旧 `api-keys` 按 key 值加来源头（同旧服务），开放访问共用一个作用域；原生绑定只用于它所属的那一轮（`ResponseId`），不沿链回溯更早的轮；只在本轮需要保留时向上游发 `store: true`，`DELETE` 只删本地历史与绑定；原生引用被拒后的一次重建不计入重试、不冷却帐号、不释放 session 绑定。用户同时指出重构不应引入版本号：本变更里“历史版本”只指一轮（一个 `ResponseId`），不设整形/格式版本字段 |

额度模块在文档中暂命名为 `ck-quota`，对应用户的“ck-额度”；命名不改变上述职责。

### 4. 模块与依赖边界

先确定功能边界，不因表中出现一个名称就自动新增一个 crate。

| 模块 | 拥有 | 不拥有 |
| --- | --- | --- |
| 接入边界 | HTTP/WS 基础解析、资源限制、提取控制 key、创建请求上下文 | 用户身份、provider 选择算法、完整历史存储 |
| ck-data-control | 请求/attempt 生命周期、准入、路由匹配结果、目标选择编排、续接与重建、轻量数据描述 | token 算法、SQL、JSON 文件发布、协议编解码、物理布局 |
| ck-quota | 控制 key 余额、上游配额状态、并发算法、档内分发策略的实现（默认随机与旧 round-robin、fill-first、weighted-round-robin、soonest-reset）、内存结算、恢复与后台保存时机 | 用户身份、文件操作细节、tokenizer、provider 原始响应解析 |
| ck-translate | 选择入口/出口协议、转换链编排、输入输出连接、调用 ck-provider | provider 规则的第二份实现、载荷保留、余额扣减、重试决定 |
| ck-provider | 登录、套餐、thinking/context 等能力接口、候选合并及分发策略所需的接口与候选数据、协议转换、上游错误标准化、认证与传输适配 | 用户身份、目录兜底优先级、显式跨目标优先级策略、额度保存、物理布局 |
| upstream 实例（配置数据） | 地址、帐号/凭据引用、前缀、协议适配器、实际上游模型与能力覆盖 | 一份独立协议实现；不同实例可以共享同一适配器代码 |
| ck-model-catalog | 调用 provider 能力接口、用户覆盖、目录兜底、版本化目录与客户端展示 | 推理调度、用户身份、把元数据兜底变成可用帐号 |
| 负载均衡策略 | 显式目标列表及从左到右的选择次序；与已有 session 粘性组合 | 另存一份 provider 能力、协议转换或额度状态 |
| LLM 数据模块 | append 数据、读租约、位置、保留、淘汰、分配和布局 | 额度算法、provider 语义、配置数据库 |
| ck-config | 配置结构、控制键记录引用、初始化、校验、导入导出、不可变运行视图 | 用户身份、SQL、配置文件替换、请求期查库 |
| ck-utils | 命名明确的配置 SQLite 适配、额度 JSON/原子文件适配 | 额度政策、运行时全局状态、统一所有数据存储的抽象 |
| 观测模块 | 请求/attempt 事件、规范化 usage、脱敏、append 日志及指标 | 客户端余额权威、再次解析完整上游响应 |
| 应用组装层 | 注入各模块的能力、驱动流程、拥有任务和关闭顺序 | 重新成为包含所有领域规则的 Runtime |

`ck-translate -> ck-provider` 和 `ck-model-catalog -> ck-provider` 是目标调用方向。不能原样搬入现有 `ck-exec -> ck-translate` 依赖后，再添加相反依赖。协议转换所需的规范化事件/请求视图与 codec 保持同一语义所有者，随转换实现整理到 ck-provider 的 codec 边界；ck-translate 编排，不再定义另一份语法。DataRef 只持有数据访问与用途，不携带协议解析实现。

轻量 DataRef/请求描述由 ck-data-control 的领域模型持有，消费者只取得所需视图。这个小型 LLM 数据契约不是新建通用 primitives/core 包。ck-data-control 不反向依赖 provider 转换实现：它产生决定，应用驱动调用 ck-translate/ck-provider，再提交结果。ck-quota 通过自身输入输出接缝接入；JSON 适配器由组装层提供，避免 ck-utils 与领域模块相互依赖。

实际 trait、函数指针或闭包形式在首个切片中按调用关系确定。无需逐事件动态分发、插件注册表或泛化所有 I/O。

选择原因：将已有协议规则移到一个权威位置，明确数据控制与处理的方向。拒绝方案是给旧依赖图套一层 facade，长期保留两份实现。

#### 路由、目录与目标选择

公开模型名是 route path，不是所有上游共用能力的全局 Model 对象。route 指向目标集合；目标由 upstream 实例、帐号引用、实际上游模型和适配器组成。多个别名指向同一帐号时共享该帐号的配额、冷却和并发，不按公开模型名另建额度副本。

目录信息优先级为：用户自定义配置 > ck-provider 接口信息 > ck-model-catalog 兜底。目录合成只填补缺失信息，保留明确的 0、false 等值和字段来源；已有显式配置规则决定如何覆盖。调用 provider 接口不等于每个推理请求都远程查询，目录构建/刷新产生不可变视图供请求使用。兜底元数据不能创建未配置的目标、绕过 key 准入或证明某个帐号一定能执行。

上下文、输入/输出限制、模态和 thinking 参数分别保留语义。目标实际请求仍做逐 attempt 的能力校验；用户覆盖是元数据优先级，不是成功执行保证。不内置 tokenizer，因此不能声称精确校验了任意输入的 token 长度；已知请求参数可校验，剩余限制由上游返回标准化错误，不隐式估算、截断或降低 thinking 强度。

默认把同一路由的合法候选合并。先复用仍在允许范围且可用的 session 绑定；没有有效绑定时才随机选择并绑定。显式负载均衡规则把目标按书写顺序分档，首次或重新选择时从左到右取可用档，同档内帐号随机。高优先级目标恢复不主动抢走有效会话，沿用现有粘性边界；帐号失效、绑定过期或不再属于允许路由范围时才重新选择。

```text
public route A
  priority 1: provider/A  -> eligible accounts -> sticky/random
  priority 2: provider2/A -> eligible accounts -> sticky/random
  priority 3: provider3/B -> eligible accounts -> sticky/random
```

这里的 A 是对外路由名，B 是第三个目标的实际模型名。provider/* 形式表示目标路径范围，不是让 A 任意落到范围中不相干的模型。沿用现有前缀/别名解析生成目标映射，不按模型字符串的第一个斜杠猜 provider；帐号前缀、裸名暴露和 force-model-prefix 等现有配置语义随迁移保留。不另外发明文本配置语言。

session 标识独立于 RequestId，直接迁移 session.resolve、LCP、affinity 缓存与失效机制；不把每次请求的新 ID 当会话。具体路径规则不能被随机或 failover 绕过。入口协议由客户端 API 决定，出口协议由选定目标决定，例如 Anthropic 客户端可以调用 OpenAI-compatible 目标，不提前把整个请求绑定到一种 provider 协议。

#### Tokio 单进程执行模型

采用稳定 Rust 的 async/await 和 Future 表达异步过程，由 Tokio 提供运行时、任务、网络与同步能力。Rust 标准库提供异步语言和 Future 接口，不自带用于这些 I/O 的通用任务执行器；不依赖实验性 coroutine/generator 特性。

单进程允许 Tokio 多线程调度，不要求全部工作挤在一个线程上。配置、额度与流存储仍有各自状态所有者；异步不消除共享状态的同步要求，也不意味着每个请求对应一个操作系统线程。

| 工作 | 首版执行位置 |
| --- | --- |
| 上下游 HTTP/WS、超时与通知等待 | Tokio 异步任务，复用现有异步客户端与传输 |
| 请求/attempt 编排、额度状态转换 | 所属异步任务与明确同步边界，不通过 IPC |
| 小块协议解析与转换 | 流任务内有界增量执行，不为每个 chunk 另建进程或任务 |
| JSON/SQLite 编码、同步文件操作、fsync、原子替换 | 受控 spawn_blocking；持有输出资源直到实际工作结束 |
| 关闭与取消 | 组件停止准入、通知取消并等待所有所属任务，含 blocking 工作 |

Rust async 不会自动把同步磁盘或 CPU 工作变成非阻塞。不能在网络任务中执行长时间同步保存，也不能持有 std::sync 锁跨 await。额度保存顺序不因转到 blocking 线程而放松：由 ck-quota 串行准入保存工作，避免无限堆积 blocking 写入任务。

取消异步等待者不能停止已经运行的 spawn_blocking；关闭必须保留并等待其结果，随后才释放文件、工作目录和数据租约。推理 producer、客户端 reader 和 usage 结算的生命周期仍然分开，客户端断开不能丢弃属于服务的采集或保存任务。

不重写 Tokio 的调度、计时器、网络 reactor 或 blocking pool。使用 futures/bytes 等现有配套库不等于引入第二个运行时；不为满足这个边界删除必要的成熟协议客户端。首个切片选择纯进程内 HTTP/WS 路径，依赖外部辅助进程的 provider 能力列入后续迁移评估，不据此提前引入多进程架构。

### 5. 请求、attempt 与载荷引用

一个下游请求持有一个 RequestContext。它包含请求 ID、技术控制键引用、session、入口协议/操作、配置与路由视图、输入数据引用、续接意图和观测关联。它不包含人的身份、整份 body、复制的历史或任意模块可修改的全局配置。

路由匹配形成一个固定结果：公开模型 path、路由版本和允许的目标档位。目标选定后，BoundTarget 保存 upstream/帐号引用、实际上游模型、适配器与能力视图；后续转换不重复解析前缀。每次上游发送建立 AttemptContext，包含请求 ID、attempt 序号、BoundTarget、续接绑定、输出引用、超时和结果。重试保持请求标识，但创建新 attempt，并重新检查目标当前可用性。

```text
RequestContext
  request_id, control_key_ref, session
  config_view, route_match
  client_protocol, operation, input_ref, continuation
  |
  +--> AttemptContext #1 --> response_ref #1
  |
  +--> AttemptContext #2 --> response_ref #2

DataRef
  kind: document / media / live-session-metadata
  purpose: input / history / attempt-output
  source_handle, logical_range_or_cursor, generation
  semantic_metadata
```

DataRef 只描述数据用途、访问位置和有效期，不选择存储方式。kind 是领域枚举，不用一个任意整数让每个消费者猜测意义。

用户提出的“函数作为 class 属性”对应受所有权约束的数据访问能力：函数/闭包连同需要的环境，或窄的源/目标接口。生命周期必须覆盖访问过程，不能传递解除映射后仍可使用的裸地址。

单任务顺序阶段优先借用；跨任务共享时使用持有生命周期的 handle/Arc。不要把所有状态置于一个 Arc<Mutex<RequestContext>>，也不要把“只传指针”误解为所有转换零拷贝。重编码产生新字节是合理工作；重复复制未改变的完整载荷才是需要减少的成本。

转换接口要能消费分片、增量读取、在需要重建时重新打开已保留范围。它可以要求有界语义视图、终止信号和取消能力，但不能要求固定页、mmap 地址、SQL 连接或全量连续内存。媒体、完整字段校验和 JSON 请求不一定能在请求尚未完整时发送上游；流接口不构成任意协议都可提前发送的承诺。

### 6. 请求主流程

```text
Client -> RequestId -> control-key / quota admission
                           | reject -> error + sanitized log
                           v
                   decode client protocol
                           |
                           v
          canonical input -> validate -> continuation access check
                           |
                           v
              match model path -> allowed target groups
                           |
                           v
             usable sticky target OR ordered/random choice
                           |
                           v
        current credential/quota + target fence + concurrency lease
                           | rejected -> next eligible candidate
                           v
                    bind AttemptContext
                           |
                           v
         target continuation hit -> encode delta
         no binding              -> encode reconstructed history
                           |
                           v
                        upstream
                           | explicit cache miss before commitment
                           +--> invalidate binding -> rebuild once
                           |
                           v
                  canonical response stream
                    /              |              \
                   v               v               v
             client codec     usage snapshot    observation
                                   |
                                   v
                           in-memory settlement
                                   |
                                   +--> background JSON save
```

最早检查在昂贵 body 处理和上游发送之前完成 key 存在/有效性、余额及保存故障状态检查，不查询人的身份。协议语法、模型 path 和 body 内续接信息在输入可用后检查。先做与目标无关的客户端 fence，再为每个候选做目标 fence；一个目标不支持请求不意味着所有候选都失败。

目标选择只在允许范围内进行，当前凭据状态、额度观察和并发槽位在发送前检查。原生续接绑定在目标确定后查找，不能拿上一个帐号的引用给新帐号使用。ck-data-control 决定重建/重试，provider 返回标准化原因；额度保存错误不属于可以重发上游的原因。

首次向客户端产生可交付字节后禁止 failover；网络写失败不撤销该承诺。参数校验失败不发送上游，已发送的失败 attempt 仍结算实际返回的 usage。响应成功不等待额度文件保存，具体内存与持久状态的顺序见 §8。

#### 终态、并发与释放

请求不是一个同时代表连接、生成、结算和缓存的 done 布尔值。由请求 owner 驱动 attempt 状态，额度 owner 独立推进保存状态。

| 事件 | 必须完成的处理 | 释放边界 |
| --- | --- | --- |
| 入口拒绝/客户端文档无效 | 本地错误和关联日志，无上游 attempt | 释放输入临时资源；最后持有者归还请求 ID |
| attempt 失败，尚未 commit | 发布保留记录的终态，提取 usage，内存结算一次，再考虑下一个候选 | 上游实际结束后归还并发；失败流在 usage 不再引用其字节后丢弃 |
| 已 commit 后成功或失败 | 结束本 attempt，不 failover；完成 usage 及客户端协议终态 | 并发不随响应缓存继续占用；保留流按原有策略到期/淘汰 |
| 文档客户端断开 | 关闭该 reader，producer 与 usage 继续 | 不因客户端断开提前归还仍运行的上游槽位 |
| 显式取消、实时会话断开、WS turn 取消 | 沿用各协议取消语义；停止上游并收集已产生的 usage | 等待实际任务/传输结束后释放，不把发出取消当作已停止 |
| 额度保存失败 | 保留最新内存扣减、标记故障，拒绝相关新准入；已准入请求继续收尾 | 不把文件故障转换成上游重试或撤销已发送的结果 |
| shutdown | 停止新准入，结束并等待上游任务，收完 usage，再排空额度保存，最后关闭存储 | 保存未完成不得宣称正常关闭；不在 blocking 写入仍运行时释放文件所有权 |

直接复用 Exchange/Settled、Lease、TaskTracker 与既有完成门。usage 必须转成小型自持有快照，不因等待 JSON 保存而钉住完整失败响应。内部流终态先可供 usage reader 消费；客户端完成门只协调必要索引发布和内存结算，不等待额度磁盘同步，不产生“usage 等 done、done 又等 usage”的循环。

请求 ID 只在最后一个实际持有者释放时归还；后台保存按额度修订保存完整状态，不必持有每个请求 ID。RequestId、上游并发槽位、数据租约和历史保留不能共享一个释放时点。

#### 资源边界

复用现有单 exchange 的输入/响应/scratch 共同预算、metadata 限额、缓存 TTL 和容量。排队和后台任务保持有界；范围大小、容量不足、数据失效通过领域结果返回控制层，不暴露 frame/page 对齐细节。文档 producer 不因慢客户端暂停，但空间耗尽必须明确失败，不自动切换到另一种存储继续采集。历史淘汰同时使依赖它的本地重建与绑定失效，索引不能无限钉住大块数据。

### 7. 两层额度及乐观扣减

ck-quota 维护不同的数据域：

- 控制 key 余额：绑定技术控制键记录的可消费 token 数，与用户身份无关。
- 上游凭据状态：按 upstream/帐号及适用的模型范围维护配额窗口、观察值、冷却/可用性和并发限制；同一帐号的路由别名共享这些状态。

provider 负责把套餐、响应头、usage 和错误转换成带来源的观察值；ck-quota 负责如何用于准入。明确配置可覆盖 provider 默认并发值；未提供的值不能伪造为已确认额度。上游权威 remaining 快照和 token 扣减不能不加区分地作用两次。

客户端规则：入口剩余量大于零即可准入，不预估本次成本，不预留 token。规范化后的上游实际 token usage 用于结算，剩余量按 `max(remaining - charged, 0)` 更新。无符号实现使用防下溢扣减，不先做可能回绕的减法。

没有 usage 时按零扣减。这是明确的本地乐观规则，不是对 provider 实际是否计费的事实证明。观测保留 usage 未报告的状态，避免把缺失伪造成上游明确报告零。失败的 attempt 若返回 usage，同样结算。后续准入看到零时拒绝；不因余额刚归零而终止已经获准的请求。

例：余额 5 时两个请求都已准入，随后分别返回 8 和 3 个 token。余额最终为 0，观测仍记录 11，后续请求拒绝。允许这种超额，不增加估算器或预留算法。并发槽位的 acquire/release 独立于 token 余额。

计量复用现有 canonical usage/scope 模型：同一 scope 的新快照替换旧快照，不将累计快照逐条求和；对互相独立的 scope 使用既有规则。标准化器选择权威 total，或在协议明确时组合输入与输出；不把 total 与明细再次相加，不重复叠加包含在输入中的 cache token。媒体和工具计费维度继续保留各自单位，不擅自换算成 token。续传和多个读者不重复扣减。

不迁移 `ck-exec/src/tokenizer.rs` 等本地 tokenization 执行路径。count_tokens/input_tokens 操作只能调用上游支持的计数接口；不支持时走明确的能力拒绝，不偷偷生成一次回答来估算，也不把一次计数请求的返回值当作生成用量。

### 8. ck-quota 并发与 JSON 整体替换

ck-quota 是额度状态的唯一逻辑写入者，负责内存扣减、恢复、保存时机和故障状态。ck-utils 只执行 JSON 编解码、私有文件操作、同步与替换，不决定扣谁、何时重置或是否准入。第一版使用独立 JSON 文件，不使用 SQLite 保存额度。

明确区分 `live_revision` 与 `saved_revision`：前者表示当前已应用的内存额度，后者只在完整文件保存成功后推进。正常准入读取最新内存状态，不等待两者相等。

```text
usage snapshot -> atomic in-memory debit -> mark scope settled
                           |                        |
                           |                        +--> client may finish
                           v
                owned single background writer
                           |
                    snapshot revision N
                           |
        encode -> private temp -> file sync -> atomic replace
                           |
                      directory sync
                           |
                 advance saved_revision to N
                           |
            newer live revision? -> save latest state
```

短临界区内完成 read-modify-publish 内存转换，网络执行和文件 I/O 不持有该锁。后台只允许一个 writer，完整镜像按修订顺序保存；较旧保存完成只推进 saved_revision，不能把内存恢复成旧快照。如果写入期间又有扣减，继续保存最新完整状态，不把每个请求都变成无限排队的磁盘任务。同一额度文件只能由一个进程拥有，复用原生文件锁。

正常保存期间，余额仍大于零的新请求立即按当前状态准入；不能因 dirty/saving 状态而等待 fsync。内存扣减完成后客户端响应可以正常结束，保存完成才表示 durable。当前 scope 的单次结算标记防止重复扣减；文件重试不重放 usage，不以可复用 RequestId 作为持久幂等键。

保存失败进入明确的故障状态，拒绝依赖该额度文件的新请求，返回本地存储不可用错误而非余额不足；不无限等待、不重新发送上游。已准入请求继续收尾，其后续 usage 仍更新内存。保留最新状态，不退回旧余额；同一 owner 负责重试保存，成功覆盖当前待保存状态后才解除故障。替换后目录同步失败也按失败处理，不能假设磁盘已回滚。

原子替换不等于持久性。镜像在目标目录中以私有临时文件构造，文件同步、原子替换、目录同步完成后才推进 saved_revision。文件、备份和目录保持私有。正常关闭先停止新的扣减来源、收完在途 usage，再排空后台写入；无法完成时报告未完成的关闭，不能声称已保存。

已落盘额度跨重启保留。异常崩溃可能丢失最后尚未保存的扣减，包括客户端已经收到成功响应的请求；这是用户选择异步保存的明确取舍。坏 JSON、缺少应有的额度记录或不支持的格式不得静默恢复成满额。第一版不新增事件日志、WAL 或恢复未保存请求的账本。

#### 控制键记录生命周期

额度文件保存格式版本、修订和控制键记录引用对应的余额，不保存 API key 明文或人的身份。控制键记录引用由配置记录持久保存，ck-quota 使用它关联额度；它不是用户 ID，也不是会回绕的请求 ID。不能依据用户名、邮箱、外置监控身份或相同人员来合并余额。

| 操作 | 额度语义 |
| --- | --- |
| 首次创建控制键记录 | 显式初始化额度；额度记录建立成功前不开放该 key，重启加载不能代替初始化命令 |
| 同一记录更换 key 值、停用再启用 | 保留原余额，不创建新消费预算 |
| 删除后恢复/重加、配置历史恢复 | 沿用保留的控制记录与额度，不因条目暂时不可见而重新授额 |
| 充值或重置 | 显式 ck-quota 操作，不是配置重载或变更身份的副作用；成功确认前保存增加后的授额 |
| 删除时仍有在途请求 | 禁止新准入，仍将最终 usage 记入原控制记录；不能先清除记录再丢弃扣减 |

配置与额度不跨文件伪装成一个事务：新记录先准备额度再开放，删除先关闭准入且保留额度记录；恢复找不到对应记录时明确失败，而不是自动补满。配置结构与控制键生命周期仍由配置/管理入口统一驱动，不增加用户账户系统。

新工程的完整备份至少包含配置 SQLite 快照与额度 JSON。取得一致备份时暂停相应变更并排空额度写入，或在服务正常停止后收集。旧工程单数据库备份的保证不能宣传为新工程完整额度恢复保证。

### 9. 本地续接与上游绑定

区分三种不同状态：本地可重建历史、上游原生续接引用、上游 prompt cache。prompt cache 可能降低计算费用，却不一定允许客户端省略历史；不能把其命中标记当作原生续接键。

```text
(control_key_scope, local_history_key, revision)
  |
  +--> canonical history DataRef
  |
  +--> target A: native reference + represented revision
  |
  +--> target B: native reference + represented revision
```

每条绑定标明 provider/endpoint、凭据身份、模型或会话兼容范围、表示的历史版本、原生引用及有效状态。需要时包含影响可复用语义的整形版本。一次新追加产生新的历史版本，不原地修改旧版本；并发分支不能互相覆盖。

按 §4 的路由范围、session 粘性及首次/重选策略确定目标，再读取兼容的原生绑定；原生缓存命中不能绕过这些限制。现有 owner 校验在这里是技术控制作用域隔离，不是人的身份。key 有效性与数据访问检查在历史、绑定和 cursor 查询之前完成；原生引用不跨控制作用域泄露，跨凭据签名或加密 reasoning 仍受 provenance 约束。

上游明确拒绝失效引用且尚未对客户端提交响应时，控制模块废弃该绑定，调用既有 history expansion，以完整语义重建并创建下一 attempt。同一失败绑定不循环重试。本地历史缺失时明确返回错误，不能发送增量冒充完整历史。provider 不支持原生续接时直接走完整编码，不制造一个假的上游 key。

一般超时、断连、任意 404 不能归为 cache miss：无法确定上游是否已执行的重发有重复消费风险。保留现有错误分类与重试边界。发布新的绑定只指向已确认的对应历史版本，不从半条失败响应构造可继续历史。

复用来源是 `responses_state.rs`、`ck-translate/src/responses/history/expand.rs`、`codec/provenance.rs` 及其现有测试。现有 Codex WS 主路径发送展开历史，因此原生 delta 发送是新增能力，不是只改字段名。

### 10. uint 标识与有效期

使用固定宽度无符号数表示本地请求 ID、attempt 序号和自然非负计数；第一版 RequestId 采用 u64 语义。Rust 没有通用的 `uint` 类型；内存索引仍可使用 usize，空间敏感字段保留合适宽度，不为统一外观扩大所有结构体。

RequestId 分配使用原子递增并允许回绕。候选值还须在当前有效身份集合中原子取得占用权；冲突就尝试下一个，不把旧对象当成新对象。有效范围包括仍运行的任务、保留流、可恢复的当前请求状态，以及仍依赖该身份的未结束处理。最后一个有效持有者释放后才能复用。集合容量耗尽应明确拒绝，不能无界搜索或碰撞复用。

原子加法只解决取号竞争，不负责发布请求对象。对象可见性和集合操作使用成熟同步机制。这里只统一请求相关号，不替换已有存储 generation 的有效期保护，也不允许额度、文件偏移或配置修订随之回绕。

不同对象不能混用 ID：请求 ID 不等于响应流 ID，不等于会话历史键，不等于 provider 原生引用。外部协议要求的字符串 ID、签名、浮点/小数、缺失值保留其语义；不能强制转成 u64。计费维度已有 Count/Decimal/Text，迁移必须保留。

历史日志可出现重复的请求整数；时间、日志文件/运行上下文辅助解释，但不宣称跨重启全局唯一。对外续接仍做控制作用域与对象有效性校验，RequestId 不是访问凭据，也不直接替代外部响应 ID。控制键记录引用和 session 标识也不使用每请求重新分配的 ID。

### 11. 配置与存储领域

ck-config 的“全生命周期存在”表示服务持有当前配置视图，而每个请求捕获一个不可变版本。路由、前缀映射和目录视图按请求保持一致；每次 attempt 仍读取当前凭据可用性、撤销、冷却、并发和额度观察值，不能从旧配置复活已撤销帐号。解析、校验和目录编译在配置接受/目录刷新时执行，不在每个请求上重复 SQL/YAML/JSON 解析。

入口控制 key 的禁用或删除阻止新准入；已经发出的请求按既有生命周期收尾，后续重试不得重新使用已撤销的上游凭据。余额耗尽允许已准入请求继续，不等于可以绕过凭据撤销或数据访问检查。恢复流和管理请求仍检查当前 key/访问作用域。

配置持久化继续复用完整状态编码与原子发布。完整持久状态不等于运行时 Config：原始凭据、资源身份、历史和已有冷却记录不能在抽取时丢弃。凭据恢复与配置历史恢复仍是不同领域。

ck-utils 内部按职责使用命名子模块，例如配置 SQLite 适配和原子 JSON 文件适配；不提供一套同时覆盖配置、日志和 LLM body 的通用数据库接口。配置接受与文件效果分开后，仍保留 validate -> durable publication -> install view -> ordered notification 的顺序，以及已有 pending recovery 行为。

| 数据域 | 第一版存储 | 语义 |
| --- | --- | --- |
| 配置及已有凭据持久状态 | 独立 SQLite 镜像 | 内存查询，显式持久化，继续复用单 owner |
| 客户端额度与需持久化的额度状态 | 独立 JSON 完整镜像 | ck-quota 决定更新，ck-utils 原子保存 |
| 请求/attempt 日志 | append 文件 | 脱敏、轮转；不是余额权威 |
| LLM 请求/响应 | 现有 append 事件流与 mmap 位置 | 保留、租约、续传和淘汰 |
| 续接绑定/会话索引 | 有界内存元数据 | 生命周期依赖其历史数据；不擅自承诺重启续接 |
| Realtime/Live | 传输帧与元数据投影 | 不强制记录完整媒体 backlog |

选择独立领域存储，而不是共享 SQLite 或通用 Storage 原语。重组的目标是让每个领域只关心自己的状态与效果。

### 12. 对齐与低拷贝边界

必须分别讨论物理地址对齐、分片连续性、协议记录完整性，以及配置预编译。它们不是同一种“对齐”。

输入和数据访问边界负责必要限制、增量解析及局部拼接。原始数据、内部事件和 provider 编码输出各有自己的写入边界；转换产生新字节时，仍由数据层满足布局，不由业务控制层重新整理。

| 问题 | 所属位置 | 控制层看见什么 |
| --- | --- | --- |
| 热点原子变量/cache line false sharing | 分配与对象布局 | 普通计数/状态接口 |
| slice 连续范围不足 | 数据访问/协议解析 | 有界可读视图或增量输入 |
| SSE/JSON/UTF-8/base64 跨输入块 | 协议适配器状态机 | 完整语义事件或需继续输入 |
| mmap 页/frame 布局、补齐、回收 | LLM 存储实现 | 逻辑位置与租约 |
| 配置格式到运行视图转换 | 配置加载/发布 | 已校验的版本化视图 |

约束：

- 不要求客户端以特定对齐发送 TCP/HTTP chunks；合法数据任意分片应产生相同语义。
- 不为让每个事件页对齐而填充所有 SSE 记录；记录跨 frame 不意味着必须复制。
- 不默认把 body linearize/toString。只在算法确实需要时拼接最小范围，并计入资源预算。
- 不在 ck-data-control、ck-quota 或路由分支中出现页大小、frame 补齐、对齐算术或存储选型。
- 不给所有上下文统一加 64 字节 padding。热点隔离和 per-worker 优化需要数据；不凭“未对齐必然慢”重写。
- 不要求 xDS 或共享 protobuf。配置模型预编译的目标是避免请求期重复转换，不是无转换地直接使用所有控制面数据。

Envoy 的 Buffer 接口提供 getRawSlices、reserve/commit、drain、move 与 linearize。固定源码显示 linearize 仅在所需前缀不足以连续访问时复制；move 的某些路径也会合并或复制。不能把所有 slice 描述成引用计数对象，也不能把 move 当作绝对零拷贝保证。

当前 ck-stream 已有 align(64/128)、位置、租约、fallocate 与页面操作。#174 合入的非对齐跨帧记录、批量分配和 demand flush 已是 master 的 ck-stream 能力，随其回归一并复用。输入限制与有效性检查保留；frame 大小、批量数和缓存行布局仍为实现细节，不写入领域数据模型。

### 13. 观测模型与外部分析

借鉴 Envoy 的请求上下文与逐 upstream attempt 观测，而非复制 filter 插件框架。

| 记录 | 最小事实 |
| --- | --- |
| Request | 请求整数 ID、脱敏控制键引用、session、公开路由、协议/操作、视图版本、整体结果与时间 |
| Attempt | 请求 ID、attempt 序号、目标/帐号引用、实际上游模型、粘性/重选及续接结果、耗时、标准化错误、usage scope |
| Quota | 控制键记录引用、live/saved 修订、扣减与保存结果；usage 未报告时标明本地零扣减 |
| 数据层指标 | 分配与保留字节、复制字节、局部连续化、淘汰、发布与等待延迟 |

usage 不由日志反向驱动；provider 标准化一次，ck-quota 与观测读取相同结果。每个独立计量 scope 只结算一次，累计快照不逐条求和，重读和续传不追加消费。

请求 ID 不作为指标标签，避免无限基数。日志不记录完整凭据、原生敏感续接 key 或默认全量 prompt。现有 usage queue 有明文 key 的特权导出语义，不能原样当作新观测或数据湖接口。复用脱敏实现，不将该特权导出视作所有消费者的权限。

当前 usage/errors RESP 出口不提供持久 offset、确认或可靠回放；记录有订阅者时绕过内存队列，错误只发订阅者。其接口不能充当额度数据库或可靠数据湖总线。

人的身份关联由外置监控负责，网关不解析用户/租户身份，不为该关联输出 key 明文。未来需要分析时，由外部 collector 消费脱敏 append 文件或另行定义的导出接口。collector 处理位置、轮转、重复与保留窗口；请求整数不能单独充当跨重启全局关联键。第一版不内置 Kafka、对象存储客户端或分析数据库。

## Risks / Trade-offs

| 风险 | 处理 |
| --- | --- |
| 乐观额度在并发或上游无 usage 时超额 | 这是已确认政策；保留未报告标记和真实已报告量，不偷偷加入估算/预留 |
| JSON 全量替换有写入成本 | 单后台 writer 保存最新完整状态，内存准入不等磁盘；测量后再考虑优化，不引入第二数据库 |
| 保存错误被误当余额不足或无限等待 | 故障期间明确拒绝相关新请求，保留内存扣减，保存恢复后开放 |
| 成功响应被误解为额度已持久化 | 明确 live/saved 区分；正常关闭排空，异常崩溃可丢未保存扣减 |
| 原生续接键跨目标、凭据或历史版本误用 | 绑定完整身份与版本，先 owner 授权，保留 provenance 过滤 |
| 普通上游错误误分类为 cache miss 导致重复消费 | provider 明确标准化 cache-miss；仅允许在响应提交前按控制政策重建 |
| 可复用整数成为持久去重键或访问凭据 | 分离请求 ID、控制键记录引用、session、历史键、额度修订与存储 generation |
| 目录元数据被当作可用上游或用户身份 | 用户覆盖/provider/目录兜底只合成能力；实际目标仍检查准入，身份关联留给外部 |
| 每请求随机或恢复高优先级导致会话跳动 | 先复用有效绑定，只在首次/失效时执行随机或有序选择 |
| 拆 codec/存储造成性能回退 | 保留分片和位置访问，既有基准对照；拒绝用全量 Vec/String 桥接长期遮盖耦合 |
| ck-translate 与 ck-provider 形成循环依赖 | 移动转换实现到唯一所有者，由 translate 编排；不长期保留两套相互包装路径 |
| 对齐要求引出第二套分配器或每事件补齐 | 复用已含 #174 的 ck-stream，只在数据边界测量和调整 |
| 新 JSON 额度文件遗漏于备份 | 新工程恢复文档明确配置和额度两份状态，配置历史恢复不重置余额 |
| 旧行为在“重写”中被误删 | 完整兼容矩阵逐项验收，未迁移项阻止整体完成；本地 tokenizer/计数回退是唯一已确认移除项 |

## Migration Plan

### 14. 迁移来源与排除项

#### 完整兼容范围

以 §1 的固定 Rust 基线为准，保留其中实际支持的组合，不承诺每个 provider 支持每种协议/操作。新额度、目录与路由行为按对应规格验收；不能借这些增量删除原有操作、登录方式或管理入口。实现可以逐项落地，但下表任何未迁移项都阻止整体完成。兼容验收见 [existing-feature-compatibility](specs/existing-feature-compatibility/spec.md)。

| 功能族 | 固定基线入口/实现 | 必须保留及现有验证来源 |
| --- | --- | --- |
| provider 全集 | `ck-exec/src/lib.rs:184-222,328-349,402-416` 的字段、execute 与 supports | Claude、Codex、OpenAI-compatible 自定义实例、Gemini/Interactions、Vertex、AIStudio、Antigravity、xAI、Kimi/Platform/Coding 别名、Meta、Devin；保留 `exec_*` provider fixtures，不能只迁移 start 的新契约 arms |
| 文本与模型入口 | `ck-server/src/lib.rs:56-131`、`ck-core/src/format.rs:4-19` | Chat/Completions、Responses/Codex 路径、Messages、Gemini generateContent/Interactions、模型列表/详情；`routes`、`gemini_routes`、`codex_models`、`openai_compat_routes` |
| 原生协议细节 | `ck-translate` codecs、provider 整形、`REQUIREMENTS.md` 的 G5 例外 | streaming/non-stream、tools/reasoning/signatures、原生 compact、上游 count、Claude cloak 原始字节透传、扩展字段与错误形状；`claude_passthrough`、`execution_contract`、codec goldens |
| 媒体与延迟任务 | inference 的 images/speech/videos/xai_deferred、Executors 的 job binding | 图像生成/编辑/查询、语音、原生与 OpenAI 视频接口、内容获取、deferred chat；job 查询固定原目标且不重复计量；`exec_media`、`media_go`、`stream_media`、`exec_xai` |
| 会话与保留流 | Responses state、streams、sessions、websocket、realtime、AIStudio relay | 查询/删除/取消/background、流续传、Responses WS、Codex/xAI 上游 WS、Realtime/Gemini Live/AIStudio relay；`responses_state`、`stream_resume`、`stream_duplex`、`realtime`、`aistudio_relay` |
| 登录与帐号生命周期 | cooker/main 登录 flags、management OAuth、Executors prepare/refresh | OAuth/device/browser 登录、导入、自动/强制刷新、撤销、代理/自定义头、来源隔离；现有 CLI 单元测试、`management`、`quota_probe_go` 和 provider auth fixtures |
| 路由与能力 | registry、scheduling、inference/model_router、model_updater | 前缀/别名/exclusions、已有显式选择策略、粘性/LCP、冷却/并发、judge 路由、模型更新、web-search/payload/thinking 整形；`scheduler_attempts`、`soonest_reset`、`catalog_sources` 及模块测试 |
| 配置与管理 API | management/api.rs:725-925、store/config_store、cooker/config_cli | admin/v1、v8 和现有 v0 别名、资源编辑/导入导出/历史恢复、凭据批量/下载/刷新、管理 session、API-call/日志/usage；`admin_contract`、`management`、`manage_go`、`legacy_go` |
| dashboard、TUI、CLI | `ui/src/app/routes.ts:44-95`、`ui/src/features`、`cooker/src/tui`、main/config_cli | 现有页面、账户/provider/key/model/payload/usage/log/config 操作、连接指南、远程/本地 TUI、登录/config 命令、语言/主题/可访问性；UI checks/browser 用例与 TUI golden/e2e |
| 运维与观测 | net、observability、discovery、Dockerfile、现有 bench | 监听器/TLS/代理、health/safe mode、日志/metrics/pprof、usage/errors RESP、发现与关闭生命周期、Linux Docker 交付；`resp_protocol`、`usage_routes`、`stream_redaction`、既有 size/idle/alloc gates |

入口 key 是技术控制键，仍保留现有 key 有效性和管理会话验证。未启用新额度政策的既有入口（含已配置允许匿名的入口）维持原准入行为；启用额度控制必须显式建立记录。已启用后记录缺失/损坏不能退回未限额模式。外置身份关联不删除 dashboard 的安全 session 或 provider 自己的登录。

现有受控凭据/配置导出仍按原有管理权限提供，不把它转换成公开观测数据；新日志和外置监控出口只使用脱敏引用。现有模型路由器等能力也不因默认随机或有序目标新增而被移除。

| 能力 | 现有来源 | 迁移策略 |
| --- | --- | --- |
| 请求/attempt 管理 | ck-server/inference/dispatch、streams、runtime Lease/Outcome | 抽取生命周期；不搬整个 Runtime |
| provider 登录、套餐、配额与认证 | ck-exec 各 provider、quota、OAuth/refresh 相关模块 | 归入 ck-provider，保留来源与默认值语义 |
| 前缀、别名与目标映射 | ck-core/registry/dynamic.rs 的 credential_prefix、apply_prefix、execution_models | 抽取现有 Rust 实现，区分公开 path 与上游模型 |
| session 粘性 | scheduling/session、affinity、lcp、scheduler.pick_session | 保留现有命中、过期、失效和恢复优先级行为 |
| 模型能力与目录 | cooker registry 类型；AI-gateway model-catalog 的 prepare/project、来源表及 fixtures | Rust 能力先复用，目录行为和数据迁移；不引入 Node/Lua 运行栈 |
| 协议转换 | ck-translate/codec、anthropic、responses、gemini、media 与 ck-exec 整形代码 | 搬实现、改接口和调用方向，不重新写协议规则 |
| 历史/续传 | responses_state、responses/history、codec/provenance、streams/resume | 保留 owner、版本、签名来源与断连语义 |
| 流存储 | 已含 PR #174（`03459f7d`）的 ck-stream | 以不早于 `546ca49d` 的主干基线整体复用，连同其测试与 `bench/stream` 门禁；不再逐项评估 #174 |
| 配置持久化 | store/config_store 的 state/resources/encode/published/notifications | 分开领域与效果，不丢完整状态、pending recovery 或原子发布 |
| 额度磁盘保存 | 现有私有文件、原生锁、同步/原子替换技术 | 抽取可复用部分用于 JSON；不把 SQL 业务直接搬入额度模块 |
| usage 与日志 | usage_snapshot、usage_record、request_logging、redact | 保留 scope/维度/脱敏，连接新请求身份和 ck-quota |
| 本地 tokenizer | tokenizer、tokens 相关调用及本地 Counted 分支 | 不迁移为执行能力；检查依赖闭包后移除新工程中无用依赖 |

复用意味着代码来源可追踪、测试随迁移走，不意味着让新 workspace 永久通过 path dependency 依赖旧工作区。保留许可证、notice 和必要 fixture；不复制构建产物、密钥、真实配置或完整旧框架。

### 15. 纵向切片

1. 冻结来源 SHA（不早于 `546ca49d`，含 #174 与 #215）、能力和验证清单，并按该基线重核 §1 的源码位置。#174 合入只说明旧工程具备该能力，不能当作新工程迁移完成。
2. 在 `/home/xz/Code/ai/cooker-next`（包名 `cooker`、crate 前缀 `ck-`）初始化 Cargo workspace。按共享路径的依赖安排开发顺序，不再缩小 provider/协议交付范围。
3. 跑通一个控制 key、一个上游目标、一个现有文本协议。包含早期准入、路由结果、ck-quota 内存扣减、后台 JSON 保存、provider 转换和日志；响应及正常准入不等待保存。不包含本地 tokenizer。
4. 抽出 DataRef 和入口/出口转换接缝，迁移前缀、目标能力与目录来源规则。用两个 mock 目标验证同名路由、显式有序列表、不同实际模型名和既有 session 粘性；不新增加权或自适应 LB 算法。
5. 迁移本地完整历史展开，再加入原生 delta/1:N 绑定与失效重建。验证目标切换不复用错误帐号的原生 key、历史淘汰会使绑定失效。
6. 完成全部 provider、媒体、实时会话、Responses resources/background/cancel、上游计数、原生 compact，以及管理 API、CLI/TUI/dashboard 和运维能力。迁移旧 arm 的可达功能后才删除重复实现；缺失功能不能标为暂缓后宣告整体完成。
7. 迁入 ck-stream（含 #174）时保持其回归与 §9.3 同机对照（决定 80）。任何基准结论包含来源、编译参数、同机负载和重复测量，不把不同布局混为同一基线。
8. 行为和性能验收后另行决定替代旧服务。切换前备份配置与额度文件；回退不能恢复旧额度快照从而赠回已消费余额，且旧进程不应读取不支持的新状态。发布或生产切换不在本变更当前授权内。

### 16. 最小验收

- 无效 key、余额为零、上游 key 不可用在适用入口拒绝，且没有上游请求；错误有脱敏关联日志。
- 单 key 并发准入符合乐观政策；并发 usage 结算不丢更新、不下溢，后续请求在余额归零后拒绝。
- 上游不返回 usage 时零扣减且保留未报告标记；重复累计快照、续传和额外 reader 不重复扣减。
- 人为延迟 JSON 保存时，内存扣减后的响应仍可完成，新请求按最新余额准入；saved_revision 不得冒充 live_revision。
- 保存失败时明确拒绝相关新请求，但已准入请求继续收尾；恢复保存后开放，不重复扣减、不因旧快照完成覆盖新内存。
- 正常关闭排空保存后重启保留额度；异常崩溃恢复最后完整镜像，不声称保留未保存扣减。损坏 JSON 或缺失已有记录不恢复满额。
- 删除重加、同记录换 key、配置恢复不自动补额；在途 usage 记回原控制记录，网关不通过人的身份关联余额。
- 计数操作使用上游能力；缺失能力时不调用本地 tokenizer、不发送替代生成请求。
- 用户目录覆盖高于 provider 信息、provider 信息高于目录兜底；未知与显式零/false 不混淆，目录条目不自动生成可用目标。
- 公开路由 A 可以有序指向 provider/A、provider2/A、provider3/B；每次发送使用目标自己的模型名和能力，范围外帐号不能被前缀绕过。
- 首次/失效时按随机或显式顺序选择；有效 session 不逐请求换帐号，高优先级目标恢复不抢回会话，别名共享帐号并发/额度。
- Anthropic 入口与 OpenAI-compatible 出口可以独立组合，每个 attempt 重新做目标 fence，不因第一个目标不支持就跳过其他合法候选。
- 本地续接支持完整展开；原生引用命中只发增量；明确失效只重建一次；本地历史缺失明确失败。
- 两个目标的原生 key、不同 owner、历史分支及凭据签名互不混用。
- 客户端响应提交后不 failover；上游失败已有 usage 仍结算；文档流与实时会话断连语义分别验证。
- 以测试小整数域迫使 ID 回绕，仍被流/任务持有的值不重用；释放后可复用，不将其当持久身份。
- 同一 SSE/JSON/UTF-8/base64 输入采用不同分片方式得到相同语义；控制与额度模块不出现物理对齐逻辑。
- 配置快照、持久化失败、凭据撤销、恢复和有序通知保留现有回归用例。
- 上游槽位跟随实际执行结束释放，不跟随客户端断开或缓存淘汰；失败流在自持有 usage 提取后可释放，不等待额度落盘。
- shutdown 停止准入、结束 producer、收完 usage、排空保存后再释放所有权；未保存完不得宣称正常关闭，不解除仍有租约的数据存储。
- 慢磁盘保存期间网络任务仍可推进；取消 async 等待者不让 blocking 写入脱离所有者，退出必须等待实际保存完成。首版运行不依赖第二个异步运行时或进程 worker。

首先迁移现有 `ck-server/tests/{responses_state,stream_resume,stream_usage,stream_pipeline}.rs`、配置 store 测试、scheduler 的 session 粘性用例，以及相关 codec/provider mock。目录使用 AI-gateway 的 membership/metadata fixtures 与 cooker registry 用例核对语义；不宣称其 TypeScript 测试已在 Rust 上通过。新增测试只覆盖新增契约或移动造成的边界风险。JSON 持久化使用真实私有临时目录与故障注入，网络使用本地 mock，不测试真实 provider 账户。

## Open Questions

以下细节不改变上述数据流与已确认政策，可在对应切片准备时确定：

- 额度模块最终英文名称（引入该 crate 时确定）。新工作区路径与项目名已于 2026-11-18 确定：`/home/xz/Code/ai/cooker-next`，包与二进制沿用 `cooker`，crate 沿用 `ck-` 前缀；本地 git，暂无远端。
- 内部切片的具体先后由依赖和现有 mock 决定；所有既有 provider/协议都在最终交付范围，不再作为用户的范围选择题。
- 配额 JSON 的具体文件名和首版测量参数；不改变异步保存、单 writer 与失败暂停准入的既定语义。
- 既有套餐/并发默认值中，哪些具备可验证来源，哪些必须表现为未知或由配置指定。
- 各 provider 原生续接能力、失效错误和有效期的明确矩阵；不支持原生续接的目标始终可走完整编码。

## References

旧工程引用固定在 `51de2d14` 快照（§1）；迁移时按任务 1.2 冻结的来源基线重核。

- [现有状态与并发契约](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/docs/STATE-AND-CONCURRENCY.md)
- [现有执行契约](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/docs/EXECUTION-CONTRACT.md)
- [现有内部流契约](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/docs/INTERNAL-STREAM.md)
- [配置服务变更](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/openspec/changes/centralize-configuration-service/proposal.md)及其三份规格
- [现有前缀和别名](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-core/src/registry/dynamic.rs#L982)、[thinking 类型](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-core/src/registry.rs#L43)
- [现有 session 选择](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-server/src/scheduling/scheduler.rs#L1013)、[恢复高优先级不抢回会话的测试](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-server/src/scheduling/scheduler.rs#L2372)
- [现有 attempt 释放约束](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-server/src/inference/streams.rs#L85)、[客户端完成门](https://github.com/prep-cook/cooker/blob/51de2d14871fb2590aaa985e4db6b9c9c5f4ac65/crates/ck-server/src/inference/streams/resume.rs#L178)
- [AI-gateway 目录合成](https://github.com/xz-dev/AI-gateway/blob/8fa23434d350515c764e8ccaaa0072f9031d59e3/services/routing/model-catalog/src/build.ts)、[TypeScript/共享核心依赖](https://github.com/xz-dev/AI-gateway/blob/8fa23434d350515c764e8ccaaa0072f9031d59e3/services/routing/model-catalog/package.json)
- [Envoy StreamInfo / FilterState](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/advanced/data_sharing_between_filters)
- [Envoy 请求生命周期](https://www.envoyproxy.io/docs/envoy/latest/intro/life_of_a_request)
- [Envoy upstream attempt 日志](https://www.envoyproxy.io/docs/envoy/latest/api-v3/extensions/filters/http/router/v3/router.proto)
- [Envoy 流控说明](https://www.envoyproxy.io/docs/envoy/latest/faq/configuration/flow_control)
- [固定版本 buffer 接口](https://github.com/envoyproxy/envoy/blob/0d7446a18fa5fff164f9a60baf4dc53f0dae6d6b/envoy/buffer/buffer.h)
- [固定版本 buffer 实现](https://github.com/envoyproxy/envoy/blob/0d7446a18fa5fff164f9a60baf4dc53f0dae6d6b/source/common/buffer/buffer_impl.cc)

本变更的规格与任务是规划工件，不是实现证据。所有实施任务仍须实际完成并验证；规划就绪不授权自动创建新工程、替换服务或发布。
