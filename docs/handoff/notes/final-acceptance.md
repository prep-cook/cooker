# 最终同树验收缺证表

工作基座：`8ef3705729e9e943270fc79c7328e7b75c185fe0`，不是最终候选。开始验收时另封一个源码树，绑定固定 Rust 基线 `546ca49dec5697ec84f8fb75015c2fafbc4574fc`、候选、实际执行文件、夹具、命令、原始退出值和每一项结论。历史分树回归只用于选择夹具。依据：`openspec/changes/reorganize-dataflow-architecture/tasks.md:85–89`、`design.md:500–519` 和 `acceptance.md`。本表不勾选任务或提高覆盖率。

| 验收 | 实际入口、缺证 | 前置、负责人、下一个可裁决检查 |
| --- | --- | --- |
| 11.1 规格场景 | 七文件共有 55 场景：现有能力 10、流 9、观测 5、准入 12、目录 5、继续 6、路由 8。88 个行为条目与 55 个场景分列。旧断言审计仍 27/299；定点结果不增加覆盖。 | 验收负责人按 `specs/*/spec.md` 每项场景绑定真正触及该断言的已登记测试名、夹具和结果。先从 `acceptance.md:39–186` 区分已有入口、无有效测试、尚需设计裁决。新行为按风险先红后绿，高风险逐 hunk 消融；最终执行和忽略处理绑定同一候选。 |
| 11.1 Count → RESP | `POST /v1/messages/count_tokens` 文件型 Kimi 同一次实际执行的拒绝和既有 Neutral 尚不能凭最终记录认定归属。`flow.rs:2362–2372` Count 证明仍受 `count_snapshot` 约束；`:1466–1500` 原决策进入原 lease 的 `complete` 或 `note` 时没有 Count 字段。`crates/cooker/tests/slice_route/count_rejection.rs:33–46,121–132` 是原加载器和最终结果对照，不是所有者测试。 | 负责人是 Count 独立设计审查方；等待原预审恢复条件，不自动重派或换模型。只裁决：观测关闭时，实际执行的已证拒绝与原 `Selected::Neutral` 能否交给真正处理尝试的 lease，且不改准入、重试、结算或记录语法。先完成 #6 同树证据，再验授权 RESP 实收、重连不回放、计费与订阅独立。 |
| 11.2 双版工作流 | 按 §14 保留两版真实支持组合：provider、文本/原生协议、媒体/继续、帐号/路由、管理调用方、运维。R4 和 Gemini 显式参数只作定点正对照；覆盖没有扩展到压力、全部协议或全部调用方。 | 双版夹具负责人使用两个真实二进制和私有 ZFS、同一合成输入与证明充分的 mock，关联两版断言及允许差异。先判定 Devin 原加载器是否接纳合成凭据、管理现有接口是否暴露已认证低权限主体；不把注入状态或缺认证当正控。不为虚构状态加接口。前台断开、后台 `/cancel`、生产者在途撤销和 Realtime 会话结束分列。 |
| 11.3 完整门禁 | 已采用树 `tools/check-rust-size.py` 254 项、退出 1。`Dockerfile:102–124` 的 `check` 把尺寸排在 Clippy 前，因此尺寸红灯不能算 Clippy 通过。还缺完整 backend（含 media-relay、doctest、忽略项）、dashboard/API、requirements、依赖/notice/idle/alloc 和有效的同机配对。 | 构建负责人准备可承载全量的隔离执行机；先明确 gate runner 的输入来源。该封存清单没有 `harness/`、`.github/`、`REQUIREMENTS.md` 或基线 `bench/{run,messages,latency}.sh`，有 `bench/stream-gate.sh`；Dockerfile 有 `dashboard/check/test/runtime`，没有 `requirements/perf/test-report` 同名 stage。已核同样缺口在 `4a54073` 私有集成和 `c4f3fa0` 检查点的相关目录，不是本批删掉的。优先核对既有外部 harness 收据和治理源码：确定哪些需随候选配套、哪些用固定基线外部运行器；不能拿旧 Go 目标复制顶替 Rust 行为。批准且封树后跑实际存在的阶段；独立本地测试可用 `cargo test --workspace --locked --offline -j2 --features ck-server/media-relay`，不等同正式镜像门禁。压力与性能须同时满足资源、非饱和和相同构建/夹具条件。 |
| 11.4 运行与联合恢复 | `docs/BACKUP-RESTORE.md:38–85` 写的是停机后独立复制 SQLite 与配额、校验再恢复，不保证在途复制；历史定点不覆盖最终树保存中断或所有损坏情况。恢复步骤必须区分正常重启、可启动的旧完整副本、损坏副本拒绝和未完成保存拒绝/回退。 | 运行负责人先核对现有 `crates/cooker/tests/slice_chat.rs:418–454` 重启/崩溃测试、`slice_route/management_http.rs:76,222` 配置和扣款测试、历史联合恢复收据。用一个真实 release CLI、私有 ZFS、无真实凭据或上游，确认两个冷副本完整性、恢复后端口与用量、损坏/未完成不接流及不修改原件。最终更新 README、架构、备份恢复说明和变更片段。 |

已核对两套外部资产：早期 `92aa8bc4` 试验只变更真实 CLI 测试辅助文件 `crates/cooker/tests/slice_chat/service.rs`，不是交付 `harness/` 的依据。固定 Rust 基线含驱动，`harness/run:16,22–23` 则固定 Go 参考并编译 Go 与现有 Rust harness，不能原样当 Rust→Rust 验收；`bench/messages.sh:49,78–81` 分别编译本地驱动、启动实际选定二进制，适合先核对可复用参数和原有预算。以上仅做静态核对，未调用驱动。

**11.4 局部实测（已采用树，不是最终验收）：** [恢复演练的 19 条脱敏事件](../evidence/recovery.json) 来自私有 ZFS 上重新链接的 release CLI。完整恢复仅凭独立 SQLite 与额度副本，原路径不可用，余额/修订为 93/2；下一次受控调用后为 82/3。两次真实请求各一 mock 命中，均正常退出。损坏 SQLite 由 CLI 退出 1 拒绝、无监听或 mock 命中、坏副本未改；缺件和校验失败由恢复流程在复制/启动前拦下，不归于 CLI。原件和验证副本哈希不变。这次未注入运行中的保存中断，不证明 Docker。

先做可独立的 gate 资产归属核对与恢复夹具定界，不再循环做无关定点。Count 停在既有裁决条件；镜像按用户要求仍暂停，须原定可信 Linux Buildx 与无源码 OCI 预检获准后恢复。完成 11.1–11.4 才提交 11.5 独立终审及负责人验收。检查点上传、发布和生产切换各自独立。
