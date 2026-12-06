## 1. 实施入口与固定基线

- [x] 1.1 在新的 apply 授权后确认独立工作区路径和项目名，核对最终 High 风险计划及独立审查结论；验证目标不覆盖旧工程且未授权部署/发布。
- [x] 1.2 将 design §14 的完整兼容矩阵建立为新工程验收清单，固定不早于 `546ca49d` 的 Rust 基线（含 PR #174 合入提交 `03459f7d`）并重核 design §1 的源码位置，固定 AI-gateway 目录来源；验证每一功能族都有来源与对应回归，唯一移除项是本地 tokenizer/计数回退。
- [x] 1.3 在批准路径初始化 Cargo workspace 并迁入实际需要的既有依赖、Linux Docker 构建和许可证信息；以 cargo metadata、最小编译及无旧工作区永久 path dependency 检查验证，暂不宣称任何功能迁移完成。
- [x] 1.4 实现首个纵向切片（design §15 第 3 步）：一个控制 key、一个 OpenAI-compatible 上游（本地 mock）、Chat Completions 入口，端到端经过早期准入、固定路由结果、ck-quota 内存扣减与后台原子 JSON 保存、provider 转换和日志，响应不等待保存，不含本地 tokenizer。只迁入该路径所需的 2.1、3.x、4.1–4.3、5.1、6.1 部分，这些任务在完整范围完成前不勾选；以先失败后通过的端到端 mock 测试、额度相关 hunk 逐一消融和独立审查验证，并在 verification.md 记录可运行的请求示例。

## 2. 数据访问与共享协议接缝

- [ ] 2.1 抽取领域数据引用及流输入/输出接缝，迁入既有 ck-stream 存储、租约、保留和限制；用内存测试源与实际存储回放相同数据，验证控制接口不暴露 mmap/frame 布局（flow-lifecycle）。
- [ ] 2.2 迁移 ck-wire 和 codec 的规范化事件/请求视图到唯一语义所有者，建立 ck-translate 调用 ck-provider 的方向；验证无循环依赖，现有 codec fixtures 和不同分片边界用例语义不变。
- [ ] 2.3 保留 Claude cloak 原始字节透传、签名来源及所有必要协议扩展字段；迁移 claude_passthrough 与相关 provenance/codec 用例，证明统一视图未破坏例外。
- [ ] 2.4 迁移有界资源、慢 reader、空间耗尽及终态保留机制；用现有 ck-stream/stream_pipeline/stream_duplex 用例验证，不通过无界缓存或换存储掩盖失败。

## 3. 请求与 attempt 控制

- [ ] 3.1 实现无符号请求关联标识、占用跟踪和逐 attempt 序号；用小整数测试域验证回绕不复用活动/保留对象占用的值，最后持有者释放后才可复用（flow-lifecycle）。
- [ ] 3.2 迁移入口 key 检查、请求快照及客户端/目标两级校验；以原 routes/body-limit/执行用例验证无效请求不发送、候选不兼容可继续检查及旧快照不能复活撤销凭据。
- [ ] 3.3 抽取 Exchange/Settled、Lease/Outcome 的提交、重试及释放编排；用 stream_pipeline/execution_flow 验证提交后不 failover，失败 usage 结算一次且失败载荷不等待额度落盘。
- [ ] 3.4 迁移 producer/reader/实时会话的差异化取消和关闭规则；用断连、取消、并发槽位和 shutdown 回归验证实际执行结束才释放，blocking 工作不脱离所有者。

## 4. 两层额度与独立 JSON 保存

- [ ] 4.1 建立 ck-quota 的控制记录余额和上游帐号配额两个领域；验证同帐号别名共享配额/并发、权威 remaining 与 usage 不重复扣减，未启用新额度政策的旧配置保留原准入（layered-key-admission）。
- [ ] 4.2 接入 canonical usage/scope 的内存扣减；用余额 5 并发消费 8/3、缺失 usage、失败 attempt、累计快照和多 reader 场景验证饱和减法及单次计量。
- [ ] 4.3 通过 ck-utils 复用私有文件/同步/原子替换机制，实现单 owner 后台保存；用真实私有临时目录和写入屏障验证响应及正常准入不等落盘、旧保存完成不覆盖新内存。
- [ ] 4.4 实现保存故障状态、恢复与有界待保存状态；注入写入/替换/目录同步错误，验证仅故障期间拒绝相关新请求、在途继续收尾、重试不重新扣减或重发上游。
- [ ] 4.5 接入正常关闭排空与重启恢复；验证正常重启保留已保存余额、异常崩溃只恢复完整镜像、损坏或缺失的已启用记录不能退回满额/不限额。
- [ ] 4.6 接入控制键初始化、换值、删除恢复及显式充值/重置；验证同记录保留余额、删除后的在途 usage 不丢失、配置恢复不补额，也不引入用户/租户身份。
- [ ] 4.7 移除新工程中的本地 tokenizer/Counted::Local 执行回退并更新依赖闭包；验证上游 count 能力仍可用，不支持时明确拒绝、不发替代生成，也不将计数结果当生成 usage。

## 5. 模型路径、目录与候选选择

- [ ] 5.1 抽取 registry 的前缀、别名、exclusions 与 execution_models，形成公开 path 到目标的固定匹配结果；迁移现有前缀/别名测试，验证 A 可映射至 provider3/B 且不能越出限定范围（route-target-selection）。
- [ ] 5.2 迁移 provider 能力接口与 ck-model-catalog 合成；将 AI-gateway 来源规则/fixtures 与既有 Rust registry 对照，验证用户配置 > provider > 目录、未知与 0/false 区分及目录不创造可用帐号（model-catalog-resolution）。
- [ ] 5.3 迁移 session.resolve、LCP、affinity 的绑定/过期/失效机制，并接入默认候选随机；验证同会话不逐请求换帐号、不同 RequestId 不破坏绑定。
- [ ] 5.4 接入显式目标从左到右优先及同档帐号随机；用两个以上 mock 目标验证失效重选和高优先级恢复不抢回有效会话，保留既有已配置选择策略。
- [ ] 5.5 迁移既有 judge/model-router、模型更新、payload/web-search/thinking 整形和目录客户端投影；迁移模块与 catalog_sources/model_updater 用例，验证新增默认路由不删除这些功能。

## 6. 全部 provider 的既有能力

- [ ] 6.1 迁移 OpenAI-compatible 实例、自定义 base URL/头/代理及已有模型兼容适配；运行 exec_openai_compat、echo、GLM/effort 等现有 fixtures，验证动态 provider 名称仍可用（existing-feature-compatibility）。
- [ ] 6.2 迁移 Claude 登录、refresh、套餐/配额观察、Messages 及现有跨协议路径；运行 exec_anthropic、cloak、计数上游与 usage 回归，保留原字节例外。
- [ ] 6.3 迁移 Codex 登录/device/SIWC、refresh、Responses/compact 与模型能力；运行 exec_codex、codex_models、codex_alpha、routed-images 既有用例。
- [ ] 6.4 迁移 Gemini/Interactions 与 Vertex 的现有帐号/导入、文本、工具和媒体能力；运行 exec_gemini、exec_vertex、gemini_routes 和现有权限/配额用例。
- [ ] 6.5 迁移 Antigravity 登录、refresh、能力探测、套餐/credits 和协议整形；运行 exec_antigravity、antigravity_capabilities、antigravity_credits 用例。
- [ ] 6.6 迁移 AIStudio 的旧执行路径及 relay 连接规则；以 aistudio_relay 和既有 provider fixtures 验证，不因缺少新契约 arm 丢弃功能。
- [ ] 6.7 迁移 xAI 认证、refresh、工具/usage 与 deferred 操作；运行 exec_xai、usage/cancel、媒体任务绑定回归。
- [ ] 6.8 迁移 Kimi Platform/Coding 及所有现有别名、device 登录、proof headers 和 Claude 委托路径；运行 exec_kimi、kimi_proof_headers 及设备登录 fixtures。
- [ ] 6.9 迁移 Meta 与 Devin 的登录、准备/刷新及旧执行能力；分别运行 exec_meta、device_fixtures 和现有 CLI/management 登录回归，验证没有把旧 arm 当作不支持。

## 7. 完整协议入口、媒体与会话

- [ ] 7.1 迁移全部现有文本/模型 HTTP 注册路径及方法、头、错误形状；用 routes、gemini_routes、openai_compat_routes 和 codec fixtures 对照 Rust 基线，不增删受支持组合。
- [ ] 7.2 迁移图像生成/编辑/查询及语音/tts 入口；以 exec_media、media_go、stream_media 验证 streaming/non-stream 与引用/二进制载荷行为。
- [ ] 7.3 迁移原生/OpenAI 视频入口、编辑/扩展、内容获取及 xAI deferred chat；验证各操作按既有支持范围工作、固定原目标并且轮询不重复计量。
- [ ] 7.4 迁移 Responses resources/background/delete/cancel 与流续传；运行 responses_state、stream_resume、stream_usage 的作用域、过期、删除和断连回归。
- [ ] 7.5 迁移 Responses WS 与 Codex/xAI 上游 WS turn；验证连接复用、取消、凭据撤销和已有 HTTP 回退条件，运行现有 ws_fixtures/stream_duplex 用例。
- [ ] 7.6 迁移 Realtime、Gemini Live 和 AIStudio relay 的实时生命周期；运行 realtime/aistudio_relay 及现有帧格式/关闭测试，不把实时会话改成文档保留流。

## 8. 续接绑定与历史重建

- [ ] 8.1 迁移本地 history expansion、保留和 provenance；用 responses_state、history/codec 用例验证完整语义重建、分支独立和技术作用域隔离（native-continuation-bindings）。
- [ ] 8.2 为已有可验证原生续接能力的目标接入版本化 1:N 绑定，其余目标保持完整编码；用两个 mock 目标验证帐号/模型/版本引用不混用，原生错误映射有明确来源。
- [ ] 8.3 实现明确失效且未提交时的一次重建及历史删除/淘汰联动；验证普通超时/404 不冒充 cache miss、缺历史明确失败、提交后不重建发送。

## 9. 配置、管理与全部现有调用方

- [ ] 9.1 抽取 ck-config 结构/校验/视图与 ck-utils SQLite 效果，迁移完整配置和凭据状态；用真实私有数据库及配置 store 回归验证 durable publication、陈旧写入拒绝、pending recovery 和有序通知。
- [ ] 9.2 迁移 admin/v1 资源、批量凭据、导入导出和历史恢复操作；运行 admin_contract/management，验证配置恢复不覆盖独立额度 JSON，受控秘密导出权限不扩张。
- [ ] 9.3 迁移 v8/v0 既有管理别名、OAuth/device/callback、session、配额探测、API-call 和日志/usage 操作；运行 manage_go、legacy_go、quota_probe_go 及 dashboard session 回归。
- [ ] 9.4 迁移 cooker CLI 的 config/import/login/discovery/运行参数及本地/远程 TUI；运行现有 main/config_cli 单元测试、TUI golden/e2e，验证无需旧工作区服务代办。
- [ ] 9.5 接通全部现有 dashboard 页面、子视图、对话框和管理写操作；运行既有 UI checks/API 映射和浏览器用例，验证语言/主题/可访问性及秘密不落脚本可读存储，提交预览供 owner 核对。
- [ ] 9.6 迁移监听器/TLS/代理、health/safe mode、日志/metrics/pprof 与 Linux Docker 运行入口；以现有配置/路由用例和 Docker 本地启动检查验证，不增加安装器或其他平台。

## 10. 观测与存储优化复用

- [ ] 10.1 接通请求/attempt、公开路由/实际目标、usage scope、live/saved 额度结果的脱敏观测；用 stream_redaction、usage_dimensions、stream_usage 验证缺失 usage 标记和失败尝试可追踪（flow-observation）。
- [ ] 10.2 迁移既有 usage/errors RESP、受控日志导出和消费语义；运行 resp_protocol/usage_routes，验证无订阅者仍计量且不新增可靠回放承诺。
- [ ] 10.3 迁入已含 PR #174（`03459f7d`，决定 81/82）的 ck-stream 存储实现及其原测试与 `bench/stream` 门禁，不把旧工程合入当作新工程迁入完成；记录源码来源、触及的预算/布局与独立回退点，并按决定 80 与旧工程 master pool 同机对照。
- [ ] 10.4 对迁入的存储实现及任何新的布局、冷页、租约或发布改动，与来源基线的 pool 执行同机、绑核、交错的重复测量（决定 80），记录编译参数、负载和数据；验证既有吞吐、内存、存储及延迟门槛，不以更改门槛接受回退。已接受的并发 wall 例外（决定 82）沿用，不重开；新的劣于基线项须 owner 以数据接受。

## 11. 完整兼容验收与交付

- [ ] 11.1 将七份规格的场景关联到新工程的既有迁移测试或最小新增回归；新增行为先证明相应未满足/回归失败，再验证通过，高风险行为逐 hunk 消融，不能把仅阅读测试当通过。
- [ ] 11.2 按 design §14 的完整矩阵对照固定 Rust 基线运行本地 mock/fixture 验收，包含旧执行路径与所有管理调用方；验证没有缺项、未授权移除、跳过测试或永久旧工程代理。
- [ ] 11.3 在足够资源的机器运行新工程对应的 fmt/clippy、完整后端测试、harness、dashboard/API、requirements、依赖/notice/size/idle/alloc 检查；记录实际命令、结果和缺失门禁，真实上游流量需另获批准。
- [ ] 11.4 更新新工程 README、架构、运行及配置/额度联合备份恢复说明和变更片段，验证命令与真实实现一致；用私有数据演练正常重启、损坏状态及未完成保存的失败关闭。
- [ ] 11.5 完成最终独立代码审查和 owner 功能验收，核对全部任务有证据再宣告迁移完成；部署、切换 Core 和发布仍须分别取得项目要求的批准。
