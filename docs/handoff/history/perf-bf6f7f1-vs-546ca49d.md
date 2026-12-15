# 性能对照：合并候选 bf6f7f1 vs 基线 546ca49d（2026-11-27）

诊断性质：Claude Messages 路径 soak，非最终性能门禁（11.3/10.4 仍需在完整版本复测全部矩阵）。

## 方法
- bench/messages.sh（沿用既有 harness，未改负载）：N=160、C=4、payload 100–500KB、SETTLE=30s；8 轮交错（baseline/candidate 各 1 warm + 3 测量）。
- 同机绑核隔离：server 4–7、load 8–11，realtime 编译在 0–3 互不占核；loopback-only netless。
- 输入二进制 sha256 固定在 run 目录 host.txt；候选 release 构建自 LOCAL_ARTIFACTS/cnx-replacement @ bf6f7f1。
- 结果：LOCAL_ARTIFACTS/cnx-perf-bf6f7f1/run.l3Ahyc/results.jsonl

## 结论（3 轮中位数，分布紧致不重叠）
| 指标 | 基线 | 候选 | 比值 |
|---|---|---|---|
| ttfb p50 | 22.05ms | 21.87ms | 0.992（持平偏好） |
| total p50 | 339.46ms | 339.47ms | 1.000 |
| rps | 11.70 | 11.72 | 1.002 |
| CPU 时间 | 4.42s | 4.66s | +5.4% |
| settled RSS | 149.9MB | 158.9MB | +6.0%（+9MB） |
| idle RSS | 21.5MB | 23.3MB | +8.2%（+1.8MB） |
| HWM | 159.8MB | 166.3MB | +4.0% |

## 判读
1. **延迟/吞吐在合并候选上完全持平**——早期诊断版的 TTFB +4.7% 已消失。新架构不是固有性能回退，继续在其上迁移功能是安全的（存在性风险退役）。
2. heap-trim 缺失假设证伪：候选已迁移等价机制（crates/ck-server/src/net/heap_trim.rs，比基线更积极），并已接线 cooker main。
3. 剩余差异：CPU +5.4%、settled RSS +9MB。shmem（mmap 池）两边完全一致 118272KB，anon 差仅 +0.7MB；smaps 单次快照因基线进程提前退出而不可靠，未再深挖。判定为普通优化项而非地基问题，记入 10.4/11.3 验收项，不阻塞功能迁移。
4. --local-model 仅基线需要（目录拉取禁用）；候选无此 flag，harness 已按侧区分。
