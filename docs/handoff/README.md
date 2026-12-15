# 设计与调查索引

新接手先读 [未尽工作](../../Handoff.md) 与 [开发原则](../../agents.md)。定位设计取舍时，按下表进入原文，不需要原开发机。查看行为差异时先看 [决策和反例](decisions.md)，再查 [验证方法与结果](verification.md)。

## 哪份材料回答哪个问题

| 问题 | 入口 |
| --- | --- |
| 为什么重组，必须保留什么？ | [提案](../../openspec/changes/reorganize-dataflow-architecture/proposal.md)、[设计 §1–4 与 §14](../../openspec/changes/reorganize-dataflow-architecture/design.md)、[原功能清单](../../openspec/changes/reorganize-dataflow-architecture/acceptance.md) |
| 代码移到了哪里，哪些是过渡实现？ | [迁移地图](../../openspec/changes/reorganize-dataflow-architecture/migration-map.md)、[模块整批迁入试验：provider](../../openspec/changes/reorganize-dataflow-architecture/provider-bulk-move-experiment.md)、[server](../../openspec/changes/reorganize-dataflow-architecture/server-bulk-move-experiment.md) |
| 为什么先做一条端到端路径？ | [第一切片](../../openspec/changes/reorganize-dataflow-architecture/slice-1-plan.md)、[第二切片](../../openspec/changes/reorganize-dataflow-architecture/slice-2-plan.md)、[历史分工](../../openspec/changes/reorganize-dataflow-architecture/lane-schedule.md)。旧分支名仅用于追溯。 |
| 如何续接、重建及回收？ | [续接设计](../../openspec/changes/reorganize-dataflow-architecture/continuation-design.md)、[本地到上游的 1:N 绑定](../../openspec/changes/reorganize-dataflow-architecture/specs/native-continuation-bindings/spec.md)、[流生命周期证据](notes/flow-lifecycle.md) |
| 如何判定没有漏迁？ | [操作组合审计](../../openspec/changes/reorganize-dataflow-architecture/pairs-audit.md)、[集成义务](../../openspec/changes/reorganize-dataflow-architecture/integration-obligations.md)、[规格与用例](../../openspec/changes/reorganize-dataflow-architecture/verification/spec-scenarios.md)、[最终缺证表](notes/final-acceptance.md) |
| 哪些已执行，哪些只提过？ | [验证总录](../../openspec/changes/reorganize-dataflow-architecture/verification.md)、[分项报告](../../openspec/changes/reorganize-dataflow-architecture/verification/)、[实测摘录](verification.md)。按源码范围区分验证，不按文档日期合并结果。 |
| 哪些必须由负责人裁定？ | [已定和未决事项](../OPEN-QUESTIONS.md)、[Count 独立裁决问题](notes/count-neutral-decision-aa92df82.md)、[任务清单](../../openspec/changes/reorganize-dataflow-architecture/tasks.md) |

## 七份规格

[既有能力兼容](../../openspec/changes/reorganize-dataflow-architecture/specs/existing-feature-compatibility/spec.md) · [流生命周期](../../openspec/changes/reorganize-dataflow-architecture/specs/flow-lifecycle/spec.md) · [计量与观测](../../openspec/changes/reorganize-dataflow-architecture/specs/flow-observation/spec.md) · [分层准入](../../openspec/changes/reorganize-dataflow-architecture/specs/layered-key-admission/spec.md) · [模型目录](../../openspec/changes/reorganize-dataflow-architecture/specs/model-catalog-resolution/spec.md) · [原生续接](../../openspec/changes/reorganize-dataflow-architecture/specs/native-continuation-bindings/spec.md) · [目标选择](../../openspec/changes/reorganize-dataflow-architecture/specs/route-target-selection/spec.md)。

## 方案演进和反例

`history/` 保存早期方案、修改版和审查意见。它们解释为什么修改设计，不是新的执行授权。请先看同组最后一版，再按需回看初稿和提出异议的依据。`notes/` 是后期定位笔记。标题中的编号表示当时的代码范围，不代表待办仍未做。

| 领域 | 早期材料 | 继续前要看 |
| --- | --- | --- |
| 整体差距 | [第一轮盘点](history/gap-map-2026-11-26.md)、[逐任务审计](history/coverage-7147b95/matrix.md) | [后期分诊](notes/replacement-acceptance-triage-5e0f0244.md)、[当前缺证](notes/final-acceptance.md) |
| 自动选路与计费 | [初稿](history/judge-7147b95/plan.md)、[初审](history/judge-7147b95/plan-review.md)、[计费裁决](history/judge-7147b95/billing-ruling.md) | [修订案](history/judge-7147b95/plan-v2.md)、[复审](history/judge-7147b95/plan-v2-review.md)、[日志缺字段](notes/sticky-route-log-boundary.md) |
| 续接绑定 | [原案](history/native-bindings-7147b95/plan.md)、[同修订绑定](history/native-bindings-7147b95/plan-v2.md) | [目标局部绑定](history/native-bindings-7147b95/plan-v3.md)、[审查](history/native-bindings-7147b95/plan-v3-review.md) |
| 主动刷新 | [行为对照](history/proactive-refresh-7147b95/characterization-and-plan.md)、[初审](history/proactive-refresh-7147b95/plan-review.md) | [修订案](history/proactive-refresh-7147b95/plan-v2.md)、[复审](history/proactive-refresh-7147b95/plan-v2-review.md)。这是已有扫描器的历史；不放行后来的刷新补丁。 |
| 诊断监听器 | [初稿](history/pprof-7147b95/plan.md)、[初审](history/pprof-7147b95/plan-review.md)、[监听范围](history/pprof-7147b95/owner-decisions.md)、[传输层例外](history/pprof-7147b95/parser-ruling.md) | [修订案](history/pprof-7147b95/plan-v2.md)、[复审](history/pprof-7147b95/plan-v2-review.md) |
| Realtime、Native 和 Count | [直连计划](history/843a90a-gates/realtime-direct-plan.md)、[Native 事实归属](notes/native-terminal-result-owner-plan.md)、[Count 早期输入](notes/count-neutral-review-input-e870b006.md) | [取消可达性](notes/native-lifecycle-reachability-adba7e8d.md)、[Realtime 拒绝消融](notes/realtime-rejection-omission-aa92df82.md)、[Count 裁决边界](notes/count-neutral-decision-aa92df82.md) |
| 目录和兼容 | [CLI 冷启动判据](notes/cli-catalog-cold-start-plan.md)、[Antigravity 证据入口](notes/acceptance-p7-antigravity-2d46efd4.md) | [Gemini 显式参数差分](notes/gemini-explicit-differential.md)、[轮询粘性](../../openspec/changes/reorganize-dataflow-architecture/verification/r4-round-robin.md)、[优先目标恢复](../../openspec/changes/reorganize-dataflow-architecture/verification/r4-preferred-recovery.md) |
| 资源和代码尺寸 | [早期性能对照](history/perf-bf6f7f1-vs-546ca49d.md)、[原尺寸计划](notes/size-gate-e8a9812d.md)、[编解码边界](notes/size-gate-ck-translate-production-plan.md) | [历史分组方法](notes/remaining-gate-batches-54f0d154.md)、[交接时的 254 个精确键](evidence/size.tsv)。只有后者是本次快照。 |

## 历史证据怎么读

- 旧版原文件请用 `git show 546ca49dec5697ec84f8fb75015c2fafbc4574fc:<仓库内路径>`。例如 `docs/EXECUTION-CONTRACT.md`、`docs/STATE-AND-CONCURRENCY.md`、`docs/BENCHMARKS.md`、`REQUIREMENTS.md`、`REVIEW.md`、`openspec/changes/centralize-configuration-service/` 均属于旧代。无需并行维护。
- 迁移方案中的 `BASELINE_546ca49d`、`LOCAL_ARTIFACTS`、旧绝对路径、`.receipt`、`.log`、临时树和内部任务号都是历史定位信息。并非克隆后应存在的依赖。不要照抄原机器的清理、凭据或运行命令。旧方案记录的审核范围不能替代新版审核。
- 可公开的设计原文保留了当时的矛盾和失败。已去除新增归档中的机器路径前缀。原始会话、私有上游信息、数据库、运行目录、未审查补丁、原始日志和构建缓存不属于公开交接包。不能回溯到原件的结论只作线索；先用仓库中的夹具重新建立必要的证据。
