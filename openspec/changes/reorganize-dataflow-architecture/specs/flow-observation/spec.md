## Purpose

提供请求、上游尝试、用量和额度保存之间的可追溯技术事实，同时保护凭据和敏感载荷。观测允许外部系统自行关联人的身份，但不能成为网关余额权威或虚构可靠持久事件总线。

## ADDED Requirements

### Requirement: Distinguish request outcomes from attempt outcomes

观测 SHALL 区分一次客户端请求与各次上游尝试，记录脱敏控制引用、公开路由、实际目标/模型、尝试结果、续接状态及 usage scope。请求整数只能在有效运行上下文中解释，MUST NOT 宣称其跨重启全局唯一或将其用作无界指标标签。

#### Scenario: A request fails once and succeeds on retry

- **WHEN** 同一请求先在 X 失败再在 Y 成功
- **THEN** 观测包含一个请求结果和可区分的两个尝试结果，各自的目标、usage 和错误不被最后一次覆盖

### Requirement: Report accounting and persistence as distinct facts

观测 SHALL 区分已应用的内存扣减、已保存额度和保存错误。usage 缺失保持未知标记；同一 scope 的累计快照和多个读者不能导致重复消费记录。日志或订阅者消费状态 MUST NOT 决定余额是否扣减。

#### Scenario: A response finishes before saving

- **WHEN** 客户端响应已结束但额度保存尚未完成
- **THEN** 观测可显示响应完成与保存待处理两个事实，不将响应成功报告为额度已持久化

#### Scenario: A usage subscriber is absent or disconnected

- **WHEN** 没有外部订阅者或订阅者连接断开
- **THEN** 已报告 usage 仍按额度规则结算，不依赖日志队列被读取或消费确认

### Requirement: Keep identity association external and protect secrets

网关 SHALL 仅输出必要的脱敏技术标识，不建立用户/租户身份模型。人的身份关联由外置监控处理；新观测和日志 MUST NOT 输出 API key、上游凭据、敏感原生引用或默认完整 prompt。现有受控管理导出不因此获得更广的访问权限。

#### Scenario: A request contains credentials and sensitive continuation data

- **WHEN** 该请求成功、失败或被拒绝并产生观测记录
- **THEN** 记录包含足够关联原因的脱敏引用，但不含 key 明文、上游认证值或敏感原生引用

### Requirement: Preserve existing export semantics without promising durability

系统 SHALL 保留现有受控日志、usage/errors 导出能力及其已定义消费语义；易失队列或无确认的订阅 MUST NOT 被描述为可靠账本或可恢复事件流。外部采集器自行处理位置、轮转、重复与保留窗口。

#### Scenario: An operator reconnects to an existing live usage subscription

- **WHEN** 连接中断后重新订阅现有易失 usage 出口
- **THEN** 系统按原消费契约返回可用记录，不保证重放中断期间的所有记录，也不因此重做额度扣减
