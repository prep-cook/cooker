# 通道 L2ffix

范围：`/var/tmp/cnx-L2ffix` @ `4419730`，承接 L2f 独立审查 3 项（`/var/tmp/review-L2f-findings.md`）。基线 `546ca49d`，规则见 `design.md` §11/§16、`verification.md` §1.4/D1–D3。

- [x] 保存并核查前任的 13 个未提交文件、测试与消融副本；`retained-flow.log`：10/10 通过。
- [x] 核查执行任务真正开始前的凭据复核、结果选择、请求配置引用与 finalizer 协作。
- [x] 各 hunk 定向消融：凭据失效（failover、pool、派发前）、请求选择/重试/冷却、prefix/registry 以及发布后旧请求响应头（A1–A15 均使回归失败）。
- [x] `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`、全工作区、依赖检查、release `slice_route` 复跑通过。
- [x] 在 `integration-obligations.md` 登记三个不变量。

实现位置：`flow.rs`/`flow_tests.rs`（一次请求快照、选择/派发与回归）；`runtime/{credential_store,config_publication}.rs`（凭据修订与 registry）；`ck-data-control/src/select.rs`（请求本身的 routing）；`ck-quota/src/upstream.rs`（结果使用请求 cooling policy）。无依赖变更。所有测试及探针用 `/var/tmp/netless timeout … taskset -c 0-3 cargo … --locked --offline`，`CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/var/tmp/L2ffix-target TMPDIR=/dev/shm`，仅本机 mock。消融只改 `/var/tmp/L2ffix-abl`。

## 实现与基线对照

- `ck-server::flow::{serve,Run::current,Run::attempts}`：入口已有/保留一次 `request_snapshot()`；body 读完用同一个配置和同一个 `(credential_epoch, credentials)` 构造初始 registry 与路由。`current` 比较 live epoch，变化才在请求的 registry 下重建候选；每次选取时检查 pending OAuth grant（同基线 `runtime/state.rs::select_ranked` 的 `grant_blocks`）。重试等待也从 live 候选计算，但用请求自己的 retry 策略。不会重读当前配置替换一个已准入请求的模型或前缀。
- `Run::{models,attempt}`、`Finalizer::run`：每次实际调用 provider 前（包括 pool 中已列出的下一个 model）做一次 live `CredentialStore::can_dispatch`，同时核对存在、revision、disabled、grant 阻塞及拒绝的 token 指纹。该检查是派发的边界，不把 store guard 带入网络 future，也不取消已经开始的尝试。落选的第一发不占 attempt、不写结果或扣费、不排除同 ID 新修订，可重新选择；pool 若已有结果则保留前一次失败/跳过，不冒充新的一发。已派发走原有的 `DataControl::complete` 和 settlement gate（D1–D3）。转发响应头也用请求快照，符合基线 `inference/dispatch/attempt.rs::sent`。
- `runtime::credential_store::{epoch_snapshot,can_dispatch}`：前者在同一把 read lock 下取集合与 epoch，后者在 read lock 下复核 revision 和可用性。`runtime::config_publication::{registry,registry_for}`：registry 按请求版本与该集合建造；现有缓存仍按 config Arc、store epoch、catalog 和 capability 代数区分。旧配置或旧 credential epoch 不能覆盖已安装的缓存。
- `ck-data-control::select::{Routed::selection,Selector::pick,Selector::retry_wait,Selector::record,session_result}`：`Selection` 接收请求自己的 `Routing`；`Routed` 将其配置保存到最终结果。选择优先级/排除、strategy、重试和结果的 affinity TTL/cooling 读取这份 routing。`DataControl::{new,configure}` 共用 `select::cooling_rules`；新配置仍按基线重置公共轮转、亲和和 LCP 表，保留共享冷却及基线 live `affinity_off`（`scheduler.rs:833–856`；不会重新开启旧请求的亲和，按规格 load-balancer 仍粘性）。`ck-quota::Upstream::apply` 接收尝试的规则；`set_rules` 仍提供恢复磁盘冷却时的已安装规则，不改 quota record。
- 测试侧：更新 `Selection`、`Routed`、`Upstream::apply` 的已有测试调用点。回环 mock 用 `Notify` 将 A 的响应关在测试控制点之后，不依赖慢读碰巧比凭据变更慢。只有单元测试编译的 `DispatchGate` 确定性重现“选择已完成，provider 任务未开始”的窗口；生产不含该 hook。`a_pick_reselects_when_the_credential_rotates_before_dispatch` 把 `max-retry-credentials` 固定为 1，断言实际只发出新 token 的一发。

## 单项消融

每次只修改 `/var/tmp/L2ffix-abl` 的一处，运行该处回归后恢复文件。脚本 `/var/tmp/L2ffix-work/ablate.py`，汇总 `ablation.log`，每项原始输出 `abl-A<n>.log`。命令是 `CARGO_TARGET_DIR=/var/tmp/L2ffix-abl-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm /var/tmp/netless timeout 2100 python3 /var/tmp/L2ffix-work/ablate.py`，每个子测试命令为 `timeout 300 taskset -c 0-3 cargo test -p … --lib --locked --offline -- <filter>`；A14/A15 以同一脚本带两个 ID、外层 600s 单跑。

| ID | 只植入这一处错误 | 失败的用例或断言 |
| --- | --- | --- |
| A1 | 不刷新运行请求的候选 epoch | `a_failover_never_sends_to_a_credential_changed_during_the_attempt`：派发复核阻止旧凭据、但失去一次正确的重选，客户端 15s 读超时（用例失败，非外层命令超时） |
| A2 | 去掉 provider 开始前的 live 复核 | `a_pick_reselects_when_the_credential_rotates_before_dispatch`、`a_pool_stops_sending_on_a_credential_changed_during_its_attempt` |
| A3 | 只检查 revision，跳过 token/revocation 判断 | `a_pool_stops_sending_on_a_credential_changed_during_its_attempt` 的同 revision 拒绝分支 |
| A4 | 未派发仍计入 `max-retry-credentials` | `a_pick_reselects_when_the_credential_rotates_before_dispatch` |
| A5 | 未派发仍排除同 ID | `a_pick_reselects_when_the_credential_rotates_before_dispatch` |
| A6 | 选择使用已安装的 routing | `a_request_selects_under_its_own_routing`、`a_request_keeps_its_strategy`、`affinity_pick_and_result_use_the_requests_ttl` |
| A7 | retry wait 改用已安装的 routing | `the_retry_wait_reads_the_requests_routing` |
| A8 | 结果冷却改用已安装的规则 | `a_result_cools_under_its_own_routing` |
| A9 | 结果刷新绑定的 TTL 使用已安装值 | `affinity_pick_and_result_use_the_requests_ttl` |
| A10 | 去除基线的 live 关闭亲和开关 | `turning_affinity_off_stops_bindings_of_running_requests` |
| A11 | body 完成后重新调用无参 `registry()` | `a_publication_changing_the_prefix_mapping_leaves_the_running_request_on_its_registry` |
| A12 | 旧配置视图无条件写 registry cache | `an_earlier_views_registry_leaves_the_installed_cache`（同配置重复请求不再共享 Arc） |
| A13 | 响应头过滤重新读取当前配置 | `a_publication_changing_header_passthrough_leaves_the_request_on_its_snapshot` |
| A14 | HTTP flow 选取用已安装 routing（A6 的 HTTP 探针单跑） | `a_publication_changing_the_routing_leaves_the_running_request_on_its_own` |
| A15 | 同配置的旧凭据 epoch 可覆盖 live cache | `an_earlier_views_registry_leaves_the_installed_cache`（同 config Arc、旧 credential epoch） |

## 运行结果

命令环境：`CARGO_TARGET_DIR=/var/tmp/L2ffix-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm`；`cargo fmt` 以 `taskset -c 0-3` 运行；其余 cargo 检查/测试命令外包 `/var/tmp/netless timeout <900–1800s> taskset -c 0-3`，release 热跑限时 300s。

- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`、`sh tools/check-crate-deps.sh`：通过。
- `cargo test --workspace --locked --offline`：2169 通过、0 失败、7 忽略（81 个测试汇总）。见 `workspace-final.log`；覆盖 D1–D3、删 control key 仍按旧记录结算、余额耗尽的 failover 以及未初始化 ref 拒绝。
- `cargo test --release -p cooker --test slice_route --locked --offline`：3 次各 41/41（含 `fallback_after_a_failed_attempt_exhausts_the_balance`、`storage_fault_after_admission_lets_the_fallback_finish`）；日志 `release-1.log` 至 `release-3.log`。
- `git diff --check`，index 未暂存；`Cargo.lock` 未变。没有真实上游、没有 commit；独立复审还没运行。

边界：这是当前 Chat 引擎的修复，未来入口需承接 `integration-obligations.md` 的三项。测试覆盖 live token 拒绝、轮换、删除、禁用；尚未在最终 HTTP 入口端到端验证真实 OAuth grant/refresh 的状态转换（仍由后续接线的本机 mock 覆盖）。
