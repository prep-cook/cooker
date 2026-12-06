## Purpose

定义一次客户端请求、多次上游尝试及其保留数据的可观察生命周期，使重试、取消、断连和关闭不会造成串流混淆、重复执行或数据提前释放。资源和协议语义保持独立于底层存储布局。

## ADDED Requirements

### Requirement: Correlate requests and attempts without reusing live identifiers

系统 SHALL 为请求分配并发安全的无符号关联标识，为每次上游尝试分配不同的尝试序号。请求标识回绕后 MUST 避开仍被活动任务或保留对象占用的值；关联范围仅限当前进程有效对象，不承诺跨重启唯一。

#### Scenario: The identifier range wraps while a response is retained

- **WHEN** 标识分配回绕到零且某个旧标识仍由可续传响应占用
- **THEN** 新请求取得未占用的标识，旧响应查询和观测仍指向原请求

#### Scenario: A request retries another target

- **WHEN** 尚未向客户端提交可交付内容的请求依法重试
- **THEN** 请求关联标识保持不变，尝试序号改变，记录能够区分两个目标及各自结果

### Requirement: Separate client validation from destination validation

系统 SHALL 先校验客户端请求，再按每次所选目标校验协议能力、凭据当前状态和可用并发。固定请求视图 MUST NOT 复活已撤销凭据；一个候选不支持请求不能直接证明全部候选均不支持。

#### Scenario: A compatible destination follows an incompatible candidate

- **WHEN** 请求本身有效，允许范围内第一个候选不支持该操作而另一个候选支持
- **THEN** 系统可按既定选择策略检查下一候选，不向不兼容候选发送请求

#### Scenario: A credential is revoked after request admission

- **WHEN** 请求仍持有旧配置视图，而准备发送的凭据已被撤销
- **THEN** 新尝试不使用该凭据，不因旧视图曾允许它而重新启用

### Requirement: Never fail over after deliverable response commitment

系统 MUST 在首次提交可交付响应后停止跨尝试 failover，包括提交后的客户端写失败；提交前的重试仍受既有错误分类限制。已执行失败尝试返回的 usage SHALL 正常计量，保存错误不能触发上游重发。

#### Scenario: The upstream fails after the first deliverable event

- **WHEN** 客户端已收到响应事件，随后上游中断
- **THEN** 客户端得到该协议的失败终态，系统不向第二个目标重新发送请求

### Requirement: Preserve distinct disconnect and cancellation behavior

系统 SHALL 保留文档流与实时/WS 会话各自的断连和取消契约。文档客户端断开不自动停止已拥有的生成和 usage 收集；上游并发占用 SHALL 跟随实际执行结束释放，而不是跟随客户端连接或缓存寿命。

#### Scenario: A document reader disconnects

- **WHEN** 客户端断开但文档生成仍在上游执行
- **THEN** 后台继续按既有规则收集结果和 usage，上游并发槽位不提前归还

#### Scenario: A failed response is no longer needed for accounting

- **WHEN** 失败尝试的 usage 已提取并完成内存扣减，额度文件仍在保存
- **THEN** 该失败响应不因等待额度落盘而继续占用整份载荷，后续合法尝试不重复计量

### Requirement: Preserve semantics across fragmentation and bounded resource failure

系统 SHALL 对合法的不同传输分片产生相同协议语义，不要求客户端按内部页或帧大小发送。容量耗尽、失效数据和输入限制 MUST 产生明确结果，不无限占用资源或自动切换存储掩盖失败。

#### Scenario: An encoded field crosses input chunks

- **WHEN** 同一合法 SSE、JSON、UTF-8 或 base64 内容以不同分片边界进入
- **THEN** 解码与最终响应语义一致，不因内部对齐差异改变额度或目标选择

### Requirement: Finish owned work before reporting normal shutdown

系统 SHALL 在停止新准入后收完已拥有任务的终态和 usage，再完成应保存状态并释放相关存储。仍在执行的文件写入或持有租约的数据 MUST NOT 因取消等待者而失去所有者。

#### Scenario: Shutdown begins during a quota save

- **WHEN** 服务关闭时仍有上游收尾和额度写入
- **THEN** 服务等待必要收尾及保存，未完成保存时不宣称正常关闭，不删除仍被写入的目录或映射
