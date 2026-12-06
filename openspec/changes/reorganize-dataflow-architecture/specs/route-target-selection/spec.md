## Purpose

把公开模型名作为网关路由路径，将上游实例、帐号和实际模型分开，规定前缀范围、默认随机、会话粘性及显式目标优先级。目标切换不得破坏既有能力校验、凭据状态或帐号配额边界。

## ADDED Requirements

### Requirement: Resolve public paths to explicit upstream targets

系统 SHALL 将公开模型 path 解析为允许的目标集合，分别保留公开路由名、上游实例/帐号和实际上游模型。前缀、别名与 exclusions SHALL 延续现有配置含义，不能只按字符串中的第一个斜杠猜测 provider。

#### Scenario: A public alias targets a differently named upstream model

- **WHEN** 公开路由 A 的配置目标是 provider3/B
- **THEN** 客户端仍通过 A 选择路由，实际发往 provider3 的请求使用模型 B，观测能够区分两者

#### Scenario: An account prefix limits the target set

- **WHEN** 客户端使用限定某个帐号范围的模型前缀
- **THEN** 随机、重试和 failover 都不越出该允许范围；没有可用候选时明确失败

### Requirement: Combine random selection with existing session stickiness

默认未绑定选择 SHALL 在合法可用候选中随机进行；已存在且仍有效可用的 session 绑定 MUST 优先复用，不为每次请求重新随机。session 与每请求关联标识不同，过期、失效或不再属于允许范围时才重选。

#### Scenario: Two requests belong to the same session

- **WHEN** session S 已绑定帐号 X，后续请求仍允许 X 且 X 可用
- **THEN** 后续请求继续使用 X，即使有其他可用帐号也不重新随机

#### Scenario: The bound account is no longer eligible

- **WHEN** X 被撤销、不可用或不再属于请求的允许目标集合
- **THEN** 系统在当前允许候选中重新选择并绑定，不从旧会话状态复活 X

### Requirement: Apply explicit priority only when selecting or rebinding

显式负载均衡配置 SHALL 在首次/重新选择时按目标列表从左到右选择可用档，同档帐号随机；有效 session 绑定不因更高优先级目标恢复而被抢回。provider 路径范围可表达候选集合，但 MUST NOT 允许选择未匹配路由的任意模型。

#### Scenario: Ordered targets fall back to an alias

- **WHEN** A 依次配置 provider/A、provider2/A、provider3/B，没有有效 session 绑定，前两档不可用
- **THEN** 系统使用第三档的可用帐号并发送模型 B，不越过列表选择其他目标

#### Scenario: A preferred target recovers

- **WHEN** 会话已绑定第二档可用帐号，随后第一档恢复
- **THEN** 有效绑定继续使用第二档，直到其失效或过期才重新应用优先级

### Requirement: Keep protocol choice and account limits independent of aliases

入口协议 SHALL 由客户端入口决定，出口协议由目标能力决定；系统不得将公开模型名误当成唯一协议。相同帐号经多个别名使用时 MUST 共享原有并发、冷却和配额状态。

#### Scenario: Two aliases point at one account

- **WHEN** 两个公开路由映射到同一帐号，而该帐号已达到并发限制
- **THEN** 第二个别名不能获得独立的额外并发额度来绕过限制

#### Scenario: Client and upstream use different supported protocols

- **WHEN** Anthropic Messages 请求选择基线支持的 OpenAI-compatible 目标
- **THEN** 客户端仍收到其入口协议结果，上游收到目标要求的协议，不要求客户端改变入口
