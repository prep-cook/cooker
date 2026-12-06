## Purpose

保证数据流重组不缩减现有产品能力，让既有客户端、上游帐号和管理工具继续工作。以固定 Rust 基线及设计中的兼容矩阵为边界，区分用户明确批准的行为变化、内部开发顺序与完整交付验收。

## ADDED Requirements

### Requirement: Preserve the existing supported capability matrix

系统 SHALL 保留基线 `51de2d14871fb2590aaa985e4db6b9c9c5f4ac65` 中已可达的 provider、协议、操作及其受支持组合。范围包括 Claude、Codex、OpenAI-compatible 自定义实例、Gemini/Interactions、Vertex、AIStudio、Antigravity、xAI、Kimi 及其现有别名、Meta、Devin；不能只迁移当前新执行路径覆盖的 provider。唯一已确认的功能移除是本地 tokenizer/计数回退；其余已确认的额度、路由、目录增量按对应规格验收。

#### Scenario: A provider still uses the old execution path

- **WHEN** 既有客户端通过 AIStudio 或 Devin 执行基线支持的操作
- **THEN** 新工程提供对应能力和既有成功/失败语义，不能以尚未迁移到新执行路径为由拒绝

#### Scenario: An unsupported combination is requested

- **WHEN** 某 provider 在基线就不支持请求中的操作或协议组合
- **THEN** 系统保留明确的不支持结果，不把全功能迁移解释为新增所有 provider 与协议的笛卡尔积

### Requirement: Preserve client protocol behavior

系统 SHALL 保留现有 HTTP/WS 路径、方法、协议字段、streaming/non-stream 结果、工具调用、reasoning/signature、扩展字段和错误契约；模型列表/详情、Chat/Completions、Messages、Responses/Codex、Gemini generateContent/Interactions 均在范围内。协议规定的原始字节透传例外 MUST 保留，不能强制重编码破坏签名或上游识别。

#### Scenario: Existing clients replay a protocol fixture

- **WHEN** 同一受支持请求及相同 mock 上游结果分别经过基线与新工程
- **THEN** 除已确认变化及明确归一化的非确定字段外，客户端观察到等价的状态、头、事件顺序和语义载荷

#### Scenario: Claude passthrough depends on original bytes

- **WHEN** 请求命中基线已有的 Claude cloak 原始字节透传条件
- **THEN** 新工程保留原始请求字节参与整形和发送，不因内部视图统一而改变签名输入

### Requirement: Preserve stateful and media operations

系统 SHALL 保留图像生成/编辑/查询、语音、视频创建/编辑/扩展/查询/内容获取、deferred chat，以及 Responses 查询/删除/取消/background、流续传、Responses WS、Codex/xAI 上游 WS、Realtime/Gemini Live 和 AIStudio relay 的既有行为。

#### Scenario: A deferred job is polled repeatedly

- **WHEN** 客户端多次查询此前创建的媒体或 deferred chat 任务
- **THEN** 查询仍绑定创建时的目标和技术访问作用域，不换帐号查询，也不因轮询重复扣减同一用量

#### Scenario: A retained response is cancelled or deleted

- **WHEN** 客户端执行基线支持的 Responses 取消、删除或续接操作
- **THEN** 返回和后续可访问状态符合原契约，删除后的历史不能悄悄作为有效续接输入复活

### Requirement: Preserve upstream account lifecycle and routing controls

系统 SHALL 保留既有登录、device/browser/OAuth 流程、导入、自动及强制刷新、撤销、代理/自定义头、前缀/别名/exclusions、已配置选择策略、LCP/session 粘性、冷却、并发、模型更新、judge 路由和 payload/web-search/thinking 整形能力。客户端 key 不承担人的身份管理，但这 MUST NOT 删除上游登录或管理会话验证。

#### Scenario: An upstream credential refreshes

- **WHEN** 已导入凭据到期或收到基线支持的一次强制刷新触发
- **THEN** 新工程继续执行相应 provider 刷新流程，持久保存结果并保留撤销和来源边界

### Requirement: Preserve management clients and operational interfaces

系统 SHALL 保留 admin/v1、v8 及现有 v0 管理别名、配置和凭据管理、历史恢复、受控导出、dashboard、CLI/TUI、监听器/TLS/代理、health/safe mode、现有日志/指标/pprof、usage/errors RESP 和 Linux Docker 交付能力。界面现有操作、语言、主题与可访问性不能因后端重组被删除；管理秘密仍受原访问边界保护。

#### Scenario: An existing management client changes configuration

- **WHEN** dashboard、TUI 或 CLI 通过已有入口提交配置、导入凭据或执行恢复
- **THEN** 调用仍到达有效后端，持久化成功后才确认配置更新；陈旧写入仍被拒绝，凭据不进入脚本可读存储或日志

#### Scenario: Existing configuration has no new quota policy

- **WHEN** 导入基线有效且未启用新额度控制的配置，包括原本允许匿名的入口
- **THEN** 系统保留原准入行为，不凭空授予零余额或删除匿名配置能力
- **AND** 已明确启用额度控制的入口不能在额度记录缺失或损坏时退回不限额模式

### Requirement: Complete all supported functionality before declaring migration complete

系统迁移 SHALL 以设计中的完整兼容矩阵和对应验收证据判定完成。开发切片、单 provider 演示、未迁移清单或运行旧工程代为处理请求 MUST NOT 代替完整交付；旧实现的代码可复用，但新工程不能永久依赖旧工作区运行。

#### Scenario: Shared text inference works but media or management is absent

- **WHEN** 首个文本切片已通过，但任一基线支持的 provider、媒体、会话或管理功能仍缺失
- **THEN** 仅将该切片标为完成，整体迁移保持未完成，不能通过删除测试或标记暂缓满足验收
