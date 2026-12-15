# cooker-next 开发交接

**接手的是可编译、做过局部实测的开发版，不是可发布版本。** `cooker-next` 是新版唯一开发分支。代码和文档就在该分支根目录。`master` 保留旧版，日期检查点仅供追溯。后续工作都直接在 `cooker-next` 上继续，不再按人、功能或日期开分支。

新开发者请指定分支克隆，避免默认检出旧版：

```sh
git clone --single-branch --branch cooker-next https://github.com/prep-cook/cooker.git
cd cooker
git status --short --branch
```

已有仓库先保存自己的修改，再执行 `git fetch origin cooker-next`、`git switch cooker-next` 和 `git pull --ff-only origin cooker-next`。若原仓库仅跟踪旧版，可直接使用上面的全新克隆命令。

## 接手第一天

1. 读 [开发原则](agents.md) 和 [设计索引](docs/handoff/README.md)。先确认要改的行为属于哪个模块，避免再建一套调度、计费或存储逻辑。
2. 在 Linux 的隔离开发环境按 [复现步骤](docs/handoff/verification.md) 做只读检查或最小测试。不要用生产存储、真实帐号或公网推理请求。镜像构建仍暂停。
3. 先交给独立审查人解决下文 **Count 结果归属**。在结论明确前，可以做双版测试工具、管理权限正控和保存中断验证。不要先写 RESP 发布器。
4. 从 [OpenSpec 任务](openspec/changes/reorganize-dataflow-architecture/tasks.md) 选择对应条目。读完现有源断言再补缺口。交接时只勾选了 1.1–1.4；另外 53 项有不少已实现一部分，不是 53 项从零开发。

## 两代代码如何取回

| 代际 | Git 提交 | 用途 |
| --- | --- | --- |
| 原 Rust 版 | `546ca49dec5697ec84f8fb75015c2fafbc4574fc` | 唯一功能对照。包括流存储的 PR 174。旧版 CI、基准脚本、运行文档、`centralize-configuration-service` 规格都在这个提交。 |
| 新版首个完整源码检查点 | `11d84a6e8c3140ef959ea01a0609914b7c3a643e` | 新架构根目录的起点，不是交付验收。 |
| 交接前产品快照 | `8b03868af48a09174906fafbed25d82277c2fbe8` | 新版代码及两份 R4 记录。按下方命令核对产品目录。 |
| 完整交接包 | `5c0548bf8f17b0b4b8992c0acacc5fcae4ff8bb8` | 放入设计、调查与验证资料的提交。本分支后续修订了交接入口，接手时以 `origin/cooker-next` 为准。 |

```sh
old=546ca49dec5697ec84f8fb75015c2fafbc4574fc
git show "$old:docs/STATE-AND-CONCURRENCY.md"
git show "$old:openspec/changes/centralize-configuration-service/design.md"
git diff --stat "$old" HEAD -- crates Cargo.toml Cargo.lock ui
git log -1 --format='%H %T' -- Handoff.md
git rev-parse HEAD:crates
```

`8ef3705729e9e943270fc79c7328e7b75c185fe0` 是交接前验证过的 **Git 树**，不是公开提交号。1971 个文件与产品快照逐个比过模式和内容：只新增两篇 R4 验证记录，另有 `verification.md` 末尾少一空行。不要对历史试验树执行 `git checkout`，短号不保证在公有仓库可解析。离线核对用 [实测记录](docs/handoff/verification.md) 中的 Git 子树 ID 和测试入口。

## 未尽工作

下列 `#` 编号是原工作清单的追踪号，不是 GitHub issue。按依赖合组，保留已通过的范围和停止条件。交接、检查点上传、实现、实测和验收各自独立。

### 先解决的功能阻塞

| 编号 / 责任 | 已有基础 | 下一步及退出条件 |
| --- | --- | --- |
| #134、#116 / 独立设计审查人 | Count 已有 `obs1.v2` 最终拒绝、混版恢复、撤销、接受前断连和结果替换对照。 | [唯一待裁决的问题](docs/handoff/notes/count-neutral-decision-aa92df82.md)：关闭观测时，普通文件型 Kimi 的真实拒绝及原 `Selected::Neutral` 能否送到实际处理该次尝试的租约？不能改变准入、重试、结算或记录语法。此前限流和超时都没有裁决；等负责人明确恢复独立预审，不自动重派、换模型或先写代码。 |
| #6、#75、#85、#95 / 观测 | 部分 Chat 成功、重试与 429 有受控读回。完整和短 ID 经干净重启仍可读，撤销的暂存记录不可见。 | 同树验证关闭、鉴权、读回、在途撤销、容量、错误来源、旧记录、失败状态边界、关停和崩溃恢复。验证未发布对象不可见；不能把存储故障当成空历史。原始正文捕获不准入。 |
| #90、#93、#98、#135 / Realtime | Calls 201、绑定挂断 200 和拒绝 422 有局部读回证据；省略失败字段触发保留不可用 500。 | 补暂存清理、剩余消融、会话和结算分界。旧夹具在初始化前失败，不原样重跑；只复用通过真实服务初始化的挂载。另一次世代断言 101 原因未知，诊断通过不能抹掉它。见 [排障与反例](docs/handoff/decisions.md)。 |
| #102、#147 / Native Responses | 已有真实内容后上游显式协议失败、单次扣费 7 和来源消融。 | 在途撤销先解决测试夹具尺寸增长，再审查、复验。前台 HTTP 断开不等于终止 producer，后台取消不是前台 `/cancel`。只测实际可达入口。 |
| #7 / RESP | 已有传输和结果处理位置，尚无合格的完整错误事件链。 | 前置为同一树验证 #6 所需事实并独立通过。锁内复用结果所有者的匹配决定，锁外只发一次。以真实认证订阅验实收、断线重连不回放、过期或未发送不误报、无订阅者计费不变。 |
| #4 / 凭据生命周期 | 原 `start_auto_refresh()` 保留。显式刷新普通成功并不证明争用下安全。 | 新补丁未准入。先独立审查安全等价方案，再验证同一所有者、旧修订保护、持久确认、断开与关停排空的组合，最后复核固定差异。不重演被拒的凭据来源实验。 |
| #8 / 控制额度 | 充值、重置 CLI 与同库所有权检查已存在，勿重复实现。 | 正式审查并在最终树复验离线排他、路径与锁顺序、写失败不确认、无隐式补额，覆盖配置恢复和删除后在途结算。见 [运行手册](docs/BACKUP-RESTORE.md)。 |
| #9 / 目录 | 真实 CLI 已验证普通目录、Codex 专有投影。Devin 只有进程内正例。 | 用原加载器可接纳的合成凭据，经真实 CLI 鉴权读回 Devin 独有标记。禁止注入 provider 冒充正常装载；若不存在支持路径，记录合同缺口。 |

### 证明可以替换旧版

| 编号 / 责任 | 要交回的证据 |
| --- | --- |
| #16、#22、#23 / 迁移验证 | [兼容清单](openspec/changes/reorganize-dataflow-architecture/acceptance.md) 88 行行为、[场景索引](openspec/changes/reorganize-dataflow-architecture/verification/spec-scenarios.md) 7 份规格共 55 场景。另有 299 个旧断言的审计，历史仅核过 27 个：7 等价、13 部分、7 在已查范围未找到。逐条记录旧断言、新测试和真实命中，不能按测试同名计通过。旧 `harness/run` 固定 Go 对照，不是这次的 Rust 双版驱动。 |
| #17 / 管理调用方 | 真实导入、重启读回已有限定证据。继续覆盖管理 API、历史恢复、浏览器、TUI 和 CLI。先找产品支持的已认证低权限主体及正控，不能用来源校验 403 或未登录替代。 |
| #18、#45 / 文本、模型与媒体 | 按 provider 和支持组合对照方法、状态、帧、模型映射及真实出站。只修 Gemini 无参数入口的裁决不变。旧 Responses 502 要定位在 `advance` 还是 `finish`、实际 mock 哪一轮，后来通过不是根因。 |
| #19 / 会话与流 | [九个场景逐条核对](docs/handoff/notes/flow-lifecycle.md)。覆盖在途断线、重接、保留与淘汰、原生绑定、取消、并发槽位及关停。请求号回绕已有实现；缺的是保留响应被查询、观测关联和回绕同时成立的实证。 |
| #20、#21 / 计量、调度和实时 | 复核所有适用入口的 usage、脱敏、授权读回、RESP、实际账号命中、粘性失效、刷新和 Realtime 长会话。两条 R4 工作流不代表所有调度策略；不要从日志行数推断发送。 |
| #15、#59 / 完整运行 | 同一最终树完整运行后端及文档测试，列出每个失败、忽略和原因。旧树 `7cc8efd7` 首次整仓退出 124；续跑分段 3005 过、13 忽略；doctest 0 个正文执行、1 忽略。不是一次整仓绿灯。 |
| #43、#24、#25、#26、#58 / 性能 | 恢复双版驱动和预算，用同机构建、独立物理核、交错配对比较 Chat、Messages、Responses 的流式/非流式、大小负载、并发 4–1024、空闲、分配和长稳。复测活跃 Messages 约 10 MiB 的稳定 RSS 差异及非饱和 C32 流式 Chat。按数据修复或由负责人接受差异。 |
| #27 / 压力计费 | 同负载核对每次上游报告、总扣费、零余额拒绝且不多发、正常关停内存与落盘一致、重启和无滞留流。另验保存中断，不能以正常恢复代替。 |
| #28、#88 / 构建与交付 | 原尺寸检查 **254 项，退出 1**。按 [验证说明](docs/handoff/verification.md) 处理全仓、UI/API、harness、requirements、依赖、notice、尺寸、性能与联合恢复。镜像明确暂停；取得可信 Linux amd64 Buildx 执行环境、独立获准的无源码 OCI 执行和非空导出证明、负责人恢复许可后才构建项目镜像。 |
| #29 / 独立终审及负责人 | 11.1–11.4 必须绑定同一封存候选及实际可启动镜像，才能走 11.5。记录独立审查范围、未决项及负责人功能验收。仓库交接不授予发布、部署或切换 Core 的权限。 |

### 已装入这次交接的四笔增量

#186 [优先目标恢复记录](openspec/changes/reorganize-dataflow-architecture/verification/r4-preferred-recovery.md) `ef81a51d`，#191 三处编解码拆分 `ccd418b7`，#195 延迟 Chat `ce3d07bb`，#200 Google 执行器测试 `8b03868a`。这些提交已包含在 `cooker-next` 的历史中，不要重复移植。

## 交付判定

交接时没有签收完整替换。以 [最终验收缺证表](docs/handoff/notes/final-acceptance.md) 和 [OpenSpec 11.1–11.5](openspec/changes/reorganize-dataflow-architecture/tasks.md#11-完整兼容验收与交付) 为准。每次接手先记录提交和实际二进制散列；同一提交的结果才能更新对应验收项。旧评审、私有树的独立结果和设计推演只帮助选下一步，不得累加成通过。
