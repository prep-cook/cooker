## Purpose

为公开路由和上游目标提供来源明确、可覆盖的模型能力信息，保留 thinking、上下文、输入输出和模态的独立含义。目录用于合成与展示能力，不代替实际帐号的准入、可用性或执行结果。

## ADDED Requirements

### Requirement: Resolve metadata in the confirmed source order

模型目录 SHALL 先取得 provider 接口信息，缺失项使用目录兜底，并让用户显式配置具有最高优先级。信息合成 MUST 保留未知与明确的零、false 等值的区别，不把缺失当作已确认能力。

#### Scenario: All sources define a context limit

- **WHEN** 用户配置 context 为 32000，provider 报告 64000，目录兜底为 128000
- **THEN** 合成视图使用用户值 32000，能辨认其配置来源

#### Scenario: Provider information is partially missing

- **WHEN** provider 明确报告某能力为 false，但未提供输出上限，目录拥有两项默认值
- **THEN** false 不被目录的 true 覆盖，缺失的输出上限可以使用目录兜底

### Requirement: Do not turn catalog entries into execution authority

目录条目、默认能力或用户元数据覆盖 MUST NOT 创建未配置的上游帐号、绕过控制 key 或实际目标校验，也不能证明请求一定会被上游接受。

#### Scenario: The catalog knows a model but no target serves it

- **WHEN** 目录包含模型 A，但没有合法可用的配置目标
- **THEN** 推理请求得到明确的无可用目标结果，系统不凭目录条目自动联系未知上游

### Requirement: Preserve capability dimensions without fabricating precision

系统 SHALL 分开表示 context、input/output 限制、模态和 thinking/reasoning 等级，并按实际目标校验已知请求参数。没有本地 tokenizer 时 MUST NOT 声称精确测得任意输入的 token 长度，不隐式截断请求或降低明确指定的思维强度。

#### Scenario: A selected target rejects a requested reasoning level

- **WHEN** 请求指定的 thinking 等级不在该目标已知支持范围
- **THEN** 系统按目标能力和现有错误契约处理，不因目录兜底存在该等级就静默改写参数

### Requirement: Keep route and catalog views consistent for a request

系统 SHALL 为一个请求维持一致的路由与目录视图；配置或目录刷新只让后续请求采用新视图。当前凭据撤销和运行时可用性仍须生效，不能由快照覆盖。

#### Scenario: Catalog metadata changes during streaming

- **WHEN** 一个请求开始后目录更新了同一路由的目标映射或能力
- **THEN** 该请求不在处理中混用新旧映射，后续请求可使用更新；已撤销帐号仍不能被旧视图重新发送
