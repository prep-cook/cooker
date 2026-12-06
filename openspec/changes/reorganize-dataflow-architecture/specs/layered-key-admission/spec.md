## Purpose

规定技术控制 key 的本地额度与上游帐号配额如何共同影响准入，以及并发扣减、异步保存、故障和重启的对外语义。额度只控制数据流，不建立用户身份或采用本地 token 估算扣费。

## ADDED Requirements

### Requirement: Keep local balance separate from upstream limits

系统 SHALL 分别检查已启用额度控制的 key 余额与上游帐号的配额、冷却和并发。上游权威剩余额度观察值和本次 token usage MUST NOT 被重复应用为两次扣减；同一帐号的路由别名共享该帐号状态。

#### Scenario: Local credit remains but the upstream is unavailable

- **WHEN** 控制 key 余额大于零，但所选帐号已冷却或达到并发上限
- **THEN** 系统不向该帐号发送请求，只在允许范围内选择其他可用目标或返回明确的不可用结果

### Requirement: Admit optimistically and debit only reported usage

对启用控制的 key，系统 SHALL 在入口余额大于零时允许准入，不预估或预留消费；使用上游实际报告的 token usage 扣减并饱和到零。余额归零只阻止后续新请求，MUST NOT 仅因此取消已准入请求。

#### Scenario: Concurrent requests consume more than the remaining balance

- **WHEN** 余额为 5 时两个请求已获准，随后分别报告 8 和 3 个 token
- **THEN** 两个请求均可收尾，余额为 0，后续请求被拒绝，观测保留总报告量 11

#### Scenario: A failed attempt reports usage

- **WHEN** 上游尝试失败但返回有效 usage
- **THEN** 系统按该 usage 扣减，不因客户端没有得到成功结果而忽略消费

### Requirement: Preserve missing usage and settle each scope once

系统 SHALL 对缺失 usage 执行本地零扣减，但保留“未报告”状态，不伪称上游明确报告零。同一 scope 的累计快照只取既有语义下的最终值，续传和额外读者 MUST NOT 产生重复扣减。

#### Scenario: No usage is returned

- **WHEN** 上游结束且没有报告 usage
- **THEN** 本地余额不变，观测标记 usage 缺失而不是确认上游未计费

#### Scenario: Cumulative usage is observed and the response is replayed

- **WHEN** 同一 scope 先后报告累计 4 和 7 个 token，客户端随后续传响应
- **THEN** 该 scope 只扣减 7 个 token，续传不再扣减

### Requirement: Complete responses independently of normal quota saving

系统 SHALL 在内存扣减后允许响应正常结束，并让正常保存期间的新请求检查最新内存余额；额度落盘 MUST NOT 成为这些操作的前置条件。后台保存不得用旧完整快照覆盖较新的内存扣减或倒退已保存状态。

#### Scenario: Disk synchronization is delayed

- **WHEN** 余额从 10 扣至 7，额度保存被测试屏障阻塞但没有失败
- **THEN** 原请求可正常完成，新请求按余额 7 准入，不等待该保存屏障释放

#### Scenario: Another debit happens while an older image is saving

- **WHEN** 正在保存余额 7 的镜像时，内存余额又扣至 4
- **THEN** 旧保存完成不会将准入余额恢复为 7，后续保存反映余额 4

### Requirement: Pause new admission on quota storage failure

系统 SHALL 在保存失败时保留最新内存状态，明确拒绝依赖该额度存储的新准入；该错误不是余额不足。已准入请求仍可收尾并记账。恢复保存成功后 SHALL 重新开放准入，不重放扣减或重发上游。

#### Scenario: Persistence fails while another request is already running

- **WHEN** 一次保存失败且另一个请求此前已获准
- **THEN** 新请求得到本地存储不可用结果，已准入请求仍可结束，其 usage 只扣减一次，恢复时保存包含该扣减

### Requirement: Recover saved balance without inventing crash durability

系统 SHALL 正常关闭时排空待保存额度，重启恢复完整有效镜像。异常崩溃允许丢失未保存扣减，包括已返回成功的请求；系统 MUST NOT 对这部分作持久承诺。损坏文件、已启用记录缺失或格式不支持 SHALL 明确阻止相关额度域就绪，不能自动恢复满额或不限额。

#### Scenario: A normal restart follows completed saving

- **WHEN** 余额 4 已保存并正常关闭服务
- **THEN** 重启后的余额为 4，不从配置中的初始额度重新授额

#### Scenario: The process crashes before a debit reaches disk

- **WHEN** 已保存余额为 7，内存扣至 4 后响应完成，但保存前发生异常崩溃
- **THEN** 重启只承诺恢复有效持久镜像中的余额 7，不声称恢复了未保存的扣减

### Requirement: Associate balance with control records rather than people

系统 SHALL 将额度关联持久控制键记录，不根据用户、租户、邮箱或外置监控身份关联额度。同记录换 key 值、删除重加、配置恢复 MUST NOT 自动补额；充值/重置须显式执行。删除时已准入请求的 usage 仍归原记录。

#### Scenario: A key is rotated or restored

- **WHEN** 余额为 4 的控制记录更换 key 值，或删除后恢复
- **THEN** 余额仍为 4；系统不查询人的身份，也不重新授予初始余额

### Requirement: Do not ship local token counting fallback

系统 MUST NOT 内置 tokenizer、估算消费或本地计数回退。现有计数入口 SHALL 使用受支持的上游计数能力；上游不支持时明确拒绝，不能发起生成来伪造计数。计数结果本身不是一次生成的实际 usage。

#### Scenario: A provider has no count endpoint

- **WHEN** 客户端请求 count_tokens 或 input_tokens，而目标没有对应上游能力
- **THEN** 返回明确的不支持结果，不调用本地 tokenizer，也不偷偷生成回答估算 token
