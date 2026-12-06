## Purpose

让客户端使用本地历史续接，而网关根据所选目标和历史版本选择原生引用或完整历史重建。隔离不同控制作用域、帐号和分支，避免将 prompt cache、响应保留或失效引用混作可继续的会话状态。

## ADDED Requirements

### Requirement: Bind local history to target-compatible native references

系统 SHALL 允许一份本地历史按兼容目标与历史版本关联多个原生引用，保留帐号、实际模型及必要的签名来源限制。新历史分支 MUST NOT 覆盖其他分支的引用；prompt cache 命中不等于拥有原生续接能力。

#### Scenario: One history has references on two targets

- **WHEN** 历史版本 R 分别在帐号 X 和 Y 上有有效引用，当前路由选中 Y
- **THEN** 系统只使用兼容 Y 与 R 的引用，不将 X 的原生 key 或签名发送给 Y

### Requirement: Check technical access scope before reading retained data

系统 SHALL 在读取历史、绑定或恢复游标前检查当前控制 key 与技术数据作用域。此检查不要求人的身份服务，但 MUST 防止不同控制作用域读取彼此保留的数据或原生敏感引用。

#### Scenario: Another control key requests a retained response

- **WHEN** 与原保留对象不兼容的控制作用域请求其历史或恢复游标
- **THEN** 系统拒绝访问，不暴露历史内容或原生引用，也不尝试上游续接

### Requirement: Reconstruct retained history after a recognized invalid reference

上游明确拒绝原生引用且响应尚未提交时，系统 SHALL 使该绑定失效，使用仍保留的完整历史重建并创建新尝试。同一失败绑定 MUST NOT 被无限循环重试。

#### Scenario: A native reference expires before client commitment

- **WHEN** 上游返回可识别的原生引用失效结果，客户端尚未收到可交付内容且完整历史仍在
- **THEN** 系统废弃该绑定并至多执行一次由该失效触发的完整重建，不反复发送同一个无效引用

### Requirement: Do not reinterpret uncertain upstream failures as cache misses

系统 MUST 保留现有错误分类和提交边界；一般超时、断连或任意 404 不能自动解释为原生引用失效。已经提交可交付响应后不得为重建切换尝试。

#### Scenario: An upstream connection times out

- **WHEN** 无法确认请求执行情况的普通超时发生
- **THEN** 系统按既有超时/重试契约处理，不仅因为请求带有引用就强制完整重发

### Requirement: Invalidate continuation when required history is gone

目标不支持原生续接时，系统 SHALL 使用完整编码；重建所需历史不存在时 SHALL 明确失败，不能把增量冒充完整请求。历史淘汰、删除或版本不兼容 MUST 使依赖其有效性的本地续接失效。

#### Scenario: A target has no native continuation support

- **WHEN** 当前目标不支持原生引用但完整本地历史仍在
- **THEN** 系统发送完整语义请求，不制造假的上游续接 key

#### Scenario: History was deleted before reconstruction

- **WHEN** 绑定失效需要重建，但所需历史已经删除或淘汰
- **THEN** 客户端得到明确的历史不可用结果，系统不发送不完整的增量来继续对话
