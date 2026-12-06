## Why

现有 cooker 已实现 provider 接入、统一事件流、mmap 存储、Responses 续接和单 owner 配置持久化，但转换接口直接依赖存储实现，请求控制分散在运行时、调度和协议代码中。需要以数据流和数据所有权重新组织工程，在未来独立的新 Cargo workspace 中复用这些实现，而不是继续扩大旧框架或重新编写协议算法。

## What Changes

- 完整迁移基线中已有的 provider、协议、操作、管理 API、CLI/TUI、dashboard 和运维功能；开发可以分切片，但不以单 provider 原型或部分功能替代最终交付。唯一已确认的功能移除仍是本地 tokenizer/计数回退；本次明确的新额度与路由规则作为已确认的行为增量单独验收。
- 分离请求上下文、逐次上游 attempt、载荷引用和具体存储。请求只传递轻量元数据与受生命周期保护的数据访问能力，不复制完整载荷，不建立通用共享原语库。
- 首版单进程，使用稳定 Rust `async/await`、`Future` 与 Tokio 调度。网络 I/O 使用异步任务，阻塞编码和文件同步使用受生命周期管理的 Tokio blocking 任务；不新增其他异步运行时、自制协程或多进程 worker。
- `ck-data-control` 负责请求准入、路由结果、续接绑定和重建决策；`ck-quota` 负责控制 key 额度、上游配额、并发安全、恢复和保存时机。key 只作技术数据控制，不建立用户、租户或账户身份模型；身份关联属于外置监控。
- 额度采用乐观计量：入口检查剩余额度，按上游返回的 token usage 扣减，缺失 usage 按零扣减；无符号余额扣至零后拒绝新请求，不追溯取消已准入请求。内存扣减后响应不等落盘，`ck-quota` 调用 `ck-utils` 在后台串行原子替换独立 JSON 镜像；正常保存期间按最新内存余额准入，仅保存失败时暂停相关新请求。正常关闭排空保存，异常崩溃可能丢失未保存扣减。
- 额度关联持久的控制键记录，不关联人的身份。删除重加、同一记录换 key 值、配置恢复不自动补额；充值或重置通过显式额度操作完成。
- `ck-translate` 调用 `ck-provider`。后者负责 provider 登录、套餐、thinking/上下文等能力、上游结果标准化及协议转换；入口协议与出口 provider 分开选择。协议适配器代码与上游主机/帐号配置实例分离，两者不负责载荷持久化或物理对齐。
- 新增 `ck-model-catalog`，调用 `ck-provider` 接口取得模型信息，缺失时由目录兜底；用户自定义配置优先级最高。参考 AI-gateway 的目录合成、来源覆盖与测试，并抽取 cooker 已有 Rust registry 实现，不引入另一套运行时。
- 将模型名视为传统网关的路由 path，provider/帐号视为上游服务目标。前缀限定目标范围，同一路由默认合并候选并随机选择；直接复用既有 session 粘性，只有首次或绑定失效时重选。
- 显式优先级由专门的负载均衡策略负责，目标列表从左到右优先，同档帐号随机。支持 provider 路径范围和具体路径；公开路由 A 可以依次指向 provider/A、provider2/A、provider3/B。优先级用于首次或重新选择，不因高优先级目标恢复而抢走有效会话绑定。
- **BREAKING**：新工程不内置 tokenizer，不提供本地 token 估算回退；计数操作只能使用上游能力，不支持时明确拒绝。
- 建立按控制键作用域和历史版本隔离的本地续接键到多个上游原生引用的绑定，保留现有 owner 访问隔离而不引入用户系统。上游明确拒绝失效引用且尚未对客户端提交响应时，使用现有历史组装能力重建完整请求。
- 请求 ID 使用并发安全的无符号整数，回绕到零后避开仍在使用或保留中的身份。保证限于当前进程的有效对象范围，不承诺跨重启或历史日志唯一。
- `ck-config` 负责内存结构、初始化、校验与导入导出；配置到 SQLite 的适配放在 `ck-utils` 的明确子模块中。额度使用独立 JSON 镜像，日志使用 append 文件，LLM 数据使用 append 事件流和位置引用，不统一存储技术。新工程备份必须包含配置快照和额度 JSON，旧工程的备份行为不在本次修改。
- 将分片、对齐、局部连续化和配置预编译限制在各自的数据边界；额度、路由和续接决策不包含 frame/page 布局逻辑。
- 复用已有请求/attempt 观测、usage scope、脱敏、流恢复和生命周期机制；PR #174 的存储优化已于 2026-11-18 合入 master（`03459f7d`），随 ck-stream 一并复用；不把旧工程合入当作新工程已迁移。

## Capabilities

### New Capabilities

- `existing-feature-compatibility`: 保留现有可达 provider/协议/操作与管理调用方，只有明确的 tokenizer 排除项；未迁移功能阻止整体完成。
- `flow-lifecycle`: 请求标识、attempt 终态及资源释放、载荷引用与存储分离，以及有效标识的回绕复用约束。
- `layered-key-admission`: 控制 key 与上游配额的分层准入、乐观计量、异步 JSON 保存、失败暂停准入、额度恢复和无本地 tokenizer 的计数行为。
- `route-target-selection`: 模型 path、provider/帐号前缀、目标绑定、粘性随机选择及显式有序目标。
- `model-catalog-resolution`: 目录调用 provider、用户覆盖优先、目录兜底及公开路由和目标能力的区分。
- `native-continuation-bindings`: 本地历史到多个上游引用的版本化绑定、访问隔离和失效重建。
- `flow-observation`: 请求/attempt 关联观测、逐 usage scope 计量和独立的脱敏日志出口。

### Modified Capabilities

无。当前 `openspec/specs/` 尚无主规格。配置、持久化与任务所有权沿用 `centralize-configuration-service` 已有工件和 `docs/STATE-AND-CONCURRENCY.md` 的契约，不在此重复创建对应能力。

## Impact

- 当前 OpenSpec 工作仅保存 proposal、design、全部 delta specs 与 tasks；不创建新 Cargo workspace、不实施重构、不部署。PR #174 另有处理授权，已重新打开、修复并合入（见 design §1），不代表新架构已经实现。
- 未来迁移主要涉及 `ck-server` 的 inference/runtime/scheduling/store/observability、`ck-core` registry、`ck-translate`、`ck-exec` 和 `ck-stream`，以及相应调用方、测试和基准。开发切片从单控制 key/目标验证共享路径，再覆盖全部现有能力；所有切片完成后才可验收完整迁移。实际工作区路径和项目名在后续 apply 开始前确定，不再让“首个 provider”限制交付范围。
- 规划基线为 `51de2d14871fb2590aaa985e4db6b9c9c5f4ac65` 的 2026-11-17 快照。PR #174 当日关闭后重新打开，修复后于 2026-11-18 squash 合入（`03459f7d`），master 现为 `546ca49d`；任务 1.2 以不早于该提交的来源基线重核引用。处置经过与验证边界见 design §1。完整差距、复用来源和未决项见 design。
- 实施风险为 High：涉及 key 准入、额度、续接隔离和状态完整性。原草案已完成 Opus 5.5 独立静态审查，本次按后续确认修订；实施前仍需核对最终计划。复用既有 mock、golden 和基准，不在本阶段声称测试通过或性能提升。
