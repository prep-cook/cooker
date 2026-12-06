# 流池迁移与性能验收前置（10.3–10.4）

来源：`prep-cook/cooker` 的 `546ca49d`（含 `03459f7d`，PR #174）；核对对象：`cooker-next` 的 `a2d63ef`。此次补齐 `bench/stream-gate.sh`，不改流池或性能门槛。

| 范围 | 源码核对 |
| --- | --- |
| `crates/ck-stream/` | 37 个已跟踪路径，无缺失或新增。Rust 实现和测试逐文件去掉迁移用来源注释后与 `546ca49d` 字节相同；`Cargo.toml` 另外去掉了仓库、主页和打包排除的继承设置，依赖未变。`FRAME_BYTES` 为 16,384。 |
| `bench/stream/` | 9 个已跟踪路径，无缺失或新增。除来源注释外，只有 standalone lockfile 的 `ck-stream` 工作区包版本从 `0.4.1` 变为 `0.0.0`。不改 workload、阈值或外部依赖。 |
| `bench/stream-gate.sh` | 复用 `546ca49d` 的可执行文件，Git blob `9b07a4cc830d2bc532fe956e068c0bafcaa54b71`。 |

`bash -n bench/stream-gate.sh` 通过。`/var/tmp/netless timeout 45 python3 -I bench/stream/gate.py --self-test` 通过：植入的 heap 回退被报告，失败与缺失的证据被拒绝。组合树运行过原流池测试；未在此工作中运行完整流池门禁或性能测量。不能据此勾选 10.3 或 10.4。

## 成品测量

- 固定 `546ca49d` 与成品 SHA；分别用同一 `rustc -vV`、发布模式、`--locked --offline --manifest-path bench/stream/Cargo.toml` 和独立 `CARGO_TARGET_DIR` 预编译。检查 `provenance.json` 的帧尺寸、编译参数、绑定 CPU、tmpfs 和主机负载。采用专用空闲主机时段，不与编译、测试或其他测量并发。
- 给每棵树准备私有且有至少 8 GiB 可用空间的 tmpfs 目录和不同的外部证据目录。使用 `tools/netless.sh taskset -c <同一 CPU 集合> bash bench/stream-gate.sh "${TMPFS}" "${OUT}"`；基线仓库没有工具时可用成品工具的绝对路径。实际门禁需要 user/mount namespace 支持和可用的 `mount`，包括真实 ENOSPC 行。若前置条件不满足，记录为不能验收，不能替换路径或调高额度来凑通过。
- 依照 `docs/INTERNAL-STREAM.md` §9.3 和 `docs/OPEN-QUESTIONS.md` 的决定 80–82：在同一主机和 CPU 集合，把两棵树的 `ck-stream-bench pool ROW DIRECTORY` 逐行交错测量，轮换先后顺序、每样本独立进程和私有目录；沿用 gate 的样本数、热身、指标、有效性校验。为 A/A 与 A/B 保留原始数据、IQR、配对中位数、RSS/tmpfs 与环境。heap 对照只报告。对照基线是已经含 #174 的 pool，不能把旧并发 wall 例外当成接受新回退。另在同一成品上按 `docs/BENCHMARKS.md` 用 mock 复跑 `bench/run.sh`、`bench/messages.sh`、`bench/latency.sh`；模块门禁不过渡为整机性能结论。

Gate 补齐提交可与流池实现单独回退；本次不改池布局、发布、冷页回收、保留预算或后台任务。
