# 第二个纵向切片实施计划（design §15 第 4 步）

本文是第二个纵向切片的实施计划，不是实现证据。来源基线为 prep-cook/cooker `546ca49d`（下文 `@546ca49d`），只读副本在 `/var/tmp/cooker-baseline-546ca49d`；新工程现状为 cooker-next master `986c3ea`（任务 1.4 已勾选）。

## 1. 范围

本切片对应 design §15 第 4 步：“抽出 DataRef 和入口/出口转换接缝，迁移前缀、目标能力与目录来源规则。用两个 mock 目标验证同名路由、显式有序列表、不同实际模型名和既有 session 粘性；不新增加权或自适应 LB 算法。”它迁移任务 2.1、5.1、5.3、5.4 的一部分，以及 5.2 中本步需要的部分。这些任务都不在本切片勾选（见“触及但不勾选”）。

### 目标与结束条件

- 一个公开路由名可由两个（及以上）OpenAI-compatible 上游实例服务；每次发送使用所选目标自己的实际模型名、上游 key 与 base URL。
- 帐号前缀、`force-model-prefix` 与别名沿用旧语义，前缀限定的请求在随机、重试与 failover 中都不越出范围。
- 默认分发：未设置 `routing.strategy` 时在最高可用档内随机选择，未设置 `session-affinity` 时粘性开启；显式配置的 `round-robin`、`fill-first`、`weighted-round-robin`、`soonest-reset` 与 `session-affinity: false` 保持旧行为。有效绑定优先复用；高优先级目标恢复不抢回有效会话；绑定帐号失效时在允许范围内重选。
- 显式优先级：新增按路由的 `load-balancers` 列表；每个目标一档、从左到右，档内帐号随机且粘性；没有条目的路由用默认分发，旧 `routing.providers.order` 保留为全局回退（§4）。
- 旧 `scheduling` 按 design §4/§7 拆为四处：ck-provider（候选合并，提供分发接口的实现与候选数据）、负载均衡策略（ck-data-control 的 `balance` 模块，显式顺序）、ck-quota（上游凭据状态：冷却、可用性、配额窗口与探测；以及全部档内分发策略的实现，含默认随机）与 ck-data-control（选择编排与 session 绑定）；函数体与 64 个单元测试尽量照搬，按职责重新归属（§2.1）。
- 提交前的上游失败可换到下一个候选（旧 run_loop 的 failover 子集），每个 attempt 各自结算一次；提交后不 failover。
- 控制层（ck-data-control）的请求/attempt 描述只持有 DataRef 与领域类型，不出现 ck-stream 类型；attempt 不再直接携带 `Store`。
- 切片 1 的 24 个 `slice_chat` 用例、`quota_cli` 用例与全部单元测试照常通过（单目标配置不变）。
- 结束状态：§6.1 的端到端用例先失败后全部通过；§6.4 的消融逐项让指定用例失败；§7 人工运行记录在 verification.md；汇合后的切片通过一次独立审查（READY）。

### owner 规则（原文引用，计划不重新解释）

- 网关模型：“模型本身其本质是传统网关的path”，“上游 provider 本质是多个服务主机”（design §3，2026-11-17）。
- 目录权威：ck-model-catalog 调用 ck-provider 接口，否则 ck-model-catalog 兜底，“用户自定义配置优先级最高”（design §3）。
- 默认分发：“provider 合并候选目标 随机分发”，并且“随机我们也需要session粘性，别一个请求切一个具体应该我们自己早就实现了而且成熟”（design §3 默认分发行；原话见 summary 的 correction 96e37c57、55bbf392）。
- 显式优先级：“如果用户需要自己指定优先级，请使用专门的负载均衡，负载均衡的逻辑类似于 provider/* provider1/* 或者 A provider/A provider2/A .../B 这样”；“A 是对外路由名，后续项是具体目标，目标列表‘从左到右优先’”（design §3）。
- 帐号前缀：“我们的 provider 可以自定义前缀和多个帐号分不同的自己的前缀（类似于 CPA）”。
- 不新增加权或自适应 LB 算法（design Non-Goals、§15 第 4 步）。
- 完整兼容：“现在有的需要原样兼容，不要删除任何有的功能”；最大化复用 `546ca49d` 代码（连同测试复制、文件头注明来源，重组而不重写）；层任务完整范围完成前不勾选；Tokio 单进程；uint 标识；不建共享 primitives crate；不因出现一个名称就新建 crate。
- 2026-11-19 决定（design §3 第 111–116 行）：“未设置 `routing.strategy` 时为随机，未设置 `session-affinity` 时为开启；显式配置的 round-robin、fill-first、weighted-round-robin、soonest-reset 与 `session-affinity: false` 保持旧行为。两者都未设置的旧配置行为随之改变”；“新增按路由的 YAML 列表，例如 `load-balancers: [{name: A, targets: [provider/A, provider2/A, provider3/B]}]`；每个目标一档、从左到右，档内帐号随机且粘性；`provider/*` 只表示该 provider 下与路由同名的模型。没有 `load-balancers` 条目的路由用默认分发，旧 `routing.providers.order` 保留为全局回退”；“第二个切片就按 §4/§7 把旧 scheduler 拆到 ck-provider（候选合并与分发接口）、负载均衡策略（显式顺序）、ck-quota（上游凭据状态：冷却、并发；档内分发策略实现见下一行）与 ck-data-control（选择编排与 session 绑定），不先整体复制。各部分仍尽量照搬 546ca49d 的函数体与测试，按职责重新归属”；“同一条目中同一 provider 出现在两个目标时本切片启动拒绝；条目名可与已暴露的裸模型名相同，由该条目接管该路由名，未列入的条目不再服务该名；全局 `routing.providers.exclude` 同样作用于其目标”；“逻辑实现都放在 ck-quota，但是 ck-provider 提供接口”，并确认包括默认随机：“随机与旧 round-robin、fill-first、weighted-round-robin、soonest-reset 的实现都在 ck-quota，ck-provider 提供接口与候选数据，候选合并仍在 ck-provider”；以及第 116 行对目录、LCP 作用域与任务 2.1 范围的接受（§8 D4–D6）。

### 纳入

- 入口仍只有 `POST /v1/chat/completions`（Chat → Chat）；流式与非流式都沿用切片 1 的路径。
- 配置：多个 `api-keys.openai-compatibility` 条目，每条多个 `models`（含同一 alias 的多个 name，即旧 alias 池）、`prefix`、`priority`、`disabled`；`routing` 节的 `strategy`、`force-model-prefix`、`session-affinity`、`session-affinity-ttl`、`session-affinity-subagents`、`providers.exclude/order`、`retry.*`、`cooldown.disable-cooling` 与 `cooldown.transient-error-cooldown-seconds`、`cooldown.max-trusted-cooldown`；新增 `routing.strategy: random` 与顶层 `load-balancers`（§4）。
- 路由匹配：旧 registry 的 `models_for`（OpenAI-compatible 分支）、`compat_models`、`apply_prefix`、`Registry::providers`、`execution_models`、`strip_prefix`、`alias_pool`、`selection_model`、`state_model`（§2）。
- 选择：旧 `scheduling` 的全部选择、粘性、冷却、配额窗口与探测代码（`scheduler.rs`、`affinity.rs`、`lcp.rs`、`provider_policy.rs`、`session.rs`、`classify.rs`）及 `runtime/state.rs` 的 `ready`/`select_ranked`，按 §2.1 的逐函数表拆到四处；任务 4.1 中“上游帐号配额领域”的冷却/可用性部分随之进入本切片（范围见 §2.2）。
- 请求 session 标识：旧 `scheduling/session.rs::resolve` 与 `ck-wire/src/session.rs` 的提取规则（头、body、LCP 的 turn 提取）。
- 提交前 failover：旧 `dispatch.rs::run_loop` 中的候选循环（`Next`/`Skip`/`Stop`、`request-retry` 轮次、`max-retry-credentials`、`selection.exclude`、alias 池轮转 `runtime/state.rs:480` `next_pool_offset`），以及选择失败的错误形状（`auth_not_found`、`auth_unavailable`、冷却 429 与 `Retry-After`）。
- 目标能力：路由结果中的 `BoundTarget` 携带该目标的 `Spec`（来自用户配置的 thinking、context、模态及显式标记），供 attempt 的目标 fence 使用。
- DataRef 与 attempt 接缝：ck-data-control 的领域类型 `DataRef`；`AttemptContext` 持有 DataRef 而非 `Store`（§5）。
- `X-Ck-Routed-Provider` 响应头（`routing.providers` 设置了 `exclude` 或 `order` 时，旧语义见 `docs/CONFIGURATION.md@546ca49d:282`）。

### 不纳入（各自归属后续任务）

- 第二个协议对与 ck-translate（2.2、§15 第 6 步）；因此本切片不验证“Anthropic 入口 + OpenAI-compatible 出口”的组合（design §16 第 12 条），也不新建 ck-translate。
- 候选不兼容时继续检查下一个候选的完整目标 fence 规则（3.2）；本切片只保证每个 attempt 用所选目标重新 fence，不新增不兼容场景。
- 目录三来源合成与 AI-gateway fixtures、`GET /v1/models` 列表、`model-catalog` YAML 覆盖、`models.json` 等内置目录（5.2 余下、5.5；§8 决定 D4）。
- judge/model-router、`auto` 模型、模型更新（5.5）；`routing.providers` 之外 model-router 自己的 `providers`。本切片只写下 model-router 与 `load-balancers` 的优先规则（§4），其测试随 5.5。
- 上游帐号并发上限：旧服务对 OpenAI-compatible 帐号没有并发限制（`docs/CONFIGURATION.md@546ca49d` 与 `scheduling/` 中都没有此类设置；唯一的并发设置是客户端侧 `realtime.max-sockets-per-key`，`:389`），没有可搬的函数；ck-quota 的并发槽位、权威 remaining 与 usage 不重复扣减、控制域与上游域并存的准入仍属 4.1。
- 其他 provider 的帐号、登录、刷新、OAuth alias（`oauth-model-alias`）、`excluded-models`（OpenAI-compatible 分支在旧 `models_for` 中不应用 exclusions，`dynamic.rs:1064-1069` 在 `apply_excluded` 之前返回；exclusions 随 6.x 的 provider 迁移）。
- 把 Claude/Codex 响应头接入配额窗口观察（6.2/6.3）：`Windows` 的数据、排序与探测记录本切片搬到 ck-quota，头解析 `Windows::observed` 搬到 ck-provider（连同测试），但本切片没有产生这些头的 provider；`soonest-reset` 对 OpenAI-compatible 帐号沿用旧行为（无已知 reset，探测一次后轮流，`docs/MULTI-ACCOUNT.md@546ca49d:34`）。
- 冷却状态的快照/恢复（`records`/`restore`）与管理接口的冷却重置：函数与测试搬到 ck-quota，但不接线（持久化与管理 API 属 9.1/9.x）。
- 冷却持久化 `save-cooldown-status`（需要配置 SQLite，9.1）、`request-scoped-errors` 与 `oauth.request-scoped-errors`（随 provider 迁移）。
- 续接绑定与历史重建（8.x）、流续传、管理 API、dashboard（9.x）。
- 自定义上游头、代理、thinking 后缀（6.1 余下）。

### 触及但不勾选的 acceptance.md 行

R1（帐号前缀与 apply_prefix）、R2（别名；exclusions 不在本切片）、R3（execution_models）、R4（session 粘性、恢复高优先级不抢回）、R5（LCP）、R6（已有显式选择策略、冷却）只迁移 OpenAI-compatible 范围，全部保持 `[ ]`。tasks.md 的 2.1、3.1、3.3、4.1、5.1、5.2、5.3、5.4、6.1 不勾选，只在 verification.md 记录已迁入部分。

## 2. 模块、crate 与依赖边

不新建 crate。按 owner 2026-11-19 的决定，旧 `scheduling` 现在就按 design §4/§7 拆到四处，不先整体复制；各部分仍照搬 `546ca49d` 的函数体与测试，按职责重新归属（§2.1）。

| 现有 crate | 本切片新增 | 来源@546ca49d | 迁移方式 | 理由 |
| --- | --- | --- | --- | --- |
| `ck-config` | 多个 `openai-compatibility` 条目（`name`、`base-url`、`keys`（含键级 `weight`）、`models` 的 `name`/`alias`/`thinking`/`max-context-length`/模态/`image`、`prefix`、`priority`、`disabled`，以及进入候选与冷却的 `disable-cooling`、`request-retry`、`request-scoped-errors`，`credentials.rs:773-776`、`:809`）；`routing` 节的原始结构、校验与规范化（`RoutingView`，含 `Strategy`）；`routing.providers` 解析；新的 `load-balancers` 解析与校验（§4） | `ck-core/src/config.rs:487-515`（`RoutingConfig`、`RetryConfig`、`CooldownConfig`）及其解析；`ck-core/src/config/credentials.rs:747-830` 读取的字段与 `SHARED` 字段表（`:141-151`）；`scheduler.rs:322-421`（`RawRouting`、`normalize`、`trusted_cooldown`）；`provider_policy.rs:20-64`、`:151-194`（`Providers`、`parse`、`problems`） | 复制解析段，扩大切片 1 的已知设置表（`crates/ck-config/src/lib.rs:204-222`）；不在本切片的键仍拒绝 | 配置结构与不可变运行视图的 owner（design §4）；切片 1 的“恰好一个条目”限制（`lib.rs:372`）改为接受多个 |
| `ck-provider` | ① 完整 `Credential`；② 配置条目到凭据的合成；③ registry 的能力与名称映射；④ 请求 session 标识、LCP turn 提取与 LCP 契约的构造（`lcp_request`、`prepare`）；⑤ 上游错误分类与 `Failure` 构造；⑥ 候选合并与候选数据：`ProviderCandidate`（priority、weight、冷却开关、重试上限、选择器名、`Windows` 快照），实现 ck-quota 的分发接口 `Member` 与 ck-data-control 的 `Candidate`；⑦ 配额信号解析（`Windows::observed`） | ① `ck-core/src/credential.rs`（154 行）；② `config/credentials.rs:33-47`（`Ids`）、`:470-506`（`base_draft`）、`:509-520`（`openai_compat_provider`）、`:747-830`（`openai_compat`）；③ `ck-core/src/registry/dynamic.rs:63-178`（`Spec`）、`:302-336`、`:337-412`、`:512`、`:834-910`、`:982-1016`、`:1058-1070`、`:1266-1390`、`:1490-1756` 及 `:1976`、`:2007`、`:2032`、`:2130`、`:2169`、`:2186` 的测试；④ `ck-wire/src/session.rs`（1,979 行）、`scheduling/lcp.rs` 的提取部分（§2.1：`:20-22`、`:35`、`:41`、`:46-78`、`:90-686`、`:699-713`、`:720-735`、`:796-806`、`:819-850`）、`scheduling/session.rs:32-58`；⑤ `scheduling/classify.rs`（719 行）、`scheduler.rs:422-441`、`:534-586`；⑥ `scheduler.rs:442-533`、`:587-603`、`:746-772` 的候选字段函数；⑦ `scheduler.rs:122-230` | 见 §2.1；`gostr`、`json` 已在 ck-provider（切片 1 迁入） | design §4（2026-11-19 更新）：ck-provider 拥有“候选合并及分发策略所需的接口与候选数据”，不拥有“显式跨目标优先级策略、额度保存” |
| `ck-data-control` | ⓪ LCP 纯契约与 `Matcher`（`lcp` 模块：`Prepared`、`Request`、匹配常量与辅助函数）；① `RouteMatch`、`Candidate` trait（编排所需的候选视图，以 ck-quota 的 `Member` 为 supertrait）、`Failure`、`Outcome`、`DataRef`、多 attempt；② 选择编排 `select`（绑定 → 分档 → 调 ck-quota 分发 → 记录）与 session 绑定（affinity 缓存、LCP `Matcher`）；③ 负载均衡策略模块 `balance`（显式分档：`load-balancers` 与 `routing.providers`）；④ 配置策略到 ck-quota 策略的映射 | `scheduler.rs:715-745`、`:773-793`、`:833-857`、`:987-1135`、`:1313-1373` 的编排部分；`scheduling/affinity.rs`（297 行）；`lcp.rs:23-34`、`:36-38`、`:79-89`、`:687-697`、`:714-719`、`:736-790`、`:807-818`、`:851-1744` 与 `lcp_tests.rs` 中测契约与匹配的用例；`provider_policy.rs:65-150`；`scheduling/session.rs:10-28`；`runtime/state.rs:1414-1461`（`ready`）、`:1463-1525`（`AcquireError`、`Selection`）、`:1585-1597`（`Outcome`、`Admit`）、`:2441-2491`（`select`/`select_with`/`select_ranked`） | 见 §2.1 | design §4：数据控制拥有“路由匹配结果、目标选择编排”；它仍不依赖 ck-provider 与 ck-stream |
| `ck-quota` | 新模块 `upstream`：① 上游凭据状态（按凭据 id 与模型的冷却/可用性、信任上界与退避级别、探测预留、配额窗口与探测记录、同一凭据各模型键的联动、令牌被拒的不可用记录、快照/恢复函数）；② 全部档内分发策略的实现（`random` 与旧 round-robin、fill-first、weighted-round-robin、soonest-reset，含轮转游标与权重信用）及其输入接口 `Member` 与 `Strategy`；③ `canonical_model`；④ 余额侧新增 `Admission`：已准入请求为每个 attempt 铸造新的 `Scope`（§5.2） | `scheduler.rs:35-121`、`:231-258`、`:604-714`、`:794-831`、`:858-986`、`:1154-1293`、`:1294-1312`、`:1332-1342`、`:1374-2045`；`ck-core/src/registry/dynamic.rs:46-58`；`store/cooldown_store.rs:10-63` | 见 §2.1；余额 API 只加 `Admission`（§5.2），其余不变 | design §4 表（2026-11-19 更新）：ck-quota 拥有“上游配额状态、并发算法、档内分发策略的实现（默认随机与旧 round-robin、fill-first、weighted-round-robin、soonest-reset）”；design §7 的上游凭据状态 |
| `ck-server` | `flow`：从 registry 取候选、调用选择编排、提交前 failover 循环、逐 attempt 的 finalizer 与结算、选择失败的错误形状、`X-Ck-Routed-Provider` | `ck-server/src/inference/dispatch.rs:221-330`（`Failure` 与文本）、`:466-507`（`route`）、`:921-1214`（`run_loop` 的候选循环，去掉 pinned、free-plan、alpha、media、usage 队列分支）、`dispatch/attempt.rs` 的 `Attempt::{Done,Committed,Skip,Stop,Next}` | 复制循环骨架与错误文本，接到切片 1 的 `flow` | 接入边界驱动流程；选择算法不在这里 |
| `cooker` | 组装：构造凭据列表、registry、`Upstream`（ck-quota，含 `CoolingRules` 与随机源）、`Selector`（ck-data-control，持有 `Arc<Upstream>`），交给 ck-server；配置示例 `docs/examples/slice-2.yaml` | 无 | 新写 | 组装层 |

不新建 ck-model-catalog（§8 D4）与 ck-translate（第二个协议对出现时再建）。

负载均衡策略放在 ck-data-control 的 `balance` 模块，不单独成 crate，理由：

1. design §4 只给它“显式目标列表及从左到右的选择次序；与已有 session 粘性组合”，不给它 provider 能力、协议转换或额度状态；它的输入是候选 id、选择器名与配置视图，输出是档位，不需要任何其他 crate 的类型。
2. 与粘性“组合”要求在同一个临界区内先查绑定、再分档（旧 `pick_session` 在调用 `pick_unbound` 之前查绑定，`scheduler.rs:1013-1039`）；绑定在 ck-data-control，放在一起不需要跨 crate 的锁。
3. ck-provider 明确“不拥有显式跨目标优先级策略”（design §4 表）；ck-config 只负责解析和校验 `load-balancers`，运行时规则不放在配置 crate。
4. 规模约数百行（旧 `provider_policy.rs:65-150` 的分档与范围判断加新的 `load-balancers` 分档）；单为名称建 crate 违反“不因出现一个名称就新建 crate”。

### 2.1 旧 scheduler 的逐函数去向

方式：**照搬**＝函数体不改，只改 `use` 与可见性；**改签名**＝函数体保留，输入/输出类型替换（如 `&Credential` → `&Candidate` 或凭据 id 字符串、`&ExecError` → `&Failure`/`&Observed`）；**重写**＝控制流因状态分属不同 crate 而重新组织，原分支体尽量复制。所有“重写”行风险提升为 High（§9）。行号均为 `ck-server/src/scheduling/scheduler.rs@546ca49d`，另注明者除外。

| 基线 | 内容 | 去向 | 方式 | 随迁测试（行号） |
| --- | --- | --- | --- | --- |
| `:19-29` | `Strategy` | ck-config `routing::Strategy`（配置值）与 ck-quota `upstream::Strategy`（实现选择），由 ck-data-control 穷尽匹配映射 | 改签名：两处都新增 `Random`；配置侧 `#[default]` 改为 `Random` | 2215、4231（均需改预期，见 §6.2） |
| `:35-121` | `Windows`、`WindowId`、`Rollover`、`Window` 及 `exhausted_until`、`window_length`、`reset_time` | ck-quota `upstream::windows` | 照搬（字段改为 crate 外可构造） | 经 soonest-reset 用例覆盖 |
| `:122-230` | `Windows::observed`（Claude/Codex 头解析） | ck-provider `quota_signals::observed`，返回 `ck_quota::Windows` | 改签名：外部类型不能写固有 impl，改为自由函数 | 4276、4633、4662、4689、4706 |
| `:231-258` | `Windows::order`、`Probes`、`probed` | ck-quota `upstream::windows` | 照搬 | 经 soonest-reset 用例覆盖 |
| `:259-261` | `Ranks`（按凭据取 `Windows` 的闭包） | 删除：改为 `Member::windows`（ck-provider 提供该次选择的 `Windows` 快照） | 重写（小） | — |
| `:262-321` | `Policy` 与 `Default` | 拆为 ck-config `RoutingView`（策略、粘性、TTL、重试、全局 `disable-cooling`）、ck-quota `CoolingRules`（`transient-error-cooldown-seconds`、`max-trusted-cooldown`）、ck-provider `classify::Rules`（错误规则） | 改签名：字段原样分配；全局 `disable-cooling` 只作为 ck-provider 解析帐号级冷却开关的最后回退（`:506-510`），不进 `CoolingRules`，以免一个帐号的覆盖被写成全局值 | 2215 |
| `:322-385` | `RawRouting`、`From`、`normalize` | ck-config `routing` | 改签名：`:367` 未设置的 strategy 改为 `Random`；`:372`/`:374` 的 `session_affinity` 改为 `Option<bool>`，未设置为开启（§4） | 2215（改预期）、2289 |
| `:386-421` | `DEFAULT_TRUSTED_COOLDOWN`、`trusted_cooldown` | ck-config `routing` | 照搬 | 2445 |
| `:422-441`、`:534-586` | `ErrorRule`、`ErrorAction`、`error_action`、`retry_status` | ck-provider `classify` | 改签名：`ExecError` 换为 ck-provider 现有的 `ExecError`（`crates/ck-provider/src/error.rs:24`），结果写入 `Failure.action` | 3863、3884、3904 |
| `:442-455`、`:463-495` | `metadata`、`priority`、`integer`、`boolean`、`oauth` | ck-provider `candidate`（计算 `ProviderCandidate` 字段） | 照搬 | 经 3752 与跨界组覆盖 |
| `:456-462` | `scope`（取路由自己的或全局 `providers`） | ck-data-control `balance` | 改签名 | 2410 |
| `:497-533` | `retry_limit`、`cooling_disabled`、`provider_cooling` | ck-provider `candidate`（写入 `ProviderCandidate`，经 `Candidate` trait 读出）；解析后的 `cooling_disabled`（凭据 metadata `disable_cooling` → 兼容条目 `disable-cooling` → 全局，`:506-510`）由 `Selector::record` 写入 `Observed.cooling_disabled` 交给 `Upstream::apply` | 改签名：`Policy` 方法改为对凭据加视图的函数 | 3839；`selection.rs` 新增 `per_account_cooling_override_reaches_the_quota_transition` |
| `:587-603` / `:604-609` | `weight` / `Rotation` | `weight` → ck-provider `candidate`（经 `Member::weight` 提供）；`Rotation` → ck-quota `upstream::distribute` | 照搬 | 2319、2334（→ ck-quota，用测试用 `Member`） |
| `:610-714` | `Cooldown`、`QuotaKind`、`quota_block`、`Trust`、`accept`、`PROBE_HOLD`、`MAX_TRUST_WINDOW`、`until`、`newer_than` | ck-quota `upstream::cooldown` | 照搬 | 大部分 ck-quota 组（下文） |
| `:715-745` | `Scheduler` 结构 | 拆为 ck-data-control `Selector`（`affinity`、`lcp`、`affinity_off`）与 ck-quota `Upstream`（`cooldowns`、`probes`、`generation`、`dispatched`、`rejected`、`rotations`、`cursors`，一把锁） | **重写**：一个 `&mut self` 变成两个状态 owner | 跨界组（下文） |
| `:746-772` | `compat_cooling` | ck-provider `candidate` | 改签名：结果写入 `ProviderCandidate.cooling_disabled` | 3839 |
| `:773-793` | `SessionKeys`、`session_keys` | ck-data-control `select` | 改签名：`Selection` → `RouteMatch` 加 `SessionKeys` | 跨界组 |
| `:794-831` | `quota_backoff`、`bound`、`transient` | ck-quota `upstream::cooldown` | 照搬 | 2548、2579、3386 |
| `:833-857` | `configure`、`affinity` | ck-data-control `Selector::configure` 调 ck-quota `Upstream::reset_rotation`，冷却不动 | **重写**：一处重置拆成两处调用 | 3681、3720 |
| `:858-912` | `quota_cooling`、`wait`、`cooling`、`last_error`、`retry_eligible` | ck-quota `Upstream`（可用性查询） | 照搬（键为凭据 id 与模型字符串） | ck-quota 组 |
| `:913-947`、`:955-978` | `accept_probe`、`accept_probe_picked`、`outside_selection_generation`、`reserve_probe` | ck-quota `Upstream`；`reserve_probe` 在 `Upstream::acquire` 内调用，`accept_probe_picked` 经 `Selector::accepted` 在首个可交付响应时调用（§5.1） | 照搬（函数体）；接线见 `:987-1012` 与 `runtime/state.rs:1656-1663` 两行 | 2660、2722、2816、2887 |
| `:987-1012` | `pick`、`pick_ranked` | ck-data-control `Selector::pick` 加 ck-quota `Upstream::acquire` | **重写**：在 `Selector` 锁内依次为绑定 → `balance` 分档 → `Upstream::acquire`（一次 `Upstream` 锁内完成可用性复核、分发或沿用绑定、`reserve_probe`、`dispatch`，与旧 `runtime/state.rs:2472-2478` 同一事务）→ 写绑定；新选与粘性选择都走 `acquire` | 跨界组、`selection.rs` 新增用例（§6.3） |
| `:1013-1085` | `pick_session`、`pick_legacy` | ck-data-control `select` | 改签名：内部改调新的未绑定选择 | 2372、2410、3527 |
| `:1086-1135` | `session_result` | ck-data-control `select` | 改签名：`policy.error_action` 的结果由 `Failure.action` 提供 | 3527、3640 |
| `:1136-1212` | `pick_unbound` | 档位选择（`scope.rank` 取最大，`:1148-1153`）→ ck-data-control `balance`；按 provider 分组与跨 provider 策略（`:1154-1212`）→ ck-quota `upstream::distribute`；轮转键 `model = canonical_model(selection.model)`（`:1144`，公开路由、含帐号前缀）改由 `Choice::Fresh.route` 传入，游标 `cursors`（`:1193`）与跨 provider 的 weighted-round-robin（`:1187`）用（providers 连接串，route），不用 `Member::model` | **重写**：一个函数拆成两步，分支体复制 | 2410、4250 |
| `:1213-1293` | `pick_within` | ck-quota `upstream::distribute`（由 `Upstream::acquire` 调用；全部策略分支，含 soonest-reset 的探测标记，与轮转、探测状态同在 `Upstream` 一把锁内；`rotations` 键（scope，route）原样，`:1221`） | 改签名：`&Credential` → `&dyn Member`，`Ranks` 闭包改为 `Member::windows` | 2334、4055、4115、4175 |
| `:1294-1312` | `admits`、`reject_tokens`、`tokens_rejected` | ck-quota `Upstream` | 改签名：`admits`（`:1294-1296`）的 `policy.strategy` 改为该路由实际使用的策略（`strategy(route, ..)` 的结果；`load-balancers` 路由为 `Random`，因此不按 weighted-round-robin 排除 weight 0 的帐号），`weight(c)` 改为 `Member::weight`；`rejected` 从 `Arc<Credential>` 改为令牌指纹字符串，`tokens_rejected`（`:1305-1309`）比较 `Member::tokens` 而非调用 `runtime::state::credentials_changed` | 2115 |
| `:1313-1373` | `record`、`record_picked`、`dispatch`、`record_dispatched` | 编排（先 ck-quota `apply`，即旧 `record_dispatched`，再 `session_result`，与 `runtime/state.rs:2693-2709` 相同）→ ck-data-control `Selector::record`；`record_dispatched` 的序号标记（`:1359-1369`）读 `error_action` 与 `cooling_disabled`，改读 `Observed.action` 与 `Observed.cooling_disabled`；`dispatch`（`:1332-1335`）只在 `Upstream::acquire` 内调用 | **重写**：一次调用拆为跨 crate 的两步，顺序固定（§5.1） | 3094、3640 |
| `:1374-1679` | `apply` | ck-quota `upstream::cooldown` | 改签名：输入 `(&Credential, &Outcome, &Policy)` 改为（凭据 id、`Observed`、`CoolingRules`）；体内读取的 `classify::{is_model_support, is_invalid_grant, is_cloudflare, credential_scoped, go_status, error_text}` 由 ck-provider 预先算入 `Observed` 字段；`policy.error_action(c, ..)`（`:1443`）改读 `Observed.action`；`policy.cooling_disabled(c)`（`:1454`）改读 `Observed.cooling_disabled`，`disabled = cooling_disabled && !action.force_cooldown` 原样保留，`:1499-1500` 的 429 分支与 `transient` 的 `disabled` 参数随之不变；其余不改 | 3190、3210、3386、3467 等 |
| `:1680-1712` | `extend_siblings` | ck-quota | 照搬 | 3316、3341 |
| `:1713-1726` | `reset` | ck-data-control `Selector::reset` 失效 affinity 与 LCP 绑定（旧 `:1721-1722`），再调 ck-quota `Upstream::reset` 清冷却与探测并返回模型列表（旧 `:1714-1720`、`:1723-1725`） | 改签名：一个函数拆为协调者与配额两部分；旧调用方是管理入口 `runtime/state.rs:2588` `reset_cooldown`（9.x，不接线） | 无旧单元测试直接调用（4601 测的是保留绑定的 `reset_cooldowns`，`:1989-2011`）；新增 `selection.rs` 的 `reset_invalidates_bindings_and_clears_cooldowns` |
| `:1730-1922`、`:1956-1967` | `records`、`restore`、`CooldownState` | ck-quota（不接线，持久化属 9.1；`records` 读 `c.id` 与 `c.provider`（`:1735`、`:1751-1752`），`restore` 读 `c.id`（`:1854`），改为 `&dyn Member`），连同 `store/cooldown_store.rs:10-63` 的 `Record`、`Quota`、`LastError` 数据结构（不含 `Writer` 与 SQLite） | 照搬（`crate::store::cooldown_store` 路径改为 ck-quota 内部） | 2054、2159、3060、3172、3229 |
| `:1923-1932` | `clear_disabled` | ck-quota（不接线：调用方是凭据与配置重载 `runtime/state.rs:2417-2424`，本切片没有热重载） | 改签名：读 `c.disabled` 与 `policy.cooling_disabled(c)`（`:1929`），改为接收每个凭据 id 的“已禁用或冷却已禁用”布尔值（由 ck-data-control 从 `Candidate::disabled`/`cooling_disabled` 算出） | 无旧单元测试直接调用；9.x 接线时补 |
| `:1934-1941` | `reconcile` | ck-data-control `Selector::reconcile` 保留仍存在凭据的 affinity 与 LCP 绑定（`:1937-1938`），再调 ck-quota `Upstream::reconcile` 保留冷却、探测与令牌拒绝记录（`:1935-1936`、`:1939-1940`）（不接线，同上） | 改签名：与 `reset` 相同，一个函数拆为协调者与配额两部分 | 无旧单元测试直接调用；9.x 接线时补 |
| `:1944-1951` | `recover_after` | ck-quota | 照搬 | ck-quota 组 |
| `:1968-2045` | `cooldowns_of`、`reset_cooldowns`、`clear_unauthorized` | ck-quota（管理接口不接线，9.x） | 照搬 | 2115、4601 |
| `affinity.rs:1-297` | 绑定缓存 | ck-data-control `select::affinity` | 照搬 | `:245`、`:270`、`:286` |
| `lcp.rs:20-22`、`:35`、`:41`、`:46-78`、`:90-686` | 提取常量、正则、`Part`、`Turn`、`fingerprint`、`extract` 及各协议的 turn 提取 | ck-provider `session::lcp` | 照搬；`sha_hex`、`field` 从 ck-data-control `lcp` 引用（`fingerprint` `:92-114`、摘要 `:472`、`:494`） | `lcp_tests.rs:86`、`:224` |
| `lcp.rs:79-89` | `sha_hex`、`field`（Go `writeFingerprintField` 的长度前缀编码） | ck-data-control `lcp`（`pub`；ck-provider 的 `fingerprint`、摘要与 `environment_digest` `:725` 引用同一份，不复制、不新建 crate） | 照搬 | `lcp_tests.rs:86`（ck-provider 经引用覆盖 `field`）、`:117`（ck-data-control 覆盖 `sha_hex`/`field` 生成的 session id）、新增 `namespace_and_session_hashes_match_baseline`（§6.3） |
| `lcp.rs:23-34`、`:36-38` | `DEFAULT_MAX_TURNS`、`DEFAULT_MAX_GROUPS`、`DEFAULT_MAX_PREFIXES`、`MAX_TURNS`、`MIN_COMPACTION_OVERLAP`、`PROBE_WINDOW`、`MAX_TAILS_PER_KEY` | ck-data-control `lcp`（`MAX_TURNS`、`PROBE_WINDOW`、`DEFAULT_MAX_TURNS` 设为 `pub`，ck-provider 的提取从这里引用） | 照搬 | `lcp_tests.rs:209` |
| `lcp.rs:687-697`、`:714-719`、`:736-790`、`:807-818` | `Prepared`、`usable`、匹配用辅助函数（`fallback_environment`、`last_window`、`rolling_prefix_keys`、`sequence_key`、`session_id`、`compaction_session_id`）、`Request` 结构与 `namespace`/`prepared` | ck-data-control `lcp`（纯契约） | 照搬（`fallback_environment` 调 `field`，`session_id`、`compaction_session_id` 调 `sha_hex`，`:740-742`、`:773-780`，均为同模块）；`Request` 增加 `from_parts` 构造（`usable` 才返回） | 经 `lcp_tests.rs:117` 覆盖 |
| `lcp.rs:699-713`、`:720-735`、`:796-806`、`:819-850` | `Prepared::new`、`environment_digest`、`Request::new`、`nests_deeper` | ck-provider `session::lcp`：`prepare(turns)`、`lcp_request(format, body, caller)` | 改签名：外部类型不能写固有 impl，改为产出 ck-data-control 类型的自由函数 | `lcp_tests.rs:315` |
| `lcp.rs:851-1744` | `Match`、`Limits`、`Matcher` | ck-data-control `lcp` | 照搬（只引用同模块的契约与常量） | `lcp_tests.rs:117`、`:209` → ck-data-control（用 `:62-69` 的字面量 `Prepared`）；`:262`、`:282`（其 `texts` 辅助经 `Prepared::new` 构造，`:244-256`）→ ck-provider，ck-provider 依赖 ck-data-control 可直接驱动 `Matcher` |
| `provider_policy.rs:20-64`、`:151-194` | `Providers`、`parse`、`login`、`problems`、`login_file` | ck-config | 照搬 | `:196` 的解析部分 |
| `provider_policy.rs:65-150` | `is_set`、`global`、`within`、`matches`、`excludes`、`excludes_direct`、`out_of_scope`、`rank`、`name` | ck-data-control `balance` | 改签名：`&Credential` → `Candidate.selector_names` | `:196` 的分档部分 |
| `session.rs:10-28` / `:32-58` | `Session` / `resolve` | ck-data-control `SessionKeys` / ck-provider `session` | 改签名 | `:70`（→ ck-provider） |
| `classify.rs:1-719` | 错误分类 | ck-provider `classify` | 照搬（`ExecError` 换为 ck-provider 的类型） | 文件内测试 |
| `runtime/state.rs:1414-1461`、`:2441-2491` | `ready`、`select`/`select_with`/`select_ranked` | ck-data-control `Selector::pick` 与 ck-quota `Upstream::acquire` | **重写**：去掉 Runtime 读锁与凭据存储；`ready` 的可用性查询（`wait`、`last_error`、`quota_cooling`、`reserve_probe`）按每个候选自己的冷却键模型 `m`（`:1438-1448`、`:2476-2477`）进行，新实现由 `Member::model` 提供；`grant_blocks`（`:1988-1996`）只对文件来源凭据生效，本切片的配置凭据恒为 false，不迁入；`:2472-2478` 的事务（`ready` → `pick_session` → `reserve_probe` → `dispatch`）整体保留在 `Selector` 锁内的一次 `Upstream::acquire` 中，返回代数与发送序号 | `state.rs:4497`、`:4566` |
| `runtime/state.rs:1656-1663`、`:2647-2661`；`inference/dispatch/attempt.rs:424-426` | `Lease::accepted`、`accept_probe`（修订检查后调 `accept_probe_picked`）；提交时调用 `lease.accepted()` | ck-data-control `Selector::accepted`；ck-server 在切片 1 的提交点（`Delivery::first`）调用 | 改签名 | `selection.rs` 新增用例（§6.3） |
| `runtime/state.rs:4136-4200` | `credentials_changed` 比较的令牌字段 | ck-provider `candidate`：计算 `ProviderCandidate.tokens` 指纹 | 改签名：比较改为指纹相等 | 2115 |
| `ck-core/src/registry/dynamic.rs:46-58` | `canonical_model` | ck-quota `upstream`（ck-data-control、ck-provider 引用） | 照搬 | 经冷却、LCP 与 registry 用例覆盖 |
| `runtime/state.rs:1463-1525`、`:1585-1597` | `AcquireError`、`Selection`、`Outcome`、`Admit` | ck-data-control | 改签名：`Outcome::Failure` 携带 `Failure` | 跨界组 |
| `runtime/state.rs:1600-1621` | `admission`（provider 在路由内、执行器支持、registry 支持该模型时返回该帐号的冷却键模型 `selection_model`） | ck-provider `candidates`：不满足的帐号不成为候选；返回值写入 `ProviderCandidate.model`，经 `Member::model` 读出 | 改签名 | 跨界组；`public_alias_sends_the_targets_own_model_name` |

新代码（无基线）：`Strategy::Random` 分支与可注入随机源（ck-quota）、`Member` 与 `Candidate` trait 及 ck-provider 的实现、配置策略到 ck-quota 策略的映射（ck-data-control）、`load-balancers` 分档（ck-data-control `balance`）与解析校验（ck-config）、`Observed` 与 `Failure → Observed` 映射。

64 个 `scheduler.rs` 单元测试的去向（行号为测试函数所在行）：

- ck-config（3）：2215（改预期）、2289、2445。
- ck-provider（9）：3839、3863、3884、3904、4276、4633、4662、4689、4706。
- ck-quota（39）：2054、2115、2159、2319、2334、2492、2548、2579、2625、2660、2703、2722、2759、2816、2855、2887、2917、2939、2961、2994、3030、3060、3094、3172、3190、3210、3229、3316、3341、3369、3386、3467、3752、4354、4393、4412、4461、4506、4554。测试工具中的 `Credential`/`Outcome` 构造改为凭据 id、测试用 `Member` 与 `Observed`，断言不改。
- 跨界组（13）：2372、2410、3527、3640、3681、3720、4055、4115、4175、4195、4231（改预期）、4250、4601。它们经 `pick` 同时断言绑定、分档、分发与冷却，放到 `crates/ck-server/tests/selection.rs`，用真实的 ck-data-control、ck-quota 与 ck-provider 的 `ProviderCandidate` 组装，断言不改。
- 若实施时发现某个 ck-quota 组用例实际经由 `pick`，移入跨界组；每个用例的最终去向与改动写入 verification.md。

### 2.2 带入本切片的任务 4.1 部分

任务 4.1 是“建立 ck-quota 的控制记录余额和上游帐号配额两个领域……”。本切片只带入其中上游帐号领域的这些部分，全部只在内存：

- 按（凭据 id，模型）及凭据级键 `(id, "")` 的冷却/可用性、信任上界与退避级别（§2.1 中 `:610-714`、`:794-831`、`:858-912`、`:1374-1729`）；凭据级键使同一凭据的各模型/别名共享凭据级冷却（旧 `extend_siblings`）。
- 探测预留、配额窗口与 `soonest-reset` 的探测记录（`:35-121`、`:231-258`、`:913-986`）。
- 令牌被拒的不可用记录（`:1294-1312`）与快照/恢复、管理重置函数（搬入但不接线）。

档内分发策略的实现也放在 ck-quota（D10），但它不属于任务 4.1 的范围，归 5.3（默认候选随机）与 5.4（显式分档与保留既有选择策略）。

不带入、仍属 4.1：上游并发槽位（旧服务无对应功能，见 §1 不纳入）、权威 remaining 与 usage 不重复扣减、控制域与上游域同时准入、未启用新额度政策的旧配置准入核对。4.1 不勾选。

ck-quota 继续不依赖任何 workspace crate（`crates/ck-quota/Cargo.toml` 只有 `serde`、`tokio`）：`upstream` 模块不做存储，输入都是本 crate 的类型（凭据 id 与模型字符串、`Observed`、`CoolingRules`、`Windows`），时间由调用方以 `Instant`/`SystemTime` 参数传入（与旧函数签名相同）；它不读 ck-config，`CoolingRules` 由组装层从 `RoutingView` 构造。余额文件仍经 ck-quota 的 `Store` trait（`crates/ck-quota/src/lib.rs:47`）由 ck-utils 实现，本切片不改。

### 2.3 四部分之间的接口

写法是示意，不是最终接口。所有方法都是同步的，不跨 `.await`。

```text
// ck-quota::upstream —— 上游凭据状态、分发策略的实现与它们的输入接口（ck-quota 自身的输入接缝）
fn canonical_model(model: &str) -> &str;         // 旧 dynamic.rs:46-58；冷却、轮转、绑定与 LCP 命名空间的模型键
enum Strategy { Random, RoundRobin, FillFirst, WeightedRoundRobin, SoonestReset }
trait Member {                                   // 策略与可用性读取的候选数据；由 ck-provider 实现
    fn id(&self) -> &str;                        // 凭据 id
    fn provider(&self) -> &str;                  // provider key（跨 provider 分组用）
    fn weight(&self) -> i64;                     // 旧 scheduler.rs:587-603
    fn model(&self) -> &str;                     // 该帐号的冷却键模型（旧 runtime/state.rs:1600-1621 admission 的返回值 m，已去帐号前缀）；
                                                 // 只用于冷却、可用性、探测预留与回写，不作轮转键
    fn windows(&self) -> &Windows;               // 本次选择的配额窗口快照（取代旧 Ranks）
    fn tokens(&self) -> &str;                    // 令牌指纹（旧 runtime/state.rs:4136-4200 比较的字段），供 tokens_rejected
}
enum Choice<'a> { Fresh { tier: &'a [&'a dyn Member], strategy: Strategy, providers: &'a [String],
                          route: &'a str },   // 轮转键：canonical_model(公开路由模型，含帐号前缀)（旧 scheduler.rs:1144）
                  Sticky { member: &'a dyn Member } }   // 粘性路径不读写轮转状态（旧 pick_legacy 命中绑定即返回）
struct Acquired { index: usize, stamp: Stamp, seq: u64 }     // stamp：旧 reserve_probe 返回的代数；seq：旧 dispatch 序号
struct Upstream { /* std::sync::Mutex<State>：cooldowns、probes、generation、dispatched、rejected、rotations、cursors */ }
impl Upstream {
    fn new(rules: CoolingRules, rng: fastrand::Rng) -> Self;              // 测试用固定种子
    fn acquire(&self, choice: Choice, now) -> Option<Acquired>;
        // 两个键各管各的：轮转与游标按（provider 或 providers 逗号连接串，route）（旧 :1176-1206、:1221）；
        // 每个成员的可用性复核与探测预留按（id，canonical_model(Member::model)）（旧 runtime/state.rs:1438-1448、:2476-2477）
        // 一次取锁完成旧 runtime/state.rs:2472-2478 的配额侧事务：可用性复核（旧 ready）→ 分发（Fresh）或沿用绑定（Sticky）
        // → reserve_probe（旧 scheduler.rs:964-978）→ dispatch（:1332-1335）；None 表示该档或该绑定当前不可用
    fn availability(&self, id: &str, model: &str, now) -> Availability;   // 只读；选择失败时决定 429 冷却还是 503
    fn accept_probe_picked(&self, id: &str, model: &str, stamp: Stamp, now);   // 首个可交付响应（旧 :925-947）
    fn reset(&self, id: &str) -> Vec<String>;                             // 只清冷却与探测（旧 :1713-1726 的配额部分）
    fn reset_rotation(&self);                                             // 旧 configure 的轮转重置
    fn apply(&self, id: &str, model: &str, observed: &Observed, stamp: Stamp, seq: u64, now);
}
struct Observed { success: bool, neutral: bool, status: u16, retry_after: Option<Duration>,
                  model_support: bool, invalid_grant: bool, cloudflare: bool,
                  credential_scoped: bool, text: String, action: Action,
                  cooling_disabled: bool }   // 该帐号解析后的冷却开关（旧 scheduler.rs:506-510），由 Selector::record 从 Candidate 写入；
                                             // apply 内 disabled = cooling_disabled && !action.force_cooldown（旧 :1362、:1454）

// ck-quota（余额侧，§5.2）
impl Quota { fn admit(&self, record: &str) -> Result<Admission, Refusal>; }   // 只有这里检查余额与保存故障
impl Admission { fn scope(&self) -> Scope; }     // 已准入请求为每个 attempt 铸造新的 Scope，不再检查余额与保存故障

// ck-data-control
mod lcp {                                        // 纯 LCP 契约与 Matcher（§2.1；旧 lcp.rs:23-38 中的匹配常量、:79-89、:687-697、:714-719、:736-790、:807-818、:851-1744）
    struct Prepared { fingerprints, min_prefix, tails, environment }   fn usable(&self) -> bool;
    struct Request { caller_scope, prepared }  fn from_parts(caller_scope: String, prepared: Prepared) -> Option<Request>;  // usable 才返回
    fn namespace(&self, model) -> String;      // 用 ck_quota::upstream::canonical_model
    struct Matcher { .. }                      // context/find/bind/touch 只读本模块的类型与常量
    pub fn sha_hex(data: &[u8]) -> String;     // 旧 :79-81；session_id/compaction_session_id 用，ck-provider 的摘要也引用
    pub fn field(hash: &mut Sha256, value: &[u8]);  // 旧 :83-89；fallback_environment 用，ck-provider 的 fingerprint/environment_digest 也引用
}
trait Candidate: ck_quota::upstream::Member {   // 编排读取的候选视图；由 ck-provider 实现
    fn selector_names(&self) -> &[String];
    fn priority(&self) -> i64;
    fn disabled(&self) -> bool;
    fn retry_limit(&self) -> Option<u32>;
    fn cooling_disabled(&self) -> bool;
    fn revision(&self) -> u64;                   // 首个响应与回写前的凭据修订检查
}
mod balance {
    fn tiers(route: &RouteMatch, lb: Option<&LoadBalancer>, providers: &ProvidersView,
             candidates: &[&dyn Candidate]) -> Vec<Tier>;   // 从左到右；已排除范围外与 exclude 的候选
}
fn strategy(route: &RouteMatch, config: ck_config::routing::Strategy) -> ck_quota::upstream::Strategy;
                                                 // load-balancers 路由恒为 Random（§4.2）；其余穷尽映射配置值
struct Selector { affinity, lcp: lcp::Matcher, affinity_off, upstream: Arc<ck_quota::Upstream> }
impl Selector {
    fn pick(&self, route: &RouteMatch, session: &SessionKeys, lcp: Option<&lcp::Request>,
            candidates: &[&dyn Candidate], exclude: &[String], now) -> Result<Picked, AcquireError>;
                                                 // Picked 含 index、Pick（Sticky/Fresh/Rebind）、stamp、seq、lcp_match
    fn accepted(&self, picked: &Picked, candidate: &dyn Candidate, now);   // 修订检查后调 accept_probe_picked
    fn record(&self, picked: &Picked, candidate: &dyn Candidate, outcome: &Outcome, now);
                                                 // 先 upstream.apply（旧 record_dispatched），再 session_result；同一 Selector 锁内
    fn reset(&self, id: &str) -> Vec<String>;    // 失效 affinity 与 LCP 绑定，再调 upstream.reset（旧 :1713-1726）
    fn reconcile(&self, ids: &[&str]);           // 不接线（9.x）：保留现存凭据的绑定，再调 upstream.reconcile（旧 :1934-1941）
}

// ck-provider
struct ProviderCandidate { credential: Arc<Credential>, provider: String, priority: i64, weight: i64,
                           retry_limit: Option<u32>, cooling_disabled: bool, selector_names: Vec<String>,
                           model: String, windows: ck_quota::upstream::Windows, tokens: String }
impl ck_quota::upstream::Member for ProviderCandidate { .. }
impl ck_data_control::Candidate for ProviderCandidate { .. }
fn candidates(registry: &Registry, route: &RouteMatch, view: &RoutingView) -> Vec<ProviderCandidate>;  // 候选合并
fn lcp_request(format: &str, body: &[u8], caller: &str) -> Option<ck_data_control::lcp::Request>;
                                                 // 旧 lcp.rs:796-806 的 Request::new：caller_scope、嵌套深度检查、提取、prepare
fn prepare(turns: &[Turn]) -> ck_data_control::lcp::Prepared;   // 旧 Prepared::new（:699-713）改为自由函数
fn classify(error: &ExecError, credential: &Credential, rules: &Rules) -> Failure;  // Failure 是 ck-data-control 类型
fn observed(provider: &str, signals: &Signals, at: SystemTime) -> ck_quota::upstream::Windows;
```

`&dyn Candidate` 到 `&dyn Member` 用 trait upcasting（Rust 1.86 稳定；workspace `rust-version = "1.88"`，`Cargo.toml:12`）。`Failure → Observed` 的映射在 ck-data-control（它同时认识两者）；`Observed.cooling_disabled` 取自本次回写的 `Candidate::cooling_disabled`，不从 `Failure` 推导（旧 `error_action` `:534-582` 与它相互独立）。`session_result`（旧 `:1086-1135`）仍只看 `Failure.action.cooldown`（`:1100`），不读 `cooling_disabled` 与 `force_cooldown`：帐号冷却开关只影响配额侧的冷却转移，不影响 session 绑定是否保留。锁只有两把：`Selector` 与 `Upstream`，顺序固定为 `Selector` → `Upstream`，`Upstream` 不回调任何外部代码（`Member` 的方法只读 ck-provider 已算好的字段，不取锁）。两把锁都是 `std::sync::Mutex`，守卫不是 `Send`，持锁跨 `.await` 的 future 无法交给 `tokio::spawn`，另在 ck-data-control、ck-provider、ck-quota 打开 `clippy::await_holding_lock = "deny"`。

组装：`cooker` 构造 `Quota`（已有）、`Arc<Upstream>`（`CoolingRules` 由 `RoutingView` 转换，随机源用系统种子）与持有它的 `Selector`，连同 ck-provider 的 `Registry` 交给 ck-server。每个请求由 ck-server 调 `ck_provider::candidates` 得到 `Vec<ProviderCandidate>`、调 `ck_provider::lcp_request` 得到 LCP 契约，以 `&[&dyn Candidate]` 交给 `Selector::pick`；不需要跨 crate 注入 trait 对象。

### 2.4 依赖边与接口方向

箭头指向被依赖者：

```text
cooker -> ck-server, ck-data-control, ck-provider, ck-quota, ck-utils, ck-config, ck-stream   # 新增 ck-provider
ck-server -> ck-data-control, ck-provider, ck-quota, ck-config, ck-stream
ck-provider -> ck-data-control, ck-quota, ck-config, ck-stream        # 新增 ck-data-control、ck-quota、ck-config
ck-data-control -> ck-quota, ck-config
ck-quota -> (无 workspace 依赖；外部只加 fastrand)
ck-utils, ck-config, ck-stream -> (无 workspace 依赖)
```

无环：按 {ck-quota, ck-utils, ck-config, ck-stream} < ck-data-control < ck-provider < ck-server < cooker 排序，每条边都指向更靠前的 crate。这一结论只在下面三处共享代码按此放置时成立：

- **LCP 契约在 ck-data-control。** 旧 `Matcher` 的 `context`/`find`/`bind`/`touch`（`lcp.rs:1001`、`:1021`、`:1032`、`:1053`）直接使用 `Prepared`（`:687-697`）、`usable`（`:714-719`）、`fallback_environment`、`last_window`、`rolling_prefix_keys`、`sequence_key`、`session_id`、`compaction_session_id`（`:736-780`），后三者又调用哈希辅助函数 `sha_hex`、`field`（`:79-89`；调用处 `:740-742`、`:773-780`），以及常量 `DEFAULT_MAX_TURNS`、`DEFAULT_MAX_GROUPS`、`DEFAULT_MAX_PREFIXES`、`MAX_TURNS`、`MIN_COMPACTION_OVERLAP`、`PROBE_WINDOW`、`MAX_TAILS_PER_KEY`（`:23-38`）。这些放在 ck-data-control 的 `lcp` 模块，`sha_hex` 与 `field` 设为 `pub`；协议载荷提取与契约的构造（`extract`、`fingerprint`、`Prepared::new`、`environment_digest`、`Request::new`、`nests_deeper`）留在 ck-provider，以自由函数产出 ck-data-control 的类型，其中的哈希都引用 ck-data-control 的 `sha_hex`/`field`（只有一份实现，Go 兼容的哈希字节不会因复制而分叉）。
- **外部依赖 `sha2`。** 上述哈希用 `sha2::Sha256`（旧 `lcp.rs:18`），cooker-next 的 `Cargo.lock` 目前没有 `sha2`。ck-data-control 与 ck-provider（caller scope 摘要 `ck-wire/src/session.rs:141` `caller_scope` 与令牌指纹，§8）各加直接依赖 `sha2 = "0.10"`；`Cargo.lock` 新增 `sha2 0.10.9` 及其依赖链（`digest 0.10.7`、`block-buffer`、`crypto-common 0.1.7`、`generic-array`、`typenum`、`cpufeatures 0.2.17` 等），版本全部取 546ca49d 的 `Cargo.lock`，不引入基线之外的包。
- **`canonical_model` 在 ck-quota。** 它是纯字符串函数（`ck-core/src/registry/dynamic.rs:46-58`），旧 scheduler 的冷却、探测与轮转键都经它计算（`scheduler.rs:859`、`:965`、`:1144`、`:1353` 等），LCP `namespace`（`lcp.rs:807-813`）也用它。放在依赖图最底层需要它的 crate，ck-data-control 与 ck-provider 的 registry 都从 ck-quota 引用；不为一个函数新建 crate。
- **令牌比较在 ck-provider。** 旧 `tokens_rejected`（`scheduler.rs:1305-1309`）调用 `runtime::state::credentials_changed`（`runtime/state.rs:4136-4200`）比较凭据；ck-quota 不认识凭据，改为保存 ck-provider 经 `Member::tokens` 提供的指纹并比较字符串。
  实施要求：指纹必须保留 `credentials_changed`（`runtime/state.rs:4136-4200`）的全部规范化——生效的 access token（`use_siwc` 为真时取 `siwc.access_token`，`:4177-4186`）；`access_token`/`accessToken`、`refresh_token`/`refreshToken`、`id_token`/`idToken` 各取第一个去空白后非空的值（`:4137-4148`、`:4188-4194`）；`api_key` 先取非空 attribute，否则取 metadata（`:4157-4163`）；`siwc` 的 `access_token`、`refresh_token`、`id_token`、`client_id`（`:4149-4156`、`:4196-4198`）；`use_siwc` 的三态（未设置、假、真，`:4164-4176`、`:4199`）。指纹为这些字段按固定顺序、经 ck-data-control 的 `field` 长度前缀编码后的 SHA-256 十六进制（三态编码为互不相同的值），不含明文，字段边界无歧义；两份凭据指纹相等当且仅当旧比较认为未变（不计哈希碰撞）。`ProviderCandidate` 的 `Debug` 不打印 `tokens` 与凭据。测试：ck-provider `token_fingerprint_matches_credentials_changed`（逐字段改动与只改空白、别名、三态的组合，结果与 546ca49d 的 `credentials_changed` 的判断表一致）、`token_fingerprint_hides_secrets`（指纹与 `ProviderCandidate` 的 `Debug` 不含任何测试秘密子串）；端到端沿用切片 1 的 `secrets_stay_out_of_logs`（`crates/cooker/tests/slice_chat.rs:473`）的做法新增 `slice_route` 的 `upstream_keys_stay_out_of_logs_across_failover`（两个帐号、一次 failover 后日志与响应都不含两个上游 key）。

接口方向（D10）：owner 的原话是“逻辑实现都放在 ck-quota，但是 ck-provider 提供接口”。Rust 中实现一个 trait 的 crate 必须依赖定义它的 crate，因此只有两种方向：

- 采用：`Member` 定义在 ck-quota、由 ck-provider 为 `ProviderCandidate` 实现（`ck-provider -> ck-quota`）；`Candidate` 定义在 ck-data-control、同样由 ck-provider 实现。ck-provider 是候选数据的唯一提供者并实现这两个接口；ck-quota 只认识自己的 `Member`。理由：design §4 写明“ck-quota 通过自身输入输出接缝接入”，ck-quota 不依赖领域外的 crate（它目前只依赖 `serde`、`tokio`，`crates/ck-quota/Cargo.toml:10-12`）；且“ck-data-control 不反向依赖 provider 转换实现”。
- 不采用：trait 定义在 ck-provider、由 ck-quota 实现。这需要 `ck-quota -> ck-provider`，而已有 `ck-provider -> ck-data-control -> ck-quota`，会形成环；即使去掉 `ck-provider -> ck-data-control`，ck-data-control 也会经 ck-quota 间接依赖 ck-provider 与 ck-stream，违反上面两条。

ck-quota 继续不依赖 ck-utils：余额文件仍经 ck-quota 自己的 `Store` trait（`crates/ck-quota/src/lib.rs:47`）由 ck-utils 实现、组装层注入；`upstream` 模块不做存储。ck-config 不依赖 ck-quota：两个 `Strategy` 枚举分别属于配置值与实现，由 ck-data-control 穷尽映射（新增变体时编译失败）。§6.3 用 `cargo tree` 断言：ck-data-control 不含 ck-provider 与 ck-stream；ck-quota 不含任何 workspace crate。

### 2.5 切片 1 代码需要改动的接缝

| 位置 | 现状 | 改动 |
| --- | --- | --- |
| `crates/ck-config/src/lib.rs:77-91` `Upstream`、`:145` `Config::upstream`、`:372` 恰好一个条目 | 单个上游 | 改为条目列表、`RoutingView` 与 `load-balancers` 视图；`upstream()` 删除，调用方改读列表 |
| `crates/ck-config/src/lib.rs:430` `credential_attributes`、`:447-466` `openai_compat_provider` | 用 Rust 小写生成 provider 名（owner 2026-11-19“先记录、后修”） | 移到 ck-provider，用已迁入的 `gostr::go_lower`，履行“在任务 2.x/6.1 扩展 provider 配置时改为共用 gostr”的决定；ck-config 只保留原始字符串 |
| `crates/ck-data-control/src/lib.rs:79-81` `Route`、`:168` `route`、`:175-185` `attempt`（`:178` `number: 1`） | 固定路由、唯一 attempt | `route` 由 `RouteMatch` 取代；`attempt` 接受序号与 `BoundTarget`，每次发放新的 `Completion`；请求级的 `RequestHold` 共享，`RequestContext` 持有 `Admission`（§5.2）；新增 `lcp`、`select`、`balance` 模块 |
| `crates/ck-quota/src/lib.rs`（单文件，460 行）：`Scope`（`:119-135`）字段私有，唯一的公开构造是 `Quota::admit`（`:372-386`） | 只有控制 key 余额；一个请求只有一个 `Scope` | 新增 `upstream` 模块；`Quota::admit` 改为返回 `Admission`，`Admission::scope` 为每个 attempt 铸造新的 `Scope`，不重复余额与保存故障检查；`settle`（`:391` 起）每个 `Scope` 仍只能一次（§5.2） |
| `crates/ck-provider/src/types.rs:29-34` `Credential`、`:62-67` `Attempt { store: &Store, .. }` | 精简凭据；attempt 持有 `Store` | 换成完整 `Credential`；`Attempt` 的数据访问改为由 ck-server 从 DataRef 解析出的流句柄（§5） |
| `crates/ck-server/src/flow.rs:60-68` `Inner`（单个 `credential`，`:64`）、`:319-333`（固定路由与目标） | 单目标 | 改为 registry + `Selector`；`:386` 的 `attempt` 调用移入 failover 循环 |
| `crates/ck-server/src/log.rs:14-20` `Line` | 一请求一行 | 每个 attempt 一行，带 attempt 序号与 `sticky`/`rebind`/`fresh` 选择结果（design §13 Attempt 记录）；请求 ID 仍不作指标标签 |

## 3. 单个请求的数据流

切片 1 的步 1–5（取 key、分配 `RequestId`、早期准入、读 body、客户端 fence）不变（`slice-1-plan.md` §3）。下表从路由开始。

| 步 | 动作 | owner | 来源/要点 |
| --- | --- | --- | --- |
| R1 | 解析 session：显式头（Claude Code、Codex、`X-Http-Session-Id`、`X-Session-ID` 等家族）、body 字段、执行 session；开启 affinity 且无显式 session 时为 LCP 提取 turn 指纹 | ck-provider（解析），结果是纯数据 | `scheduling/session.rs:32` `resolve`；`ck-wire/src/session.rs:569` `extract_session_info` 与 `:1137-1160`；`dispatch.rs:1018-1022` 只在 `session_affinity && !explicit` 时建 `lcp::Request`（`lcp.rs:796`，匿名调用方不建）。session 与 `RequestId` 无关（design §10） |
| R2 | 路由匹配：公开名去掉 thinking 后缀后查 registry，得到可服务的 provider key 列表；为空则 400 未知模型，不联系上游 | registry 在 ck-provider；结果装入 ck-data-control 的 `RouteMatch` | `dispatch.rs:466-507` `route`（`auto`、`forced_provider`、`check_route_only` 不在本切片）、`dynamic.rs:1352` `Registry::providers`（精确后小写）、`:1341-1342` `model_providers`（Go `GetModelProviders`：注册数多者优先，其次按名）；不按第一个斜杠猜 provider（design §4）。公开名→目标映射来自各条目 `models[].alias`/`name` 与 `prefix`（`compat_models`、`apply_prefix`）。公开名（去后缀后）是某个 `load-balancers` 条目的 `name` 时，`RouteMatch` 记下该条目，候选只来自其目标（§4） |
| R3 | 候选：ck-provider 从 registry 与凭据构造 `Candidate`（priority、weight、冷却开关、重试上限、选择器名、`Windows` 快照）；编排过滤：启用、未在本请求试过、在 `routing.providers.exclude` 与前缀范围内、轮次内、有该模型、ck-quota 报告可用 | ck-provider（构造）、ck-data-control（过滤）、ck-quota（可用性） | `state.rs:1414-1461` `ready`（全部冷却 → `Cooldown`，否则 `Unavailable`）、`provider_policy.rs:120` `out_of_scope`、`scheduler.rs:858-912`（可用性查询） |
| R4 | 选择（一个同步临界区内）：粘性开启时先用 LCP 绑定或 session 绑定，绑定帐号不在候选中则放弃；否则 `balance` 分档（有 `load-balancers` 条目时按其目标从左到右，否则按 `routing.providers.order`，其次 `priority`），取第一个有可用候选的档；档内由 ck-quota `Upstream::acquire` 选一个并在同一把锁内预留探测、取发送序号（候选数据经 ck-provider 实现的 `Member` 接口读取），再写绑定；`load-balancers` 路由档内恒为随机且粘性，其余路由按 `strategy` | ck-data-control（编排、绑定、`balance`）、ck-quota（全部策略、时戳）、ck-provider（候选数据） | `scheduler.rs:1013-1039` `pick_session`、`:1041-1085` `pick_legacy`、`:1136-1212` `pick_unbound`、`:1213-1293` `pick_within`、`provider_policy.rs:129` `rank`、`runtime/state.rs:2472-2478`（选择、`reserve_probe`、`dispatch` 同一事务）。高档恢复不抢回绑定（`scheduler.rs:2372`、`:2410` 的测试）。未设置的 strategy 为 `random` |
| R5 | 实际模型：去掉该帐号前缀，把公开名映射到该条目的上游名；同一 alias 的多个 name 按旧规则轮转；跳过该帐号下正在冷却的实际模型 | ck-provider（映射），ck-data-control（冷却查询） | `dispatch.rs:1075-1101`、`dynamic.rs:1623` `strip_prefix`、`:1633` `execution_models`、`:1698` `alias_pool`、`state.rs:480` `next_pool_offset` |
| R6 | 形成 `BoundTarget`（帐号引用、provider key、实际模型、该目标的 `Spec`、适配器），建 `AttemptContext #n`（同一 `RequestId`，新的 attempt 序号，由 `Admission::scope` 铸造的新 `Scope` 组成的新 `Completion`，不重新检查余额与保存故障，§5.2）；用该目标重新做目标 fence | ck-data-control（上下文），ck-provider（fence） | design §5；切片 1 的 `pipeline::refence`（`crates/ck-server/src/flow.rs:341-356`）按所选目标的凭据与模型执行 |
| R7 | 发送与交付：同切片 1 步 8–9；上游 key、base URL 取自所选凭据 | ck-provider、ck-server | 客户端 key 永不到达上游 |
| R8 | attempt 结果：提交前失败 → 按旧分类决定 `Next`（换候选）、`Skip`、`Stop`；结果回写顺序固定（旧 `runtime/state.rs:2693-2709`）：在 `Selector` 锁内先把 `Failure` 映射为 `Observed`，连同选择时戳与发送序号交给 ck-quota `apply`（旧 `record_dispatched`），再按旧 `session_result` 释放或保留绑定；提交后的失败不 failover | ck-server（循环），ck-provider（分类与 `Failure`），ck-data-control（绑定、映射），ck-quota（冷却） | `dispatch.rs:1121-1135`、`:1137-1213`（`round_error` 自 `:1140`，轮次与最终错误）、`scheduler.rs:1086-1135` `session_result`、`:1343-1373` `record_dispatched`、`:1374-1679` `apply`、`classify.rs:63` `upstream_attempted`、`:222` `is_request_invalid`；提交点沿用切片 1 的 `Delivery::first`（首个可交付字节） |
| R9 | 结算：每个 attempt 由自己的服务所有 finalizer 读 usage、用自己的 `Completion` 结算一次；提交前失败但有 usage 的 attempt 同样扣减；下一 attempt 不等前一个的保存，也不因前一个 attempt 把余额扣到 0 或保存刚出故障而被拒绝（design :281、:303、:339、:401） | finalizer（ck-server），ck-quota | design §6、§7；切片 1 的 `complete`（`crates/ck-data-control/src/lib.rs:190-210`）按 attempt 调用。客户端完成门只等已提交的那个 attempt 的内存结算（切片 1 的 D1/D3 修复） |
| R10 | 日志：每个 attempt 一行，请求 ID、attempt 序号、`ref`、公开路由、目标条目与实际模型、选择结果（`sticky`、`fresh`、`rebind`）、状态、usage、扣减量、两个修订；不含 session 原文与任何 key | ck-server | design §13；session 以哈希摘要出现或不出现（旧 usage record 的 `session_source` 只记来源种类） |

重启：affinity 与 LCP 绑定、冷却只在内存，重启后为空（design §11 “有界内存元数据”；`save-cooldown-status` 不在本切片）。额度行为与切片 1 相同。

## 4. 配置

沿用旧工程 v8 YAML 键名（`docs/CONFIGURATION.md@546ca49d` 的 `api-keys`、`routing` 节；`docs/MULTI-ACCOUNT.md@546ca49d`）。切片 1 的键不变，切片 1 的配置文件不改一字仍然有效。本切片新增识别下列键，其余仍报 `unsupported setting … (not part of the first slice)`（文本改为“not part of this slice”）。旧条目的 `headers` 与每个 key 的 `proxy-url`（`crates/ck-core/src/config/credentials.rs:747-830`@546ca49d）不在本切片范围内，继续启动拒绝而不是忽略，由任务 6.1 迁入。

```yaml
routing:
  strategy: random                 # 未设置时为 random（2026-11-19）；显式的旧取值保持旧行为
  force-model-prefix: false
  session-affinity: true           # 未设置时为开启（旧默认 false）；显式 false 保持旧行为
  session-affinity-ttl: 1h
  session-affinity-subagents: true
  providers:
    exclude: []
    order: [up-a, up-b]            # 从左到右的档位；一档可以是列表 [up-a, up-c]
  retry:
    request-retry: 0
    max-retry-credentials: 0
    max-retry-interval: 0
  cooldown:
    disable-cooling: false
    transient-error-cooldown-seconds: 0
    max-trusted-cooldown: 1h
api-keys:
  openai-compatibility:
    - name: up-a
      base-url: http://127.0.0.1:18081/v1
      keys:
        - api-key: sk-mock-a
      models:
        - name: model-a            # 实际上游模型名
          alias: fast              # 公开路由名（path）
    - name: up-b
      prefix: team-b               # 帐号前缀：暴露 team-b/fast；无 force 时也暴露 fast
      priority: 0
      base-url: http://127.0.0.1:18082/v1
      keys:
        - api-key: sk-mock-b
      models:
        - name: model-b            # 同一公开名 fast 映射到不同实际模型
          alias: fast
```

- `routing.providers` 沿用旧语义：选择器是条目 `name`、登录类型或单个登录（`provider_policy.rs:1-9`），`order` 按档从上到下，档内由 `strategy` 均衡，绑定会话不移动（`docs/CONFIGURATION.md@546ca49d:263-282`）。它是没有 `load-balancers` 条目的路由的全局回退。
- owner 的“多个帐号分不同的自己的前缀（类似于 CPA）”在旧配置里是多个条目各自 `prefix`；同一条目的多个 `keys` 共享条目的 `prefix`（`credentials.rs:768-781` 的 `group_key`）。不新增逐 key 前缀。
- 本切片开放同一条目的多个 `keys`（旧行为：每个 key 一个凭据，互为候选）；切片 1 对多个 key 的拒绝取消。无 `keys` 或 key 为空仍按 F1 接受。
- `models` 条目新增识别 `thinking`、`max-context-length`、`input-modalities`、`output-modalities`、`image`、`display-name`、`force-mapping`（`ConfigModel`，`dynamic.rs:337-350`），仅进入目标能力视图，不改变当前切片的请求整形（thinking 后缀整形属 6.1）。
- 校验：条目 `name` 为空时按旧规则取 `openai-compatibility`；缺 `base-url` 的条目按旧 `SanitizeOpenAICompatibility` 忽略（`credentials.rs:753-755`），而不是报错——这改变切片 1 的“base-url 不能为空”报错（`crates/ck-config/src/lib.rs:394`），属于恢复旧语义；重复的 `name` 沿用旧行为（不拒绝）。未知 `routing.providers` 选择器按旧行为只记日志。
- 与旧工程的差异（与切片 1 相同）：每次启动只读 YAML，没有配置 SQLite、热重载与管理编辑（9.1）。

示例配置放在 `docs/examples/slice-2.yaml`。

### 4.1 默认分发的未设置值（2026-11-19 决定）

| 设置 | 旧行为@546ca49d | 本切片 |
| --- | --- | --- |
| `routing.strategy` 未设置或空 | `soonest-reset`（`scheduler.rs:367-368`）；无 `routing` 节时 `Policy::default()` 为 `round-robin`（`:19-21`、`:298-321`） | 两种情况都是 `random`（档内均匀随机，不加权） |
| `routing.strategy` 为 `round-robin`、`fill-first`、`weighted-round-robin`、`soonest-reset` 及其别名（`reset-first`、`wrr`、`ff` 等，`:364-368`） | 各自的旧行为 | 不变 |
| `routing.strategy` 为其他任意字符串 | `round-robin`（`:369`） | 不变；`random` 是新增取值 |
| `routing.session-affinity` 未设置 | 关闭（`ck-core/src/config.rs:491` 为 `bool`，默认 false；`scheduler.rs:372`） | 开启；字段改为 `Option<bool>` |
| `routing.session-affinity: false` / `true` | 关闭 / 开启 | 不变 |
| `routing.session-affinity-subagents` | `!session_affinity \|\| subagents.unwrap_or(true)`（`scheduler.rs:374`） | 公式不变，代入的是生效后的 `session_affinity` |

行为变化（owner 已接受：“两者都未设置的旧配置行为随之改变”）：两者都未设置的旧配置，原来对 OpenAI-compatible 帐号是“探测一次后轮流”且不粘性（`docs/MULTI-ACCOUNT.md@546ca49d:34`），现在是档内随机、同一 session 粘在同一帐号，并且非匿名调用方在没有 session 头时也按会话前缀（LCP）绑定；只设置了其中一个的配置只改变另一个。测试：端到端 `unset_strategy_and_affinity_are_random_and_sticky`、`explicit_round_robin_without_affinity_keeps_old_behaviour`、`explicit_soonest_reset_keeps_old_behaviour`（§6.1）；单元 2215 与 4231 改预期，另加“未知字符串仍为 round-robin”与“未设置 affinity 时 subagents 为 true”的断言（§6.3）。verification.md 记录这一兼容性变化。

### 4.2 `load-balancers`（显式优先级，2026-11-19 决定）

```yaml
load-balancers:
  - name: fast                     # 对外路由名（path）
    targets: [up-a/*, up-b/fast, up-c/model-c-fast]   # 每项一档，从左到右
```

语义：

- `name` 是客户端发送的公开路由名。请求先去掉 thinking 后缀，再按旧 registry 的查找规则（精确，其次小写，`dynamic.rs:1352`）匹配。
- 每个目标 `<provider>/<model>` 是一档。`<provider>` 是 `openai-compatibility` 条目的 `name`，按旧 `routing.providers` 选择器对条目 `name` 的匹配规则（不区分大小写，`provider_policy.rs:7-9`），因此同名的多个条目及其全部 `keys` 属于同一个目标。`<model>` 是该条目不带前缀暴露的模型名：有 `alias` 时是 alias，否则是 `name`（与 `compat_models` 生成的 id 相同，`dynamic.rs:834-910`）；`*` 只表示该 provider 下与路由 `name` 同名的模型。实际发送的上游模型仍由 `execution_models` 决定（含 alias 池轮转）。
- 选择：有有效绑定时复用绑定；否则取第一个有可用候选的档（启用、未在本请求试过、不在冷却、不被 exclude），档内**随机**选一个帐号并绑定。owner 规则是“档内帐号随机且粘性”（design §3 第 112 行，spec `route-target-selection/spec.md:37`），因此 `load-balancers` 路由不使用全局 `routing.strategy`；显式配置的旧策略只继续作用于普通路由与 `routing.providers.order` 分档。
- 粘性：`load-balancers` 路由始终粘性（显式 session 与无 session 头时的 LCP 绑定都启用），即使配置了 `session-affinity: false`；该设置只保持普通路由的旧行为。`session-affinity-ttl` 与 `session-affinity-subagents` 照常作用于 `load-balancers` 路由，后者未设置时为 true。这是按 owner 规则写明的结果，不由全局开关推导；verification.md 记录这一点。高档恢复不抢回有效绑定；提交前 failover 先在同档剩余帐号中重选，再到下一档（与旧 `order` 分档经 `selection.exclude` 重选的行为相同）。
- session 绑定键为（该路由全部目标的 provider key、路由 `name`、session），绑定值仍是凭据；由于校验保证一个 provider 在一个条目里只出现一次，绑定的凭据唯一决定档位与实际模型。

与已有规则的关系：

| 规则 | 关系 |
| --- | --- |
| `routing.providers.order` | 有 `load-balancers` 条目的路由不用它（条目的档位取代全局顺序，类比旧 model-router 的 `order` 取代全局 `order`，`docs/CONFIGURATION.md@546ca49d:397-443`）；其他路由照旧使用 |
| `routing.providers.exclude` | 仍作用于 `load-balancers` 目标：被排除的 provider 那一档没有候选（类比旧 model-router 的“两个 exclude 都生效”；§8 D9） |
| 帐号前缀 `prefix` | 目标按条目 `name` 指向条目，与其 `prefix` 无关；`load-balancers` 的 `name` 不含 `/`，带前缀的请求（如 `team-b/fast`）不是 `load-balancers` 路由，照旧只在该前缀范围内选择 |
| `force-model-prefix: true` | 只隐藏带前缀条目的裸名（`apply_prefix`）；不隐藏 `load-balancers` 的 `name`（它是显式配置的公开路由），目标也可以指向带前缀条目的模型 |
| 别名与裸模型名 | `name` 可以与条目暴露的裸模型名相同（owner 的例子 `A provider/A ...` 即如此）：此时该公开名由 `load-balancers` 条目接管，未列入目标的条目不再以该裸名服务（有前缀的仍可经前缀路径访问；§8 D8） |
| model-router（5.5，本切片该键仍拒绝） | router 的 `name` 不得与 `load-balancers` 的 `name` 相同（启动报错）；router 候选可以是 `load-balancers` 路由，此时按该条目分档，router 的 `providers.exclude` 叠加到全局 exclude，router 的 `order` 不覆盖条目档位。对应测试随 5.5 |
| `X-Ck-Routed-Provider` | `load-balancers` 路由的响应也带该头，值为服务条目的名称 |

启动时校验（任一失败则拒绝启动，错误指出 `load-balancers[i]` 与字段）：

1. `load-balancers` 不是列表、项不是映射、项内出现 `name`/`targets` 以外的键。
2. `name` 为空、含 `/`、或带 thinking 后缀 `(...)`。
3. 两个条目的 `name` 相同（不区分大小写，与 registry 的小写回退一致）。
4. `targets` 缺失或为空列表。
5. 目标不是 `<provider>/<model>`（两段都非空），provider 段为 `*`，或模型段带 thinking 后缀。
6. 未知目标：没有该 `name` 的 `openai-compatibility` 条目（按旧规则忽略缺 `base-url` 的条目之后），或该条目没有该模型（`*` 时没有与路由同名的模型）。
7. 同一条目内重复的目标，或同一 provider 出现在两个目标中（§8 D7：本切片启动拒绝；旧绑定只记凭据，`affinity.rs:16-20`，无法区分两档）。
8. 不报错：目标条目 `disabled: true` 或没有可用 key——该档没有候选，请求落到下一档；全部档都没有候选时按旧选择失败形状回答（503 `auth_not_found`，`dispatch.rs:1143-1146`）。

## 5. 数据结构

以下为 ck-data-control 的领域类型（不含 ck-stream 与 ck-provider 类型），字段取自旧代码实际读取的部分。写法是示意，不是最终接口。

```text
RequestContext                      # 切片 1 已有；request_id 不变
  request: RequestHold              # u64，可回绕，不复用活动值（design §10）
  admission: Option<quota::Admission>  # 早期准入结果（只在这里检查余额与保存故障）；每个 attempt 用 Admission::scope 铸造自己的 Scope（§5.2）
  session: SessionKeys              # 新增：primary、parent/fallback、fork、explicit、source（旧 scheduling/session.rs:10-28）
  lcp: Option<Prepared>             # 新增：旧 lcp.rs:687-697，只含指纹字符串与长度；外加 caller scope
  input: DataRef                    # 新增：客户端请求体

RouteMatch                          # 取代切片 1 的固定 Route
  public: String                    # 公开 path（含 thinking 后缀原样）
  model: String                     # 路由模型，含帐号前缀（旧 Selection.model，如 team/fast）；canonical_model 后作为轮转、游标、affinity 与 LCP 的路由键（§5 状态键表）
  providers: Vec<String>            # 按旧 Registry::providers 顺序；有 load-balancers 条目时为其目标的 provider
  balancer: Option<usize>           # 命中的 load-balancers 条目下标（配置视图内）
  view: u64                         # 配置/registry 视图版本，整个请求不变（model-catalog-resolution 规格）

Candidate（ck-data-control trait，supertrait 为 ck_quota::upstream::Member；由 ck-provider 的 ProviderCandidate 实现，§2.3）
  Member::id / provider / weight / model / windows / tokens   # 凭据 id（旧 credentials.rs Ids）、provider key（旧 dynamic.rs:312）、旧 scheduler.rs:587-603、冷却键模型（旧 runtime/state.rs:1600-1621）、配额窗口快照（取代旧 Ranks 闭包；OpenAI-compatible 为空）、令牌指纹（§2.4）
  priority / disabled / selector_names       # 旧 scheduler.rs:450；provider_policy 与 load-balancers 匹配用（条目 name、类型）
  retry_limit / cooling_disabled / revision  # 由 ck-provider 按旧 scheduler.rs:497-533、:746-772 算出；cooling_disabled 在回写时写入 Observed.cooling_disabled；回写前的修订检查

Tier                                # balance 的输出；下标小者优先
  members: Vec<usize>               # Candidate 下标
  model: String                     # 该档的路由模型（load-balancers 目标可不同；默认与 RouteMatch.model 相同）

Picked                              # Selector::pick 的输出
  candidate: usize, pick: Pick      # Sticky | Fresh | Rebind
  stamp: ck_quota::Stamp            # Upstream::acquire 内 reserve_probe 返回的代数（旧 runtime/state.rs:2477）
  seq: u64                          # Upstream::acquire 内取的发送序号（旧 :2478 dispatch）
  lcp_match: Option<Match>

Outcome                             # 旧 state.rs:1585-1593；Failure 取代 ExecError
  Success | Failure(Failure) | Neutral(Failure) | Cancelled

BoundTarget                         # design §5；目标选定后不再解析前缀
  candidate: Candidate
  upstream_model: String            # execution_models 的结果（可能来自 alias 池）
  state_model: String               # 冷却键用的模型（旧 state_model）
  capability: Capability            # 来自 Spec：thinking、context、模态、explicit_* 标记；未知与 0/false 分开
  picked: Picked                    # 含 Pick、stamp 与 seq，首个响应与结果回写时使用；lcp_match 为旧 lcp.rs:853-864 的 access generation

AttemptContext                      # design §5
  request: RequestHold              # 同一请求的所有 attempt 共享
  number: u32                       # 从 1 起，每次发送加一；不回绕（受 request-retry 与候选数限制）
  target: BoundTarget
  output: DataRef                   # 该 attempt 的响应流
  completion: Completion            # 每个 attempt 一个，内含 Admission::scope 铸造的新 Scope；只能由其 finalizer 结算一次

Failure                             # ck-provider 构造；旧 ExecError 中被 error_action/session_result/apply 读取的内容
  status: u16, scope: FailureScope, retry_after: Option<Duration>, text: String
  action: Action                    # error_action 的结果（旧 scheduler.rs:534-582）
  flags: model_support, invalid_grant, cloudflare, credential_scoped   # 旧 apply 体内的 classify 谓词，预先算好
                                    # ck-data-control 把 Failure 映射为 ck_quota::Observed（§2.3）

DataRef                             # design §5
  kind: Document | Media | LiveSessionMetadata
  purpose: Input | History | AttemptOutput
  source: SourceHandle              # 不透明：由数据层（ck-server 持有的 ck-stream Store）解析
  range: Cursor                     # 逻辑起点/长度或游标，不含页/帧偏移
  generation: u64                   # 存储已有 generation 有效期保护，不替换
```

- 关联：一个 `RequestContext` 有 1..n 个 `AttemptContext`，共享同一 `RequestHold`；`RequestId` 在最后一个 attempt 的 finalizer 释放后才归还（切片 1 已实现的持有者计数）。attempt 序号与 `ck_stream` 的 `Identity.attempt`（切片 1 `flow.rs` 中请求流为 0、响应流为 1）一致。
- session 绑定键与寿命（旧实现原样）：
  - 显式 session：`(provider scope, canonical model, session id)`（`affinity.rs:11`），provider scope 是该请求允许的 provider key 以逗号连接（`scheduler.rs:780-791` `session_keys`，`:782`）；绑定组把 session 与其 parent/会话别名一起绑到一个帐号、一个截止时间（`affinity.rs:1-5`）。TTL 为 `session-affinity-ttl`（默认 1h），命中即刷新；上限 65,536 项，按创建顺序淘汰（`affinity.rs:13`）。
  - 无显式 session（LCP）：命名空间 `lcp:v1::mixed::<canonical model>::<caller scope>`（`lcp.rs:807-813`），caller scope 是调用方字符串的 SHA-256 摘要（`ck-wire/src/session.rs:141-149`）；控制 key 用其 `ref`，旧 `access.api-keys` 用 key 值（§8 D5）。
  - `load-balancers` 路由：键中的 canonical model 是路由 `name`，provider scope 是其全部目标的 provider key（§4.2）。
- 状态键一览（旧实现原样；路由键 = `canonical_model(RouteMatch.model)`，含帐号前缀；帐号键 = `canonical_model(Member::model)`，已去前缀）：
  - 轮转状态 `rotations`（round-robin 的 `last`、weighted-round-robin 的 `weights`/`current`、soonest-reset 的 `last`）：（provider 或 providers 逗号连接串，路由键）——`scheduler.rs:1144`、`:1176`、`:1183`、`:1187`、`:1206`、`:1221`。
  - 跨 provider round-robin 游标 `cursors`：（providers 逗号连接串，路由键）——`:1193`。
  - affinity 绑定：（providers 逗号连接串，路由键，session）——`:780-791`。
  - LCP 命名空间：路由键加 caller scope——`lcp.rs:807-813`，调用处 `scheduler.rs:1025`、`:1104`。
  - soonest-reset 探测标记 `probes`：只按凭据 id（`:1245`），不含模型；窗口来自 `Member::windows`。
  - 取得阶段的可用性（`wait`、`last_error`、`quota_cooling`、`retry_eligible`）与探测预留、接受（`reserve_probe`、`accept_probe_picked`）：（凭据 id，帐号键）——`runtime/state.rs:1438-1448`、`:1611-1619`、`:2476-2477`。
  - 执行阶段的冷却查询与结果回写（`record_dispatched` 的 `canonical_model(model)`，`:1353`；`:2660` 的 `lease.execution_model`）：（凭据 id，执行状态键）。执行状态键通常等于帐号键；别名池逐个尝试上游模型时是该次执行的上游模型（`dynamic.rs:1743-1754`，`dispatch.rs:1390`、`:1449`、`:1579` 经 `Lease::note` 回写），即 `BoundTarget.state_model` 或别名池循环显式传入的模型。
  - 令牌拒绝 `rejected`：只按凭据 id；`generation`、`dispatched`：全局计数。
  - 因此带前缀的条目同时暴露 `fast` 与 `team/fast` 时（`apply_prefix`，`dynamic.rs:982-1005`；前缀去除 `:1729-1735`），两个路由的轮转、游标、affinity 与 LCP 各自独立，而同一帐号的冷却与探测共享。
  - 缺省：未设置 `session-affinity` 时粘性开启（§4.1）。
  - 失效：绑定帐号不在当前候选中（停用、冷却、超出前缀或 `providers` 范围）时不继承、重选并重绑（`scheduler.rs:1062-1064`）；归因于凭据的失败删除该键的绑定，请求级与传输失败不动绑定（`scheduler.rs:1079-1082`）。
  - session 绑定不使用 `RequestId`，也不跨重启保留。
- DataRef 接缝（任务 2.1 的切片内部分，范围见 §8 D6）：控制层产生和传递 DataRef；ck-server 持有 `ck_stream::Store`，把 DataRef 解析为 `Writer`/`Reader` 后交给 ck-provider。ck-provider 的 codec 仍使用 ck-stream 的逻辑 append/lease 接口（切片 1 迁入的 36 个文件引用 `ck_stream`），这些接口不暴露页或帧偏移。`types::Attempt` 的 `store: &Store` 字段（design §2 差距表点名的 `ck-exec/src/types.rs:23-38`）改为由调用方交入已解析的流句柄。

### 5.1 选择与冷却更新的顺序

旧实现把选择与结果回写放在同一把 scheduler 锁下：选择在 `select_ranked`（`runtime/state.rs:2460-2491`），回写在 `record_model`（`:2667` 起，只在凭据修订仍为当前时，`:2680-2684`），先 `record_dispatched` 后 `session_result`（`:2693-2709`）。选择时取的 `generation` 与发送时取的 `dispatched` 序号保证“在更新的冷却或探测之前选中的请求，其迟到的结果不清除新状态”（`scheduler.rs:699-714` `until`/`newer_than`；测试 2887、2917、3094）。

拆分后保持同一顺序与同一串行化：

1. 获取事务（新选与粘性选择相同）：`Selector::pick` 取 `Selector` 锁，查绑定；有效绑定走 `Choice::Sticky`，否则 `balance::tiers` 后逐档走 `Choice::Fresh`。每次 `Upstream::acquire` 在一次 `Upstream` 锁内完成旧 `runtime/state.rs:2472-2478` 的全部配额侧步骤：可用性复核（旧 `ready`）→ 分发或沿用绑定 → `reserve_probe`（旧 `scheduler.rs:964-978`，过期的有界冷却窗口只给一个请求探测，并返回新代数）→ `dispatch`（`:1332-1335`）。`acquire` 返回 `None` 时（绑定帐号此刻不可用或该档为空）编排重选或进入下一档；成功后在 `Selector` 锁内写绑定。整个事务由 `Selector` 锁拥有：配额侧的原子部分在其内的单次 `Upstream` 锁中完成，两把锁都不跨 `.await`。
2. 首个响应：ck-server 在切片 1 的提交点（首个可交付字节，`Delivery::first`）调用 `Selector::accepted`，后者确认凭据修订仍为当前后调 `Upstream::accept_probe_picked`（旧 `runtime/state.rs:1656-1663`、`:2647-2661`、`inference/dispatch/attempt.rs:424-426`），使探测帐号在流进行中即可被其他请求使用。
3. 回写：`Selector::record` 取 `Selector` 锁，确认凭据修订仍为当前，先 `Upstream::apply`（带 stamp 与 seq），再 `session_result`。
4. 本切片内 `Upstream` 的所有写入都经 `Selector`（先取 `Selector` 锁），管理重置等其他写入入口不接线；因此“可用性查询——选择——冷却写入”与旧单锁等价。`Upstream` 自己的互斥锁只提供内部可变性与将来（9.x 管理接口）的独立入口。
5. 客户端取消：旧 `Lease` 的 `Drop` 上报 `Cancelled`（`state.rs:1679-1683`）；新实现由 attempt 的 finalizer 调用 `Selector::record(.., Outcome::Cancelled)`，不在 `Drop` 里取锁之外做任何等待。

§6.4 第 37–45 项与第 56–58 项消融覆盖这些顺序。

### 5.2 已准入请求的 attempt 结算范围

当前 ck-quota 的 `Scope` 字段私有、没有 `Clone` 或其他构造，唯一的公开构造是 `Quota::admit`（`crates/ck-quota/src/lib.rs:119-135`、`:372-386`）；`admit` 在保存故障或余额为 0 时拒绝（`:375-382`），`settle` 每个 `Scope` 只结算一次（`:391-394`）；切片 1 把这唯一的 `Scope` 交给 attempt #1 的 `Completion`（`crates/ck-data-control/src/lib.rs:175-185`）。多 attempt 时若对 fallback 再调 `admit`，前一个失败 attempt 把余额扣到 0 或保存刚出故障就会拒绝已准入的请求，违反 design 的“已准入请求继续收尾”（`design.md:281`、`:303`、`:339`、`:401`）；若复用第一个 `Scope`，第二次结算返回 `AlreadySettled`，扣减丢失。

改动（ck-quota 余额 API，High）：

- `Quota::admit(record) -> Result<Admission, Refusal>`：检查与现在相同（保存故障、修订用尽、未初始化、余额为 0）。
- `Admission`（不可 `Clone`，持有记录引用）：`scope(&self) -> Scope` 为每个 attempt 铸造新的 `Scope`，不再检查余额与保存故障；`Admission` 随 `RequestContext` 存活到最后一个 attempt。
- `settle` 不变：每个 `Scope` 仍只结算一次，饱和扣减；保存故障期间仍更新内存（现有行为）。
- 调用方随之改：`crates/ck-data-control/src/lib.rs:154-163` 的 `admit` 保存 `Admission`，`attempt` 每次调用 `Admission::scope`。
- 测试：ck-quota 单元 `admitted_request_mints_attempt_scopes_after_exhaustion`、`storage_fault_after_admission_still_mints_and_settles`、`each_attempt_scope_settles_once`；端到端 §6.1 的两个用例；消融第 51–53 项。


## 6. 测试计划

网络只用本地 mock。两个 mock 目标复用切片 1 的 Rust mock（`crates/cooker/tests/slice_chat/mock.rs`：按脚本返回 SSE 或 `Reply::Json(status, body)`，记录路径、鉴权与 body），各占一个端口；`service.rs` 扩展为按模板生成多条目配置。服务仍作为子进程运行，只通过 HTTP 与文件观察。冷却用旧规则的最短值：不带 reset 的 429 首次退避 1 s（`scheduler.rs:794-801` `quota_backoff`），5xx 用配置 `transient-error-cooldown-seconds: 1`；用例等待真实时间，不注入时钟到子进程。随机类断言用足够多的请求（如 40 次，两个目标各半概率下全落一侧的概率约 2⁻³⁹）。

### 6.1 先失败后通过的端到端测试（`crates/cooker/tests/slice_route.rs`）

先在 `986c3ea` 上提交并运行，记录失败输出（多条目配置被切片 1 的 ck-config 拒绝：“must have exactly one entry in the first slice”），实现后通过。以下配置中两个条目分别叫 `up-a`（mock A，实际模型 `model-a`）与 `up-b`（mock B，实际模型 `model-b`），公开名都是 `fast`，除非另有说明。

| 用例 | 断言 |
| --- | --- |
| `one_route_name_merges_candidates_from_two_targets` | 无 session、`strategy: round-robin`：40 次请求两个 mock 都收到请求；每个 mock 收到自己的实际模型名与自己的上游 key，从不收到客户端 key；日志的 target 分别为 `up-a/model-a` 与 `up-b/model-b` |
| `public_alias_sends_the_targets_own_model_name` | `up-b` 配置 `{name: model-b, alias: fast}`：发往 B 的请求 body 的 `model` 是 `model-b`，客户端仍按 `fast` 请求；客户端响应正常结束 |
| `alias_pool_rotates_the_upstream_model` | 同一条目两个 `models` 的 alias 都是 `fast`（`model-a1`、`model-a2`）：连续请求轮流发送两个实际名（旧 `compat_pools_rotate_through_every_name`，`dynamic.rs:2169`） |
| `account_prefix_limits_the_target_set` | `up-b` 设 `prefix: team-b`：`team-b/fast` 只发往 B；B 返回 429 时客户端得到旧形状的本地错误，A 始终未收到请求；不带前缀的 `fast` 仍可落到 A 与 B |
| `force_model_prefix_hides_the_bare_name` | `routing.force-model-prefix: true`：`fast` 只发往无前缀的 A，`team-b/fast` 发往 B（旧 `apply_prefix`，`dynamic.rs:982-1016`） |
| `explicit_order_uses_the_first_available_tier` | `routing.providers.order: [up-a, up-b]`：20 次请求全部发往 A，B 未收到；响应带 `X-Ck-Routed-Provider: up-a` |
| `ordered_targets_fail_over_and_send_the_fallback_model` | 顺序同上，A 返回 429：同一请求在提交前换到 B，B 收到 `model-b`，客户端得到 200 与 `[DONE]`；A 只收到一次；日志两行，attempt 1、attempt 2，同一 `request_id` |
| `cooling_target_is_skipped_until_it_recovers` | 顺序同上，A 返回一次 429 后恢复：冷却期内（< 1 s）的新请求直接发往 B，A 不再收到；冷却结束后无 session 的新请求回到 A |
| `session_stays_on_its_account` | `session-affinity: true`、round-robin、无顺序：带 `X-Session-ID: s1` 的 10 次请求全部发往同一个 mock；不同的 session 分布到两个 mock；每次请求的 `request_id` 都不同（日志），证明绑定不依赖请求 ID |
| `recovered_priority_does_not_take_back_a_bound_session` | `order: [up-a, up-b]`、affinity 开：A 冷却期间 `s1` 绑定到 B；A 恢复后 `s1` 的请求仍发往 B，新 session `s2` 发往 A（对应 `scheduler.rs:2410` 的单元测试） |
| `failed_bound_account_rebinds_the_session` | affinity 开：`s1` 绑定到 A；A 返回 500（归因于凭据），该请求在提交前换到 B；之后 `s1` 的请求留在 B，即使 A 已恢复 |
| `bound_account_out_of_prefix_scope_is_not_inherited` | `s1` 用 `fast` 绑定到 B；同一 session 改请求仅限 A 的前缀路径时发往 A，不延用 B |
| `conversation_without_session_header_binds_by_prefix` | affinity 开、不带 session 头：同一个控制 key 发出两轮逐步增长的 messages（第二轮包含第一轮完整历史）：两轮发往同一 mock（LCP，`lcp.rs:1021` `find`）；匿名开放访问下不做 LCP 绑定（`lcp.rs:796-801`） |
| `each_attempt_is_charged_once_across_failover` | 控制 key 余额 100；A 发出只带 usage（total 3）的 chunk 后在任何内容前断开，请求换到 B，B 报告 total 7：余额恰为 90；两行日志各自 `charged=3`、`charged=7`；保存后的文件为 90 |
| `fallback_after_a_failed_attempt_exhausts_the_balance` | 控制 key 余额 1；A 发出只带 usage（total 3）的 chunk 后在任何内容前断开，请求在提交前换到 B，B 报告 total 7 并正常结束：客户端得到 200 与 `[DONE]`；两行日志各自 `charged=3`、`charged=7`；保存后的余额为 0；下一个新请求得到 429 `insufficient_quota`，两个 mock 都未再收到请求（§5.2） |
| `storage_fault_after_admission_lets_the_fallback_finish` | 余额 100；请求 R1 发出前把数据目录设为只读（切片 1 的 `make_data_read_only`，此时尚无故障，R1 正常准入）；A 发出 usage（total 3）后断开，B 的 mock 在第一个事件前保持（`hold_before: Some(0)`）；测试用切片 1 的准入探针等到 503 `quota_storage_unavailable`（探针不联系上游），再放行 B：R1 得到 200，日志 `charged=7`；恢复目录权限后余额保存为 90（§5.2） |
| `no_failover_after_commitment` | A 发出一个内容 chunk 后重置连接：客户端以错误帧结束，B 未收到任何请求，A 的 usage 只结算一次 |
| `exhausted_candidates_answer_like_the_old_service` | 两个目标都在 429 冷却：本地 429，带 `Retry-After`；都用尽但不是配额冷却时得到 503 `auth_unavailable`；两者的错误体与旧 `Failure::text`（`dispatch.rs:221-330`）一致 |
| `unknown_model_is_refused_without_an_upstream_call` | 任何条目都不提供的公开名：400 未知模型，两个 mock 都未收到请求（model-catalog-resolution 的“目录知道但没有目标”场景） |
| `disabled_entry_is_never_selected` | `up-b` 设 `disabled: true`：所有请求发往 A |
| `slice_one_config_still_serves` | 不改一字使用 `docs/examples/slice-1.yaml`：切片 1 的流式请求与扣减不变（另外 `slice_chat.rs` 的 24 个用例全部继续通过） |
| `secrets_and_sessions_stay_out_of_logs` | 日志不含客户端 key、两个上游 key 与 session 原文；含 attempt 序号与选择结果 |

默认分发的未设置值（§4.1）。以下无 session 头的请求每次用不同的第一条 user 消息，避免默认开启的 LCP 绑定把它们当成同一会话：

| 用例 | 断言 |
| --- | --- |
| `unset_strategy_and_affinity_are_random_and_sticky` | 配置不写 `strategy` 与 `session-affinity`：40 次无 session 的请求两个 mock 都收到，且收到顺序不是严格交替（严格交替的概率约 2⁻³⁹，用来区分随机与 round-robin）；带 `X-Session-ID: s1` 的 10 次请求都到同一个 mock |
| `explicit_round_robin_without_affinity_keeps_old_behaviour` | `strategy: round-robin`、`session-affinity: false`：带同一 `X-Session-ID` 的 6 次请求严格 A、B 交替（旧跨 provider 游标，`scheduler.rs:1189-1212`），即不粘性 |
| `explicit_soonest_reset_keeps_old_behaviour` | `strategy: soonest-reset`、`session-affinity: false`：按旧行为只用第一个 provider 分组（`scheduler.rs:1180-1184`，测试 4250）；组内每个帐号先各探测一次，之后等级相同的帐号轮流（测试 4115、4175）。用一个条目两个 key 断言 |

`load-balancers`（§4.2）。配置为 `load-balancers: [{name: fast, targets: [up-a/*, up-b/fast, up-c/model-c-fast]}]`，`up-c`（mock C，第三个端口）以 `name: model-c-fast` 不带 alias 暴露自己的模型，除非另有说明：

| 用例 | 断言 |
| --- | --- |
| `load_balancer_uses_targets_left_to_right` | 20 次无绑定请求全部到 A，实际模型 `model-a`；响应头 `X-Ck-Routed-Provider: up-a`；B、C 未收到 |
| `star_target_means_the_route_name` | `up-a` 另有 `{name: model-a2, alias: other}`：`fast` 从不发送 `model-a2` |
| `load_balancer_falls_through_to_each_tiers_model` | A 返回 429：同一请求在提交前到 B 并发送 `model-b`；A、B 都在冷却时新请求到 C 并发送 `model-c-fast`；日志的 attempt 序号与档位一致 |
| `load_balancer_tier_is_random_and_sticky` | `up-a` 有两个 key：无 session 的请求分布到两个 key；同一 session 的请求始终用同一个 key；B 未收到 |
| `load_balancer_tier_ignores_global_strategy` | 另设 `routing.strategy: fill-first`；`up-a` 有两个 key：40 个不同 session、不同首条消息的请求分布到两个 key（fill-first 会全部落在第一个 key）；同一时刻普通路由 `slow`（两条目都暴露）仍按 fill-first 只到第一个候选 |
| `load_balancer_stays_sticky_when_affinity_is_off` | 另设 `session-affinity: false`：`fast` 上同一 `X-Session-ID` 的 10 次请求都用同一个 key；普通路由 `slow` 上同一 session 不粘性（按旧行为） |
| `load_balancer_recovery_does_not_take_back_a_session` | A 冷却期间 `s1` 绑定到 B；A 恢复后 `s1` 仍到 B，新 session `s2` 到 A |
| `load_balancer_overrides_global_order_only_for_its_route` | 另设 `routing.providers.order: [up-b, up-a]`，两条目都暴露 `slow`：`fast` 到 A（条目档位），`slow` 到 B（全局顺序） |
| `load_balancer_route_owns_its_bare_name` | 另加 `up-d`（`prefix: team-d`，也以 alias 暴露 `fast`，不在目标中）与 `up-e`（无前缀，以 `name: fast` 暴露，不在目标中）：服务正常启动；`fast` 从不到 D 或 E；`team-d/fast` 到 D（D8） |
| `same_provider_in_two_targets_refuses_to_start` | `targets: [up-a/fast, up-a/other]`：进程以非零退出，stderr 指出 `load-balancers[0]` 与重复的 provider `up-a`，未监听端口（D7） |
| `load_balancer_name_survives_force_model_prefix` | `force-model-prefix: true` 且 `up-b` 有 `prefix: team-b`：`fast` 仍可服务，A 冷却时仍能落到 `up-b/fast` |
| `excluded_provider_tier_is_empty` | `routing.providers.exclude: [up-a]`：`fast` 到 B；A 未收到（D9） |
| `disabled_target_falls_through` | `up-a` 设 `disabled: true`：服务启动，`fast` 到 B |
| `invalid_load_balancers_refuse_to_start` | 表驱动，每种情况启动一次子进程：§4.2 校验第 1–7 条各一例，进程以非零退出，stderr 指出 `load-balancers[i]` 与字段，且未监听端口 |

### 6.2 随迁移代码带来的旧测试

- `scheduling/scheduler.rs` 的 64 个单元测试按 §2.1 末尾的分组迁入：ck-config 3 个、ck-provider 9 个、ck-quota 39 个、跨界 13 个（`crates/ck-server/tests/selection.rs`，用真实的三个 crate 组装）。重点是 `affinity_beats_recovered_priority_until_unusable_or_expired`（`:2372`）、`provider_order_ranks_unbound_picks_and_never_moves_a_bound_session`（`:2410`）、`session_affinity_matches_go_selector`（`:3527`）、`delayed_failure_keeps_binding_made_after_policy_change`（`:3640`）、`smooth_weights_keep_signed_credits_across_temporary_exclusions`（`:2334`）、`a_success_dispatched_before_a_cooldown_keeps_it`（`:3094`）。只有 2215 与 4231 改预期（未设置值变化）；其余只改测试工具中的类型构造，断言不改。每个用例的去向与改动写入 verification.md。
- `affinity.rs`（3 个）、`session.rs` 的 `identity_matches_go`（`:70`）、`lcp_tests.rs`（7 个）、`provider_policy.rs`（1 个）、`ck-wire/src/session.rs` 内的测试、`classify.rs` 内的测试。
- `ck-core/src/registry/dynamic.rs`：`compat_provider_key_follows_go`（`:1976`）、`compat_provider_lookup_lowercases_like_go`（`:2007`）、`api_key_aliases_use_lowercase_keys_before_fold`（`:2032`）、`config_models_and_force_mapping`（`:2130`）、`compat_pools_rotate_through_every_name`（`:2169`）、`wildcard_matches_go`（`:2186`）。`exclusions_aliases_forks_and_prefixes_follow_go`（`:1910`）依赖 Claude OAuth 通道目录，属 6.2，只迁移其中前缀部分的断言并记录。
- `ck-server/src/runtime/state.rs` 的 `select_round_robins_enabled_credentials_and_honours_exclusions`（`:4497`）与 `standalone_admission_reads_attributes_first`（`:4566`）。
- ck-server `tests/scheduler_attempts.rs` 的 5 个用例（`:192`、`:250`、`:308`、`:343`、`:368`：同轮 failover、每轮上限、stop/continue、提交前传输故障、提交后不重放）改写到新组装；依赖 `request-scoped-errors` 的断言随 provider 迁移。
- ck-server `tests/openai_compat_routes.rs` 的 `lcp_session_reaches_custom_headers_and_usage_records`（`:480`）中 LCP 绑定部分（自定义头与 usage record 属 6.1、10.x）。

### 6.3 接缝与新增单元测试

- `cargo tree -p ck-data-control` 不包含 ck-stream 与 ck-provider；`cargo tree -p ck-quota` 不包含任何 workspace crate（含 ck-utils、ck-config）（脚本断言，结果写入 verification.md）。
- 锁：ck-data-control、ck-provider、ck-quota 打开 `clippy::await_holding_lock = "deny"`；`selection.rs` 的 `pick_and_apply_are_serialised`：两个线程各交错执行 10,000 次 `pick` 与带 429 的 `record`，断言从未选中在选择时刻已冷却的候选、也没有丢失冷却。
- 帐号冷却开关（`selection.rs`）：`per_account_cooling_override_reaches_the_quota_transition`——同一全局 `disable-cooling`，两个帐号 A、B 的条目分别覆盖为 `true` 与 `false`，各以相同的 429（无 `Retry-After`、同一 `Failure.action`）经 `Selector::record` 回写：A 不进入冷却、下一次选择可用，B 进入 429 冷却；再把全局值取反重复一次，结果不变（覆盖优先于全局）。同一用例中 A 的条目另配 `request-scoped-errors` 的 `continue-and-cooldown` 规则时，A 照常冷却（`force_cooldown` 优先，旧 `:1454`，测试 3752 的跨界版本）；A 的 session 绑定是否保留只随 `Failure.action.cooldown` 变化。
- LCP 哈希（ck-data-control）：`namespace_and_session_hashes_match_baseline`——对固定输入断言 `Request::namespace`（含 `(high)` 后缀的模型）、`session_id`、`compaction_session_id`、`fallback_environment`、`sha_hex`、`field` 的输出逐字等于 546ca49d 同名函数对同一输入的输出（期望值在实施时由基线函数生成并写成字面量，不由新代码生成）。`lcp_tests.rs:117` `matcher_replays_go_call_by_call` 继续逐字比较 Go trace 中的 211 个 `SessionID`（含 69 个 compaction 匹配）；`:86` `canonical_turns_and_fingerprints_match_go` 在 ck-provider 经引用的 `field` 继续比较指纹与 `environment`。
- 两个键（`selection.rs`）：`bare_and_prefixed_routes_keep_separate_rotation_cursors`——一个条目 `prefix: team`、两个 key a、b，显式 `routing.strategy: round-robin`、`session-affinity: false`：依次请求 `fast`、`team/fast`、`fast`、`team/fast` 选中 a、a、b、b（两个路由的游标独立，旧 2319 的跨界版本）；随后让 a 经 `team/fast` 收到 429，下一次 `fast` 也跳过 a（冷却按去前缀的帐号键共享）。迁入 ck-quota 的 2319 经 `Choice::Fresh.route` 传入 `"m"`、`"other"`、`"m(high)"`，断言不改。
- 冷却键模型（`selection.rs`）：`each_candidate_is_checked_under_its_own_model_key`——两个帐号对同一公开名映射到不同上游名（alias），只让 A 的上游名进入冷却：选择跳过 A、选中 B；对 B 的上游名冷却不影响 A。
- 顺序：`record_applies_cooldown_before_releasing_binding`（归因于凭据的 500 之后，同一 session 的下一次 `pick` 既不复用旧绑定也不选中该凭据）；`stale_revision_result_is_ignored`（凭据修订变化后的旧结果不写冷却，对应 `state.rs:2680-2684`）。
- 获取事务（`selection.rs`，确定性，按调用顺序而非线程时序）：
  - `one_probe_per_expired_bounded_window_fresh`：某帐号的有界冷却窗口已过期，连续两次新选择：第一次选中并预留探测，第二次在 `PROBE_HOLD` 内不选中该帐号（对应旧 `reserve_probe`，`scheduler.rs:964-978`，与 ck-quota 2660 同义的跨界版本）。
  - `one_probe_per_expired_bounded_window_sticky`：两个 session 都绑定在该帐号上，同样的两次选择走粘性路径，第二个 session 不得同时探测（重选或进入下一档）。
  - `first_response_frees_the_probe`：预留探测的选择调用 `Selector::accepted` 后，下一个选择可以使用该帐号；不调用时要等到 `PROBE_HOLD` 结束。
  - `failure_between_pick_and_send_keeps_the_newer_cooldown`：L1 选中帐号 X；L2 随后选中 X 并以 500 回写（冷却记录 L2 的序号）；L1 再以成功回写：冷却保留（旧 `scheduler.rs:1401-1410`，测试 3094 的跨界版本）。L1 的序号必须小于 L2 的，这只有在序号于获取事务内取得时成立。
  - `reset_invalidates_bindings_and_clears_cooldowns`：`Selector::reset` 之后该帐号的 session 绑定与 LCP 绑定都不再命中，冷却与探测清空，返回的模型列表与旧 `reset` 相同。
- 已准入请求的结算范围（ck-quota）：`admitted_request_mints_attempt_scopes_after_exhaustion`（余额 1，第一个 scope 结算 3 后余额 0，`Admission::scope` 仍返回新 scope 并结算 7，余额仍为 0，此后 `Quota::admit` 返回 `Exhausted`）；`storage_fault_after_admission_still_mints_and_settles`；`each_attempt_scope_settles_once`（同一 scope 第二次结算返回 `AlreadySettled`，不同 scope 各自结算）。
- LCP 契约（ck-data-control）：`Request::from_parts` 对不可用的 `Prepared` 返回 `None`（对应旧 `usable`）；`namespace` 与旧格式逐字一致；`lcp_tests.rs:117`、`:209` 用字面量契约驱动 `Matcher`。ck-provider：`lcp_tests.rs:86`、`:224`、`:315`，以及 `:262`、`:282`（经 `prepare` 构造后驱动 ck-data-control 的 `Matcher`）。
- `load-balancers` 策略与粘性（ck-data-control）：`strategy(route, config)` 对 `load-balancers` 路由恒返回 `Random`，对其他路由按配置映射；`session-affinity: false` 时 `load-balancers` 路由仍查询与写入绑定。
- `Failure → Observed` 映射表：`model_support`、`invalid_grant`、`cloudflare`、`credential_scoped`、`retry_after`、`action` 逐一翻转，结果与旧 `apply` 对同一 `ExecError` 的处理一致（用旧 `classify.rs` 测试样本）。
- `Candidate` 字段：由旧 `Credential` 样本构造的 priority、weight、`retry_limit`、`cooling_disabled`、`selector_names` 与旧 `scheduler.rs:442-533`、`:587-603`、`:746-772` 的计算结果相同。
- ck-quota 分发：固定种子的 `fastrand::Rng` 下 `Random` 只在给定档内选择、40 次内各成员都被选中，且同一种子结果可复现；`reset_rotation` 清空轮转与游标；五种策略都只返回档内下标。
- `Member`/`Candidate` 实现（ck-provider）：由旧 `Credential` 样本构造的 `ProviderCandidate`，其 `weight`、`provider`、`priority`、`retry_limit`、`cooling_disabled`、`selector_names` 与旧计算一致；跨界组用例用真实的 `ProviderCandidate`。
- 策略映射（ck-data-control）：配置的五个 `Strategy` 各自映射到 ck-quota 的同名变体。
- `balance`（ck-data-control）：`load-balancers` 档位顺序、`*` 展开、exclude 后的空档、无条目时回退到 `routing.providers.order`。
- `load-balancers` 解析与校验（ck-config）：§4.2 第 1–8 条各至少一例。
- 未设置值（ck-config）：未设置 strategy 为 `Random`；未知字符串仍为 `RoundRobin`；未设置 `session-affinity` 为开启且 subagents 为 true；显式 `false` 保持关闭。
- DataRef 回放：同一客户端请求体分别经内存测试源与实际 ck-stream 存储进入 Chat 请求 ingress，且以不同分片边界送入，得到相同的规范化请求视图与相同的上游编码字节（任务 2.1 的验证句）。
- attempt 序号：同一请求三次 attempt 序号为 1、2、3，共享同一 `RequestId`；三个 `Completion` 各自结算一次，重复结算被拒绝；最后一个持有者释放前 `RequestId` 不归还。
- 配置：多条目、前缀、`routing` 各键的解析与默认值（`scheduler.rs:2215` `normalization_matches_go_runtime_not_example_config` 迁移并改预期）；缺 `base-url` 的条目被忽略而非报错。
- provider 名小写改用 `go_lower` 后，非 ASCII 名称（如 `İ`）与旧 `compat_provider_lookup_lowercases_like_go` 一致。

### 6.4 行为 hunk 的逐一消融

每项单独回退后至少一个列出的测试必须失败，结果记入 verification.md。标注 High 的是金钱路径或提交语义。

1. 选择时不查 session 绑定（直接 `pick_unbound`）→ `session_stays_on_its_account`。
2. 绑定前先按档位重排（高档恢复抢回）→ `recovered_priority_does_not_take_back_a_bound_session`。
3. 凭据失败不释放绑定（`session_result` 不调用或不删除）→ `failed_bound_account_rebinds_the_session`。
4. 绑定帐号不在候选中仍被继承 → `bound_account_out_of_prefix_scope_is_not_inherited`。
5. session 键改用 `RequestId` 或每请求新值 → `session_stays_on_its_account`。
6. 关闭 LCP 绑定 → `conversation_without_session_header_binds_by_prefix`。
7. 忽略帐号前缀范围（`strip_prefix`/前缀匹配去掉）→ `account_prefix_limits_the_target_set`。
8. 忽略 `force-model-prefix` → `force_model_prefix_hides_the_bare_name`。
9. 发送公开名而非 `execution_models` 的结果 → `public_alias_sends_the_targets_own_model_name`。
10. 不轮转 alias 池 → `alias_pool_rotates_the_upstream_model`。
11. 忽略 `providers.order` 的档位 → `explicit_order_uses_the_first_available_tier`。
12. failover 时不排除已试候选（`selection.exclude`）或不重新选择 → `ordered_targets_fail_over_and_send_the_fallback_model`。
13. 失败后不记录冷却 → `cooling_target_is_skipped_until_it_recovers`。
14. （High）提交后仍 failover → `no_failover_after_commitment`。
15. （High）第二个 attempt 复用第一个的 `Completion`/scope，或不结算失败 attempt 的 usage → `each_attempt_is_charged_once_across_failover`。
16. （High）客户端完成门等待的不是已提交 attempt 的结算（例如等第一个失败 attempt）→ `each_attempt_is_charged_once_across_failover` 与切片 1 的 `the_client_finishes_only_after_the_in_memory_debit`。
17. 选择失败的错误状态码或文本与旧服务不同 → `exhausted_candidates_answer_like_the_old_service`。
18. 未知模型按斜杠猜 provider 或联系上游 → `unknown_model_is_refused_without_an_upstream_call`。
19. 停用条目参与选择 → `disabled_entry_is_never_selected`。
20. 日志写出 session 原文 → `secrets_and_sessions_stay_out_of_logs`。
21. DataRef 解析绕过（ck-data-control 引入 ck-stream 类型）→ `cargo tree` 断言脚本；内存源与存储源不一致 → DataRef 回放测试。

默认分发的未设置值：

22. 未设置 strategy 仍映射为 `soonest-reset` 或 `round-robin` → `unset_strategy_and_affinity_are_random_and_sticky`（严格交替或只落一侧）与 ck-config 未设置值单元测试。
23. 未设置 `session-affinity` 仍为关闭 → `unset_strategy_and_affinity_are_random_and_sticky`（粘性部分）。
24. 显式 `session-affinity: false` 被当作未设置 → `explicit_round_robin_without_affinity_keeps_old_behaviour`。
25. 显式 `round-robin` 被替换为 `random`，或未知字符串不再回退为 `round-robin` → 同上与 ck-config 单元测试。
26. 显式 `soonest-reset` 的分组或探测规则改变 → `explicit_soonest_reset_keeps_old_behaviour`、跨界组 4115、4250。

`load-balancers`：

27. 忽略 `load-balancers`，照普通路由选择 → `load_balancer_uses_targets_left_to_right`、`load_balancer_route_owns_its_bare_name`。
28. 档位不按从左到右（合并为一档或反向）→ `load_balancer_uses_targets_left_to_right`。
29. 不落到下一档，或发送路由名而非该档目标的实际模型 → `load_balancer_falls_through_to_each_tiers_model`。
30. `*` 展开为该 provider 的全部模型 → `star_target_means_the_route_name`。
31. 档内不粘性或不随机（固定取第一个帐号）→ `load_balancer_tier_is_random_and_sticky`。
32. 高档恢复抢回绑定 → `load_balancer_recovery_does_not_take_back_a_session`。
33. 全局 `order` 覆盖条目档位，或条目档位影响其他路由 → `load_balancer_overrides_global_order_only_for_its_route`。
34. `force-model-prefix` 隐藏 `load-balancers` 的 `name` → `load_balancer_name_survives_force_model_prefix`。
35. `exclude` 不作用于目标 → `excluded_provider_tier_is_empty`；停用目标导致启动失败或请求失败 → `disabled_target_falls_through`。
36. 删去任一条启动校验 → `invalid_load_balancers_refuse_to_start` 的对应行与 ck-config 单元测试。

跨 crate 移动的行为（均为 High）：

37. 回写顺序颠倒（先 `session_result` 后 `apply`）或不调用 `apply` → `record_applies_cooldown_before_releasing_binding`、跨界组 3640、端到端 `cooling_target_is_skipped_until_it_recovers`。
38. 不传选择时戳与发送序号（用当前值代替）→ ck-quota 3094、2887、2917。
39. 在可用性查询与分发之间释放 `Selector` 锁，或让 `Upstream` 绕过 `Selector` 写入 → `pick_and_apply_are_serialised`。
40. 凭据修订变化后仍写冷却 → `stale_revision_result_is_ignored`。
41. `Failure → Observed` 丢失任一标志，或 `Candidate` 的 `cooling_disabled`/`retry_limit` 未从凭据算出 → 映射表测试、`Candidate` 字段测试、ck-quota 3210、3467、3752、ck-provider 3839。
42. `configure` 不调用 `Upstream::reset_rotation`，或轮转状态每次选择重建 → 跨界组 3720、ck-quota 2319、2334。
43. soonest-reset 的探测标记不在 `distribute` 的同一把 `Upstream` 锁内写入 → 跨界组 4115、ck-quota 4354、4554。
44. `pick_unbound` 拆分后分组或跨 provider 游标用错顺序 → 跨界组 2410、4250、端到端 `explicit_round_robin_without_affinity_keeps_old_behaviour`。
45. 在三个 crate 中任一处持锁跨 `.await` → `cargo clippy` 失败；ck-quota 引入 workspace 依赖 → `cargo tree` 脚本失败。

2026-11-19 细则（D7–D10）：

46. 删去 §4.2 校验第 7 条（同一 provider 出现在两个目标）→ `same_provider_in_two_targets_refuses_to_start` 与 ck-config 单元测试（D7）。
47. 未列入目标的条目仍以 `load-balancers` 的 `name` 服务，或该同名配置被当作冲突拒绝启动 → `load_balancer_route_owns_its_bare_name`（D8）。
48. 全局 `routing.providers.exclude` 不作用于 `load-balancers` 目标 → `excluded_provider_tier_is_empty`、ck-data-control `balance` 单元测试（D9）。
49. 配置 `Strategy` 到 ck-quota `Strategy` 的映射错位（如 `round-robin` 映射为 `random`）→ 策略映射单元测试、`explicit_round_robin_without_affinity_keeps_old_behaviour`、`explicit_soonest_reset_keeps_old_behaviour`（D10）。
50. ck-provider 的 `Member` 实现返回错误的 `provider` 或 `weight`（如恒为同一 provider 或权重 1）→ `Member`/`Candidate` 实现测试、跨界组 4250、端到端 `explicit_round_robin_without_affinity_keeps_old_behaviour`（D10）。

复审补充（2026-11-19）：

51. （High）fallback attempt 重新调用 `Quota::admit` 而非 `Admission::scope` → `fallback_after_a_failed_attempt_exhausts_the_balance`、`admitted_request_mints_attempt_scopes_after_exhaustion`。
52. （High）fallback attempt 复用第一个 `Scope` → `fallback_after_a_failed_attempt_exhausts_the_balance`（第二行日志不是 `charged=7`）、`each_attempt_scope_settles_once`。
53. （High）`Admission::scope` 检查保存故障 → `storage_fault_after_admission_lets_the_fallback_finish`、`storage_fault_after_admission_still_mints_and_settles`。
54. `load-balancers` 路由使用全局 `routing.strategy` → `load_balancer_tier_ignores_global_strategy`、ck-data-control 策略单元测试。
55. `load-balancers` 路由的粘性跟随全局 `session-affinity: false` → `load_balancer_stays_sticky_when_affinity_is_off`。
56. （High）`Upstream::acquire` 不调用 `reserve_probe`（新选或粘性任一路径）→ `one_probe_per_expired_bounded_window_fresh`、`one_probe_per_expired_bounded_window_sticky`。
57. （High）发送序号在获取事务之外（如进入 attempt 时）才取 → `failure_between_pick_and_send_keeps_the_newer_cooldown`。
58. 首个响应不调用 `Selector::accepted` → `first_response_frees_the_probe`。
59. `Matcher` 或 LCP 契约引用 ck-provider 的类型 → `cargo tree` 断言（ck-data-control 不含 ck-provider）；`Request::from_parts` 不检查 `usable` → LCP 契约单元测试。
60. `Selector::reset` 不失效 affinity 或 LCP 绑定 → `reset_invalidates_bindings_and_clears_cooldowns`。

二次复审补充（2026-11-19）：

61. `Selector::record` 不写 `Observed.cooling_disabled`（恒为 false）→ `per_account_cooling_override_reaches_the_quota_transition`（A 被冷却）、ck-quota 3752 的迁入版本。
62. `apply` 内 `disabled` 不再与 `!action.force_cooldown` 组合 → `per_account_cooling_override_reaches_the_quota_transition` 的强制冷却断言、3752。
63. 全局 `disable-cooling` 改由 `CoolingRules` 直接决定（忽略帐号覆盖）→ `per_account_cooling_override_reaches_the_quota_transition`（全局取反一轮失败）。
64. `field` 或 `sha_hex` 的编码变化（去掉长度前缀或 `\0`，或 ck-provider 另写一份不同的实现）→ `namespace_and_session_hashes_match_baseline`、`lcp_tests.rs:86`、`:117`。
65. `Upstream::acquire` 用路由公开名而不是 `Member::model` 查询冷却 → `each_candidate_is_checked_under_its_own_model_key`。
66. 令牌指纹漏掉一个规范化字段或改用明文拼接 → `token_fingerprint_matches_credentials_changed`、`token_fingerprint_hides_secrets`。

三次复审补充（2026-11-19）：

67. 轮转键改用 `Member::model`（或档内第一个成员的模型）而非 `Choice::Fresh.route` → `bare_and_prefixed_routes_keep_separate_rotation_cursors`（第二次 `team/fast` 选中 b）、ck-quota 2319。
68. 冷却与探测改用路由键而非 `Member::model` → `bare_and_prefixed_routes_keep_separate_rotation_cursors`（`fast` 仍选中冷却中的 a）、`each_candidate_is_checked_under_its_own_model_key`。

## 7. 人工运行

`tools/mock-openai.py` 增加可选参数 `--model NAME` 与 `--status CODE`（只用标准库、只监听 127.0.0.1），两个实例分别在 18081 与 18082 上。

```sh
cd /home/xz/Code/ai/cooker-next
cargo build --release --locked
mkdir -m 700 -p /var/tmp/cooker-slice2/data
cp docs/examples/slice-2.yaml /var/tmp/cooker-slice2/config.yaml   # 两个条目 up-a/up-b，quota.directory 为 /var/tmp/cooker-slice2/data
python3 tools/mock-openai.py 18081 --model model-a &
python3 tools/mock-openai.py 18082 --model model-b &
target/release/cooker quota init --config /var/tmp/cooker-slice2/config.yaml --ref demo --tokens 100
target/release/cooker --config /var/tmp/cooker-slice2/config.yaml &
for s in s1 s1 s1 s2 s2 s3; do
  curl -s http://127.0.0.1:9100/v1/chat/completions -H 'Authorization: Bearer demo-key' \
    -H "X-Session-ID: $s" -H 'Content-Type: application/json' \
    -d '{"model":"fast","stream":false,"messages":[{"role":"user","content":"hi"}]}' | jq -r .model
done
```

预期与记录项：

- 示例配置不写 `strategy` 与 `session-affinity`（§4.1）：同一 session 的请求返回同一个上游模型名，不同 session 分布到两侧；两个 mock 的 stderr 各自只出现自己的上游 key 与实际模型名。
- 加入 `load-balancers: [{name: fast, targets: [up-b/fast, up-a/*]}]` 并重启：新 session 都得到 `model-b`；以 `--status 429` 重启 B 后得到 `model-a`。再写一个引用不存在条目的目标，启动失败并指出 `load-balancers[0]`。
- 把 `routing.providers.order` 设为 `[up-a, up-b]` 并重启：新 session 都到 `model-a`；以 `--status 429` 重启 A 后同一请求得到 `model-b`，响应头 `X-Ck-Routed-Provider: up-b`；A 恢复后已绑定到 B 的 session 仍得到 `model-b`。
- 服务日志每个 attempt 一行，含 attempt 序号与 `sticky`/`fresh`/`rebind`，不含 key 与 session 原文；`quota.json` 按实际 usage 扣减。
- `kill -TERM` 后退出码 0。

verification.md 记录上述命令的实际输出。

## 8. 风险与已定事项

### 已定（沿用，不重议）

1. 切片 1 的全部决定（`slice-1-plan.md` §7）与 design §3 的 2026-11-19 决定：请求 ID 用尽 503 `server_busy`、容量 65536、`quota init` 拒绝未知 ref。
2. provider 名小写：owner 选择“先记录、后修”，“在任务 2.x/6.1 扩展 provider 配置时改为共用 gostr”。本切片扩展 provider 配置，因此按该决定把 provider 名生成移到已有 gostr 的 ck-provider（§2）。
3. 选择失败与未知模型沿用旧状态码与文本（400 未知模型、503 `auth_not_found`/`auth_unavailable`、429 冷却加 `Retry-After`，`dispatch.rs:244-250`）。
4. session 绑定与冷却只在内存，不跨重启（design §11）。

### 2026-11-19 owner 决定（design §3 第 111–116 行）

- **D1 旧 scheduling 拆成四处。** owner 选择“Split it four ways now”，没有采用本计划更早一版推荐的“先整体复制到 ck-data-control”。落实：§2.1 的逐函数表与测试分组、§2.2 带入的 4.1 部分、§2.3 接口、§2.4 方向、§5.1 顺序；标为“重写”的行风险为 High；拆分是一条单独轨道、一个写入者、单独一次独立审查（§10）。
- **D2 默认分发的未设置值。** 未设置 `routing.strategy` 为 `random`，未设置 `session-affinity` 为开启；显式配置的旧策略与 `session-affinity: false` 保持旧行为；两者都未设置的旧配置行为改变（§4.1，测试见 §6.1、§6.4 第 22–26 项）。
- **D3 显式优先级。** 新增按路由的 `load-balancers` 列表；每个目标一档、从左到右，档内帐号随机且粘性；`provider/*` 只表示该 provider 下与路由同名的模型；没有条目的路由用默认分发，`routing.providers.order` 保留为全局回退（§4.2，测试见 §6.1、§6.4 第 27–36 项）。按“档内帐号随机且粘性”，`load-balancers` 路由档内恒为随机，不用全局 `routing.strategy`，且即使 `session-affinity: false` 也保持粘性；全局设置只作用于普通路由（§4.2，测试 `load_balancer_tier_ignores_global_strategy`、`load_balancer_stays_sticky_when_affinity_is_off`，消融第 54–55 项）。
- **D4 目录来源。** 本切片只把用户配置的能力（含 `explicit_thinking`、`explicit_input_modalities` 等显式标记，保留未知与 0/false 的区别）放入 `BoundTarget`；不建 ck-model-catalog；三来源合成与 AI-gateway fixtures 留给 5.2，随第一个带内置目录的 provider（6.2/6.3）。
- **D5 控制 key 的 session/LCP 作用域。** 控制 key 用其 `ref`（换 key 值不丢绑定，与 design §8“同一记录更换 key 值保留”一致）；旧 `access.api-keys` 仍用 key 值（`dispatch.rs:1021`、`ck-wire/src/session.rs:141-149`，原样兼容）。
- **D6 任务 2.1 的切片内范围。** 只抽控制边界接缝：DataRef 在 ck-data-control，`Attempt` 不再携带 `Store`，由 ck-server 把 DataRef 解析成 ck-stream 句柄；codec 内部继续用 ck-stream 的逻辑 append/lease 接口（不暴露页/帧），ck-provider 中 264 处 `Writer`/`Lease`/`ScratchLease` 引用（`grep -rn` 于 `986c3ea`）不改；codec trait 收窄、保留与限制属 2.1 其余范围。涉及的任务均不勾选。
- **D7 同一 provider 出现在一个条目的两个目标中：本切片启动拒绝**（§4.2 校验第 7 条；测试 `same_provider_in_two_targets_refuses_to_start`；消融第 46 项）。旧绑定只记凭据（`affinity.rs:16-20`），保持旧格式。
- **D8 `load-balancers` 的 `name` 可与已暴露的裸模型名相同**：该条目接管这个路由名，未列入目标的条目不再以该名服务，有前缀的仍可经前缀路径访问（§4.2；测试 `load_balancer_route_owns_its_bare_name`；消融第 27、47 项）。
- **D9 全局 `routing.providers.exclude` 同样作用于 `load-balancers` 目标**：被排除的 provider 那一档为空（§4.2；测试 `excluded_provider_tier_is_empty`；消融第 35、48 项）。
- **D10 档内分发策略的位置。** owner 的回答是“逻辑实现都放在 ck-quota，但是 ck-provider 提供接口”，并确认包括默认随机：`random` 与旧 round-robin、fill-first、weighted-round-robin、soonest-reset 的实现及其轮转游标、权重信用、探测标记都在 ck-quota `upstream`；ck-provider 提供接口的实现与候选数据，候选合并仍在 ck-provider（§2.1、§2.3、§2.4；消融第 42–44、49–50 项）。因为策略状态与冷却、探测在同一把 `Upstream` 锁内，soonest-reset 的“选择并写探测标记”保持旧实现的原子性（`scheduler.rs:1213-1293`）。

### 接口方向的解释（父代理 2026-11-19 确认）

父代理已两次把下述方向报给 owner，owner 未反对；独立审查认为它合理满足“ck-provider 提供接口”。按本节方向实施；owner 若之后另有指示，先重划依赖再改。

**接口的定义方向（D10）。** owner 说“ck-provider 提供接口”。本计划把它落实为：分发策略的输入接口 `Member` 定义在 ck-quota、ck-data-control 的 `Candidate` 定义在 ck-data-control，二者都由 ck-provider 的 `ProviderCandidate` 实现，ck-provider 是候选数据的唯一提供者（§2.4）。若 owner 的意思是 trait 必须定义在 ck-provider，则需要 `ck-quota -> ck-provider`，与已有的 `ck-provider -> ck-data-control -> ck-quota` 成环，也违反 design §4 的“ck-quota 通过自身输入输出接缝接入”与“ck-data-control 不反向依赖 provider 转换实现”。推荐按本计划的方向执行；若 owner 坚持 trait 定义在 ck-provider，需要先重新划定 ck-provider 与 ck-data-control 之间的依赖，这超出本切片。

### 风险

- **已准入请求的 attempt 结算范围（High）**：ck-quota 余额 API 新增 `Admission`，改变切片 1 已审查的接口（§5.2）。铸造 scope 不得检查余额或保存故障，`settle` 仍每个 scope 一次；由 §6.1 的两个端到端用例、§6.3 的三个单元测试与消融第 51–53 项覆盖，汇合轨道的独立审查重点检查。
- **获取事务的完整性（High）**：旧实现在一把锁内完成选择、`reserve_probe` 与 `dispatch`（`runtime/state.rs:2472-2478`），并在首个响应时接受探测（`:1656-1663`、`:2647-2661`、`inference/dispatch/attempt.rs:424-426`）。拆分后由 `Selector` 锁拥有整个事务、其内单次 `Upstream::acquire` 完成配额侧部分，新选与粘性路径都必须经过它（§5.1）；由 §6.3 的五个获取事务用例与消融第 56–58 项覆盖。
- **LCP 契约的归属**：`Matcher` 依赖的契约、常量与辅助函数放在 ck-data-control，提取与构造放在 ck-provider（§2.4）；若实施中把契约放回 ck-provider，ck-data-control 会依赖 ck-provider。`cargo tree` 断言与消融第 59 项防范。
- **冷却、可用性与分发状态跨 crate 边界（High）**：旧实现是一个 `&mut Scheduler`；拆分后绑定在 ck-data-control，冷却、探测、轮转与权重信用在 ck-quota。缓解：`Upstream` 的写入在本切片只经 `Selector`（先取 `Selector` 锁），锁只有 `Selector` → `Upstream` 一个顺序，`Upstream` 不回调外部代码（§2.3、§5.1）；39 个 ck-quota 用例、13 个跨界用例与第 37–50 项消融。遗留：9.x 接入管理重置时，新入口必须同样先取 `Selector` 锁，或重新论证。
- **ck-quota 的职责扩大**：ck-quota 现在同时拥有余额、上游凭据状态与五种分发策略；它仍不依赖任何 workspace crate，策略只经 `Member` 读取候选数据。风险在于 `Member` 字段不够时有人顺手给 ck-quota 加 provider 依赖；`cargo tree` 断言（§6.3）与消融第 45 项防范。
- **两个 `Strategy` 枚举**：配置值在 ck-config、实现选择在 ck-quota，由 ck-data-control 穷尽映射；映射错位会让显式旧策略悄悄变成另一种。由策略映射单元测试与消融第 49 项覆盖。
- **持锁跨 `.await`**：两把锁都是 `std::sync::Mutex`，`pick`/`acquire`/`accepted`/`record` 是同步函数，与旧 `select_ranked` 相同；守卫不是 `Send`，加上 `clippy::await_holding_lock = "deny"`；finalizer 在 `.await` 之间调用 `record`。锁中毒沿用旧处理 `unwrap_or_else(PoisonError::into_inner)`（`runtime/state.rs:2691`）。
- **选择与冷却更新的顺序**：回写必须先 `apply` 后 `session_result`，携带选择时戳与发送序号，并检查凭据修订（§5.1）；顺序或时戳出错会让迟到的结果清掉新的冷却，或让绑定停在刚冷却的帐号上。由第 37–40 项消融与 `record_applies_cooldown_before_releasing_binding`、`stale_revision_result_is_ignored` 覆盖。
- **重写部分（High）**：`Scheduler` 结构、`configure`、`pick`/`pick_ranked`、`pick_unbound`、`record`/`record_picked`/`dispatch`/`record_dispatched`、`ready`/`select_ranked` 的控制流重新组织（§2.1 中方式为“重写”的行）；`pick_within` 因与轮转、探测同在 ck-quota 而降为“改签名”。原分支体复制，等价性靠迁入的用例证明；任何断言改动都要在 verification.md 写明原因。
- **任务 4.1 的范围蔓延**：只带入 §2.2 列出的部分；并发槽位、权威 remaining 去重、双域准入不在本切片，verification.md 记录已带入与未带入的部分，4.1 不勾选。档内分发策略虽在 ck-quota，归 5.3/5.4，不算 4.1。
- **默认值变化（Medium）**：两者都未设置的旧配置从“探测一次后轮流、不粘性”变为“随机且粘性、并按会话前缀绑定”；verification.md 写明这一兼容性变化，§6.1 的三个用例与 ck-config 单元测试覆盖显式旧值不变。
- **新配置语法（Medium–High）**：`load-balancers` 的校验与它和前缀、`force-model-prefix`、别名、`routing.providers`、model-router 的关系（§4.2）是新规则；D7–D9 已定，model-router 部分的测试随 5.5。
- **旧选择与 Runtime 耦合**：`select_ranked`（`state.rs:2460-2491`）在 Runtime 读锁与 scheduler 锁下运行，回写前检查凭据修订（`:2680-2684`）；`Lease` 的 `Drop` 上报 `Cancelled`（`:1679-1683`）。本切片不搬 Runtime：修订检查进入 `Selector::record`，取消由 finalizer 上报；若必须搬更多，先在 verification.md 说明。
- **冷却时长与用例时间**：端到端用例依赖旧规则下 429 首次退避 1 s、`transient-error-cooldown-seconds` 可设 1 s；实施时先用迁入的单元测试确认 OpenAI-compatible API key 帐号的实际冷却分支（`scheduler.rs:1374-1679` `apply`），再定用例的等待时间。
- **类型替换丢字段**：`Member`/`Candidate`/`Failure`/`Observed` 若漏掉旧代码读取的元数据（`disable_cooling`、`request_retry`、`request_scoped_errors`、`apply` 体内的分类谓词），行为会悄悄改变；用 §6.3 的映射与实现测试、迁入的 64 个单元测试防范。二次复审时逐一核对了移入 ck-quota 与 ck-data-control 的旧函数从凭据读取的字段（`scheduler.rs:587-2045` 中带 `&Credential` 参数的全部函数，以及 `runtime/state.rs:1414-1461`、`:1600-1621`、`:2466-2491`）：`c.id`（`Member::id`）；`c.provider`（`records`，`Member::provider`）；`weight(c)`（`pick_within`、`admits`，`Member::weight`）；`policy.error_action(c, ..)`（`session_result`、`record_dispatched`、`apply`，`Failure.action`/`Observed.action`，由 ck-provider 按凭据 metadata 的 `request_scoped_errors` 与 `oauth` 计算）；`policy.cooling_disabled(c)`（`record_dispatched`、`apply`，补为 `Observed.cooling_disabled`；`clear_disabled`，见 §2.1）；`c.disabled`、`policy.retry_limit(c)`、`out_of_scope`（`ready`，`Candidate`）；`admit(c)` 的冷却键模型（`ready`、`select_ranked`，补为 `Member::model`）；`tokens_rejected`（`Member::tokens`）；`grant_blocks`（只对文件凭据，本切片恒为 false）；`Windows`（`Member::windows`）。其余函数只读凭据 id。
- **多 attempt 的金钱路径（High）**：每个 attempt 一个 finalizer 与一个 `Completion`，客户端完成门只等已提交的 attempt；失败 attempt 的流在 usage 提取后即可释放（flow-lifecycle 规格）。需要 §6.4 第 14–16 项消融与独立审查。
- **随机与测试确定性**：ck-quota 用 `fastrand::Rng`（`fastrand 2.5.0` 已在 cooker-next 的 `Cargo.lock` 中，也在旧 `Cargo.lock` 中），只新增 ck-quota 对它的直接依赖，不给 `Cargo.lock` 增加新包（只改 ck-quota 的依赖列表）；单元测试用固定种子，端到端只做统计断言。旧 ck-translate 用的 `rand 0.9` 不在 cooker-next 的 lock 中，不引入。
- **配置兼容恢复**：缺 `base-url` 的条目由报错改为忽略（恢复旧语义），切片 1 的对应单元测试需改写，并在 verification.md 说明。

## 9. 规模与实施顺序

估算（行数含测试；按 D1 四处拆分、D4、D6）：

| 部分 | 方式 | 约行数 |
| --- | --- | --- |
| ck-config：多条目、`routing` 规范化（含新未设置值）、`routing.providers` 解析、`load-balancers` 解析与校验 | 复制 + 新写 | 900–1,300 |
| ck-provider：`Credential`、凭据合成、registry 子集 | 复制后删除未用分支 | 1,500–2,000 |
| ck-provider：session/LCP 提取、错误分类与 `Failure` 构造、`quota_signals` | 复制 | 3,600–3,900 |
| ck-provider：候选合并、`ProviderCandidate` 字段计算与 `Member`/`Candidate` 实现 | 复制 + 新写 | 300–500 |
| ck-quota：`upstream`（冷却、信任上界、窗口、探测、快照/恢复；全部档内分发策略与轮转状态、`Member`、`Strategy`） | 照搬 + 改签名 + 新写（`random`） | 3,100–3,700 |
| ck-quota：`Admission` 与 ck-data-control 调用方改动（§5.2） | 新写 | 100–200 |
| ck-data-control：`select`（`Selector`、affinity、LCP `Matcher`）、`balance`、`Candidate` trait、策略映射、领域类型、`DataRef`、多 attempt | 复制 + 重写 + 新写 | 2,200–2,800 |
| ck-server：failover 循环、选择错误、每 attempt finalizer、日志；`tests/selection.rs`（13 个跨界用例与新增用例） | 复制骨架 + 新写 | 1,500–1,900 |
| 端到端测试、mock 扩展、示例配置、组装 | 新写 | 1,800–2,200 |

新写约 3,500–4,500 行；“重写”的控制流约 400–600 行，对应基线约 400 行（§2.1 中方式为“重写”的行）；其余可追溯到 `546ca49d`。每个复制文件头注明来源路径与 SHA。

各部分风险等级：

| 部分 | 等级 | 理由 |
| --- | --- | --- |
| 端到端用例与 mock | Low | 只加测试，不改产品代码；失败输出可直接核对 |
| ck-config 多条目、`routing` 规范化与新未设置值 | Medium | 配置兼容面大；未设置值的行为变化是有意的，必须与显式旧值严格区分；缺 `base-url` 由报错改为忽略 |
| ck-config `load-balancers` 解析与校验 | Medium | 新语法；校验规则多（含 D7 的重复 provider 拒绝） |
| ck-provider 凭据合成、候选合并、`ProviderCandidate` 字段与 registry 子集 | Medium | 前缀、alias 池、provider 名小写与冷却开关决定请求发往哪里、是否冷却 |
| ck-provider session/LCP 提取、错误分类、`quota_signals` | Low–Medium | 整体复制、旧测试随迁；分类错误会改变 failover 与绑定释放 |
| ck-quota `upstream` | High | 约 1,000 行冷却逻辑改签名，`acquire` 把旧 `runtime/state.rs:2472-2478` 的事务搬入，`apply` 的输入改由 `Observed` 提供；五种分发策略经 `Member` 读取候选数据，`random` 为新代码，weighted-round-robin 信用与轮转需跨调用保持；字段遗漏会悄悄改变冷却或分发 |
| ck-data-control `select`/`balance`（含“重写”行） | High | 一个 `&mut Scheduler` 拆为两个状态 owner（`Selector`、`Upstream`）；锁、顺序与时戳决定正确性 |
| 多 attempt、逐 attempt 结算与提交点 | High | 金钱路径：重复或漏扣；提交后 failover 会向客户端发送拼接的两个响应 |
| ck-quota `Admission`（余额 API 改动，§5.2） | High | 改变切片 1 已审查的余额接口；铸造 scope 若检查余额或保存故障会拒绝已准入请求，若复用 scope 会丢扣减 |
| `Upstream::acquire` 获取事务与首个响应接线 | High | 探测预留与发送序号必须与选择在同一事务内，新选与粘性两条路径都要走；漏掉会让多个请求同时探测或让旧成功清掉新冷却 |
| DataRef 接缝（D6） | Medium | 只改控制边界，codec 不动；风险在 `Attempt` 去掉 `Store` 时的流生命周期与切片 1 的 RequestId 归还顺序 |
| ck-server failover 循环、选择错误、日志 | High | 状态码与错误文本是兼容面；循环决定轮次、排除与最终错误 |

实施顺序（每步可编译、可审查）：

1. 决定 D1–D10 已记入 design §3 第 111–116 行；§8 末尾的一项解释（“ck-provider 提供接口”的方向）请父代理一并确认。
2. 提交 §6.1 的端到端用例与 mock、示例配置，在 `986c3ea` 上运行并把失败输出写入 verification.md。
3. 共同基础（轨道 B）：ck-provider 的完整 `Credential`（复制 `ck-core/src/credential.rs`）；ck-config 多条目；ck-provider 凭据合成（provider 名改用 `go_lower`）、registry 子集（使用 ck-quota 的 `canonical_model`）、session 提取与 LCP 提取；ck-data-control 的 LCP 纯契约（`lcp` 模块中的 `Prepared`、`Request`、常量与匹配用辅助函数，不含 `Matcher`）；ck-quota 的 `canonical_model`；各自迁入的测试。
4. 第 3 步经父代理核验并合入。
5. scheduler 拆分（轨道 S，以第 4 步的合入结果为基）：ck-config `routing`（规范化、未设置值、`routing.providers`、`load-balancers`）；ck-quota `upstream`（冷却、探测、`acquire` 事务、全部档内分发策略）与 39 个用例；ck-data-control `Candidate` trait、策略映射、`select`（`Selector`、affinity、`Matcher`）、`balance`、`reset` 协调；ck-provider `candidate`（候选合并、`ProviderCandidate` 及两个 trait 的实现、令牌指纹）、`classify`、`quota_signals` 与 9 个用例；`lcp_tests.rs` 的 7 个用例按 §2.1 分到两处；`crates/ck-server/tests/selection.rs` 的 13 个跨界用例与 §6.3 新增用例。
6. ck-quota `Admission`（§5.2）；ck-data-control `DataRef`、多 attempt；`types::Attempt` 去掉 `Store`。
7. ck-server：路由与 `Selector` 接入 `flow`、failover 循环、首个响应调用 `Selector::accepted`、每 attempt finalizer、选择错误与 `X-Ck-Routed-Provider`、日志；组装；§6.1 用例逐个转绿，`slice_chat` 24 个用例保持通过。
8. §6.4 消融；§7 人工运行；Docker check/test/runtime 构建；独立审查。

## 10. 执行轨道

D1–D10 已定，§8 的接口方向解释已由父代理确认（2026-11-19）。每条轨道一个独立 git worktree、一个写入者；只有父代理提交与合并。每条轨道开工时先在 verification.md 写完成/剩余清单并随时更新（切片 1 的做法）。顺序：A 与 B 并行；B 核验合入后 S 开始；S 经独立审查 READY 并合入后进入汇合。

| 轨道 | 内容（§9 步骤） | 输入 | 输出 | 结束状态 | 不得触碰 | 风险与审查 |
| --- | --- | --- | --- | --- | --- | --- |
| A | 第 2 步：§6.1 端到端用例、mock 多实例与状态码脚本、`tools/mock-openai.py` 参数、`docs/examples/slice-2.yaml` | 本计划 §3–§7；切片 1 的 `slice_chat` 辅助模块 | `crates/cooker/tests/slice_route.rs`（只依赖 HTTP 与子进程）、mock 扩展、示例配置、失败输出 | 编译通过；用例按预期失败（多条目配置被拒绝）；`slice_chat` 24 个用例仍通过 | 任何 `crates/*/src` | Low；父代理核验 |
| B | 第 3 步：共同基础（`Credential`、ck-config 多条目与 `models` 字段、缺 `base-url` 的宽松处理、凭据合成、registry 子集、session/LCP 提取、ck-data-control 的 LCP 纯契约、ck-quota 的 `canonical_model`） | §2 表中对应来源；§6.2 的 registry/session 测试；`lcp_tests.rs:86`、`:224`、`:315` | 上述模块与迁入测试；verification.md 列出未迁入的用例与函数体改动 | 全 workspace `cargo test`、clippy、fmt 通过；`Cargo.lock` 只新增 §2.4 列出的 `sha2` 依赖链（版本与 546ca49d 的 `Cargo.lock` 相同）；`cargo tree` 断言通过 | ck-server、`crates/cooker`；ck-quota 除 `canonical_model` 之外的部分；ck-data-control 除 `lcp` 契约之外的部分（不写 `Matcher`）；ck-provider 的 `candidate`/`classify`/`quota_signals`；ck-config 的 `routing.rs` | Medium；父代理核验；合入后才开始 S |
| S | 第 5 步：scheduler 四处拆分（§2.1 全表，含 `Matcher`、`affinity.rs`、`Upstream::acquire` 事务、首个响应接口、`reset` 协调；全部档内分发策略进 ck-quota，ck-provider 实现 `Member`/`Candidate`）；ck-config `routing.rs`（含 `load-balancers`）；`crates/ck-server/tests/selection.rs` | 第 4 步合入后的 B（`Registry`、session/LCP 提取、LCP 契约、`canonical_model`、`Credential`）；§2.1–§2.4、§4.1、§4.2、§5、§5.1 | ck-config `routing.rs`、ck-quota `upstream`、ck-data-control `select`/`balance`/`Candidate`/领域类型、ck-provider `candidate`/`classify`/`quota_signals`；64 个 scheduler 用例与 `lcp_tests.rs` 其余用例按 §2.1 分组迁入；verification.md 逐行记录每个函数的去向、方式与每个用例的改动 | 全 workspace `cargo test`、clippy（含 `await_holding_lock = "deny"`）、fmt 通过；`cargo tree` 断言通过（ck-quota 无 workspace 依赖、ck-data-control 无 ck-provider/ck-stream）；§6.4 第 37–50、54–60 项消融完成 | ck-server `src/`、`crates/cooker`、ck-stream、ck-utils；ck-quota 余额部分（`Admission` 属汇合）；B 已合入的 registry、session 提取、LCP 契约（需要改时先在 verification.md 写明并通知父代理） | High；一个写入者；单独接受一次不同模型族的独立审查，READY 后才进入汇合 |
| 汇合 | 第 6–8 步：ck-quota `Admission` 与多 attempt 结算范围；`DataRef` 与多 attempt、`Attempt` 去掉 `Store`；ck-server failover 循环、首个响应接线、每 attempt finalizer、日志；组装；§6.4 其余消融（含第 51–53 项）；§7 人工运行；Docker 构建 | A、B、S 的合并结果 | §6.1 用例全部通过；人工运行记录 | 全 workspace `cargo test`、clippy、fmt 通过；Docker check/test/runtime 构建通过；消融结果写入 verification.md | 不重写 B、S 已核验/审查的公共接口；需要改时先在 verification.md 说明 | High（金钱路径、余额 API 改动与提交语义）；汇合后的切片整体接受一次独立审查，READY 后才记为完成 |

A 只加测试，可与 B、S 任意重叠。B 与 S 不并行：S 的候选合并、跨界用例与 `Matcher` 需要 B 的 `Registry`、session/LCP 提取与 LCP 契约，S 以 B 的合入结果为基，不写临时替身。S 的接口（§2.3）若在实施中需要改变，先在 verification.md 写明，再通知父代理。轨道审查只阻断本轨道交付物的缺陷。审查者与写入者属于不同模型族，并核对实际服务的模型。
