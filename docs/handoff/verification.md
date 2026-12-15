# 验证入口与交接时的结果

下列命令面向仓库根目录。交接不是发布。区分三个问题：源码是否同一份、这个命令是否运行过、运行是否足以证明目标行为。

## 从干净检出开始

使用 Linux、Git、Python 3、项目声明的 Rust 工具链及 rustfmt。构建依赖版本和原生工具见 [Dockerfile](../../Dockerfile)，Rust 版本下限与发布参数见 [Cargo.toml](../../Cargo.toml)。OpenSpec CLI 只用于校验。若没有离线依赖，先按项目锁文件单独准备缓存。不要为了通过检查去掉 `--locked` 或 `--offline`。

```sh
git rev-parse HEAD HEAD:crates HEAD:ui HEAD:Cargo.lock HEAD:Dockerfile
git show 546ca49dec5697ec84f8fb75015c2fafbc4574fc:docs/EXECUTION-CONTRACT.md
cargo metadata --no-deps --format-version 1 --locked --offline >/dev/null
cargo fmt --all --check
python3 -I -m unittest discover -s tools -p 'test_*.py'
openspec validate reorganize-dataflow-architecture --strict
```

上面各项独立判定。另运行 `bash tools/check-crate-deps.sh` 检查工作区依赖方向；它需要 Cargo 的离线依赖源。`python3 -I tools/check-rust-size.py` 是原尺寸门禁，当前预期退出 1。仓库内 `tools/rust-size-ratchet.txt` 是历史上限，不是新增白名单。按文件和符号逐键对照，不以总数下降掩盖新增或增长。

还原交接产品快照，检查以下 Git 对象，不以开发者机器上的目录名判断版本。平台若将整个 PR 压成一个提交，这些内容标识仍适用，除非产品文件又变了。

| `git rev-parse` 参数 | 交接时 Git 对象 |
| --- | --- |
| `HEAD:crates` | `94ba9de588ca5301f98fc663f2b2db0bef8a8e65` |
| `HEAD:ui` | `b47a914b17e29d8bf9970fcaba916819081c4af8` |
| `HEAD:Cargo.lock` | `9f7ce86a8ec06529d2b1e7da67cdcb3a2b7d2c8c` |
| `HEAD:Dockerfile` | `4f22390bacae45511c018b3dfc500214eb7241fd` |

## 交接核对

交接打包时从 Git 索引导出干净的 2,019 个文件，逐项核对内容和可执行位。OpenSpec 严格校验、Cargo 工作区元数据、格式和依赖方向检查通过。工具自测 22 项通过。隔离执行 `request_id::tests::` 7 项通过、0 失败、0 忽略，另有 38 项未选；包括真实 `u64` 回绕和小域跳过占用值。没有验证保留响应查询与观测在回绕时的组合行为。尺寸检查仍退出 1，与下方清单逐键一致。

## 运行有行为断言的测试

先准备正常用户的私有 HOME、TMPDIR、XDG 目录、缓存和一次性数据库。使用非特权、仅回环的 Linux 隔离环境。`tools/netless.sh` 只做网络隔离，需要用户命名空间和 `ip`；不能代替隔离数据和存储挂载。运行服务测试前预先构建 UI：使用与 Dockerfile 相同的 Node 和锁文件，在 `ui/` 运行 `npm ci --no-audit --no-fund`，再运行 `npm run check`。确认 `ui/dist` 来自这次构建，不提交生成文件。

以下为独立入口，按任务选择。使用新的临时目录和 mock，核对实际选中的测试名。部分 HTTP 用例需要真实磁盘语义。特别是观测需要独占的 `/data/observations`、受保护的父目录和可持久同步的本地文件系统，不能建在临时内存盘。历史实测用私有 ZFS。`ck-stream` 的内存页与预触页检查另需 tmpfs，沿用 Dockerfile 的运行环境。

```sh
# 验请求号，别把它和缓存编号混用。
bash tools/netless.sh cargo test --offline --locked -j2 -p ck-data-control --lib request_id::tests::

# 验三组执行器；不需要真实供应商账户。
bash tools/netless.sh cargo test --offline --locked -j2 -p ck-provider --lib -- antigravity::tests:: gemini::tests:: vertex::tests::

# 验 deferred Chat 执行器及实际 Cooker CLI。
bash tools/netless.sh cargo test --offline --locked -j2 -p ck-translate --test exec_xai_deferred
bash tools/netless.sh cargo test --offline --locked -j2 -p cooker --features ck-server/media-relay --test slice_route deferred_chat::

# 验 Gemini、图像和媒体入口。
bash tools/netless.sh cargo test --offline --locked -j2 -p ck-translate --test gemini_codec --test exec_gemini --test images_codec --test exec_media
```

## 已证范围

| 产品快照 / 试验 | 实测结果 | 不代表什么 |
| --- | --- | --- |
| `ccd418b7` 对应 `eed431dd` | Gemini 87 + 22、图像 12、媒体 8，前后各 129 项；原尺寸 264 降到 261。 | 显式 Gemini 参数的两版出站并不相同。 |
| `ce3d07bb` 对应 `d426dd9e` | 执行器 5、真实 CLI 4，前后各 9 项；`finish_body` 93 行变 75 行。provider codec 目录不再有该类违规，全仓 260。 | 没有验证观测全链或压力计费。 |
| `8b03868a` 对应 `8ef37057` | Antigravity 13、Gemini 13、Vertex 9，前后各 35 项，零失败忽略；另外 693 项未选择。原 9 个夹具引用的内容、三项历史尺寸限制不变。见 [测试对应表](evidence/google-tests.tsv)。 | 仅这三组。其他树的通过项不得计入本树。 |
| `8ef37057` 的 release CLI | 新编译链接，`cargo build --release --locked --offline -j2 -p cooker --features ck-server/media-relay` 退出 0。见下方联合恢复。 | 不是可交付镜像，没有运行生产流量。 |

`8ef37057` 的原尺寸结果是 [133 个文件和 121 个函数](evidence/size.tsv)：`ck-provider` 150、`ck-server` 72、`cooker` 12、`ck-config` 5、`ck-data-control` 5、`ck-quota` 5、`ck-model-catalog` 4、`ck-stream` 1。`ck-translate`、`ck-utils` 无该次报告键。先按同一组回归能覆盖的职责划分批次。测试路径移动须用实际测试名映射、夹具目标哈希和断言对照，保留所有权、取消、错误传播和 drop 顺序。第一次 `Mock.addr` 私有字段编译失败，改用已有 `addr()`；不要放宽字段可见性来绕过编译。

## 联合恢复的正控与反例

[脱敏事件](evidence/recovery.json) 绑定实际 release CLI 的 SHA-256 `2ffaf1ff485197c792567177b9224276e8dbaf6290488aeb9df4974a722a5fdd`，不是其他构建的预期哈希。参照 [备份恢复手册](../BACKUP-RESTORE.md) 在隔离环境复现：

1. 用合成控制记录 `demo` 和回环 Chat mock，从全新库初始化 100。仅在新库执行初始化。第一条成功报告用量 7，干净关停后余额与修订为 93/2。
2. 停机复制独立的 SQLite 和额度文件。检查 SQLite 完整性、文件权限及两份校验值。恢复到新目录，确保原路径不可用且无 YAML、认证缓存或旧 SQLite 工作区。鉴权模型列表 200，未鉴权 401。第二条真实请求报告 11，只命中 mock 一次。正常关停，余额与修订为 82/3。
3. 只让另一份独立的测试副本含损坏 SQLite。CLI 退出 1，未监听、未转发、未重写该副本。缺少额度文件和校验值不符的两组副本在恢复流程复制前即被拒绝，**没有启动 CLI**。原件和已校验备份保持不变。
4. 尚需在确实有保存运行时发起关闭、注入保存中断、验证恢复至最后完整版本或拒绝服务。还需区分重命名前失败与重命名后目录同步失败。不能拿静态坏文件替代中断。

## 最终同树门禁

在同一提交和资源足够的主机执行。保留原始退出状态、命令、构建与测试可执行文件哈希、干净环境和按目标计数的报告。`--ignored` 必须逐项核对其专用前置，不批量跳过或在普通开发机强行运行。

```sh
bash tools/netless.sh cargo test --workspace --locked --offline -j2 --features ck-server/media-relay
bash tools/netless.sh cargo clippy --workspace --all-targets --locked --offline -j2 --features ck-server/media-relay -- -D warnings
```

- `ui/` 的 `npm run check` 与实际浏览器操作分开验。保留鉴权、同源、安全存储、可访问性和真实页面截图，不用错误边界充数。依赖与许可证按 Dockerfile 的 `notices` 阶段核验，需相应离线输入和 `cargo-about 0.9.3`。
- [Dockerfile](../../Dockerfile) 有 `dashboard`、`notices`、`check`、`test`、`build`、`runtime`。`check` 在运行 Clippy 之前会先跑尺寸检查。**镜像暂停**。旧版的 `.github/`、`harness/`、`REQUIREMENTS.md`、部分 `bench/` 以及 `requirements`、`perf`、`test-report` 同名构建阶段尚未配套迁入。要恢复等效门禁，不要把缺少工作流解释为 CI 通过。
- `git show 546ca49d:harness/run` 指向 Go 参考。要比较的是固定 Rust 与新版两个 CLI，不能照搬。参考 [已有流存储门禁](../../bench/stream/README.md)、`git show 546ca49d:bench/messages.sh` 和 `git show 546ca49d:docs/BENCHMARKS.md`。用各自私有库、相同回环场景和真实 mock 命中记录，分别核对客户端、出站、用量、恢复与关闭。
- 旧的 C32 非流式 Chat 测过 501,640 个有效响应，吞吐高 3.54%–4.70%，p99 高 2.03%–2.33%，没有 TTFB。流式 Chat 的 180,029 个有效响应中，基线 CPU 达 90.16%，该轮不作计时结论。旧 C32 Messages 也有宿主压力不合格的轮次。C4 Messages 的稳定 RSS 偏高约 10 MiB，未完成归因。
- 历史压力正控为两版各 128 条 Messages，mock 各报 5,882,912 tokens，新版重开时为 194,117,088；单独耗尽对照 429 且没有新 mock 命中。最终仍要按原预算测总扣费、滞留和持久化，不把单场景数字当放行依据。
