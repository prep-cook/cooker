# 验证记录

每项任务勾选前在此记录实际执行的命令、结果和未验证范围。

## 1.1 工作区、项目名与最终计划审查（2026-11-18）

- 路径与项目名：xz-dev 于 2026-11-18 选定 `/home/xz/Code/ai/cooker-next`，包与二进制沿用 `cooker`，crate 沿用 `ck-` 前缀；版本控制为本地 git、暂无远端；OpenSpec 根整体迁入并把旧工程链接改为固定 SHA 引用。
- 不覆盖旧工程：创建前 `test ! -e /home/xz/Code/ai/cooker-next` 通过；变更目录从旧工程未跟踪位置 `mv` 迁出，旧工程已跟踪的 9 个 `openspec/` 文件未改动（`git -C /home/xz/Code/ai/cooker ls-files openspec | wc -l` 为 9，`git status --short openspec` 为空）。
- 最终 High 风险计划审查：独立审查者 gpt-6.1-sol（与撰写者不同模型族，服务端模型 ID 已核对）对 proposal、design、7 份规格和 56 项任务给出 READY，无阻断项。它核对了 12 项 owner 要求的覆盖、PR #174/基线更新的一致性（`03459f7d` 为 `51de2d14` 之上的单父 squash，`FRAME_BYTES` 由 50,000 改为 16,384，决定 80–82 与计划一致）及 High 风险证明安排。未运行构建、测试或基准，未做任务 1.2 的完整能力清点。
- 审查给出的开工前提：1.2 须冻结不早于 `546ca49d` 的来源 SHA 并重核引用；额度模块英文名、配额 JSON 文件名与测量参数、provider 默认值来源可在对应切片前确定；迁移 OpenSpec 根时保留或改指旧工程引用（已改为 `51de2d14` 永久链接）。
- 部署与发布：本计划及其审查均未授权，仍按 `AGENTS.md` Rule priority 另行批准。
- `openspec validate reorganize-dataflow-architecture --strict`：通过（新根 `/home/xz/Code/ai/cooker-next`）。

## 1.2 验收清单、来源基线与引用重核（2026-11-18）

产物：[acceptance.md](acceptance.md)。只读核查，未运行构建、测试或基准。

- 来源基线：`git -C /var/tmp/cooker-baseline-546ca49d rev-parse HEAD` 为 `546ca49dec5697ec84f8fb75015c2fafbc4574fc`；`git merge-base --is-ancestor 03459f7d HEAD` 成立；`git diff --stat 51de2d14 HEAD` 为 84 个文件，只来自 `03459f7d` 与 `546ca49d`。
- AI-gateway：本地克隆中 `git cat-file -t 8fa23434…` 为 commit；`build.ts`、`package.json` 存在；`tests/` 下 23 个文件；`#core`/`#core-worker` 指向子模块 `12791ec1`，其 `src/metadata-core.ts`、`src/metadata-worker.ts` 存在；`git diff 8fa23434 HEAD -- services/routing/model-catalog` 与对 `origin/main` 的 diff 均为空。
- 引用重核：design.md 全部 file:line 引用 22 处（§1、§2、§14、References），对每个文件运行 `git diff --numstat 51de2d14 HEAD -- <path>` 并在 `546ca49d` 定位相同代码。结果：`ck-stream/src/lib.rs:21` 改为 `:24` 且值为 16,384；`ck-translate/src/codec/mod.rs:342-391` 移至 `346-395`；`docs/INTERNAL-STREAM.md` 有改动；`resume.rs#L178` 所在函数相邻行改用 `egress_reader`；其余未变。
- 验收清单：88 行，11 个族（§14 的 10 族加 PR #174 的 13 行）。84 行有在 `546ca49d` 实际存在的命名回归；§14 点名的测试与 fixture 全部存在（`ls crates/*/tests`、`grep -rn "fn <name>"` 逐项确认）。
- 缺口 6 项，均写明负责任务与先失败的特征化测试义务：G1 Anthropic/Gemini 内联媒体跨帧 flush（2.2）、G2 metrics 入口未找到（9.6）、G3 对比度/键盘可访问性无自动检查（9.5）、G4 浏览器端到端不在 CI（9.5）、G5 真实镜像场景为手动步骤（9.6）、G6 [High] 本地 tokenizer 移除边界待决（4.7）。
- 唯一移除项：`tiktoken-rs` 只在 `ck-exec/src/tokenizer.rs` 使用；本地计数涉及 `tokenizer.rs`、`codex_tokens.rs`、`tokens.rs` 的 `count`、`count_chat_tokens`、xAI `count_input_tokens` 与 `Counted::Local` 的 6 个产生者。须保留 `tokens.rs` 的 `first_party`、上游 count 与 `local_count_refused`。待决 E1：非 Claude 上游 `message_start` 的本地 `input_tokens` 估算（`gemini_stream.rs:278-305`）。
- 未验证：测试是否在 `546ca49d` 通过、消融时是否失败；`tiktoken-rs` 传递依赖的其他使用者；`specs/existing-feature-compatibility/spec.md:9` 仍写 `51de2d14` 基线。

## 1.3 Cargo workspace 骨架（2026-11-18）

- 路径与名称：`/home/xz/Code/ai/cooker-next`，唯一成员 `crates/cooker`（包与二进制 `cooker`）。按 design §4，不为尚未迁入代码的 `ck-*` 模块建空 crate。二进制只解析 `--help`/`--version`，其余情况输出“no functionality has migrated yet”并以退出码 1 结束；不宣称任何功能迁移完成。
- 自 `546ca49d` 沿用：workspace 的 resolver 3、edition 2024、`AGPL-3.0-or-later`、`rust-version = "1.88"`、`publish = false` 和 release profile（thin LTO、`codegen-units = 1`、strip）。`clap` 及其 21 个依赖的版本取自旧 `Cargo.lock`，由 cargo 离线裁剪为 22 个包（clap 4.6.7）。以下文件逐字节复制，`cmp` 均相同：`rustfmt.toml`、`clippy.toml`、`LICENSE`、`LICENSE-MIT`、`NOTICE`、`crates/cooker/LICENSE`、`about.toml`、`tools/third-party-notices.py`。
- 未沿用（迁入相应代码时恢复）：version 改为 `0.0.0`，避免骨架被读作 0.4.1 的功能；不保留 repository/homepage，新工程暂无远端；旧 workspace 依赖、`[patch.crates-io]` gjson、memchr/blowfish 测试 profile、`.config/nextest.toml` 只服务未迁入的代码。旧工程没有 rust-toolchain 文件，工具链只由 Dockerfile 的 `rust:1.99.0-bookworm` digest 固定，这里同样不加。
- Dockerfile：保留 base（同一 rust digest、uid 1000 builder）、fetch、source、check（fmt、clippy `-D warnings`）、test（`--network=none`）、build 和 runtime（同一 debian digest、uid/gid 10001、`/data`）。dashboard、requirements、perf、harness 阶段以及 cargo-nextest、cargo-about、actionlint 暂不包含，文件头注释写明原因。runtime 也不再安装 ca-certificates、不建 `/run/cooker-runtime`，因为骨架既无 TLS 也无流存储。
- 命令（`CARGO_TARGET_DIR=/var/tmp/task13-target CARGO_BUILD_JOBS=3 taskset -c 0-3`，本机 rustc 1.100.0）：
  - `cargo metadata --format-version 1 --offline --locked`：成员仅 `cooker`，共 22 个包；没有位于 workspace 外的 path 包，也没有 registry 以外的来源。
  - `cargo build --locked --offline`、`cargo build --release --locked --offline`：通过；release 二进制 662,344 字节。`cooker --version` 输出 `cooker 0.0.0`，退出码 0；无参数运行退出码 1。
  - `cargo fmt --all --check`：通过。`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：通过。
  - `cargo test --workspace --locked --offline`：1 passed（`command_line_definition_is_valid`，即 clap 定义自检）。
  - `rg -n 'path\s*=' --glob Cargo.toml .`：无匹配；在 `openspec/` 以外 `rg 'Code/ai/cooker[^-]|cooker-baseline'` 也无匹配。没有指向旧工作区的永久 path dependency。
- 父会话补充的 Docker 验证（podman 6.2.0/buildah，`taskset -c 0-3`，拉取固定 digest 的基础镜像并从 crates.io 获取依赖，未访问任何 AI 上游）：`podman build --format docker --target check`、`--target test`、`--target runtime --build-arg BUILD_JOBS=3` 均退出 0，即在固定的 rust 1.99.0 镜像内 fmt、clippy `-D warnings` 与 `cargo test`（1 passed，`--network=none`）通过；runtime 镜像 78.7 MB，`cooker --version` 输出 `cooker 0.0.0`，无参数运行退出码 1，`id` 为 uid/gid 10001。未用 Docker BuildKit 本身构建。
- 未验证：
  - `THIRD-PARTY-NOTICES` 未生成：本机没有 cargo-about，`tools/third-party-notices.py` 还需要尚未迁入的 `ui/` 依赖，因此 runtime 镜像暂不附带该文件。该脚本只做过 Python 语法解析。骨架未发布，发布前必须补齐 clap 等依赖的许可证声明。

## 1.2 与 1.3 独立审查（2026-11-18）

- 审查者 gpt-6.1-sol（与撰写者不同模型族，服务端模型 ID 已核对），范围 `32c4186..244caa9`。
- 1.2：FIX FIRST，一项 Medium。E1 把 ck-translate 的四个 `token_count` 渲染钩子与本地估算归为一类；钩子只格式化已给定的计数，上游 countTokens 依赖它们。已按要求把钩子移入 §5.2 必须保留，E1 收窄为 `gemini_stream.rs:305` 的估算及其调用方，并写入审查的 usage 追踪结论与未验证的回退路径。另修正两处 Low 引用：L4 删去与刷新无关的 `exec_anthropic:536`、`exec_glm:117`，M5 改为 `stream_media:752` 的 deferred chat 用例。审查抽查了十个功能族的 16 行和 11 项存储/跨 crate 回归，核对了引用重核、基线与 AI-gateway 固定版本；tokenizer 移除后孤立的依赖为 `tiktoken-rs 0.7.0`、`bstr 1.13.1`、`fancy-regex 0.13.0`、`rustc-hash 1.1.0`、`bit-set 0.5.3`、`bit-vec 0.6.3`。
- 1.3：READY TO CHECK OFF。八个复制文件与基线逐字节相同；metadata 一个成员、22 个包、无外部 path 包；主机及 rust 1.99.0 镜像内（禁网）fmt、clippy、test 通过；Docker check/test/runtime 目标成功。保留限制：`THIRD-PARTY-NOTICES` 未生成，发布或分发镜像前必须解决。
- E1 是否移除仍待 owner 决定（任务 4.7 前），不阻塞 1.2。

## 1.4 轨道 A：先失败的端到端用例（2026-11-18）

- 产物：`crates/cooker/tests/slice_chat.rs`（19 个用例）及其辅助模块 `crates/cooker/tests/slice_chat/{http,mock,service}.rs`；人工运行用的 `tools/mock-openai.py`（只用 Python 标准库，只监听 127.0.0.1）；示例配置 `docs/examples/slice-1.yaml`（§4 的形状，绝对路径 `/var/tmp/cooker-slice1/data`）。各文件不超过 600 行、函数不超过 80 行（最长为 mock 的 `serve`，62 行）。
- 用例只通过子进程 `cooker` 与 HTTP 观察行为，不引用尚未存在的 crate 的类型；mock 上游用标准库实现 HTTP/1.1，沿用 `ck-server/tests/openai_compat_routes.rs@546ca49d` 的写法：记录路径、`Authorization` 与 body，按脚本应答，可让多个请求会合、在某个事件前等待放行、在不写终止 chunk 时结束以模拟连接中断。
- dev 依赖只加 `serde_json = "1"`；离线锁定后新增的 7 个包（`serde_json 1.0.154`、`serde`/`serde_core`/`serde_derive 1.0.229`、`itoa 1.0.18`、`memchr 2.8.3`、`zmij 1.0.23`）版本均与 `546ca49d` 的 `Cargo.lock` 相同（`itoa` 用 `cargo update --precise` 退回到 1.0.18）。
- 用例固定的可观察约定（来自计划 §3、§4、§6；汇合步骤须按此实现或在审查中修改用例）：
  - `cooker --config <path>` 启动服务；`cooker quota init --config <path> --ref <ref> --tokens <n>` 在服务未运行时建立记录，允许 0。
  - `quota.json` 形如 `{"format":1,"revision":N,"records":{"demo":{"remaining":R}}}`；`quota init` 写修订 1，每次结算修订加 1，后台保存写最新修订。
  - 每请求一行日志，含 `key=value` 字段 `request_id`、`ref`、`route`、`target`、`charged`、`live_revision`、`saved_revision`，无 usage 时含 `unreported`；拒绝的请求也写一行。
  - 拒绝沿用 OpenAI 错误信封：429 `insufficient_quota`、503 `quota_storage_unavailable`、403 `quota_not_initialized`（用例断言 `error.code` 与非空 `error.message`，不断言 `error.type`）；401 保持旧的 `authentication_error`、原文本（`Invalid API key`/`Missing API key`）与 `code: null`。
  - 已准入但 body 非法（`{`）得到本地 400 且不扣减；用例以此探测准入状态而不产生扣减。
  - 测试接缝 `COOKER_TEST_SAVE_GATE`：该路径的文件存在时，额度 writer 不开始新的保存（正在进行的保存照常完成）。用于“保存被阻塞”的用例。
- 命令（`CARGO_TARGET_DIR=/var/tmp/sliceA-target CARGO_BUILD_JOBS=2 taskset -c 0-3`，`TMPDIR=/var/tmp/sliceA-tmp`）：
  - `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：通过（只有 1.3 已有的 `workspace.package.categories` 未使用警告）。
  - `cargo test -p cooker --test slice_chat --locked --offline`：编译通过，`0 passed; 19 failed`，退出码 101。19 个用例都在第一步 `cooker quota init` 失败：`` `cooker quota init` failed with exit status: 2: error: unexpected argument 'quota' found ``。骨架没有 `quota` 子命令也不接受 `--config`，这正是预期的失败原因：用例在任何 HTTP 交互之前就因缺少切片功能而失败，不是因为测试本身出错。
  - 失败的用例：`stream_reaches_client_then_debits_reported_total`、`client_without_usage_opt_in_gets_no_usage_chunk_but_is_charged`、`client_with_usage_opt_in_gets_the_usage_chunk`、`non_stream_uses_a_buffered_upstream_and_debits_usage`、`refusal_does_not_wait_for_the_body`、`client_disconnect_still_settles_once`、`zero_balance_is_refused_without_upstream_call`、`invalid_key_and_uninitialized_record_are_refused`、`legacy_key_keeps_original_admission`、`missing_usage_charges_zero_and_is_marked`、`overspend_reaches_zero_then_refuses`、`upstream_failure_is_not_charged_or_retried`、`usage_before_truncation_is_charged_once`、`response_does_not_wait_for_a_blocked_save`、`save_failure_pauses_admission_until_recovered`、`restart_restores_saved_balance`、`crash_before_persistence_restores_the_last_saved_balance`、`shutdown_waits_for_the_running_save`、`secrets_stay_out_of_logs`。
  - 辅助代码自检（临时测试文件，运行后删除，不入库）：mock 的流式（含 usage chunk 与 `[DONE]`）、非流式 JSON、无终止 chunk 的截断、500 应答、两个请求会合，以及 `post_incomplete` 对等待 body 的服务器在 3 s 后报错，全部按预期，`1 passed`。
  - `tools/mock-openai.py`：`py_compile` 通过；用 curl 实测流式返回两个内容 chunk、usage chunk（5/2/7）与 `data: [DONE]`，非流式返回带同样 usage 的 JSON，stderr 记录路径、鉴权头与 body。`docs/examples/slice-1.yaml` 由 PyYAML 解析通过。
- 与计划 §5.1 的出入：
  - 计划写“每个用例启动一个进程内组装的服务”；按本轨道要求改为子进程，进程内类型尚不存在。崩溃用例本就需要子进程。
  - `client_disconnect_still_settles_once` 不能经 HTTP 直接看到 `RequestId` 占用集合与 `Store` 计数。用例改为断言：恰好一次扣减（修订为 2、余额 93）、恰好一行 `charged=7` 日志，且之后 SIGTERM 能正常退出（守卫已释放，没有在途工作拖住关闭）。占用与租约计数的直接断言须在汇合时以进程内单元测试补上。
  - `save_failure_pauses_admission_until_recovered` 与 `refusal_does_not_wait_for_the_body` 的保存故障靠把额度目录改为 0500；以特权身份运行时目录权限不生效，辅助代码会让用例明确失败而不是跳过。
  - `usage_before_truncation_is_charged_once` 的“重置连接”用不写终止 chunk 后关闭连接模拟；标准库不能设置 `SO_LINGER` 发送 RST。
- 未验证：用例在真正的切片实现上是否通过（待汇合）；`COOKER_TEST_SAVE_GATE` 接缝如何进入发布构建（是否只在测试 feature 下生效）由汇合步骤与轨道 B 决定。

## 1.4 轨道 B：ck-utils 与 ck-quota（2026-11-18）

产物：`crates/ck-utils`（`src/lib.rs` 305 行、`src/tests.rs` 162 行）与 `crates/ck-quota`（`src/lib.rs` 437 行、`tests/quota.rs` 463 行），workspace 依赖新增 `libc`、`serde`、`serde_json`、`tempfile`、`tokio`、`uuid`，版本与 `546ca49d` 的 `Cargo.lock` 相同（libc 0.2.191、serde 1.0.229、serde_json 1.0.154、tempfile 3.27.0、tokio 1.54.1、uuid 1.26.1）。任务 1.4 及 4.1–4.3 均未勾选。

- 边界：ck-quota 只依赖 serde 与 tokio，定义 `Store`（`load`/`save`，阻塞调用）与 `Clock` 接缝；ck-utils 只依赖 libc、serde、serde_json、uuid。两者互不依赖，由组装层用 `ck_utils::JsonFile` 实现 `ck_quota::Store`（design §4）。
- ck-utils 来源：`JsonFile::save` 按 `546ca49d` `crates/ck-server/src/store/config_store/published.rs` 的 `install` 顺序（私有临时文件 → `sync_all` → 同目录 rename → 目录 sync，失败删除临时文件）；`private_dir`、`private_file`、`owned` 复制自同一文件；锁的打开、`try_lock`、`unlock` 复制自 `crates/ck-exec/src/codex_siwc_bind.rs`，并加上 `published.rs` `ownership` 的 owner 检查与 `O_NOFOLLOW`。测试注入点改写自 `published.rs` 的 `installation_effects` 阶段；符号链接用例沿用 `credential_store.rs` `save_replaces_fifo_symlink_without_reading_target` 的思路。
- ck-quota 为新代码，按 design §7–§8：余额按记录引用存于内存；准入顺序为保存故障 → 记录未初始化 → 余额为 0；每个 `Scope` 只结算一次，累计快照只取最后一个；扣减量取 total，否则输入 + 输出，否则 `Unreported` 扣 0；`saturating_sub` 饱和到 0；余额实际改变时 `live_revision` 加一并唤醒唯一 writer；writer 在 `spawn_blocking` 中保存完整镜像，同一时刻只有一个保存，成功只推进 `saved_revision`；失败进入故障并暂停准入，按 1、2、4、8、16、30、30 s 退避重试；`Writer::shutdown` 取消等待中的重试、等待正在运行的保存并做最后一次保存，仍未持久时返回 `Unsaved`；`start` 加载失败或格式不是 1 时返回错误；`initialize` 供离线 `quota init` 使用，已有记录返回 `AlreadyExists`，加载失败时不覆盖文件。
- 先失败：先写只有签名、函数体为 `unimplemented!()` 的 API 与全部测试。命令 `CARGO_TARGET_DIR=/var/tmp/sliceB-target CARGO_BUILD_JOBS=2 TMPDIR=/var/tmp/sliceB-tmp taskset -c 0-3 cargo test -p ck-utils --offline --locked`：`0 passed; 9 failed`；`cargo test -p ck-quota --offline`：`0 passed; 19 failed`，均因调用到 `unimplemented!()` 而 panic。
- 实现后：`cargo test -p ck-utils -p ck-quota --offline --locked` 为 9 passed 与 19 passed；同一命令重复 20 次无失败；`cargo test --workspace --offline --locked` 通过（另含 cooker 的 1 个用例）；`cargo fmt --all --check` 通过；`cargo clippy -p ck-utils -p ck-quota --all-targets --offline --locked -- -D warnings` 通过。本机 rustc 1.100.0，未在 rust 1.99.0 镜像内运行。
- ck-utils 用例（9）：缺文件返回 `None` 与往返；目录 0700、文件与锁 0600；保存顺序为 Write、SyncFile、Rename、SyncDirectory；四个阶段各自注入失败都返回错误且不留临时文件（rename 前保留旧内容）；连续 5 次保存锁文件 inode 不变、目标 inode 每次改变；第二个持有者得到 `ResourceBusy`/`AlreadyOwned`，第一个释放后可取得；无法解码为 `InvalidData`；符号链接目标被替换而不跟随、且从不读取；符号链接目录被拒绝。
- ck-quota 用例（19）：扣减量规则；缺失 usage 扣 0 且为 `Unreported`；同一 scope 二次结算返回 `AlreadySettled`；累计 4、7 只扣 7；余额 5 时两个已准入请求报告 8 与 3 后余额为 0、随后拒绝 `Exhausted`；16 个线程各结算 1000 次（余额 20,000 得 4,000，余额 10,000 停在 0）；未初始化记录拒绝；后台保存推进 `saved_revision`；保存被屏障阻塞时准入与结算不等待；较旧保存完成不恢复内存（10 → 7 → 4，最终保存为 4）；保存期间 5 次扣减合并为一次后续保存（共 2 次保存）；2000 次扣减中同时运行的保存最多 1 个；保存失败时新准入为 `StorageUnavailable`（不是余额不足）、已准入请求仍结算、恢复后保存包含全部扣减并重新开放；退避 1–30 s 不真实睡眠；永不唤醒的时钟下关闭不被等待中的重试阻塞并返回 `Unsaved`；关闭等待被阻塞的保存并保存最新镜像；加载返回 `InvalidData`/`PermissionDenied` 或未知格式时启动失败；正常关闭后重启恢复余额与修订；`initialize` 建立一次、拒绝重复、加载失败时不写入。
- 消融（脚本 `/var/tmp/sliceB-ablate.py`，每项只改一处，运行列出的测试后恢复，结束时 `cmp` 确认源文件与备份一致）：

| 项 | 回退的 hunk | 失败的测试 |
| --- | --- | --- |
| 4 | `saturating_sub` 改为普通减法 | `admitted_requests_overspend_to_zero_then_admission_refuses`、`concurrent_settlement_loses_no_update_and_never_underflows` |
| 5 | 删除 scope 已结算标记检查 | `a_scope_settles_once` |
| 7 | total 与输入、输出相加 | `the_charge_is_the_total_else_input_plus_output_else_unreported` |
| 9 | 旧保存完成时把内存与 `live_revision` 设回该镜像 | `an_older_save_finishing_never_restores_memory` |
| 10a | 删除临时文件 `sync_all` | `tests::save_syncs_the_file_then_renames_then_syncs_the_directory` |
| 10b | 删除目录 sync | `tests::save_syncs_the_file_then_renames_then_syncs_the_directory` |
| 11a | 加载失败当作没有文件 | `an_image_that_does_not_load_never_starts_as_fresh_or_full` |
| 11b | 接受未知格式 | `an_image_that_does_not_load_never_starts_as_fresh_or_full` |

- 与计划的差异：只报告输入或只报告输出时，按已报告部分之和扣减（计划只写了两者都报告的情况），因为这仍是上游报告的用量，扣 0 会少计；ck-utils 只实现 Unix，其他平台取锁返回 `Unsupported`，不在无锁情况下保存（workspace 只构建 Linux）；临时文件用 `create_new`，因为每个名字都是新的 uuid；第 4 项中“普通减”在 debug 构建中溢出 panic，release 构建会回绕，两者都被同一测试发现。
- 未验证：ck-quota 与真实目录中的 ck-utils 组合、子进程崩溃与重启（§5.1 的 `crash_before_persistence_restores_the_last_saved_balance`）、准入在读 body 之前、关闭顺序中的 `TaskTracker`，均属汇合步骤；消融第 1–3、6、8、12–17 项不在本轨道。
- 独立审查（gpt-6.1-sol，对 fc427a0）：FIX FIRST，两项 Medium，修复如下（未提交）。修复后 ck-utils 11 个用例、ck-quota 22 个用例，debug 与 release 均通过；`cargo fmt --all --check` 与 `cargo clippy -p ck-utils -p ck-quota --all-targets -- -D warnings`（debug、release）通过；`git diff Cargo.lock` 为空（equivalent 1.0.2、errno 0.3.14、mio 1.2.3、rustix 1.1.5、smallvec 1.16.2，与 `546ca49d` 相同）。workspace 中 `cooker --test slice_chat` 的 19 个失败是轨道 A 的先失败用例（030fa75），不修复前后结果相同。
  - 修订号溢出（M1）：`State::restore` 接受任意 `u64` 修订号，`settle` 与 `initialize` 不检查地加一；修订号为 `u64::MAX` 时 debug 在余额改变后 panic，release 回绕为 0，writer 认为无待保存，`shutdown()` 返回 `Ok(())`，文件仍是旧余额。处理：修订号先用 `checked_add` 算出，再改余额与 scope 已结算标记；没有下一个修订号时什么都不改，`settle` 返回新的 `SettleError::RevisionExhausted`（原 `AlreadySettled` 变为 `SettleError::AlreadySettled`），配额进入不被保存清除的存储故障，新准入为 `StorageUnavailable`，`shutdown` 返回 `Unsaved`；`live == u64::MAX` 时准入直接拒绝，不让请求产生无法记录的扣减；`initialize` 在插入记录前 `checked_add`，没有下一个修订号时返回错误且不保存。未选择“加载时拒绝 `u64::MAX` 镜像”，因为从 `MAX-1` 起扣一次后运行中仍会到达 `MAX`，运行时检查无论如何都需要；拒绝加载还会让已保存的有效余额无法启动。
  - FIFO 阻塞加载（M2）：`load` 以只读打开后才检查 `is_file()`，名为 `quota.json` 的 FIFO 会让 `open(2)` 永久等待写者。处理：以 `O_NOFOLLOW | O_NONBLOCK` 打开，在已打开的描述符上检查普通文件、属主与权限（新增 `private`：无组与其他用户权限位，保存总是创建 0600），之后才读取；不做路径预检查。
  - 先失败（新用例在修复前；日志 `/var/tmp/sliceB-fix-failfirst-{debug,release,utils}.txt`）：
    - ck-quota debug：`19 passed; 3 failed`。`a_saved_revision_at_the_limit_admits_nothing` 在 quota.rs:469 失败（修订号 `u64::MAX` 时仍准入）；`initialize_never_wraps_the_revision` 在 lib.rs:351 溢出 panic；`the_last_revision_is_used_and_a_further_debit_is_refused_before_any_change` 在 lib.rs:392 溢出 panic（余额已改变之后）。
    - ck-quota release：同样 3 个失败，分别在 quota.rs:469、quota.rs:499（`initialize` 回绕后保存了修订号 0）、quota.rs:487（结算回绕后返回 `Ok`）。
    - ck-utils：`9 passed; 2 failed`。`a_fifo_in_place_of_the_file_is_refused_without_blocking` 在 5 s 时限后以 `load must not block on a FIFO: Timeout` 失败（加载在线程中运行，失败不会挂住测试套件）；`a_file_readable_by_others_is_refused` 在 tests.rs:155 失败（0644 文件被读取）。
  - 消融（`ONLY=R,F python3 /var/tmp/sliceB-ablate.py`，日志 `/var/tmp/sliceB-ablation-fixes.txt`；每项只改一处，结束时 `cmp` 确认源文件已恢复）：

| 项 | 回退的 hunk | 失败的测试 |
| --- | --- | --- |
| R1 | `settle` 用 `wrapping_add` 代替 `checked_add` | `the_last_revision_is_used_and_a_further_debit_is_refused_before_any_change` |
| R2 | 准入不检查 `live == u64::MAX` | `a_saved_revision_at_the_limit_admits_nothing` |
| R3 | `initialize` 用 `wrapping_add` | `initialize_never_wraps_the_revision` |
| R4 | `shutdown` 不报告被拒绝的扣减（去掉 `exhausted`） | `the_last_revision_is_used_and_a_further_debit_is_refused_before_any_change` |
| F1 | `load` 去掉 `O_NONBLOCK` | `tests::a_fifo_in_place_of_the_file_is_refused_without_blocking` |
| F2 | `load` 不检查权限位 | `tests::a_file_readable_by_others_is_refused` |

  - 原有消融 4、5、7、9、10a、10b、11a、11b 已按新的 `settle` 结构更新 hunk 后重跑，全部仍被发现（`/var/tmp/sliceB-ablation2.txt`）。

## 1.4 轨道 C：ck-stream 与 ck-provider 复用（2026-11-18）

命令均为 `CARGO_TARGET_DIR=/var/tmp/sliceC-target CARGO_BUILD_JOBS=3 taskset -c 0-3`，本机 rustc 1.100.0，worktree `/var/tmp/cnx-C`（分支 `slice1-C`）。

### ck-stream（§8 第 2 步）

- 来源：`546ca49d` 的 `crates/ck-stream` 全部（38 个文件、8,538 行）与 `bench/stream`（`Cargo.toml`、`Cargo.lock`、`README.md`、`gate.py`、`src/` 5 个文件）整体复制。每个 `.rs`、`.py`、`.md` 与 `Cargo.toml` 首行加一行注释写明来源路径；函数体未改。
- 清单调整：`crates/ck-stream/Cargo.toml` 删去 `repository`、`homepage`、`exclude` 三个 workspace 继承项（新 workspace 未定义）。根 `Cargo.toml` 的 `workspace.dependencies` 增加 `ck-stream`（path）、`libc = "0.2"`、`tokio = { version = "1.53", features = ["full"] }`，版本要求与旧工程相同。`Cargo.lock` 由旧 lock 离线裁剪为 48 个包，版本全部沿用（tokio 1.54.1、clap 4.6.7 等）。`bench/stream/Cargo.lock` 只把 path 包 `ck-stream` 的版本由 0.4.1 改为 0.0.0（`cargo update -p ck-stream --offline`），其余不变。
- `TMPDIR=/dev/shm cargo test -p ck-stream --locked --offline`：125 passed，0 failed，6 ignored（4 项需要私有 8 MiB tmpfs 的 ENOSPC/预取拒绝用例、2 项默认忽略，与旧工程相同）。
- `bench/stream`：`TMPDIR=/dev/shm cargo test --release --locked --offline` 3 passed；`python3 -I gate.py --self-test` 通过。
- `cargo fmt --all --check` 通过；`cargo clippy -p ck-stream --all-targets --locked --offline -- -D warnings` 通过。

### ck-provider：Chat codec（§8 第 3 步）

- 来源：`546ca49d` 的 `crates/ck-translate/src/codec/` 整体复制（core + `chat/`），去掉 `live.rs` 与 `multipart.rs` 两个模块：它们在 codec 内只有 `mod.rs` 的声明，没有任何引用者，Chat 编译与测试不需要。`media`、`provenance`、`source` 等被 Chat 引用，保留。`crates/ck-translate/src/boundary.rs` 只保留 Chat 用到的 `enter`；其余 10 个函数（`mapped`、`failure`、`reported`、`end_request`、`string`、`is`、`chat_effort`、`member`、`object`、`original`、`named`）只服务 Anthropic/Responses/Gemini codec，留给任务 2.2 随这些 codec 迁入。每个复制文件首行注明来源路径，函数体未改。依赖：`ck-stream`、`base64 0.22`；测试依赖 `serde_json`、`uuid`。新增外部包版本与旧 lock 相同（`equivalent 1.0.2`、`itoa 1.0.18` 用 `cargo update --precise` 回到旧版本）。
- 文件内单元测试：`TMPDIR=/dev/shm cargo test -p ck-provider --lib --offline` 18 passed。
- `tests/chat_codec.rs` 及其 27 个 `semantic/*.rs`、`fixtures/pairs/claude-openai.json`：166 passed，0 failed。旧目标共 169 个测试；未迁入 3 个，因为它们构造其他协议的 codec：`openai_boundary::invalid_json_arguments_replay_unchanged_where_the_destination_takes_a_string`（Anthropic、Gemini、Responses 能力）、`openai_boundary::chat_destination_keeps_another_protocols_valid_options`（Anthropic ingress）、`request_controls::cache_breakpoints_reach_only_anthropic_and_normalized_mutations_win`（Anthropic egress）。`openai_boundary.rs` 的 `fence_raw` 去掉 Responses egress 分支，只用 Chat egress。三项归任务 2.2，随对应 codec 迁回。
- `tests/boundary_codec.rs`（json、sse、document、source、media 的核心边界用例）：24 passed，0 failed；去掉只声明不使用的 `multipart` 测试模块（其 3 个用例测试 multipart codec，归媒体路由任务 7.x）。
- `tests/request_fidelity.rs` 未迁入：13 个用例全部是跨协议转换（Anthropic、Gemini、Responses 之间，或 Chat 到 Gemini），没有 Chat 到 Chat 的用例；归任务 2.2。

### ck-provider：OpenAI-compatible 适配器、发送、producer、usage 快照（§8 第 7 步）

- 来源与裁剪（每个文件首行注明 `546ca49d` 来源；只删除编译器报告为未使用的整个函数、类型或方法，以及只服务这些项的测试；保留的函数体未改，例外见下）：
  - 发送：`ck-exec/src/proxy.rs`（Go `http.Client.Do` 语义的 `send`、`GoHeaders`、`default_client`、环境代理 `EnvProxy`）、`openai_compat_http.rs`（`send`、`read_error_body`）、`openai_compat_headers.rs`、`upstream.rs`（`transport_error`、`scope_for`）、`xai_url.rs`（发送前按 Go `net/url` 拒绝 URL，key 不会发往 url crate 与 Go 解析不同的主机）。依赖链随之复制：`ck-core` 的 `gostr.rs`、`gostr_tables.rs`、`config/go_url.rs`，`ck-wire` 的 `json.rs`、`json/splice.rs`（plan §2 的写字段函数）、`redact.rs`（含 `redact_scan.rs`、`redact_tests.rs`）。`proxy.rs` 删去按凭据选代理的 `Proxy`/`GoClients`/`Hooks`、`lines`、`send_scanned`、`send_routed` 与连接计时（`TimedBody`、`Counted`、`watch_connections`）；`exchange` 的 `timing` 参数在旧 OpenAI-compatible 路径上恒为 `None`，按“删除未用分支”去掉。`send_request_raw` 只有测试使用，标 `#[cfg(test)]`。
  - 适配器：`openai_compat.rs`（`USER_AGENT`、`MAX_LINE`、`scope_for`、`status_error`、`credentials`、`missing_base_url`、`endpoint`）、`openai_compat_payload.rs`（`set_str_if_different`、`set_bool_if_different`、`retry_after`）、`openai_compat_go.rs`（`parse_http_time`）、`openai_compat_exec.rs`。`openai_compat_exec.rs` 按 plan §8 第 7–8 步精简：`Relay::prepare` 只设上游模型名，`Relay::chat` 只在流式时强制 `stream_options.include_usage: true`；去掉 thinking 后缀、兼容改写、prompt cache key、payload rules、自定义头、usage 记录（`record_*`）与 Responses compact、Images、本地计数。`RelayCapability` 只接受 `Generate`。客户端自己的选择由新增的 `include_usage(&Document)`（来自 `ck-server/src/inference/streams/protocol.rs`）从原请求读，缺省 false；改写只作用于上传副本。非流式：`stream:false`、无 `stream_options`、`BodyMode::Buffered`（测试 `a_buffered_client_gets_a_buffered_upstream`）。
  - 契约类型：`types.rs` 精简自 `ck-exec/src/types.rs`：`Attempt` 去掉 `cfg`、`headers`、`resolved_model`，增加 `timeouts: UpstreamTimeouts`（结构与默认值复制自 `ck-core/src/config/upstream_timeouts.rs`）；`Request` 去掉 `Client` 与 `upstream_count`；`Execute` 只保留 `capability`、`execute`；`Credential` 只保留 `provider`、`attributes`。
  - producer：`pipeline.rs` 复制自 `ck-exec/src/pipeline.rs`，去掉 `start_turn`（WebSocket）与本地计数（`local_count`、`count_locally`、`LOCAL_COUNT`）；`start` 改读 `attempt.timeouts`，并直接调用 `executor.execute`（不再按 operation 分派 count/compact）。
  - usage 快照：`usage_snapshot.rs` 复制自 `ck-server/src/observability/usage_snapshot.rs`（`CanonicalUsage`、`Usage`、`observe`、`snapshot`、`read`），去掉 `prompt_prefix`/`write_sorted`（可观测性，sha2）与未用的 `dimension_member`。
  - 函数体的例外：`gostr` 去掉未用的 `go_upper`、`go_eq_fold`（其测试断言随之去掉 6 行，保留 `go_lower` 断言）；`xai_url::Encode` 去掉未构造的 `Path`、`UserPassword` 变体及其 match 分支；`json::SetError::Invalid` 的消息只有未迁入的 `try_set_*` 读，字段标 `#[allow(dead_code)]`；`splice` 测试去掉一条 `try_delete` 断言。
- 行数：ck-provider 非 codec 源码 22 个文件 9,064 行（含文件内测试），其中新写约 230 行（`types.rs` 的精简契约与 `openai_compat_exec.rs` 的精简部分、`OpenAICompatExecutor::new`/`client`）；集成测试 1,672 行，新写只有 `the_usage_snapshot_reads_the_relay_usage_whatever_the_client_opt_in`（约 60 行）。超出 plan 估计的 2,000–2,500 行，原因是 Go 语义发送的依赖链（`json` 2,286、`gostr_tables` 1,050、`redact` 三个文件 1,336、`proxy` 1,174、`go_url` 464、`xai_url` 574）。JSON 夹具 `tests/fixtures/proxy_go.json`、`go_url_string.json` 复制自 `ck-exec/tests/fixtures/`，JSON 无法加注释，来源记在这里。
- 依赖：`wreq 6.0.0-rc.31`（`socks`）、`url`、`http`、`bytes`、`futures-util`、`tokio`、`tokio-util`（io）、`async-compression`（tokio、gzip）、`chrono`（clock）、`memchr`、`ryu`、`serde`、`serde_json`、`tracing`；测试依赖 `axum 0.8.9`、`httpdate`、`uuid`。BoringSSL：本机有 cmake、clang 23、libclang、perl，wreq 与 boring 构建成功，未换客户端。`Cargo.lock` 194 个包，除本工作区的 `ck-stream`、`ck-provider`、`cooker`（0.0.0）外全部与 `546ca49d` 的 lock 同版本（26 个新解析的包用 `cargo update --precise` 回到旧版本，`utf_types` 随之移除）。
- 测试（§5.4 exec 侧）：
  - 文件内单元测试：lib 共 45 passed（codec 18；proxy 的 Go 重定向、超时、环境代理、header 规范化，go_url、xai_url、redact、json、gostr、payload `retry_after`、`parse_http_time`）。未迁入：`proxy` 的 `scanned_bodies_*`、`lines_follow_go_bufio_scanner`（`lines`/`send_scanned` 未迁）、`proxy_parsing_*`、`effective_proxy_precedence`、`go_clients_*`、`client_cache_is_bounded_lru`（按凭据代理与客户端缓存未迁）、`timed_requests_*`（计时未迁）；`upstream.rs` 4 个测试（解码与 `framed` 未迁）；`openai_compat_payload` 的 `max_tokens_rewrites_raw_values`、`claude_code_session_from_payload_user_id`（函数未迁）；`openai_compat_go` 的 `json_valid_*`、`trim_space_*`；`go_url` 的 `request_uri_follows_go`、`accepts_and_rejects_like_go`（用到未迁的 `request_uri`、`hostname`）；`json` 的 5 个测试（`try_set_*`、`try_delete`、`valid`、`GoValue` 未迁）；`xai_url_tests` 的 `string_follows_go`、`transport_must_agree_with_go_on_the_authority`（`string`、`same_authority` 未迁）。
  - `tests/pipeline`（旧 `ck-exec/tests/pipeline`）：18 passed。未迁入 `a_local_count_publishes_the_canonical_result`（本地计数）、`a_native_upstream_error_fails_the_attempt`（用 Responses ingress）；`a_cut_stream_ends_with_one_error_in_every_protocol` 只保留 Chat 一行，其余协议归任务 2.2。
  - `tests/exec_openai_compat.rs`（旧 `ck-exec/tests/exec_openai_compat.rs` 的 Chat 客户端用例，mock 上游驱动 Chat 流）：8 passed，含新增的 usage 快照与客户端 usage 选择用例。未迁入：`every_client_protocol_goes_out_as_chat_and_comes_back`、`a_responses_client_sees_its_tools_echoed`、`a_flat_allowed_tools_choice_goes_out_nested`（其他协议，2.2）、`a_count_is_local`、`compact_goes_to_the_native_compact`（操作未迁）、`configured_relay_rewrites_apply_to_the_upload`（兼容配置，6.1）、`a_redirect_location_never_reaches_the_failure_or_its_capture`（capture 属可观测性 3.3）。
  - `ck-exec/src/openai_compat_tests.rs`（`go_reference_scenarios`）未迁入：它驱动旧 `ExecRequest` 路径（`openai_compat.rs::chat_with`），场景依赖 thinking、兼容配置、payload rules 与 usage 日志，这些都不在本切片；其 Chat 发送行为由上面的 `exec_openai_compat` 用例覆盖。

### §9 C 行进度清单

- [x] ck-stream 整体复制与测试
- [x] ck-provider Chat codec 与 §5.4 codec 测试
- [x] 发送（wreq）
- [x] OpenAI-compatible 适配器
- [x] producer
- [x] usage 快照
- [x] §5.4 exec 侧测试（迁入与未迁入见上）
- [x] wreq/BoringSSL 构建检查
- 最终检查：`cargo fmt --all --check` 通过；`cargo clippy -p ck-stream -p ck-provider --all-targets --locked --offline -- -D warnings` 通过；`TMPDIR=/dev/shm cargo test -p ck-stream -p ck-provider --locked --offline` 386 passed、0 failed、6 ignored；`cargo build --workspace --locked --offline` 通过。未提交。

### 汇合步骤需要接的缝

- 构造：`ck_provider::openai_compat::OpenAICompatExecutor::new(ck_provider::proxy::default_client())`。
- 凭据：`ck_provider::types::Credential { provider: "openai-compatibility", attributes: {"base_url", "api_key"} }`，由 ck-config 的 `openai-compatibility` 条目映射；客户端 key 不进入它。
- attempt：`ck_provider::types::Attempt { credential, model（上游模型名）, store: &ck_stream::Store, identity（Direction::Response）, timeouts: UpstreamTimeouts }`；`requests.upstream-timeouts` 的解析留在 ck-config，由 ck-server 映射为 `UpstreamTimeouts`。
- fence：客户端请求用 `codec::chat::request::Ingress` + `codec::ClientCapability`，再 `pipeline::refence(&executor, &attempt, view)`，得到 `types::Request::new(validated)`（或 `Request::owned(Fenced)`）。
- 启动：`pipeline::start(&executor, &attempt, &mut request, &mut upload, store.create_dependent(&upload)?) -> Result<pipeline::Started, error::ExecError>`；`Started { status, headers, stream, producer: pipeline::Producer }`。`Err` 时响应流已 `UpstreamError`，由 ck-server 丢弃。
- 客户端 egress：`codec::chat::egress::Egress::new(.., include_usage, ..)`，`include_usage` 用 `openai_compat_exec::include_usage(client_view.document)` 从原客户端请求读。
- usage：`usage_snapshot::read(stream.allocator(), store.reader(id, 0)?) -> (Usage, ResponseFacts)`，`Usage::attempt() -> Option<&CanonicalUsage>`；ck-server `flow` 把它换成 ck-quota 的结算输入。
- 失败分类：`error::ExecError { status, scope: error::FailureScope, .. }`；ck-data-control 不依赖 ck-provider，由 ck-server 映射。
- 脱敏：`ck_provider::redact`（`url`、`urls_in`、`bytes`）已随 `xai_url` 迁入；plan §2 的 ck-server 行原计划另复制 ck-wire `redact`，汇合时应改为复用 `ck_provider::redact`，避免第二份。

## 1.4 轨道 D：ck-config、ck-data-control 与组装层（2026-11-18）

产物（未提交）：`crates/ck-config`（`src/lib.rs` 461 行、`src/yaml.rs` 119 行、`src/upstream_timeouts.rs` 127 行、`src/tests.rs` 370 行）、`crates/ck-data-control`（`src/lib.rs` 279 行、`src/request_id.rs` 267 行、`src/tests.rs` 316 行）、`crates/cooker` 组装层（新增 `src/lib.rs` 155 行、`src/tests.rs` 188 行、`tests/quota_cli.rs` 207 行，改写 `src/main.rs` 114 行与 `Cargo.toml`）。workspace 依赖新增 `anyhow = "1"`、`serde_yaml_ng = "0.10"`；`Cargo.lock` 新增 anyhow 1.0.104、serde_yaml_ng 0.10.0、unsafe-libyaml 0.2.11、ryu 1.0.23，均与 `546ca49d` 相同，没有其他版本变化。ck-quota 与 ck-utils 的代码与公共接口未改。不涉及 ck-stream、ck-provider 与 ck-server。任务 1.4 未勾选。

- 依赖边：ck-config 只依赖 anyhow、serde_yaml_ng；ck-data-control 只依赖 ck-config、ck-quota（不依赖 ck-provider、ck-stream）；cooker 依赖 ck-config、ck-data-control、ck-quota、ck-utils、clap、tokio、anyhow。ck-quota 与 ck-utils 仍互不依赖，由组装层的 `QuotaFile` 适配。
- ck-config 来源：`src/yaml.rs` 的 `expand_merges`、`untagged`、`lookup`、`go_string`、`string_or_empty`、`normalize_keys` 复制自 `546ca49d` `crates/ck-core/src/config.rs`，`go_int` 复制自 `crates/ck-core/src/config/schema.rs`，`parse_yaml` 只保留跳过 BOM 的部分；`server.host`/`server.port`/`access.api-keys` 的读取与 `max_request_body_bytes` 沿用 `Config::parse_as`；上游字段的修剪、无名条目记为 `openai-compatibility` 沿用 `config/credentials.rs` `openai_compat`，无 `alias` 时公开名等于 `name` 沿用 `registry/dynamic.rs` `compat_models`。`src/upstream_timeouts.rs` 的 `UpstreamTimeouts`（默认 600/300/3600 s）、`read` 与其测试复制自 `crates/ck-core/src/config/upstream_timeouts.rs`；`openai_compat_provider` 复制自 `config/credentials.rs`。每处复制都有来源注释。
- ck-config 行为：`Config::parse(text, config_dir)` 得到不可变视图（字段私有，只有读取方法；嵌套类型 `#[non_exhaustive]`，外部不能构造），组装层用 `Arc<Config>` 共享。只认 §4 的键，其他键报 `unsupported setting config.<path> (not part of the first slice)`；`access: null` 等非映射节报错；`config-version` 只接受 8。校验：`ref`/`key` 修剪后不能为空；`ref` 唯一；同一 key 值不能在 `control-keys` 内重复，也不能同时出现在 `api-keys` 与 `control-keys`；存在 `control-keys` 而缺 `quota.directory`（或为空）时报错，没有默认目录；相对目录按配置文件所在目录解析，结果不是绝对路径时报错；`openai-compatibility`、其 `keys` 与 `models` 都必须恰好一个条目，多于或少于一个时报错并指向后续任务；`base-url`、`api-key`、模型 `name` 不能为空。报错只写位置和 `ref`，不写 key 值；`Debug` 输出不含任何 key 值。`open_access()` 在两个列表都为空时为真，组装层启动时警告。`requests.upstream-timeouts.{header,idle,total}-seconds` 按旧规则读取（必须为正整数，缺省用默认值），`Config::upstream_timeouts()` 返回 ck-config 自己的 `UpstreamTimeouts`，与 ck-provider `types::UpstreamTimeouts` 字段相同，由 ck-server 逐字段映射（ck-config 不依赖 ck-provider）。`Upstream` 带 `provider`（`openai-compatible-<小写 name>`，无名为 `openai-compatibility`），`Upstream::credential_attributes()` 给出旧 `openai_compat` 合成的 `base_url`、`compat_name`、`provider_key`、`api_key`，可直接构造 ck-provider 的 `types::Credential { provider, attributes }`，其中没有客户端 key。
- ck-data-control：
  - `RequestIds`（新代码，task 3.1 子集）：u64 原子计数器，允许回绕；候选值在 `Mutex<HashSet<u64>>` 中插入成功才算取得占用，冲突取下一个；集合已满（`live >= capacity`）立即返回 `IdsExhausted`；搜索最多 `live + 1` 次（持锁时集合不变，计数器在一整圈内取值不重复，必有空位）。`RequestHold` 可克隆，最后一个持有者 drop 时归还。小整数域只在测试中通过私有构造函数注入。默认容量 `RequestIds::DEFAULT_CAPACITY = 65536`（计划未给数值）。
  - `DataControl`：`requires_key`/`resolve(&[u8]) -> Option<KeyRecord>`（`Open`、`Legacy`、`Control(ref)`）；`admit(KeyRecord)` 先取 `RequestId` 再做早期准入（design §6 的顺序），控制键记录经 `Quota::admit`，旧 key 与开放访问不查额度；拒绝为 `Refused::Busy(IdsExhausted)` 或 `Refused::Quota { request, reason }`，后者保留请求的占用，以便按请求 ID 写拒绝日志。`route(model)` 只认配置的 `alias`，完全相等才匹配，不按斜杠猜测；`Route::target()` 给出上游（含实际模型名 `model` 与凭据字段），`Route::timeouts()` 给出该 attempt 的期限。`attempt(RequestContext, Route) -> Attempt { request, number: 1, route, completion }`；`complete(Completion, Option<Usage>) -> Outcome` 只在内存中结算一次，不等待保存，返回 `record`、`charge`、`settlement`、`revisions` 与请求占用。结算顺序沿用 `dispatch/attempt.rs` `settle_spawn`：producer 结束 → 读 usage → 结算一次 → 释放。
- 组装层：`load_config(path)` 把路径转为绝对路径、读文件后交给 `Config::parse`；`QuotaFile` 用 `JsonFile::open(<quota.directory>, "quota.json")`（锁为 `quota.json.lock`）实现 `ck_quota::Store`，锁被占用时报 `quota directory <dir> is owned by another cooker process`；`COOKER_TEST_SAVE_GATE` 指向的文件存在时，`save` 每 10 ms 检查一次，文件删除后才开始写入。`quota_init(config, ref, tokens)` 要求 `ref` 在 `access.control-keys` 中，取同一把锁后调用 `ck_quota::initialize`。已有记录时拒绝，报 `quota record <ref> already exists …; top-up and reset are not available yet`，不改动文件；充值与重置属于 4.6。`assemble(config, gate)` 取锁、载入镜像（损坏或未知格式时拒绝）、启动 writer、构造 `DataControl`；没有 `quota.directory` 时使用不保存的空 store。`Assembly::shutdown()` 等待 writer，包括正在运行的保存，之后锁随 writer 任务结束而释放。CLI：`cooker [--config <path>]`（缺省 `config.yaml`，同旧入口）与 `cooker quota init --config <path> --ref <ref> --tokens <u64>`。在 ck-server 汇合之前，`cooker --config` 读配置、取锁、载入额度、关闭 writer，然后以 `serving is not assembled yet …` 非零退出，不监听端口。
- 命令（`CARGO_TARGET_DIR=/var/tmp/sliceD-target CARGO_BUILD_JOBS=2 taskset -c 0-3`，真实目录用例 `TMPDIR=/var/tmp/sliceD-tmp`，本机 rustc 1.100.0）：
  - `cargo fmt --all --check`：通过。`cargo clippy --offline --workspace --all-targets -- -D warnings`：通过（只有 1.3 已有的 `workspace.package.categories` 未使用警告）。
  - `cargo test --offline --locked --workspace --exclude cooker`：ck-config 20、ck-data-control 19、ck-quota 22、ck-utils 11 全部通过。`cargo test --offline -p cooker --lib --bins --test quota_cli`：组装层单元 9、main 2、`quota_cli` 7 全部通过。
  - `cargo test --offline -p cooker --test slice_chat`（日志 `/var/tmp/sliceD-e2e.log`）：`0 passed; 19 failed`，退出码 101。19 个用例都经 `service::running` 先执行 `quota init`（全部成功），再以 `--config` 启动；全部在 `slice_chat/service.rs:122` 失败：`cooker exited with exit status: 1 before listening: cooker: serving is not assembled yet: the HTTP boundary (ck-server) joins at convergence of task 1.4`。即配置加载、取锁、载入额度均已通过，失败只在服务监听这一步。e2e 用例未改。
- 用例：
  - ck-config（20）：示例配置得到完整视图；旧测试 `present_values_win_even_when_null_or_empty`、`client_keys_are_trimmed_and_deduplicated`、`null_or_scalar_parents_are_rejected` 按本切片的键改写；端口与 body 限制的读法；本切片之外的设置被拒绝；`ref` 为空或缺失；`key` 为空或条目不是映射；`ref` 重复；key 值在 `control-keys` 内重复；key 值跨两个列表重复（错误文本不含 key 值）；缺 `quota.directory`；相对目录的解析与相对 `config_dir` 被拒绝；上游、key、模型的个数恰好为 1；`base-url`/`api-key`/模型名为空；`alias` 缺省等于名称、名称修剪；`Debug` 不含 key 值；BOM 与 `<<` 合并；`upstream_timeouts_are_configurable_and_validated`（旧测试加两个形状检查）；上游的 `provider` 与凭据属性（大小写、已有前缀、无名、非 ASCII 名，属性中没有客户端 key）。
  - ck-data-control（19）：RequestId 7 个（递增与归还；4 值域回绕时跳过仍占用的值；全部占用时拒绝、释放后复用；容量小于值域时提前拒绝；最后一个持有者才归还；u64 从 `u64::MAX` 回绕到 0；8 个线程共 4000 次取号互不相同且全部归还）。编排 12 个：key 解析为记录；无列表时开放访问；余额为 0 时拒绝；未初始化记录拒绝；保存故障时暂停额度准入，旧 key 不受影响；拒绝期间保留请求 ID；ID 集合满时为 `Busy`；路由只认 alias；完成时按上报 total 扣减、只结算一次并归还 ID；缺失 usage 时扣 0 且为 `Unreported`；旧 key 不扣减；保存被阻塞时完成不等待（`live 2 / saved 1`），第二次准入按最新内存余额进行，放行后追上。
  - 组装层（9 + 2）：`quota.json` 往返，目录 0700、文件 0600、锁文件存在；第二个持有者被拒绝且错误中给出目录；保存门在文件删除前阻止写入；init 建立记录并拒绝重复；init 拒绝不在 `control-keys` 中的 ref；装配载入已保存余额，运行期间离线 init 被拒绝，关闭后可以 init；损坏文件时拒绝装配并保留原内容；无额度目录时可以装配；保存被阻塞时关闭不返回，放行后文件为最新修订（余额 93、修订 2）；CLI 定义与 e2e 的参数形状。
  - `quota_cli`（7，每条命令是独立的 `cooker` 子进程）：init 写出 `{"format":1,"revision":1,"records":{"demo":{"remaining":100}}}`，目录 0700、文件 0600，没有遗留临时文件，输出与文件中不含 key 值；重复 init 被拒绝且文件字节不变，另一个 ref 以修订 2 加入；截断的 JSON、`format: 2`、负余额三种文件，init 与 `--config` 都拒绝，且文件字节不变；测试进程持有 `quota.json` 锁时，init 与 `--config` 都报 `owned by another cooker process`，释放后 init 成功；相对 `quota.directory` 在工作目录为 `/` 时仍按配置文件目录解析；未知 ref、`--tokens -1`、缺 `quota.directory`、未知设置均被拒绝；有效配置下 `--config` 完成装配后释放锁并明确报告尚未服务。
- 消融（脚本 `/var/tmp/sliceD-ablate.py`，日志 `/var/tmp/sliceD-ablation.txt`；每项只改一处，运行列出的测试后恢复，结束时 `cmp` 确认三个源文件与备份一致）。§5.5 原本对应的 e2e 用例要到服务汇合后才能运行；本轨道的消融落在 ck-data-control 与组装层中真正承担该行为的 hunk 上，汇合后须用 e2e 用例再跑一遍：

| 项 | 回退的 hunk | 失败的测试 |
| --- | --- | --- |
| 1 | `admit` 把 `Refusal::Exhausted` 当作无额度放行 | `tests::admission_checks_the_balance` |
| 2 | `admit` 把 `Refusal::StorageUnavailable` 当作无额度放行 | `tests::a_storage_fault_pauses_quota_admission` |
| 3 | `admit` 把 `Refusal::NotInitialized` 当作无额度放行 | `tests::an_uninitialized_record_is_refused` |
| 6a | 缺失 usage 时记为上报 0 | `tests::missing_usage_charges_zero_and_is_unreported` |
| 6b | 缺失 usage 时扣 1 | `tests::missing_usage_charges_zero_and_is_unreported` |
| 8 | `complete` 结算后等待 `saved_revision` 追上 | `tests::completion_does_not_wait_for_a_blocked_save` |
| 12 | `Assembly::shutdown` 丢弃 writer 而不等待 | `tests::shutdown_waits_for_the_running_save`（cooker 组装层） |
| ID-a | 取号时不检查占用（插入结果被忽略） | `request_id::tests::wraparound_skips_values_still_held`、`request_id::tests::a_full_set_is_refused_until_a_release` |
| ID-b | 去掉集合已满的立即拒绝 | `request_id::tests::a_capacity_below_the_domain_is_refused_early` |

- 与计划的差异：
  - 旧 `access.api-keys` 列表内部的重复与空值仍按旧行为修剪去重，不报错（完全兼容）。计划“同一列表内”的重复拒绝只对 `control-keys` 生效；两个列表之间重复时报错。
  - `quota init` 拒绝不在 `access.control-keys` 中的 `ref`，避免拼写错误产生孤立记录（计划未写明）。
  - 旧 `parse_yaml` 中 yaml.v3 对超大整数、下划线、前导零与时间戳的读法未复制：本切片没有这类数值设置。未知设置的报错文本由旧的 `unknown setting` 改为 `unsupported setting … (not part of the first slice)`，说明这些设置属于后续任务，而不是拼写错误。
  - 上游必须恰好一个 key，且 `api-key` 不能为空；旧工程允许无 key 的条目，计划 §4 规定为一个上游 key。
  - `provider` 的小写化没有复制 Go 的 Unicode 表（`gostr_tables.rs` 在 ck-provider 中，ck-config 不能依赖它）：每个字符取 Rust 的单字符小写，多字符小写时保持原字符；对 ASCII 名称与 Go 相同，个别非 ASCII 字符（如 `İ`）可能不同。无名条目的 `compat_name` 记为 `openai-compatibility`，旧代码为空串。`requests.upstream-timeouts` 不是映射时报错，旧代码依赖 schema 检查。
  - 没有新增脱敏模块：ck-config 的报错和 `Debug` 只是不写入 key 值；请求日志脱敏使用 ck-provider 的 `redact`（汇合时接入）。
  - `COOKER_TEST_SAVE_GATE` 在发布构建中同样生效（只读取环境变量，不设 feature）；轨道 A 留给汇合决定，这里保持最简单的接缝，是否加 feature 由汇合审查决定。
  - 先失败：本轨道的测试与实现同时写成，没有单独记录一次先失败的运行；ck-data-control 与组装层中每个与额度相关的 hunk 都用上表的逐项消融证明测试能发现回退。§5.1 的 e2e 用例（轨道 A 先失败）现在越过 `quota init`，停在服务监听之前。
- 交给汇合的接缝（ck-server `flow` 须调用）：`cooker::load_config(&Path) -> anyhow::Result<Arc<Config>>`；`cooker::assemble(Arc<Config>, Option<PathBuf>) -> anyhow::Result<Assembly>`（`Assembly.control: Arc<DataControl>`，`Assembly::shutdown() -> Result<(), ck_quota::Unsaved>` 在停止准入、等待在途任务之后最后调用）；接入边界从候选头取值后调用 `DataControl::requires_key()` 与 `DataControl::resolve(&[u8]) -> Option<KeyRecord>`（`None` 时为旧的 401 `Invalid API key`），之后在读 body 之前调用 `DataControl::admit(KeyRecord) -> Result<RequestContext, Refused>`（`Refused::Quota.reason` 映射到 403/429/503，`Refused::Busy` 的状态码由汇合决定）；读 body 取 `model` 后调用 `DataControl::route(&str) -> Option<Route>`（`Route::public()`；`Route::target() -> &ck_config::Upstream`，由 `Upstream.provider` 与 `Upstream::credential_attributes()` 构造 `ck_provider::types::Credential`，`Upstream.model` 为上游模型名；`Route::timeouts() -> ck_config::UpstreamTimeouts` 映射为 `ck_provider::types::UpstreamTimeouts`）；`DataControl::attempt(RequestContext, Route) -> Attempt`，`Attempt.completion` 交给服务所有的 finalizer；finalizer 在 producer 结束、读完最后的 usage 后调用 `DataControl::complete(Completion, Option<ck_quota::Usage>) -> Outcome`（provider 的 `CanonicalUsage` 由 flow 转成 `ck_quota::Usage`），写日志（`Outcome.request.id()`、`record`、`charge`、`revisions`），释放 `Settled` 后 drop `Outcome` 归还请求 ID。
- 未验证：e2e 用例在真实服务上是否通过、§5.5 第 1–3、6、8、12 项对应的 e2e 消融、第 13–17 项（属 ck-server 与 ck-provider）、关闭顺序中的 `TaskTracker` 与 SIGTERM 处理、§6 人工运行，均属汇合步骤。
- 轨道 D 进度清单：
  - [x] ck-config：v8 子集解析、校验（每条规则有测试）、不可变视图、`requests.upstream-timeouts`、可映射到 ck-provider `Credential` 的上游字段。
  - [x] ck-data-control：`RequestId`（回绕、占用、满时拒绝、小值域测试）、请求与 attempt 上下文、固定路由、不透明完成令牌；不依赖 ck-provider、ck-stream。
  - [x] 组装层：`QuotaFile`（`quota.json` 与 `quota.json.lock`）、`quota init`（已有记录拒绝）、`--config` 加载与装配、真实目录的子进程测试。
  - [x] 运行轨道 A 的 e2e：19 个都越过 `quota init`，停在监听之前。
  - [x] §5.5 第 1–3、6、8、12 项在本轨道 hunk 上的消融，外加两项 RequestId 消融。
  - [x] fmt、clippy `-D warnings`、workspace 测试（不含需服务的 e2e）；`Cargo.lock` 与 `546ca49d` 版本一致。
  - [ ] 汇合（父任务）：rebase 到含 ck-stream/ck-provider 的 master（38a8acc）、ck-server 入口与 `flow`、`Refused::Busy` 的状态码、`COOKER_TEST_SAVE_GATE` 是否只在测试构建生效、e2e 通过并用 e2e 重做第 1–3、6、8、12 项消融、§6 人工运行。

## 1.4 收敛：ck-server 与端到端（2026-11-18 至 11-19）

收敛清单（每完成一项即更新）：

- [x] M1：`stream_reaches_client_then_debits_reported_total` 通过（只走流式最薄路径；新 crate `ck-server`：access、body、errors、flow、log；组装层 `cooker::serve`）
- [x] M2：手工运行（mock 上游、`cooker quota init`、curl 流式 Chat、quota.json 100→93、余额为 0 时 429、重启后余额不变）记录在本节（见下“M2 手工运行”）
- [x] M3：`slice_chat` 全部 19 个用例通过（加上 F1 新用例共 20 个；debug 连续 5 次 20 passed；release 17 passed、4 个依赖保存门的用例按 F2 忽略，另有 release 专用用例通过）
- [x] M4：消融——§5.5 第 13–17 项；第 1–3、6、8、12 项对端到端用例重做（第 12 项的 hunk 级消融被 Tokio 运行时退出时等待 blocking 任务掩盖，见下表）
- [x] M5：真实目录、子进程崩溃、TaskTracker 关闭顺序检查
- [x] F1：openai-compatibility 无 `keys` 或 api-key 为空时照旧接受（不带上游 Authorization），带回归测试
- [x] F2：`COOKER_TEST_SAVE_GATE` 只在 debug 构建中存在，依赖它的端到端用例在 release 下忽略
- [x] 收尾：fmt、`clippy --workspace --all-targets -D warnings`（含 `workspace.package.categories` 未用警告）、全部 workspace 测试通过

### M2 手工运行（2026-11-19）

- 构建：`CARGO_TARGET_DIR=/var/tmp/sliceE-target CARGO_BUILD_JOBS=3 taskset -c 0-3 cargo build --release --locked --offline -p cooker`（本机 rustc 1.100.0，不是固定的 1.99 镜像）。
- 额度目录在磁盘上：`/var/tmp/sliceE-manual/data`（`stat -f` 为 zfs，不是 tmpfs），因此 `sync_all`、同目录 rename 与目录 sync 走真实文件系统。流存储用 `$XDG_RUNTIME_DIR/cooker`（旧默认，`ck_stream::Config::from_environment`）。
- 脚本 `/var/tmp/sliceE-manual/run.sh`：把 `docs/examples/slice-1.yaml` 复制为 `/var/tmp/sliceE-manual/config.yaml` 并把 `quota.directory` 改为上面的目录；`python3 tools/mock-openai.py 18081 &`；`cooker quota init --config … --ref demo --tokens 100`；`cooker --config … &`；curl 一次带 `stream_options.include_usage` 的流式请求、一次不带的请求、再 12 次；第 15 次（余额 2）；第 16 次（余额 0）；`kill -TERM`；重启后再 curl 一次；再 `kill -TERM`。
- 结果（完整输出 `/var/tmp/sliceE-manual/out.txt`，下附原文）：
  - 第一次 curl 输出两个内容 chunk、`finish_reason: stop`、usage chunk（`total_tokens` 7），最后一帧 `data: [DONE]`；之后 `quota.json` 为 `{"format":1,"revision":2,"records":{"demo":{"remaining":93}}}`。
  - 不带 `include_usage` 的请求没有 usage chunk，照样扣 7。
  - 14 次后余额 2（修订 15）；第 15 次被准入（余额 > 0），上游报告 7，余额饱和到 0（修订 16），日志 `charged=7`（记录上游完整 usage）。
  - 第 16 次：429 `{"error":{"message":"The control key's token quota is exhausted.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}`，mock 的请求数保持 15。
  - SIGTERM 后退出码 0；重启后余额仍为 0、修订仍为 16，请求仍得到 429；第二次 SIGTERM 退出码 0。
  - 目录 `drwx------`，`quota.json` 与 `quota.json.lock` 均 `-rw-------`，无遗留临时文件。
  - 日志一行一个请求，含 `request_id`、`ref=demo`、`route=fast`、`target=mock/up-model`、`usage`、`charged`、两个修订；两个日志文件中 `demo-key`、`sk-mock-upstream` 出现次数均为 0。mock 收到 `authorization='Bearer sk-mock-upstream'`、`model: up-model`、`stream_options.include_usage: true`，没有客户端 key。
- 与计划 §6 的差异：§6 写“重复 14 次后余额为 0”，按 7 token/次算 14 次后是 2（100 − 98），第 15 次才到 0；行为符合 design §7（余额 > 0 即准入、饱和到 0），是计划里的算术笔误，本节按实际次数记录。

```text
== stat -f /var/tmp/sliceE-manual/data
type=zfs
== cooker quota init --ref demo --tokens 100
cooker: quota record demo created with 100 tokens in /var/tmp/sliceE-manual/data/quota.json
exit=0
{"format":1,"revision":1,"records":{"demo":{"remaining":100}}}
== curl (stream, include_usage)
data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hel","role":"assistant"},"finish_reason":null}]}

data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}

data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}

data: [DONE]

== quota.json
{"format":1,"revision":2,"records":{"demo":{"remaining":93}}}
== curl (stream, no include_usage)
data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hel","role":"assistant"},"finish_reason":null}]}

data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}

data: {"id":"c1","model":"up-model","created":1,"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

== quota.json after 14 requests
{"format":1,"revision":15,"records":{"demo":{"remaining":2}}}
== curl 15 (balance 2: admitted, saturates at 0)
status=200
== quota.json
{"format":1,"revision":16,"records":{"demo":{"remaining":0}}}
== curl at balance 0
{"error":{"message":"The control key's token quota is exhausted.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}
status=429
mock requests before=15 after=15
== cooker exit after SIGTERM: 0
== after restart: curl
{"error":{"message":"The control key's token quota is exhausted.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}
status=429
== second exit: 0
== quota.json after restart
{"format":1,"revision":16,"records":{"demo":{"remaining":0}}}
total 12
drwx------ 2 xz xz  4 Nov 19 01:01 .
drwxr-xr-x 3 xz xz  9 Nov 19 01:00 ..
-rw------- 1 xz xz 61 Nov 19 01:01 quota.json
-rw------- 1 xz xz  0 Nov 19 01:00 quota.json.lock
== cooker log (first run, first 3 request lines and last 2)
cooker: request request_id=0 ref=demo route=fast target=mock/up-model status=200 elapsed_ms=3 usage=7 charged=7 live_revision=2 saved_revision=1
cooker: request request_id=1 ref=demo route=fast target=mock/up-model status=200 elapsed_ms=0 usage=7 charged=7 live_revision=3 saved_revision=2
cooker: request request_id=2 ref=demo route=fast target=mock/up-model status=200 elapsed_ms=0 usage=7 charged=7 live_revision=4 saved_revision=2
cooker: request request_id=13 ref=demo route=fast target=mock/up-model status=200 elapsed_ms=41 usage=7 charged=7 live_revision=15 saved_revision=14
cooker: request request_id=14 ref=demo route=fast target=mock/up-model status=200 elapsed_ms=1 usage=7 charged=7 live_revision=16 saved_revision=15
cooker: request request_id=15 ref=demo status=429 refused=insufficient_quota
cooker: listening on 127.0.0.1:9100
cooker: shutting down
== secrets in logs: /var/tmp/sliceE-manual/cooker.log:0 /var/tmp/sliceE-manual/cooker2.log:0
== mock saw (first request): /v1/chat/completions authorization='Bearer sk-mock-upstream' body={"model":"up-model","stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}],"stream":true}
== second run log
cooker: listening on 127.0.0.1:9100
cooker: request request_id=0 ref=demo status=429 refused=insufficient_quota
cooker: shutting down
```

### M3、F1、F2 与 quota_cli 调整（2026-11-19）

- M3：`TMPDIR=/dev/shm timeout 300 cargo test -p cooker --offline --test slice_chat` 连续 5 次均为 `20 passed; 0 failed`（19 个轨道 A 用例 + F1 新用例），每次约 2.3 s。轨道 A 的 19 个用例未改动断言；只做了两处测试改动：4 个依赖保存门的用例加 `#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]`（F2），`Service::quota_init` 的子进程改为有界等待（超时即 kill 并失败）。没有发现需要修的测试缺陷。
- F1（兼容性收窄的修复）：`ck-config` 原来要求恰好一个非空上游 key。按 `546ca49d` `crates/ck-core/src/config/credentials.rs:747-830`，没有 `keys`（或空列表、`null`）的条目是一个不带 key 的凭据，`api-key` 为空时不设 `api_key` 属性。现在两种都接受，`Upstream.api_key` 为空串，`credential_attributes()` 不含 `api_key`，ck-provider 的 `base_headers` 因此不发 Authorization。多于一个 key 仍报“not part of the first slice”。回归测试：`ck-config` `tests::an_upstream_without_a_key_is_accepted_without_the_api_key_attribute`（6 种写法）与 e2e `an_upstream_without_a_key_gets_no_authorization`（mock 收到的 Authorization 为 `None`，余额照样 100→93）。先失败：把 `crates/ck-config/src/lib.rs` 退回修改前，前者在 `tests.rs:382` panic，后者在 `quota init` 处失败（`keys must have exactly one entry in the first slice (found 0)`）；恢复后两者通过。`the_upstream_needs_a_base_url_key_and_model_name` 去掉空 `api-key` 一行并改名为 `the_upstream_needs_a_base_url_and_model_name`。
- F2：`cooker::SAVE_GATE_ENV`、`QuotaFile` 的 `gate` 字段与 `with_save_gate`、`save` 中的等待循环、`assemble_gated` 都只在 `cfg(debug_assertions)` 下编译；release 的 `main` 调 `assemble(config)`，不读该环境变量。组装层的两个用到保存门的单元测试同样只在 debug 下编译。回归测试 `a_release_binary_ignores_the_save_gate`（只在 release 下编译）：保存门文件存在时 release 二进制照样保存到 93。`cargo test --release -p cooker`：lib 7、main 2、`quota_cli` 7、`slice_chat` 17 passed + 4 ignored。
- `quota_cli`：轨道 D 的 `serve_assembles_then_stops_short_of_listening` 断言“服务尚未组装”的退出，M1 之后服务会一直监听，该用例在 release 运行中挂起（父任务手动 kill 了子进程）。它已替换为 `serve_listens_then_shuts_down_cleanly_on_sigterm`：`server.port: 0` 启动，等到 `listening on`，此时另一进程 `quota init` 因锁被拒，SIGTERM 后退出码 0、日志有 `shutting down`、`quota.json` 不变、锁已释放（之后 `quota init --ref other` 成功）。该文件中所有 `cooker` 子进程都改为有界等待（15 s，超时 kill 并让用例失败）。

### ck-server 与组装层（M1）

- 新 crate `crates/ck-server`（1,218 行含测试），依赖 ck-config、ck-data-control、ck-provider、ck-quota、ck-stream、axum 0.8.9、tokio-util 0.7（`rt`，`TaskTracker`）、zstd 0.14、http-body-util、serde、serde_json、uuid、bytes、futures-util；不依赖 ck-utils。`Cargo.lock` 新增 ck-server、zstd、zstd-safe、zstd-sys、jobserver、pkg-config，版本全部与 `546ca49d` 相同（脚本比较结果 `mismatch []`）。
  - `access.rs`：复制自 `546ca49d` `crates/ck-server/src/net/access.rs` 的 `authenticate`、`bearer`、`query_get`、`unescape` 与测试。改动：`authenticate` 不再接收配置 key 列表、不返回 `Caller`，而是接收查找函数（由 `DataControl::resolve` 把 key 值解析为记录）；开放访问由调用方判断。候选顺序（Authorization、x-goog-api-key、x-api-key、`?key=`、`?auth_token=`）、`Missing API key`/`Invalid API key` 文本与 Go 查询解析不变。旧测试中依赖 `Runtime` 的 `client_keys_record_the_config_provider_and_refuse_with_401` 未迁入（401 由 e2e `invalid_key_and_uninitialized_record_are_refused` 覆盖）；新增 `the_earlier_candidate_wins`。
  - `body.rs`：复制 `inference/openai.rs` 的 `decode_body`、`decode_zstd`，`http/body_limit.rs` 的 `MESSAGE`，`lib.rs` 的 `MAX_REQUEST_BYTES`；函数体未改，只改常量路径；新增 3 个单元测试。
  - `errors.rs`：`openai_body` 复制自 `inference/errors.rs`，`json`/`gin_json`/`error_detail` 复制自 `http/respond.rs`。改动：旧代码经 `http::gojson`（依赖 ck-wire 的 Go JSON 编码器，不在本切片）写出；这里用 serde_json（`preserve_order`）保持同样的成员顺序（`message`、`type`、`param`、`code`，其余排序），但不做 Go 的 HTML 转义（`<`、`>`、`&`）。新增 429/503/403 拒绝信封、`unknown_model`（旧 `Failure::UnknownModel`，400 `model_not_found`）与 `busy`。
  - `flow.rs`：新代码（旧的 `dispatch/attempt.rs`、`streams.rs` 绑定旧 `Runtime`）。顺序按 `settle_spawn` 与 `Settled`：取 key → `admit`（拒绝立即返回，不读 body）→ 读 body（`server.max-request-body-bytes`，缺省上限 64 MiB）→ zstd 解码 → Chat 请求 ingress 与客户端 fence（`ClientCapability`）→ 固定路由 → 从原请求读 `include_usage` → relay fence（`pipeline::refence`）→ 建响应流、usage reader、客户端 egress reader、Chat egress（流式 `BodyMode::Streaming`、非流式 `BodyMode::Buffered`）→ 在 `TaskTracker` 上 spawn finalizer。finalizer 执行 `pipeline::start`、等 producer、`usage_snapshot::read`、`DataControl::complete`、写日志，然后释放请求 ID 与自己那份流；请求流与响应流放在共享的 `Streams` 中，最后一份释放时以 `Terminal::Gone` 丢弃，所以既不早于结算，也不打断仍在读取的客户端。客户端 delivery 是 `streams/resume.rs` `Replay` 的精简复制（`first`、`advance`、`next`、`body`；去掉 resume 单元、Responses 索引门与 publication）。提交前失败时（上游非 2xx、`error` 记录），客户端得到 attempt 自身的状态与 OpenAI 信封（旧 `errors::openai`）。
  - `log.rs`：每请求一行，写 stderr：`cooker: request request_id=… ref=… route=… target=<name>/<model> status=… elapsed_ms=… usage=<n>|unreported charged=… live_revision=… saved_revision=…`；拒绝行带 `refused=<code>`；旧 key 与开放访问 `ref=-`。不写任何客户端或上游发来的文本，因此不需要另用 `ck_provider::redact`（这里没有第二份脱敏代码）。未接 tracing/tracing-subscriber。
- `crates/cooker`：`serve(config, assembly, shutdown)` 打开流存储（`ck_stream::Config::from_environment()`，即旧默认 `$XDG_RUNTIME_DIR/cooker`），构造 `ck_server::Server`，监听 `server.host:server.port`（host 为空时 `0.0.0.0`），axum 优雅关闭；之后 `Server::drain`（关闭并等待 `TaskTracker`，再关流存储）；`main` 最后调用 `Assembly::shutdown`，未保存时以非零退出。SIGTERM 与 SIGINT 都触发关闭。
- owner 决定（2026-11-19，记入 design.md §3）：`Refused::Busy`（请求 ID 集合满）返回 503 OpenAI 信封，`type: server_error`、`code: server_busy`；`quota init` 拒绝不在 `access.control-keys` 中的 `--ref`；请求 ID 容量固定为 65536。
- 延后（owner 2026-11-19 选择“先记录、后修”）：ck-config 用 Rust 的单字符小写生成 provider 名，旧代码用 gostr `go_lower`（Go Unicode 表），只对个别非 ASCII 名称不同；在任务 2.x/6.1 扩展 provider 配置时改为共用 gostr。**已关闭（2026-11-19，轨道 S 审查修复 1）**：gostr 移入 ck-config，`openai_compat_provider` 改用 `go_lower`，见“S 审查修复”。

### M4 消融（端到端，2026-11-19）

脚本 `/var/tmp/sliceE-ablate.py`，最终日志 `/var/tmp/sliceE-ablation-final.txt`（在 fmt 与最后一次代码修改之后对最终代码重跑）。每项只改所列 hunk，用 `timeout 240` 运行列出的 e2e 用例（`--exact`），之后恢复文件并逐字节比较。

| 项 | 回退的 hunk | 失败的测试（位置） |
| --- | --- | --- |
| 1 | `DataControl::admit` 把 `Exhausted` 当作无额度放行 | `zero_balance_is_refused_without_upstream_call`（http.rs:170，状态不是 429） |
| 2 | `admit` 放行 `StorageUnavailable` | `save_failure_pauses_admission_until_recovered`（service.rs:238，探测永远不是 503） |
| 3 | `admit` 放行 `NotInitialized` | `invalid_key_and_uninitialized_record_are_refused`（http.rs:170） |
| 6a | 缺失 usage 记为上报 0 | `missing_usage_charges_zero_and_is_marked`（slice_chat.rs:238，无 `unreported`） |
| 6b | 缺失 usage 扣 1 | 同上 |
| 8 | `complete` 等待 `saved_revision` 追上 | `response_does_not_wait_for_a_blocked_save`（service.rs:268，日志行不出现） |
| 12 | `Assembly::shutdown` 丢弃 writer 不等待 | **未失败**：Tokio 运行时退出时等待正在运行的 `spawn_blocking` 保存，进程照样在保存完成后退出。该 hunk 由组装层单元测试 `tests::shutdown_waits_for_the_running_save` 捕获（轨道 D 消融 12）。 |
| 12b | 进程在 serve 后直接退出、不排空 writer | `shutdown_waits_for_the_running_save`（slice_chat.rs:383，进程在保存前已退出） |
| 13 | 准入移到读 body 之后 | `refusal_does_not_wait_for_the_body`（http.rs:143，3 s 内没有响应） |
| 14 | 客户端 body 释放时 abort finalizer（结算挂在 HTTP body 上） | `client_disconnect_still_settles_once`（service.rs:220，余额不变为 93） |
| 15 | 重启时不载入已保存镜像（以内存空状态覆盖） | `crash_before_persistence_restores_the_last_saved_balance`（http.rs:158，重启后 403） |
| 16a | 所有客户端都收到 usage chunk | `client_without_usage_opt_in_gets_no_usage_chunk_but_is_charged`（slice_chat.rs:76） |
| 16b | 没有客户端收到 usage chunk | `client_with_usage_opt_in_gets_the_usage_chunk`（slice_chat.rs:91） |
| 17a | 非流式也加 `stream_options.include_usage` | `non_stream_uses_a_buffered_upstream_and_debits_usage`（slice_chat.rs:109） |
| 17b | 非流式上游仍为流式（`upstream_stream: true`） | 同上（slice_chat.rs:108） |
| M5a | `Server::drain` 不等 `TaskTracker` | `shutdown_waits_for_in_flight_settlement`（slice_chat.rs:474） |
| M5b | finalizer 用 `tokio::spawn`，不在 tracker 上 | 同上 |

### M5 真实目录、崩溃与关闭顺序（2026-11-19）

- 真实目录：`TMPDIR=/var/tmp/sliceE-tmp`（zfs）运行 `slice_chat`：`21 passed`，即每个用例的私有目录、`quota.json` 与锁文件都在磁盘上；M2 的手工运行同样在 zfs 上。`quota_cli` 的子进程用例也在真实临时目录上运行。
- 子进程崩溃：`crash_before_persistence_restores_the_last_saved_balance` 以子进程运行服务，保存被阻塞时 `SIGKILL`，用同一磁盘目录重启后余额为最后保存的 7（扣 5 后为 2），既不是内存中的 4，也不是新授额；消融 15 使其失败。
- 关闭顺序：新增 `shutdown_waits_for_in_flight_settlement`：客户端收到第一个内容 chunk 后断开（优雅关闭没有连接可等），上游仍挂起；SIGTERM 后 0.8 s 进程仍在运行；放行上游后进程退出码 0，文件为 93、修订 2。消融 M5a/M5b 使其失败。最初写的版本（客户端保持连接）在两个消融下都通过，因为 axum 优雅关闭本身等待该连接，所以改为断开的客户端。
- `shutdown_waits_for_the_running_save`（保存被阻塞时 SIGTERM，放行后退出码 0、文件为最新修订）通过。

### 收尾检查（2026-11-19，本机 rustc 1.100.0）

- `cargo fmt --all --check`：通过。`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：通过，无警告（`workspace.package.categories` 未用警告已不再出现：ck-stream、ck-provider 继承该字段）。
- `TMPDIR=/dev/shm cargo test --workspace --locked --offline --no-fail-fast`：507 passed、0 failed、6 ignored（6 个是 ck-stream 旧有的忽略项）。`cargo test --release -p cooker`：lib 7、main 2、`quota_cli` 7、`slice_chat` 18 passed + 4 ignored（F2）。
- `Cargo.lock`：除工作区 crate 外与 `546ca49d` 同版本。

### 与计划的差异与未验证项

- 差异：错误信封不做 Go HTML 转义（见 errors.rs）；日志写 stderr 而非 tracing；`authenticate` 改为查找函数；delivery 是 `Replay` 的精简版；计划 §6 的“14 次后为 0”是算术笔误（见 M2）；`Refused::Busy` 的 503 `server_busy` 已由 owner 于 2026-11-19 确认。
- 未做（计划 §8 第 10 步与 §9 汇合行）：Dockerfile 恢复 BoringSSL 构建依赖、Docker check/test/runtime 构建；所有构建只在本机 rustc 1.100.0 上，未在固定的 1.99 镜像上编译。
- 未验证：`client_disconnect_still_settles_once` 只间接证明守卫释放（关闭不被挂住），没有直接断言 `RequestIds` 活动数与 `Store` 计数回到基线；body 超限（413）与 zstd 请求只有单元测试，没有 e2e；上游超时路径未在 e2e 中触发。
- 任务 1.4 未勾选：等待收敛后的一次独立审查。

### 1.4 收敛：独立审查修复（2026-11-19）

独立审查（gpt-6.1-sol，db3d349）结论 FIX FIRST，两项缺陷均已复现。清单：

- [x] D1（High）：响应在内存结算前结束——终结器先发 outcome 再读 usage 与扣减，客户端的 `[DONE]`/缓冲响应不等结算门。恢复基线完成门（仅在终态输出前等待内存扣减与 settled 标记，不等磁盘保存，无循环）；回归测试（延迟 usage、额度 1、两次顺序请求：第一次 200 带 `[DONE]`，第二次 429）先在 db3d349 上失败
- [x] D2（Medium）：上游快速截断把已提交的流变成 502——`first()` 之后的终态复查丢弃已编码内容。恢复基线“首个可交付字节即提交”；确定性回归测试（内容与失败都在交付开始前发布）
- [x] 每项修复的消融记录
- [x] 收尾：fmt、clippy、workspace 测试（debug）、release `slice_chat` 连续 5 次、审查者探针（第二次 429）、手工脚本重跑
- [x] D3（父任务复核发现，与 D1 同类）：已提交的流若不以 `done` 结束（error 帧、无终态记录的终态、reader 结束、egress 出错），body 结束前同样要过结算门；回归测试先失败，消融记录，收尾检查重跑

**D1 修复（`crates/ck-server/src/flow.rs`）**

- 机制沿用 546ca49d 的完成门：旧 `Replay`（`inference/streams/resume.rs`）在 `first` 遇到缓冲体的 `done` 记录、在 `next` 遇到 `done` 记录时先 `passed(&mut self.gate).await`，门是 `tokio::sync::watch::Receiver<bool>`（旧用途是 Responses 索引发布）。按 design §6“客户端完成门只协调必要索引发布和内存结算”，本切片把同一个门用于内存结算：`prepare` 建 `watch::channel(false)`，发送端交给终结器，接收端交给 `Delivery`；`passed` 从 `inference/responses_state.rs` 复制（带来源注释，函数体未改）。
- 终结器顺序改为：producer 结束 → 读 usage 快照 → `DataControl::complete`（内存扣减与 settled 标记）→ `gate.send_replace(true)` → 发送 outcome → 写日志 → 释放守卫。outcome 在结算之后发送与旧 `settle_spawn` 一致（“The attempt's outcome, sent once its usage record is settled”），因此提交前失败的错误响应也在扣减之后才回给客户端。
- 只在 `done` 记录前等待：普通内容不等；门不等额度文件保存（`complete` 只做内存转换）；usage reader 是独立 reader，producer 不依赖客户端读取，所以没有“usage 等 done、done 又等 usage”的循环。终结器异常退出时 watch 发送端被 drop，`wait_for` 返回错误，客户端同样放行；客户端断开只丢掉 reader，结算照旧（`client_disconnect_still_settles_once` 仍通过）。

**D2 修复（同文件）**

- 删除 `Delivery::first` 中产生可交付字节后的 `handle.cancelled().now_or_never()` 终态复查，恢复旧 `Replay::first` 的“首个可交付字节即提交”；之后的失败照旧以 error 帧结束已提交的流。提交前的 `error` 记录、无内容的终态仍返回 `Err`，由 attempt 的失败回答。`futures_util::FutureExt` 引用随之删除。

**回归测试**

- `crates/cooker/tests/slice_chat.rs`：
  - `the_client_finishes_only_after_the_in_memory_debit`（D1，流式）：mock 先发 3001 个内容 chunk，再报 usage 1；额度 1；第一次 200 且以 `[DONE]` 结尾，紧接的第二次 429 `insufficient_quota`，mock 只收到 1 个请求。终结器的 usage reader 在 producer 结束后才从第一条记录读起，比客户端落后几乎整条流，因此没有门时客户端稳定先读到 `[DONE]`。
  - `a_failure_with_usage_answers_only_after_the_in_memory_debit`（D1，outcome 顺序）：mock 发 3001 个只含 usage 的 chunk 后截断；未选择 usage 的客户端收不到任何可交付字节，attempt 在提交前失败但 usage 已报告；第一次非 200，第二次 429，余额 0。
- `crates/ck-server/src/flow_tests.rs`（新文件，`flow.rs` 以 `#[cfg(test)] #[path]` 引入）：在 `ck_stream::Store` 上用 Chat 响应 ingress 先把记录全部发布、再开始交付，不依赖调度：
  - `content_published_before_a_failure_still_commits`（D2）：内容 chunk 后接 `ingress.fail(502)` 与 `Terminal::UpstreamError` 全部发布后，`first()` 返回含 `"Hel"` 的字节，余下的 body 以 error 帧结束、不含 `[DONE]`。
  - `done_waits_for_the_settlement_gate`（D1，流式）：门关闭时内容照常交付，`[DONE]` 不出现；开门后 body 正常结束并以 `data: [DONE]` 结尾。
  - `a_buffered_body_commits_only_after_the_settlement_gate`（D1，缓冲）：门关闭时 `first()` 200 ms 内不返回；开门后返回含 `"Hello"` 的整个 JSON。
  - `a_dropped_gate_releases_the_client`：发送端 drop 时 `first()` 不被挂住。
- 缓冲路径没有端到端回归：缓冲 ingress 在 `done` 处一次性发布，usage reader 与客户端几乎同时开始，竞态在端到端上复现不出来（试写的大 JSON 端到端用例在去掉缓冲门后仍通过，已删除），由上面的单元测试确定性覆盖。

**先失败（db3d349 代码）**

- `the_client_finishes_only_after_the_in_memory_debit`：连续 3 次失败，第二个请求 `left: 200, right: 429`（`/var/tmp/sliceF-d1-failfirst.log`）。
- `a_failure_with_usage_answers_only_after_the_in_memory_debit`：db3d349 的 outcome 顺序下连续 3 次失败，`left: 200, right: 429`；修复后连续 3 次通过。
- `content_published_before_a_failure_still_commits`：带终态复查时连续 5 次失败，`committed at the first deliverable byte: ()`（`/var/tmp/sliceF-d2-failfirst.log`）。
- 审查者探针（`/var/tmp/review-slice1-probe.py`，3000 个 chunk 后 usage 1、额度 1）：修复前审查者记录两次均 200；修复后对 release 构建跑 3 次均为 `statuses [200, 429]`，日志 `usage=1 charged=1`（`/var/tmp/sliceF-probe.log`）。

**消融（每次只回退一处，`/var/tmp/sliceF-ablate.py`，结果 `/var/tmp/sliceF-ablations.log`）**

| 消融 | 失败的用例 |
|---|---|
| A1a 去掉 `next` 中 `done` 前的门 | `flow::tests::done_waits_for_the_settlement_gate`；`the_client_finishes_only_after_the_in_memory_debit` |
| A1b 去掉 `first` 中缓冲 `done` 前的门 | `flow::tests::a_buffered_body_commits_only_after_the_settlement_gate` |
| A1c 在读 usage 之前开门 | `the_client_finishes_only_after_the_in_memory_debit` |
| A1d outcome 在读 usage 之前发送（db3d349 顺序） | `a_failure_with_usage_answers_only_after_the_in_memory_debit` |
| A2 恢复终态复查 | `flow::tests::content_published_before_a_failure_still_commits`（确定性）；端到端 `usage_before_truncation_is_charged_once` 只在部分运行中失败（第一轮失败、第二轮通过），与审查结论一致 |

**收尾检查（本机 rustc 1.100.0）**

- `cargo fmt --all --check` 通过（新测试先经 `cargo fmt` 排版）；`cargo clippy --workspace --all-targets --locked --offline -- -D warnings` 无警告；`Cargo.lock` 未变。
- `cargo test --workspace --locked --offline`（debug，`TMPDIR=/dev/shm`）：513 passed，0 failed，6 ignored（新增 4 个单元测试与 2 个端到端用例）。
- `cargo test -p cooker --test slice_chat --release --locked --offline` 连续 5 次：每次 20 passed，0 failed，4 ignored（需要 debug 保存门的用例）（`/var/tmp/sliceF-release5.log`）。
- 手工脚本按本工作树改写为 `/var/tmp/sliceF-manual/run.sh`（release 构建，额度目录 `/var/tmp/sliceF-manual/data`，zfs），输出 `/var/tmp/sliceF-manual/out.txt`：两次 SSE 均以 `data: [DONE]` 结尾，余额 100→93（修订 2）→…→2（修订 15），第 15 次准入并饱和到 0（修订 16），之后 429 且 mock 请求数保持 15；SIGTERM 退出 0，重启后余额 0、修订 16、仍 429；目录 `drwx------`、`quota.json` 与 `.lock` 为 `-rw-------`；两份日志中两个 key 均出现 0 次。运行前后 18081/9100 端口空闲。
- 未验证：固定的 1.99 镜像与 Docker 构建；断开后请求 ID 与流存储计数回到基线的直接断言（与上一节相同）。

**D3：非 `done` 结束也等结算门（父任务复核，2026-11-19）**

- 缺口：D1 只在 `done` 记录前等门。已提交的流以上游失败结束时，最后的 error 帧（`error`/`cancelled` 记录）不等门；无终态记录的终态（`egress.finish()` 失败）、reader 结束（`None`）与 egress 出错都设 `ended = Some(false)`，随后异常关闭 body，也不等门。截断且已报告 usage 的 attempt，客户端读完 body 后立即发出的下一个请求可能按旧余额准入。
- 修复（`Delivery::next`）：终态记录（`done`、`error`、`cancelled`）编码前过门——其帧就是 body 的最后字节；`ended == Some(false)` 返回异常关闭前过门。`ended == Some(true)` 只在 egress 已交付终态记录后出现，那条记录已过门，所以不再加门。普通内容仍不等门。`Kind::terminal` 在 ck-provider 中是私有方法，这里直接比较三个 kind。
- `first()` 复核：返回 `Ok` 即已提交，之后无论怎样结束都经 `next`，已覆盖；返回 `Err`（提交前的 `error` 记录、终态、reader 结束、egress 出错）时由 `Pending::respond` 等 outcome，而 outcome 在结算之后发送（D1），也已覆盖。`pipeline::start` 自身返回 `Err` 的路径（`started` 先于结算发送）未改：此时上游没有 2xx 响应体，流里没有 usage 记录，结算为 0、不改变余额，下一个请求的准入不受影响；没有可观测差异，因此不加代码（加了也无法消融）。
- 回归测试（先失败，`/var/tmp/sliceF-d3-failfirst.log`）：
  - `crates/cooker/tests/slice_chat.rs` 的 `a_truncated_committed_stream_ends_only_after_the_in_memory_debit`：额度 1；mock 发 1 个内容 chunk、3000 个内容 chunk、usage 1 的 chunk 后截断；第一次 200、以 error 帧结束且无 `[DONE]`，紧接的第二次必须 429，mock 只收到 1 个请求。当前代码上连续 3 次失败（`left: 200, right: 429`），修复后通过。
  - `crates/ck-server/src/flow_tests.rs`：fixture 的结束方式改为 `Ending::{Done, Failed, Lost}`（`Lost`：`ingress.flush` 后 `Terminal::ProducerLost`，没有终态记录）。新增 `a_failed_ending_waits_for_the_settlement_gate`（门关闭时 error 帧不出现、body 不结束，开门后以 error 帧结束）与 `a_lost_producer_ends_the_body_only_after_the_settlement_gate`（门关闭时 body 不异常关闭）。当前代码上分别失败：`the body ended before settlement: None after "data: {\"error\"…"` 与 `… Some(false) after ""`。
- 消融（`/var/tmp/sliceF-ablate2.py`，结果 `/var/tmp/sliceF-ablations2.log`）：

| 消融 | 失败的用例 |
|---|---|
| B1 终态记录的门只留 `done`（`error`/`cancelled` 不等） | `flow::tests::a_failed_ending_waits_for_the_settlement_gate`；`a_truncated_committed_stream_ends_only_after_the_in_memory_debit` |
| B2 去掉异常关闭前的门 | `flow::tests::a_lost_producer_ends_the_body_only_after_the_settlement_gate` |

- `cancelled` 记录没有单独的用例：它与 `error` 走同一个条件，B1 一并去掉二者时由 `error` 的用例失败。
- 收尾（本机 rustc 1.100.0）：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets --locked --offline -- -D warnings` 无警告；`Cargo.lock` 未变；`cargo test --workspace --locked --offline`（debug）516 passed、0 failed、6 ignored；`cargo test -p cooker --test slice_chat --release --locked --offline` 连续 3 次每次 21 passed、0 failed、4 ignored（`/var/tmp/sliceF-release3.log`）。

### 1.4 收敛：Dockerfile 与固定工具链（2026-11-19）

计划 §3 第 10 步与 §9 汇合行要求 Dockerfile 恢复 BoringSSL 构建依赖，且 Docker check、test、runtime 三个目标构建通过。这也是固定的 Rust 1.99 编译器第一次构建本工作区（此前只在本机 rustc 1.100.0 上运行）。

- [x] base 阶段恢复 cmake、clang、libclang-dev、perl（照抄 546ca49d Dockerfile）
- [x] fetch 阶段复制每个成员的 `Cargo.toml` 并放桩源码，`cargo fetch --locked` 可用
- [x] test 阶段离线、locked 运行全 workspace 测试
- [x] `podman build --target check` 通过
- [x] `podman build --target test` 通过
- [x] runtime 目标构建通过，记录镜像大小
- [x] Rust 1.99 不兼容之处：没有（check 阶段 fmt 与 `clippy -D warnings` 在 rustc 1.99.0 下零警告，代码未改）
- [x] runtime 镜像冒烟：`cooker --version`、`quota init`、一次流式 Chat，quota.json 100→93
- [x] 删除构建出的镜像，只保留日志

构建环境：本机的 `docker` 是 podman 6.2.0（rootless，overlay 存储在 zfs 上）。命令均为 `TMPDIR=/var/tmp/sliceG-tmp taskset -c 0-3 podman build --target <stage> --build-arg BUILD_JOBS=3 -t localhost/cooker-next-slice1:<stage> .`，未推送、未打仓库标签。check 镜像内 `rustc -V` 为 `rustc 1.99.0 (b940084d7 2026-09-28)`。

Dockerfile 与 .dockerignore 的改动：

- base：照抄 546ca49d base 阶段的 apt 行，只装 cmake、clang、libclang-dev、perl（BoringSSL 经 btls-sys 需要；bindgen 需要 libclang）；python3、jq、shellcheck、binutils 随用到它们的门与脚本回来。端到端用例的上游 mock 是 Rust（`tests/slice_chat/mock.rs`），test 阶段不需要 python3。
- 新增 manifests 阶段（照 546ca49d 的 manifests 阶段，只取本 workspace 的 `crates/*`）：复制根 `Cargo.toml`、`Cargo.lock` 与每个成员的 `Cargo.toml`，存在的 `src/{lib,main}.rs` 换成空文件；fetch 阶段从它复制后 `cargo fetch --locked`。`bench/stream` 是独立 workspace，没有阶段构建它，未加入。
- check、test、build 各自把 `/usr/local/cargo/registry/src` 设为缓存挂载（546ca49d 做法），source 阶段加 `CARGO_PROFILE_TEST_DEBUG=0`（同上）。check 与 test 也读 `ARG BUILD_JOBS`，按 build 阶段的写法传给 cargo 的 `--jobs`。
- 三个 heredoc 首行加 `#!/bin/bash` 与 `set -euo pipefail`。原因：podman 对没有 shebang 的 heredoc 用 `/bin/sh` 执行，不用 `SHELL`；第一次构建在 manifests 阶段报 `shopt: not found`。骨架的 check 阶段因此也有隐患：`/bin/sh` 下没有 `-e`，`cargo fmt --check` 失败而 clippy 通过时整步仍算通过。
- test 阶段 `RUN --mount=type=tmpfs,target=/tmp`。546ca49d 的 test 阶段没有这一项（CI 的 /tmp 在 ext4 上）；本机容器的 /tmp 在 zfs 上的 overlay，`pool::tests` 的 3 个用例（`cold_frames_prefault_only_the_pages_a_record_needs`、`decay_preserves_a_leased_neighbor_and_prefaults_reuse`、`startup_reserve_survives_decay_while_excess_is_reclaimed`）在非 tmpfs 上失败——本机 `TMPDIR=/var/tmp/sliceG-tmp`（zfs）直接跑 `cargo test -p ck-stream` 同样 27 passed / 3 failed（`/var/tmp/sliceG-ckstream-zfs.log`）。池目录在运行时本来就是 tmpfs（见 runtime 的注释），所以测试也放在 tmpfs 上。
- base 阶段在无网络的 RUN 中写 `/etc/hosts`（Docker 的两行 localhost）。原因：BuildKit 给每个 RUN 提供 `/etc/hosts`，podman 给 `RUN --network=none` 的步骤一个也不给，`localhost` 解析失败；`ck-provider` 的 `proxy::tests::redirects_follow_go_http_client`（`get-cross-host-strips-credentials` 用 `localhost:<port>` 作为另一个主机）因此失败。写在无网络步骤里才会留在层中；自带 `/etc/hosts` 挂载的构建器仍会覆盖它。父代理复核后改为只在看不到 localhost 条目时才写（`grep -qs localhost /etc/hosts || printf …`）：BuildKit 给 RUN 挂的 `/etc/hosts` 可能是只读的，无条件写入会让 Docker 构建失败（推断，未在 BuildKit 上验证）。改后 `podman build --target test` 重跑通过：516 passed，0 failed，6 ignored，用时 986 秒（`/var/tmp/sliceG-test-parent.log`），镜像已删除。
- runtime：照抄 546ca49d runtime 阶段的 `ca-certificates`、`/run/cooker-runtime`（0700，属 cooker）与 `ENV XDG_RUNTIME_DIR=/run/cooker-runtime` 及其 tmpfs 注释。没有它，`cooker --config` 启动即报 `the stream store directory: set XDG_RUNTIME_DIR or an explicit stream.pool_directory`。注释里的 `--tmpfs ...,uid=10001,gid=10001` 是 Docker 写法；podman 6 不认 `uid=`/`gid=`，冒烟时用 `mode=0700,U`。
- `.dockerignore` 加 `!docs/examples/slice-1.yaml`：ck-config 的测试用 `include_str!` 读它，整个 `docs` 被排除时 check（`clippy --all-targets`）与 test 都编译不过。

测试代码的修复（容器暴露的真实缺陷，不是 1.99 问题）：

- `crates/cooker/tests/quota_cli.rs` 与 `crates/cooker/tests/slice_chat/service.rs` 启动服务时依赖会话的 `XDG_RUNTIME_DIR`；容器内没有这个变量，服务启动即失败。两处改为在测试自己的私有目录下建 `runtime/`（0700）并通过 `.env("XDG_RUNTIME_DIR", …)` 传给子进程。先失败：修复前本机 `env -u XDG_RUNTIME_DIR` 跑 `--test quota_cli --test slice_chat`，quota_cli 6 passed / 1 failed（`serve_listens_then_shuts_down_cleanly_on_sigterm`），slice_chat 0 passed / 24 failed（`/var/tmp/sliceG-xdg-failfirst.log`）；修复后同样不设该变量，cooker 全部测试通过。

结果：

| 目标 | 结果 | 用时 | 日志 |
|---|---|---|---|
| check | 通过：`cargo fmt --all --check`；`cargo clippy --workspace --all-targets --locked --jobs 3 -- -D warnings` 零警告 | 首次（含拉镜像与 apt）约 5 分钟；改测试后 4 秒（target 缓存） | `/var/tmp/sliceG-check.log` |
| test | 通过：39 个测试二进制，516 passed，0 failed，6 ignored（与本机相同；ignored 为基线既有） | 改测试后 34 秒（首次编译约 3 分钟） | `/var/tmp/sliceG-test.log` |
| runtime（默认目标） | 通过；镜像 94.4 MB，`/usr/local/bin/cooker` 6,817,480 字节 | 148 秒 | `/var/tmp/sliceG-runtime.log` |

runtime 冒烟（脚本 `/var/tmp/sliceG-smoke.sh`，输出 `/var/tmp/sliceG-smoke.log`）：mock 在宿主机 `tools/mock-openai.py 18081`；容器 `--network=host --userns=keep-id:uid=10001,gid=10001`，私有目录 `/var/tmp/sliceG-smoke/data`（zfs）挂到 `/data`，池目录 `--tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,U`；配置为 `docs/examples/slice-1.yaml` 把 `quota.directory` 改成 `/data/quota`。端口 18081/9100 前后均空闲。

- `cooker --version` 输出 `cooker 0.0.0`；`quota init --ref demo --tokens 100` 退出 0，`quota.json` 为 `{"format":1,"revision":1,"records":{"demo":{"remaining":100}}}`。
- 流式 Chat（带 `include_usage`）：两个内容 chunk、`finish_reason: stop`、usage chunk（`total_tokens` 7）、`data: [DONE]`；之后 `quota.json` 为 `{"format":1,"revision":2,"records":{"demo":{"remaining":93}}}`。
- `podman stop`（SIGTERM）后退出 0，日志有 `shutting down`；目录 `drwx------`，`quota.json` 与 `quota.json.lock` 均 `-rw-------`；日志中两个 key 出现 0 次。

未验证：docker buildx（BuildKit）构建（本机只有 podman；`/etc/hosts` 一行在 BuildKit 下应跳过写入，heredoc shebang 与 tmpfs 挂载 BuildKit 均支持，均未实测）；aarch64。构建出的 `localhost/cooker-next-slice1:{check,test,runtime}` 已用 `podman rmi` 删除。

## 1.4 结论（2026-11-19）

任务 1.4 勾选。2.1、3.x、4.1–4.3、5.1、6.1 只迁入了本切片路径所需的部分，在完整范围完成前不勾选。

| 完成条件 | 证据 |
| --- | --- |
| 轨道 B 通过独立审查并合入 | gpt-6.1-sol 审查 FIX FIRST 两项（修订号用尽、FIFO 阻塞），7885e86 修复并经父代理 debug/release 复核；fc427a0、7885e86 |
| 轨道 C 经父代理核验并合入 | fmt、clippy、ck-stream 与 ck-provider 386 passed，来源路径注释抽查；38a8acc |
| 汇合后端到端用例全部通过 | `slice_chat` 24 passed（原 19 个 + 新增 5 个）；全 workspace debug 516 passed，0 failed，6 ignored（基线既有）；release `slice_chat` 连续 3 次 21 passed、4 ignored（需 debug 保存门） |
| §5.5 额度相关消融 1–17 各自让指定用例失败 | 轨道 B：4、5、7、9、10、11；轨道 D：1–3、6、8、12；收敛：13–17，并对端到端用例重做 1–3、6、8、12；审查修复另有 A1a–A1d、A2、B1、B2 |
| 手工 curl 记录 | 本节“M2 手工运行”：SSE 以 `data: [DONE]` 结束，quota.json 100→93，余额 0 时 429 且 mock 未收到请求，重启后余额不变；父代理在 release 构建上复跑一致；runtime 镜像冒烟同样 100→93 |
| 汇合切片一次独立审查 READY | gpt-6.1-sol：db3d349 FIX FIRST（完成先于内存结算 High；截断提交变 502 Medium），5941d7c 修复（含父代理发现的同类 D3）后复审 READY |
| Docker check/test/runtime 构建 | podman 在固定 Rust 1.99 上三个目标通过，test 516 passed；c5b3bf1 |

未验证（不阻断 1.4，记入后续）：docker buildx（BuildKit）与 aarch64 构建；断连后请求 ID 与流存储计数回到初值的直接断言；413、zstd、上游超时的端到端用例；单独的 `cancelled` 结束用例。THIRD-PARTY-NOTICES 在任何发布或镜像分发前生成。

## 2 切片 轨道 A：先失败的端到端用例（2026-11-19）

计划 slice-2-plan.md §10 轨道 A（§9 第 2 步）：§6.1 的端到端用例写在 `crates/cooker/tests/slice_route.rs`，只依赖 HTTP 与子进程；复用切片 1 `slice_chat` 的辅助模块；扩展 mock；示例配置 `docs/examples/slice-2.yaml`。不触碰任何 `crates/*/src`。

- [x] 读计划 §1、§3–§7、§6.1 与切片 1 的 `slice_chat.rs` 及其辅助模块
- [x] 共享辅助模块（不复制）；mock 扩展：多实例、按实例的状态/延迟脚本、请求记录
- [x] `tools/mock-openai.py` 计划要求的参数
- [x] `docs/examples/slice-2.yaml`
- [x] §6.1 主表用例
- [x] §6.1 默认分发（§4.1）用例
- [x] §6.1 `load-balancers`（§4.2）用例
- [x] 全部编译；每个 `slice_route` 用例按预期失败，记录实际失败行
- [x] `slice_chat` 24 个用例仍通过；fmt、`clippy --workspace --all-targets -D warnings` 通过

改动（只有测试、mock、示例配置与本节；`crates/*/src` 与 `Cargo.lock` 未动）：

- `crates/cooker/tests/slice_route.rs`（新，39 个用例）：以 `#[path = "slice_chat/…"]` 共用切片 1 的 `http.rs`、`mock.rs`、`service.rs`，不复制。每个 mock 目标是一个独立的 `Mock`（各占一个端口）；按实例的状态/延迟脚本沿用 `Reply::Json(status, body)` 与 `Reply::Sse { hold_before, truncate }`，请求记录沿用 `Mock::seen`（路径、`Authorization`、body）。
- 共用辅助模块的扩展（切片 1 用例行为不变，见下方检查）：`service.rs` 增加 `Service::configured(access, tail)`（切片 1 的 server/access/quota 节加任意上游、`routing`、`load-balancers` 节；`access = false` 为开放访问）、`Service::with_config(render)`（`Service::new` 改由它实现，生成的配置与原来逐字相同）与 `refused_start()`（期望启动被拒：非零退出、未监听端口、返回输出）；`http.rs` 增加 `post_with`/`request_head_with`（附加请求头，如 `X-Session-ID`）；`mock.rs` 增加 `Mock::push`（运行中追加脚本）。
- `tools/mock-openai.py`：§7 的 `--model NAME`（响应的 `model` 字段，默认仍为 `up-model`）与 `--status CODE`（每个请求都以该状态与 OpenAI 错误体回答）；无参数时行为不变。冒烟：`--model model-x` 的流式响应带 `"model":"model-x"`，`--status 429` 返回 429 与 `rate_limit_error`。
- `docs/examples/slice-2.yaml`：§7 的两个条目 `up-a`（18081，`model-a`）与 `up-b`（18082，`model-b`），公开名都为 `fast`；不写 `strategy` 与 `session-affinity`（§4.1），`routing.providers.order` 与 `load-balancers` 以注释示例给出。

用例（名称与 §6.1 一致）：

- 主表 22 个：`one_route_name_merges_candidates_from_two_targets`、`public_alias_sends_the_targets_own_model_name`、`alias_pool_rotates_the_upstream_model`、`account_prefix_limits_the_target_set`、`force_model_prefix_hides_the_bare_name`、`explicit_order_uses_the_first_available_tier`、`ordered_targets_fail_over_and_send_the_fallback_model`、`cooling_target_is_skipped_until_it_recovers`、`session_stays_on_its_account`、`recovered_priority_does_not_take_back_a_bound_session`、`failed_bound_account_rebinds_the_session`、`bound_account_out_of_prefix_scope_is_not_inherited`、`conversation_without_session_header_binds_by_prefix`、`each_attempt_is_charged_once_across_failover`、`fallback_after_a_failed_attempt_exhausts_the_balance`、`storage_fault_after_admission_lets_the_fallback_finish`、`no_failover_after_commitment`、`exhausted_candidates_answer_like_the_old_service`、`unknown_model_is_refused_without_an_upstream_call`、`disabled_entry_is_never_selected`、`slice_one_config_still_serves`、`secrets_and_sessions_stay_out_of_logs`。
- 默认分发 3 个：`unset_strategy_and_affinity_are_random_and_sticky`、`explicit_round_robin_without_affinity_keeps_old_behaviour`、`explicit_soonest_reset_keeps_old_behaviour`。
- `load-balancers` 14 个：`load_balancer_uses_targets_left_to_right`、`star_target_means_the_route_name`、`load_balancer_falls_through_to_each_tiers_model`、`load_balancer_tier_is_random_and_sticky`、`load_balancer_tier_ignores_global_strategy`、`load_balancer_stays_sticky_when_affinity_is_off`、`load_balancer_recovery_does_not_take_back_a_session`、`load_balancer_overrides_global_order_only_for_its_route`、`load_balancer_route_owns_its_bare_name`、`same_provider_in_two_targets_refuses_to_start`、`load_balancer_name_survives_force_model_prefix`、`excluded_provider_tier_is_empty`、`disabled_target_falls_through`、`invalid_load_balancers_refuse_to_start`。

先失败（`92f73cf` 的产品代码，本机 rustc 1.100.0；`TMPDIR=/dev/shm timeout 1200 taskset -c 0-3 cargo test -p cooker --test slice_route --offline --no-fail-fast`，完整输出 `/var/tmp/slice2A-failfirst.log`）：`test result: FAILED. 1 passed; 38 failed`。

- 36 个在 `crates/cooker/tests/slice_chat/service.rs:115`（`quota init` 读配置）失败，切片 1 的 ck-config 拒绝配置。实际拒绝行按配置分三类：
  - `unsupported setting config.routing (not part of the first slice)`：带 `routing` 节的用例（`account_prefix_…`、`force_model_prefix_…`、`explicit_order_…`、`ordered_targets_…`、`cooling_target_…`、`session_stays_…`、`recovered_priority_…`、`failed_bound_account_…`、`bound_account_out_of_prefix_scope_…`、`conversation_without_session_header_…`、`each_attempt_…`、`fallback_after_…`、`storage_fault_…`、`no_failover_…`、`one_route_name_…`、`public_alias_…`、`secrets_and_sessions_…`、`explicit_round_robin_…`、`explicit_soonest_reset_…`、`load_balancer_tier_ignores_global_strategy`、`load_balancer_stays_sticky_when_affinity_is_off`、`load_balancer_overrides_global_order_…`、`load_balancer_name_survives_force_model_prefix`、`excluded_provider_tier_is_empty`；`exhausted_candidates_…` 的第二部分同样带 `routing`，但它先在第一部分失败，见下一类）。
  - `unsupported setting config.load-balancers (not part of the first slice)`：不带 `routing` 的 `load-balancers` 用例（`load_balancer_uses_targets_left_to_right`、`star_target_…`、`load_balancer_falls_through_…`、`load_balancer_tier_is_random_and_sticky`、`load_balancer_recovery_…`、`load_balancer_route_owns_its_bare_name`、`disabled_target_falls_through`）。
  - `api-keys.openai-compatibility must have exactly one entry in the first slice`（计划 §6.1 预期的失败）：只有多条目而无其他新键的用例（`alias_pool_…`、`exhausted_candidates_…`、`unknown_model_…`、`unset_strategy_and_affinity_…`）。`disabled_entry_is_never_selected` 先遇到 `unsupported setting config.api-keys.openai-compatibility.disabled`。
- 2 个在 `refused_start` 之后的断言失败：`same_provider_in_two_targets_refuses_to_start`（`crates/cooker/tests/slice_route.rs:1061`：进程以非零退出且未监听，但输出是 `unsupported setting config.load-balancers`，不含 `load-balancers[0]`）、`invalid_load_balancers_refuse_to_start`（`:1166`，第 1 例同样只报 `unsupported setting config.load-balancers`）。
- 1 个通过：`slice_one_config_still_serves`。它是切片 1 配置的回归保护（§6.1 写明“切片 1 的流式请求与扣减不变”），现有代码本来就满足，不能先失败；实现期间它必须一直通过。

检查（同一工作区）：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets --locked --offline -- -D warnings` 零警告；`cargo test -p cooker --test slice_chat --test quota_cli --locked --offline`：`slice_chat` 24 passed、`quota_cli` 7 passed；`Cargo.lock` 未变。

§6.1 未写死、由本轨道选定的地方（汇合轨道实现时核对；不同意可改用例并在此更新）：

- 日志字段：attempt 行用 `attempt=<n>`（1 起，同一请求的各 attempt 共用 `request_id`），`target=<条目>/<实际模型>`（如 `up-a/model-a`）；选择结果只要求某个字段的值是 `sticky`、`fresh` 或 `rebind`，字段名不固定。
- 冷却等待：`COOL` 为 1.5 s，依据 §6 的“不带 reset 的 429 首次退避 1 s”与配置 `transient-error-cooldown-seconds: 1`；冷却期内的断言在第一个请求后立即发出。
- `exhausted_candidates_answer_like_the_old_service`：两个 mock 各返回一次 429，第一个请求两边都试过后得到 429（上游自己的错误，状态码只断言 429）；第二个请求是本地冷却回答，断言整段响应体等于旧 `Failure::Cooldown` 的文本（`dispatch.rs:278-310`@546ca49d）经 `openai_body`（`errors.rs:49-89`）的结果：`{"error":{"message":"All credentials for model fast are cooling down (last error: rate_limit_error: slow down)","type":"rate_limit_error","param":null,"code":"model_cooldown","last_upstream_error":"rate_limit_error: slow down","model":"fast","reset_seconds":1,"reset_time":"1s"}}`，`Retry-After: 1`；两个 provider，所以没有 `provider` 成员。5xx 部分（`transient-error-cooldown-seconds: 1`）断言 503 与整段 `{"error":{"message":"auth_unavailable: no auth available (providers=openai-compatible-up-a,openai-compatible-up-b, model=fast; last upstream error: server_error: boom)","type":"server_error","param":null,"code":null}}`（`unavailable_text`，`dispatch.rs:336-357`；provider key 由 `openai_compat_provider` 生成，`credentials.rs:509-518`），并带 `Retry-After`。这两段文本由基线代码推出，未在基线上运行；汇合轨道若发现旧服务的实际输出不同，以旧服务为准改用例。
- `account_prefix_limits_the_target_set`：“B 返回 429 时客户端得到旧形状的本地错误”按两步断言——该次请求得到 429（范围内没有其他候选），B 冷却期间的下一次 `team-b/fast` 得到本地 `model_cooldown` 429 并带 `Retry-After`；A 始终未收到带前缀的请求。裸名 `fast` 用 `strategy: round-robin` 发 10 次，使“仍可落到 A 与 B”可确定地断言。
- `alias_pool_rotates_the_upstream_model`：别名池放在 `up-a`，另加只暴露 `other` 的 `up-b`，使配置有两个条目；断言 4 次请求轮流发送 `model-a1`/`model-a2`（相邻不同，两者都出现）。
- `public_alias_…`、`one_route_name_…`、`session_stays_on_its_account`、`conversation_without_session_header_…`：用 `strategy: round-robin` 使“分布到两侧”与“没有绑定时会换目标”可确定地观察。LCP 用例的匿名部分是没有 `access` 节的开放访问服务（无 key、无额度），两轮请求在 round-robin 下落到不同目标。
- 无 session 头的请求每次用不同的第一条 user 消息（`question <n>`），避免默认开启的 LCP 把它们并成一个会话（§6.1 默认分发表前的说明，推广到全部用例）。
- 随机断言：40 次两侧各半，全落一侧的概率 2·2⁻⁴⁰ = 2⁻³⁹；“不是严格交替”的误判概率同为 2⁻³⁹（§6 给出的阈值）。`load_balancer_tier_is_random_and_sticky`、`load_balancer_tier_ignores_global_strategy` 对两个 key 用同样的 40 次。
- `explicit_soonest_reset_keeps_old_behaviour`：`up-a` 两个 key、`up-b` 一个；断言 6 次都在第一个 provider 分组（B 未收到）、前两次的 key 不同（各探测一次）、之后严格轮流；不断言哪个 key 先出现。
- `storage_fault_after_admission_lets_the_fallback_finish`：R1 在后台线程发出；用切片 1 的准入探针等到 503，再断言探针的错误码为 `quota_storage_unavailable`，然后放行 B；恢复目录权限后等准入恢复（最长 40 s，与切片 1 的退避用例相同），再等余额 90。
- `no_failover_after_commitment`：A 发出一个内容 chunk 与 usage（total 3）后重置连接；断言错误帧结束、B 未收到、余额 97、修订 2、`demo` 只有一行日志。
- `load_balancer_falls_through_to_each_tiers_model`：“attempt 序号与档位一致”断言为三个请求的 attempt 序列 `[up-a/model-a #1, up-b/model-b #2]`、`[up-b/model-b #1, up-c/model-c-fast #2]`、`[up-c/model-c-fast #1]`（冷却中的档不算 attempt）。
- `load_balancer_tier_ignores_global_strategy` 的普通路由 `slow`：断言 10 个不同 session 的 `slow` 请求都由同一个凭据服务（fill-first），不断言是哪一个。
- `load_balancer_stays_sticky_when_affinity_is_off`：另设 `strategy: round-robin`（`load-balancers` 路由不受它影响），使普通路由 `slow` 上同一 session 的 6 次请求“不粘性”可确定地观察（至少两个凭据）；`fast` 上同一 session 20 次都用同一个 key。
- `invalid_load_balancers_refuse_to_start`：§4.2 第 1–7 条各一例——未知键 `weights`、`name` 含 `/`、两个条目名只差大小写（`load-balancers[1]`）、空 `targets`、目标缺 `/`、未知条目 `up-x`、重复目标；断言非零退出、未监听，输出同时含 `load-balancers[i]` 与字段名（`weights`、`name` 或 `targets`）。
- `slice_one_config_still_serves`：使用 `docs/examples/slice-1.yaml` 原文，只替换三处与主机有关的值（监听端口、额度目录、mock 地址），每处断言恰好出现一次；否则固定端口与目录会与其他用例冲突。
- 共用辅助模块生成的私有目录仍以 `cooker-slice1-` 开头（`service.rs` 原样沿用）。

## 2 切片 轨道 B：共同基础（2026-11-19）

范围：slice-2-plan §10 B 行（§9 第 3 步）。来源 `546ca49d`（`/var/tmp/cooker-baseline-546ca49d`），照搬函数体与测试，文件首行注明来源路径。

完成/剩余清单：

- [x] 读计划 §1、§2（全表）、§2.3–§2.5、§4、§5、§6.2–§6.3 中属于 B 的行
- [x] 完整 `Credential`（ck-provider）（`ck_provider::credential::Credential`；切片 1 的精简 `types::Credential` 保留到汇合第 6/7 步，见下）
- [x] ck-config：多条目、每条目多 key、`models` 字段、`disable-cooling`、`request-retry`、`request-scoped-errors`、每 key `weight`；缺 `base-url` 的条目忽略（改写切片 1 对应单元测试）；`headers`、`proxy-url` 仍拒绝（另加过渡的服务闸门，见下）
- [x] 凭据合成（ck-config 条目 → `Credential`）
- [x] registry 子集与其测试
- [x] ck-quota `canonical_model`
- [x] ck-data-control LCP 纯契约（`Prepared`、`usable`、`Request`/`namespace`/`from_parts`、matcher 专用 helper 与常量、`sha_hex`/`field`）
- [x] ck-provider session/LCP 提取（`prepare`、`lcp_request`）与 `lcp_tests.rs` 中归 ck-provider 的用例
- [x] `namespace_and_session_hashes_match_baseline`（期望值由 546ca49d 代码生成）
- [x] `cargo tree` 断言（ck-quota 无 workspace 依赖；ck-data-control 不依赖 ck-provider/ck-stream）（`tools/check-crate-deps.sh`）
- [x] Cargo.lock 只新增 §2.4 的 sha2 依赖链，版本与基线一致
- [x] 收尾：fmt、clippy -D warnings、全 workspace 测试（含 slice_chat 24 个）

### 记录

文件（新）：`crates/ck-quota/src/upstream.rs`（只有 `canonical_model` 与 1 个新单元测试）；`crates/ck-data-control/src/lcp.rs`、`lcp_tests.rs`；`crates/ck-provider/src/credential.rs`（`ck-core/src/credential.rs` 原样）、`format.rs`（`ck-core/src/format.rs` 原样）、`session/mod.rs`（`ck-wire/src/session.rs`）、`session/resolve.rs`（`ck-server/src/scheduling/session.rs`）、`session/lcp.rs`、`session/lcp_tests.rs`、`credentials.rs`、`credentials_tests.rs`、`registry.rs`、`registry_tests.rs`；`crates/ck-provider/tests/fixtures/lcp_go.jsonl.zst`（原样）、`provider_key_go.json`（原样）、`session_go.json`（`ck-server/tests/fixtures/server_go.json` 的 `session` 键，其余键不属本轨道）；`crates/ck-config/src/compat.rs`；`tools/check-crate-deps.sh`。

函数体改动（其余照搬，只改 `use`、可见性与来源注释）：

- ck-data-control `lcp`：只有 matcher 读的常量与 helper（`DEFAULT_MAX_GROUPS`、`DEFAULT_MAX_PREFIXES`、`MIN_COMPACTION_OVERLAP`、`MAX_TAILS_PER_KEY`、`fallback_environment`、`last_window`、`rolling_prefix_keys`、`sequence_key`、`session_id`、`compaction_session_id`）标 `#[allow(dead_code, reason = …)]`，轨道 S 加入 `Matcher` 后去掉。`Request::new` 拆成 ck-data-control 的 `Request::from_parts(caller_scope, prepared)`（新，只保留旧构造器的两条拒绝：空 caller scope、`!usable()`）与 ck-provider 的 `lcp_request`（旧体：`caller_scope`、`nests_deeper`、`extract`，末行改为调 `from_parts`）。`Prepared::new` 改为 ck-provider 的自由函数 `prepare`（体不变，`Self` → `Prepared`）。`namespace` 的 `crate::scheduling::scheduler::canonical_model` 改为 `ck_quota::upstream::canonical_model`。
- ck-provider `session::lcp`：去掉 matcher 部分（`:23-34`、`:36-38`、`:79-89`、`:687-697`、`:714-719`、`:736-790`、`:807-818`、`:850-1744`）；`nests_deeper` 是 `:820-848`（计划 §2 写的 `:819-850` 含前后各一行空行与 matcher 的首行注释，范围本身没错；上一轮报告说计划写错、应为 `:820-851`，是我数错了），从 ck-data-control 导入 `MAX_TURNS`、`PROBE_WINDOW`、`Prepared`、`Request`、`field`、`sha_hex`。
- ck-provider `json`（切片 1 删掉的部分按需恢复，原样）：`object_members`、`std_valid`、`skip_plain`/`valid`、`json_float`、`go_unquote`、`GoValue`（含 `Drop`），供 session 提取使用；`GoValue` 中未用的 `into_array`、`visit_mut`、`from_json`、`encode_indented`、`marshal_no_html` 不迁入，`parse` 只在测试中编译（`#[cfg(test)]`，供迁入的 `go_value_nesting_limit_and_stack`）。
- ck-provider `gostr`：恢复 `simple_fold`、`to_upper_rune`、`go_eq_fold`（session 提取用；`go_upper` 仍不迁入，其 1 行断言仍不迁入）及其测试断言；并入 `ck-wire/src/gostr.rs` 的 `trim_space`、`lower_bytes`（`decode_rune` 改为 `crate::json::decode_rune`）。`gostr_tables.rs` 恢复 `CASE_ORBIT`，现与基线逐字相同。
- ck-provider 计数分配器：基线 `ck-wire/src/lib.rs` 的 `alloc_count` 移入 `lib.rs`（session 测试用）；同一测试二进制只能有一个 `#[global_allocator]`，因此 `codec/chat/request_index.rs` 测试里的同样实现删去，`allocated()` 改为调 `crate::alloc_count::bytes()`。
- ck-provider `session/resolve.rs`：`axum::http` → `http`；fixture 路径改为 `session_go.json`；两处注释中的模块路径。
- ck-provider `credentials`（`config/credentials.rs` 摘取）：输入由原始 YAML 改为 ck-config 的 `CompatEntry`（已去掉缺 `base-url` 的条目并编号，故 `continue`/`index += 1` 移到 ck-config）；`Key`、`Draft` 只留 OpenAI 兼容族设置的字段（`origin`、`headers`、`proxy_url`、`excluded` 等去掉：`headers`/`proxy-url` 在 ck-config 拒绝，`proxy` 固定为空串，仍参与 ID 计算，与旧值相同）；`rules_json` 读类型化的规则；`raw_models` 改为由类型化的 `CompatModel` 生成（只写非默认字段，`name` 总写；registry 的 `ConfigModel` 全部字段 `serde(default)`，读出相同；与旧值的差异：模型 `name`/`alias` 已被 ck-config 去空白）。provider 名用 `go_lower`（§2.5 的决定已履行于合成路径）。
- ck-config：`compat` 模块读取全部条目（新写，字段与规则照 `openai_compat`、`weight_error`，类型检查照 546ca49d `Config::parse` 在合成之前做的 `coerce_typed_scalars` 与 schema `walk_at`）。更正上一轮的记录：上一轮写“类型错的字段旧代码按未设置读取”不对——546ca49d 的 `Config::parse`（`config.rs:561-586`）先按 `schema.json` 检查字段类型，类型错报 “has an invalid type”，`credentials.rs` 的宽松读取只在通过检查之后发生。用 546ca49d 构建（`/var/tmp/slice2B-basecfg`，`src/main.rs` 与 `cases.txt`）逐项实测后：
  - 收窄（已改回）：bool 字段 `disabled`、`disable-cooling`、`models[].image`、`models[].force-mapping`、`models[].thinking.zero-allowed`、`models[].thinking.dynamic-allowed` 上一轮只收 YAML 布尔值；旧代码还收 YAML 1.1 写法（`y`、`Y`、`yes`、`Yes`、`YES`、`on`、`On`、`ON` 及对应的否定，带不带引号都算，`schema.rs:44-50` `go_bool`，`:74-83` 改写为布尔值）。现照搬 `go_bool` 到 `yaml.rs`，测试 `yaml_1_1_bools_and_float_ints_read_as_before` 每个字段一例（另加 6 种写法）。旧代码无对应的警告或日志。
  - 宽于旧代码（已改为一致）：缺 `base-url` 的条目上一轮不检查其他字段；旧代码先检查所有条目再忽略。测试为 `weights_and_field_types_are_checked` 末行。
  - 与旧代码相同、保留的拒绝（旧构建同样拒绝，逐行见该测试）：int 字段（`priority`、`request-retry`、`models[].max-context-length`、`thinking.min/max`、`request-scoped-errors[].status`）收整数或浮点（截断），字符串（含 `'5'`）拒绝；bool 字段的 `'true'`、`1`、`x` 拒绝；string 字段收任意标量，列表/映射拒绝；列表字段非列表拒绝，`null` 为空；`weight` 只收整数、上限 1000000（`document.rs` 在类型改写之前检查，`2.5` 与 `'3'` 都拒绝）。报错文字与旧代码不同（旧为 “config.<path> has an invalid type”），位置相同。
  - 宽于旧代码（未改，切片 1 的决定）：旧 `Config::parse` 要求每个 `openai-compatibility` 条目有 `keys` 列表（`document.rs:155-157`、`schema.rs:243-249`，缺 `keys` 或 `keys: null` 报 “keys must be a list”）；切片 1 的 F1 接受缺 `keys` 与 `keys: null`。不是收窄，留给父代理判断。`base-url` 缺失由报错改为忽略（恢复旧语义）。未知设置的报错文字由 “not part of the first slice” 改为 “not part of this slice”（§4）。`compat_entries(text)` 是新的公开函数：同样的检查但没有服务闸门，供合入前构造多目标凭据与测试（轨道 S 的跨界用例也可用）。

过渡接缝（父代理 2026-11-19 决定，汇合第 7 步去掉）：

- 服务闸门：`Upstream::single`（`ponytail:` 注释）在 `Config::parse` 最后拒绝多于一个可用条目、一个条目多于一个 key 或多于一个模型的配置（“multiple upstream targets are not served yet (slice 2 merge step)…”），没有可用条目时报 “has no usable entry”。主线在合入之间不会悄悄只服务第一个目标；轨道 A 的 slice_route 用例仍在启动时被拒绝。单元测试 `the_serving_gate_refuses_more_than_one_target`。
- `Config::upstream()`、`Upstream`、`Upstream::credential_attributes`、ck-config 的 `openai_compat_provider`（Rust 小写）保留给 ck-server `flow.rs:75-79`；ck-server 在本轨道禁止修改。
- 精简的 `ck_provider::types::Credential { provider, attributes }` 保留（ck-server 用结构体字面量构造），完整 `Credential` 在 `ck_provider::credential`；§2.5 的替换在第 6/7 步。

迁入的测试：

- ck-provider `session::lcp`：`lcp_tests.rs` 的 `deeply_nested_turns_skip_the_matcher_without_overflowing`（`:86`）、`tool_parts_sort_by_value_then_digest`（`:224`）、`canonical_turns_and_fingerprints_match_go`（`:315`），3 个；改动：`Prepared::new` → `prepare`、`Request::new` → `lcp_request`，去掉只给 matcher 用的 `HashMap`/`Duration`/`Instant` 导入。`lcp_tests.rs` 其余 4 个（`:117`、`:209`、`:262`、`:282`）与 `prepared`/`go_match` helper 归轨道 S。
- ck-provider `session`：`ck-wire/src/session.rs` 的 3 个；`scheduling/session.rs` 的 `identity_matches_go`（`:70`）1 个。
- ck-provider `json`：`valid_sees_string_bytes_in_every_word_lane`、`go_value_nesting_limit_and_stack`，2 个（原样）。
- ck-provider `credential.rs` 文件内 1 个（原样）。
- ck-data-control：`namespace_and_session_hashes_match_baseline`（期望值由 546ca49d 函数体按行号抽出编译运行打印，`/var/tmp/slice2B-hashgen`）与 `from_parts_refuses_what_the_old_constructor_refused`（新）。
- ck-quota：`canonical_model_drops_only_a_terminal_thinking_suffix`（新）。
- ck-config：改写切片 1 的 `exactly_one_upstream_key_and_model` → `the_serving_gate_refuses_more_than_one_target`，`the_upstream_needs_a_base_url_and_model_name` → `an_entry_without_a_base_url_is_ignored`；`settings_outside_the_slice_are_refused` 的 `prefix` 例改为 `headers`、`proxy-url`、未知模型字段 `is-compat`，报错文字改为 “this slice”；新增 `every_entry_key_and_model_parses`、`weights_and_field_types_are_checked`。ck-config 共 24 个（第二轮加 `yaml_1_1_bools_and_float_ints_read_as_before`，`weights_and_field_types_are_checked` 扩为旧构建实测的各项拒绝）。
- ck-provider `credentials`：新增 `every_key_is_a_credential_in_go_order`、`provider_names_lowercase_like_go`（期望 ID 由 Python hashlib 按 Go `StableIDGenerator` 公式算出）。

未迁入的用例：`ck-wire/src/json.rs` 的 `set_appends_and_replaces_like_sjson`、`delete_takes_one_neighbouring_comma`、`go_marshal_sorts_keys_and_picks_number_mode`（测的 `try_set_*`、`try_delete`、`canonical`、`encode_indented` 未迁入，切片 1 已如此记录）；`ck-wire/src/gostr.rs` 的 `query_escape_and_values_encode_follow_go`（url 编码不在本轨道）；`config/credentials.rs` 的测试全部测其他族或 registry（`config_models_reach_the_registry_like_go` 测 codex 族；其余测 vertex、OAuth、auth 文件），不迁入。

Cargo.lock：只新增 `sha2 0.10.9`、`digest 0.10.7`、`block-buffer 0.10.4`、`crypto-common 0.1.7`、`generic-array 0.14.7`、`typenum 1.20.1`、`cpufeatures 0.2.17`、`version_check 0.9.5`，全部与 546ca49d 的 `Cargo.lock` 同版本；没有删除或升级。新 workspace 边：ck-provider → ck-config、ck-data-control、ck-quota；ck-data-control 新增 sha2。

验证（2026-11-19 第二轮，`/var/tmp/cnx2-B`）：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets --offline --locked -- -D warnings` 通过；`cargo test --workspace --locked --offline` 541 passed、0 failed（`slice_chat` 24 个 debug 用例全部通过，`a_release_binary_ignores_the_save_gate` 只在 release 编译）；`tools/check-crate-deps.sh` 输出 “crate dependency directions hold”。

registry 子集（`crates/ck-provider/src/registry.rs`、`registry_tests.rs`，fixture `tests/fixtures/provider_key_go.json` 原样）：

- 照搬：`Spec` 结构体（`:60-111`）、`uses_siwc`/`auth_kind`/`is_api_key`（`:202-298`）、`openai_compat`/`provider_key`/`credential_prefix`（`:300-332`，`openai_compat_provider` 改指 `crate::credentials`）、`ConfigModel`/`config_thinking`/`config_models`（`:334-408`）、`wildcard`（`:511-545`）、`normalize_modalities`（`:621-628`）、`normalize_thinking`/`compat_models`（`:833-907`）、`apply_prefix`（`:981-1006`）、`Registration`/`Suspension`/`listable`/`Client`（`:1208-1262`）、`Registry` 的 `register`、`model_providers`、`providers`、`client_supports`、`has_client`、`client_model`、`client_provider`、`info`、`available_by_provider`、`ids`、`AliasResult` 到 `state_model`（`:1488-1755`）；`ThinkingSupport`（`registry.rs:38-53`）；`canonical_model` 用 ck-quota 的。
- 改动：`models_for` 只留 OpenAI 兼容分支，签名由 `(cfg, aliases, c, now)` 改为 `(force_model_prefix, c, now)`，其他 provider 返回空（旧分支需要静态目录与各 provider 频道）；`Registry::build` 由 `(cfg, credentials)` 改为 `(force_model_prefix, credentials)`（`routing.force-model-prefix` 的解析属轨道 S），不再读 OAuth 别名表；`execution_models`、`selection_model` 去掉 `cfg_aliases` 参数，非配置凭据的 OAuth 分支（`resolve_oauth`）改为“不解析”（本切片没有 OAuth 凭据），`resolve_oauth`、`same_lower` 不迁入。
- 不迁入（需要静态目录、其他 provider 或 OAuth）：`Spec::from_static`、`to_info`、`thinking_value`、`account_info`、OAuth 别名（`OAuthAlias`、`global_aliases` 等）、排除（`excluded_for`、`apply_excluded`）、各频道与内建模型、`build_config_models`、`apply_aliases`、web search 提示、`available`/`available_with`/`resolve_auto`/`responses_web_search`、`for_each_model_name`、Vertex 函数。
- 迁入的测试（7 个）：`compat_provider_key_follows_go`（`:1976`，原样）、`compat_provider_lookup_lowercases_like_go`（`:2007`，配置经 `compat_entries` + `from_config`）、`api_key_aliases_use_lowercase_keys_before_fold`（`:2032`，OpenAI 兼容 3 段同上；Claude 2 段的凭据改由测试 helper `config` 构造，带合成会写入的 `models`）、`config_models_and_force_mapping`（`:2130`，`execution_models` 部分原样；注册部分改用同样 `models` 的 OpenAI 兼容凭据；Claude 专有断言 `user_defined`、`owned_by` anthropic、静态目录 thinking 不迁入）、`compat_pools_rotate_through_every_name`（`:2169`）、`wildcard_matches_go`（`:2186`，原样）、`prefixes_follow_go`（`:1910` 的前缀部分，改用带 `prefix: team` 的 OpenAI 兼容凭据，`mid` 为配置别名）。改写的用例的期望值都由 546ca49d 构建对同样输入打印（`/var/tmp/slice2B-basecfg/src/bin/reg.rs`）；其中 `prefixes_follow_go` 的 `state_model` 结果为 `team/mid`（配置凭据的 selection 不走别名），与旧构建一致，不是旧测试里 OAuth 凭据的 `claude-sonnet-5`。`credentials_tests.rs` 的 ID、属性与元数据也经同一程序与 546ca49d 输出逐项一致。
- `:1910` 其余部分（排除、OAuth 别名与 fork）与 `:1956`、`:2078`、`:2118` 等不在 §6.2 的 B 列表中，不迁入。


## 2 切片 轨道 S：scheduler 四处拆分（2026-11-19）

计划 `slice-2-plan.md` §2.1 全表与 §10 S 行。基线 `ck-server/src/scheduling/*@546ca49d`。完成/剩余清单（随做随勾）：

- [x] ck-quota `upstream::windows`：`Windows`/`WindowId`/`Rollover`、`order`、`Probes`、`probed`（`:31-68`、`:226-257`，照搬）。**偏离（本地）**：`Window`、`FALLBACK_WINDOW`、`exhausted_until`、`window_length`、`reset_time`（`:70-121`）不进 ck-quota——`reset_time` 用 `chrono::DateTime::parse_from_rfc3339`，ck-quota 只允许 fastrand 一个外部新依赖，且这些只被 `observed` 使用；随 `observed` 归 ck-provider `quota_signals`（尚未做，见下）
- [x] ck-quota `upstream::cooldown`（`Cooldown`、`QuotaKind`、`quota_block`、`Trust`、`accept`、`PROBE_HOLD`、`MAX_TRUST_WINDOW`、`until`、`newer_than`、`quota_backoff`、`bound`、`transient`，照搬；`transient` 的参数 `&Policy` → `&CoolingRules`）与 `upstream::state`（`apply`、`extend_siblings`、`record_dispatched`，改签名）。函数体改动逐条：凭据 `c.id` → `cid: &str`；`Outcome::Success/Failure` → `Observed::Success/Failure`，`Outcome::Cancelled | Outcome::Neutral(_)` → `Observed::Neutral`；`policy.error_action(c, error)`（`:1361`、`:1443`）→ `error.action`；`policy.cooling_disabled(c)`（`:1362`、`:1454`）→ `error.cooling_disabled`，`disabled = .. && !action.force_cooldown` 原样；`classify::credential_scoped/go_status/error_text/is_model_support/is_cloudflare/is_invalid_grant`（`:1363`、`:1445-1457` 等）→ `Failed` 的同名预算字段（ck-provider 计算）；`policy.max_trusted_cooldown`/`transient(policy, ..)` 读 `CoolingRules`
- [x] ck-quota `Upstream`（`std::sync::Mutex<State>`；`State` 为旧 `Scheduler` 的配额半）：`quota_cooling`/`wait`/`cooling`/`last_error`/`retry_eligible`、`accept_probe`/`accept_probe_picked`/`outside_selection_generation`/`reserve_probe`、`dispatch`、`records`/`restore`/`CooldownState`、`recover_after`、`cooldowns_of`/`reset_cooldowns`/`clear_unauthorized` 照搬（仅 `c.id` → `cid`）。改签名：`admits(member, strategy)`（`policy.strategy` → 路由实际策略，`weight(c)` → `Member::weight`）；`reject_tokens(id, tokens)`/`tokens_rejected(member)` 存并比较 `Member::tokens` 指纹（旧存 `Arc<Credential>` 并调 `credentials_changed`）；`records(id, provider, ..)`（旧读 `c.provider`）；`clear_disabled(&[(id, disabled_or_cooling_disabled)])`（旧读 `c.disabled` 与 `policy.cooling_disabled(c)`）；`reconcile(&[id])` 与 `reset(id)` 不再碰 affinity/LCP（`:1721-1722`、`:1937-1938` 归 `Selector`，未做）。`Upstream::ready`/`unavailable` 为旧 `runtime/state.rs:1435-1458` `ready` 的可用性部分（按 `Member::model`）。`Record`/`Quota`/`LastError` 数据结构自 `cooldown_store.rs:8-63`，去掉 serde 属性（持久化 9.1 不接线）
- [x] ck-quota `upstream::distribute`：`Member` trait、`Strategy`（新增 `Random`，ck-quota 侧 `#[default]` 为 `Random`）、`Rotation`（照搬）、`pick_within` 全部策略（改签名：`&Credential` → `&dyn Member`，`ranks(c)` → `*c.windows()`）、跨 provider 分组（`:1155-1211`，改签名；`Selection::provider_keys()` 与 `canonical_model(selection.model)` 改由调用方传 `providers` 与 `route`）。新代码：`Random` 在档内按 id 排序后用注入的 `fastrand::Rng` 均匀取一个，不读写轮转状态；`pick_within`/跨 provider 的 `FillFirst` 分支并入 `Random`（不可达，穷尽匹配）。clippy `let_and_return`：旧 `let picked = ..; Some(picked)` 改为直接返回块值
- [x] ck-quota `Upstream::acquire(Choice::Fresh{tier,strategy,providers,route}|Choice::Sticky{member})`：一次锁内可用性复核（`State::is_ready`：`wait(id, Member::model)` 为空且令牌未被拒）→ `distribute` 或沿用 → `reserve_probe(id, Member::model)` → `dispatch`，返回 `Acquired { index, generation, seq }`；`None` 表示该档/该绑定不可用且不消耗序号。接口与 §2.3 示意的差异（均为本地命名，不影响汇合轨道接缝）：`Stamp` 写作 `u32` 字段 `generation`；`availability` 写作 `ready(&[&dyn Member])` 与 `unavailable(&[&dyn Member]) -> Unavailable{cooldown, wait, cause}`（旧 `ready` 失败分支原样）；`Observed` 写作 `enum { Success, Neutral, Failure(Failed) }`，字段同 §2.3 并多 `go_status`（旧 `apply` 同时用 `ExecError::status` 与 `go_status`）。新增用例 4 个（`acquire_rechecks_availability_reserves_the_probe_and_stamps_the_dispatch`、`random_is_uniform_over_the_tier_and_seeded`、`sticky_acquire_leaves_the_rotation_alone`、`rejected_tokens_hold_until_the_fingerprint_changes`）
- [x] ck-provider `classify`（续做中完成 `error_action`/`classify`，见下）：`crates/ck-provider/src/classify.rs` 为 `classify.rs` 全文照搬（含文件内 5 个用例，通过；rustfmt 后与基线只差 13 行：`ck_core::exec` → `crate::error`、`ck_core::gostr` → `crate::gostr`、`ck_exec::claude::THREAD_NOT_FOUND` → 本地常量 `THREAD_NOT_FOUND`（字面量取自 `ck-exec/src/claude/thread.rs:24`，Claude 执行器尚不在本 workspace）、`scheduler::canonical_model` → `ck_quota::upstream::canonical_model`）。`retry_status` 已在 ck-quota（`upstream::retry_status`，照搬）。**未做**：`ErrorRule`/`ErrorAction`/`error_action`（`:422-441`、`:534-582`）及 `ExecError → ck_quota::upstream::Failed` 的构造、用例 3863（需 `oauth.request-scoped-errors` 配置，本切片 ck-config 不识别 `oauth`）、3884、3904
- [x] ck-provider `candidate`：`ProviderCandidate`（metadata/priority/weight/retry_limit/cooling_disabled/compat_cooling/tokens 指纹/model/selector names/windows），实现 `Member` 与 `Candidate`；候选合并（续做，见下）
- [x] ck-provider `quota_signals::observed`（`crates/ck-provider/src/quota_signals.rs`）：`Windows::observed`（`:122-230`）改为自由函数 `observed(provider, signals, observed_at, now) -> ck_quota::upstream::Windows`（函数体不变，`Self {` → `Windows {`），连同 `FALLBACK_WINDOW`/`Window`/`exhausted_until`/`window_length`/`reset_time`（`:70-121`，照搬；见上文偏离）。迁入用例：4276、4633、4662、4689、4706（照搬，`Windows::observed(` → `observed(`，测试模块内为 `super::observed(` 以免与局部变量 `observed` 同名遮蔽）与自 ck-quota 组改去向的 soonest-reset 6 个：4354、4393、4412、4461、4506、4554（断言不变；旧 `Scheduler::pick_ranked` 由测试 `Picker` 经公开的 `Upstream::acquire(Choice::Fresh{strategy: SoonestReset})` 实现，`Ranks` 闭包结果写入测试 `Member::windows` 快照；这些用例不记录冷却，因此 `acquire` 多出的可用性复核与 `reserve_probe` 为空操作）。ck-provider 新增 dev-dependency `fastrand = "2"`（已锁定的 2.5.0，`Cargo.lock` 只在 ck-provider 依赖表多一行，无新包）。消融 43（ck-quota 半）：`pick_within` 不写 soonest-reset 探测标记 → 4393、4354、4554、4412、4506、4461 全部失败
- [x] ck-config `routing`（`crates/ck-config/src/routing.rs`，`Config::routing()`、`Config::load_balancers()`）：`Strategy`（配置侧，`#[default] Random`）、`Routing`（旧 `Policy` 的路由字段，去掉 `CoolingRules` 两项之外仍保留 `transient_error_cooldown_seconds`/`max_trusted_cooldown` 原值供组装层构造 `CoolingRules`；`compat_disable_cooling`、`oauth_request_scoped_errors` 属 ck-provider）、`RawRouting`/`normalize`（改签名：`session_affinity: Option<bool>`；体内改动：未设置/空白与新值 `random` → `Random`（旧 `SoonestReset`），`unwrap_or(true)` 的生效 affinity 代入 subagents 公式；其余照搬）、`DEFAULT_TRUSTED_COOLDOWN`/`trusted_cooldown`（体内改动：`tracing::warn!` 去重改为推入 `Routing::warnings`——ck-config 无日志依赖，组装层打印；无热重载故“每值一次”等价）、`parse_duration`（`ck-core/src/config/validate.rs:193-277`，照搬）、`providers`（`provider_policy.rs:27-58` `parse` 照搬，`v["order"]` 索引改 `v.get(..)`，`go_eq_fold` 改为本地 `eq_fold`（审查修复 1 后为 `go_eq_fold` 本身）；重复选择器的提示推入 `warnings`）；`problems`/`login_file`（`:151-194`）需要凭据与登录文件，属 ck-data-control/9.x，未迁。`load-balancers` 解析与 §4.2 校验 1–7（D7：同一 provider 两个目标启动拒绝）；D8（LB 名接管裸名）与 D9（全局 exclude 作用于 LB 目标）是选择期行为，属 ck-data-control `balance`（未做）。**设置表**：新增 `routing.{strategy,force-model-prefix,session-affinity,session-affinity-ttl,session-affinity-subagents,providers.{exclude,order},retry.*,cooldown.{disable-cooling,transient-error-cooldown-seconds,max-trusted-cooldown}}` 与顶层 `load-balancers`；`routing.cooldown.save-cooldown-status` 仍拒绝（持久化 9.1，不静默忽略）。**切片 1 用例改动**：`tests.rs` `settings_outside_the_slice_are_refused` 的 `routing: {strategy: round-robin}` 行改为 `routing.cooldown.save-cooldown-status`（routing 现在被识别）。~~**偏离（本地）**：`eq_fold` 是 Go `EqualFold` 的本地实现…~~ 已由审查修复 1 取代：`eq_fold` = `gostr::go_eq_fold`。迁入用例 2215（改预期：`""`/`" "` → `Random`，加 `" Random "`；未设置 affinity 下 `subagents: Some(false)` 现在生效，另加显式 `Some(false)` 时忽略的断言；审查修复 3 改为显式 `Some(false)` 保留）、2289、2445（照搬）；新增 `load_balancers_parse_tiers_left_to_right`、`same_provider_in_two_targets_refuses_to_start`、`load_balancer_shapes_and_targets_are_checked`、`unset_routing_is_random_and_sticky`（未知字符串仍 round-robin、显式 false 保持、unset subagents 为 true）。消融 46：去掉第 7 条 → `same_provider_in_two_targets_refuses_to_start` 失败
- [x] ck-data-control（续做中完成，见下）：`select::affinity`（`affinity.rs` 全文照搬，与基线逐字相同，3 个文件内用例 `:245`、`:270`、`:286` 通过）；`select::strategy(load_balancer: bool, configured) -> ck_quota::upstream::Strategy`（穷尽映射，LB 路由恒 `Random`；与 §2.3 示意 `strategy(route: &RouteMatch, ..)` 的差异：`RouteMatch` 尚未建立，先以布尔参数表示“是否 `load-balancers` 路由”，`RouteMatch` 落地时改为读其字段——本地改动）；新增用例 `configured_strategies_map_one_to_one_and_load_balancers_are_random`；消融 49（`RoundRobin` 映射为 `Random`）与 54（LB 路由走全局策略）均使其失败。**未做**：`Candidate` trait、`Failure`/`Observed` 映射、`Outcome`、`AcquireError`、`RouteMatch`/`SessionKeys`、`lcp::Matcher`（`lcp.rs:851-1744`）、`balance`
- [x] ck-data-control `Selector`：`pick`（绑定 → 分档 → `acquire` → 写绑定）、`record`（先 `apply` 再 `session_result`）、`accepted`、`configure`、`reset`/`reconcile` 协调（续做，见下）
- [x] 64 个 scheduler 用例全部迁入：ck-config 3（2215 改预期、2289、2445）；ck-quota 31；ck-provider 17（计划的 9 个：3839、3863、3884、3904、4276、4633、4662、4689、4706，加自 ck-quota 组改去向的 8 个：4354、4393、4412、4461、4506、4554、3467、3752）；跨界 13 在 `selection.rs`（4231 改预期）。另 2334 的 weight/admits 半在 ck-provider。`lcp_tests.rs` `:117`、`:209` → ck-data-control，`:262`、`:282` → ck-provider；`affinity.rs` 3 个用例。
- [x] `crates/ck-server/tests/selection.rs`：跨界组 13 个与 §6.3 新增 11 个，共 24 个，全部通过（见下）
- [x] clippy `await_holding_lock = "deny"`：ck-quota、ck-data-control、ck-provider 的 `[lints.clippy]`；三 crate `clippy --all-targets -D warnings` 通过
- [x] §6.4 消融 37–50、54–60 及归 S 的 61–68：全部完成并记录失败的命名用例（39 与 65/68 跨界半由审查修复 4 补齐）
- [x] 收尾：全 workspace test（slice_route 中依赖汇合的用例记录）、clippy、fmt、`tools/check-crate-deps.sh`、Cargo.lock（见文末续做收尾）

ck-quota 迁入用例（`crates/ck-quota/src/upstream/tests.rs`，31 个基线用例 + `canonical_model` 1 + 新增 4，全部通过）：2054、2115、2159、2319、2334、2492、2548、2579、2625、2660、2703、2722、2759、2816、2855、2887、2917、2939、2961、2994、3030、3060、3094、3172、3190、3210、3229、3316、3341、3369、3386。断言与函数体逐字保留，只换测试工具：`cred(id)` 为 deref 到 id 的测试 `Member`；`ExecError`/`Outcome`/`Policy`/`Selection` 为测试替身；`Outcome → Observed` 经 `go_classify`（基线 `classify.rs` 对纯文本错误的子集，遇 JSON 断言失败，避免在 ck-quota 复写完整分类器）；旧 `record`/`record_picked`/`pick` 为测试 `impl State`，`record_dispatched` 的测试调用改名 `record_dispatched_t`（换测试类型）；`records(&c, ..)` 加 `"claude"` provider 参数。2334 的 weight 解析与 `admits` 判定（`for v in [json!(0) ..]` 与两个 `weight(..)` 断言）依赖 ck-provider 的 metadata 解析，拆到 ck-provider（未做）。

**ck-quota 组 39 个中 8 个改去向（原因：输入来自 ck-provider，ck-quota 不能依赖它）**：4354、4393、4412、4461、4506、4554（soonest-reset，输入经 `Windows::observed` 与 `claude(..)` 头解析）→ ck-provider `quota_signals` 测试，经 `Upstream::acquire` 驱动；3467 `cooldowns_match_go_mark_result`（Go fixture 的 JSON 错误需完整分类器）与 3752 `forced_cooling_uses_fallback_and_quota_does_not_reuse_transient_state`（凭据 metadata 的 `request_scoped_errors` 与 `disable_cooling`）→ ck-provider（真实 `classify` + `candidate`）。状态：未迁（ck-provider 部分未做）。

§6.4 消融（S，ck-quota 部分；草稿副本 `/var/tmp/slice2S-abl/ws`，每项单独改一处、跑后还原；命令 `cargo test -p ck-quota --lib`，另注明者除外）：

| 项 | 改动 | 失败的命名用例 |
| --- | --- | --- |
| 38 | `record_dispatched` 用当前 `generation`/`dispatched` 代替传入的选择时戳与发送序号 | 3094 `a_success_dispatched_before_a_cooldown_keeps_it`、2887 `outside_selection_leases_answer_no_bounded_window`、2917 `generations_compare_across_the_wrap`，另 2759、2816、3172 |
| 42（ck-quota 半） | `distribute` 每次选择先清空 `rotations`/`cursors` | 2319 `rotation_tracks_previous_identity_and_provider_model_keys`、2334 `smooth_weights_keep_signed_credits_across_temporary_exclusions`、`sticky_acquire_leaves_the_rotation_alone`（`configure` 不调 `reset_rotation` 的一半随 `Selector`，未做） |
| 45 | (a) ck-quota 加 `ck-config` 依赖（同时更新 lock）→ `tools/check-crate-deps.sh` 退出 1（“ck-quota depends on workspace crates”）；(b) ck-quota 内持 `Upstream` 锁跨 `.await` → `cargo clippy -p ck-quota -D warnings` 报 `await_holding_lock` | 脚本与 clippy 失败。附注：脚本里 `$(tree .. \| grep .. \|\| true)` 在 `--locked` 失败时会吞掉 cargo 错误而通过（未更新 lock 的第一次尝试即如此），该脚本属 B，未改，报告父代理 |
| 56 | `acquire` 新选路径不调 `reserve_probe` / 粘性路径不调 | 新选：`one_probe_per_expired_bounded_window_fresh`；粘性：`one_probe_per_expired_bounded_window_sticky`、`acquire_rechecks_availability_reserves_the_probe_and_stamps_the_dispatch` |
| 62 | `apply` 内 `disabled = cooling_disabled`（去掉 `&& !force_cooldown`） | `forced_cooldown_overrides_the_account_cooling_switch`（3752 的迁入版本与 `selection.rs` 用例未做） |
| 65/68（ck-quota 半） | `acquire` 的可用性复核按 `route` 而不是 `Member::model` | `each_candidate_is_checked_under_its_own_model_key`（ck-quota 版） |
| 65/68（跨界半，审查复现后本轨道重跑） | ck-provider `ProviderCandidate::model()` 返回 `route_model`（冷却键错成路由模型） | `bare_and_prefixed_routes_keep_separate_rotation_cursors`（审查日志 `/var/tmp/review-slice2S-ablation-model-boundary.log`） |
| 67（ck-quota 半） | 轮转键改用 `ready[0].model()` | 2319 `rotation_tracks_previous_identity_and_provider_model_keys` |

未做（依赖未完成的 `Selector`/ck-provider/ck-config）：37、39、40、41、43、44、46–50、54、55、57、58、59、60、61、63、64、66，以及 42/65/67/68 的跨界半。

### S 收尾状态（2026-11-19 16:50 UTC，第一次时限；已被下方“续做收尾”取代）

- 完成：ck-quota `upstream` 全部（windows、cooldown、state、distribute、records、`Upstream::acquire`、`Member`、`Observed`/`Failed`、`CoolingRules`）；ck-config `routing.rs`（含 `load-balancers` 校验 1–7）；ck-provider `classify.rs`（照搬）与 `quota_signals`；ck-data-control `select::affinity` 与策略映射；三 crate 的 `await_holding_lock = "deny"`。
- 未完成（按 §2.1 仍需做）：ck-provider `candidate`（`ProviderCandidate`、令牌指纹、候选合并、`Member`/`Candidate` 实现）与 `error_action`；ck-data-control `Candidate`、`Failure → Observed`、`Outcome`、`AcquireError`、`RouteMatch`/`SessionKeys`、`lcp::Matcher`、`balance`、`Selector`（`pick`/`record`/`accepted`/`configure`/`reset`/`reconcile`）；`crates/ck-server/tests/selection.rs` 与跨界 13 例；ck-provider 组 3839、3863、3884、3904 与 2334 的 weight/admits 半、3467、3752；`lcp_tests.rs:117`、`:209`、`:262`、`:282`；消融 37、39、40、41、44、47、48、50、55、57–61、63、64、66 与 42/65/67/68 的跨界半。
- 用例计数（本轨道迁入/新增）：ck-quota 31 基线 + 1 + 8 新增 = 40（lib）；ck-config 3 基线 + 4 新增；ck-provider 11 基线（5 observed + 6 soonest）+ classify 文件内 5；ck-data-control affinity 3 + 1 新增。64 个 scheduler 用例中已迁 45 个（ck-quota 31、ck-config 3、ck-provider 11），未迁 19 个（ck-provider 组 4 个、3467、3752、跨界 13）。
- 全 workspace `cargo test --locked --offline --no-fail-fast`：610 通过（含 quota_signals 后的复跑）；失败 36：`slice_route` 35 个（全部是“multiple upstream targets are not served”，B 的过渡服务闸门，需汇合轨道），`quota_cli::init_refuses_an_unknown_ref_and_an_invalid_config` 1 个（该用例断言 `routing: {}` 被拒为 unsupported setting；本轨道按 §4 开始识别 `routing`，错误变为“no usable entry”——用例在禁止触碰的 `crates/cooker` 内，需父代理/汇合轨道把预期改为仍被拒绝的设置，例如 `routing.cooldown.save-cooldown-status`）。`slice_route` 通过 4 个：`disabled_entry_is_never_selected`、`same_provider_in_two_targets_refuses_to_start`、`invalid_load_balancers_refuse_to_start`、`slice_one_config_still_serves`。
- clippy `--workspace --all-targets -D warnings`、fmt、`tools/check-crate-deps.sh` 通过；`Cargo.lock` 只有 ck-quota 与 ck-provider 依赖表各多一行 `fastrand`（2.5.0 已锁定，无新包、无版本变化）。

### S 续做（2026-11-19 16:53 UTC 起，父代理授权）

- [x] `tools/check-crate-deps.sh`：`cargo tree` 的结果先单独赋值（不在管道里），失败时打印 `cargo tree -p <crate> failed` 并以 2 退出；之后才在已捕获的文本上 `grep .. || true`。演示（草稿副本 `/var/tmp/slice2S-abl/ws`）：给 ck-quota 加 `ck-config` 依赖但不更新 lock → `--locked` 报 “cannot update the lock file” 且脚本退出 2（旧脚本此时打印 “crate dependency directions hold” 并退出 0）；更新 lock 后同一违规 → “ck-quota depends on workspace crates: ck-config” 并退出 1；真实工作区退出 0。
- [x] `crates/cooker/tests/quota_cli.rs` `init_refuses_an_unknown_ref_and_an_invalid_config` 唯一一处预期：`routing: {}`（本切片起被识别）改为仍不支持的 `model-routers: []`，断言 `unsupported setting config.model-routers`（父代理授权，`crates/cooker` 其他内容未动）；`cargo test -p cooker --test quota_cli` 7 通过。
- 后续检查（**已由审查修复 1 处理**，下文为当时记录）：ck-config `routing::eq_fold` 是 Go `strings.EqualFold` 的本地实现（ck-config 无 workspace 依赖，不能用 ck-provider 的 `gostr`）。ASCII 名称与 `gostr::go_eq_fold` 等价；非 ASCII 的特殊折叠（`ſ`/`s`、`K`（U+212A）/`k`、`ß` 等多字符大小写）未逐一与 Go 核对，可能与旧行为不同。只影响 `routing.providers` 重复选择器的提示与 `load-balancers` 的名称/provider 匹配。
- [x] ck-provider `candidate`（`crates/ck-provider/src/candidate.rs`）：`ErrorRule`（照搬）、`ErrorAction` = ck-quota `Action`（同四字段，类型别名）、`metadata`/`priority`/`integer`/`boolean`/`oauth`（照搬）、`retry_limit`/`cooling_disabled`/`provider_cooling`/`error_action`（照搬，`impl Policy` → `impl Rules`；`Rules` 是旧 `Policy` 中这些方法读取的四个字段：`request_retry`、`disable_cooling`、`compat_disable_cooling`、`oauth_request_scoped_errors`，后者本切片为空——ck-config 不识别 `oauth`）、`weight`（照搬）、`compat_cooling(entries)`（改签名：读 ck-config `CompatEntry` 而不是 YAML 文档，过滤条件相同）。新：`classify(error, credential, rules) -> ck_data_control::select::Failure`（旧 `apply` 读取的 `classify` 各函数 + `error_action`）；`token_fingerprint`（`credentials_changed` 的闭包体照搬，比较改为按固定顺序经 ck-data-control `lcp::field` 长度前缀写入 SHA-256，`use_siwc` 三态编码为 `unset`/`false`/`true`）；`ProviderCandidate`（字段同 §2.3 并加 `prefix`、`route_model`；`Debug` 只打印 id、provider、priority、weight、model），实现 `Member` 与 `Candidate`；`admission`（`runtime/state.rs:1600-1621`，去掉执行器检查——本切片每个配置凭据都有执行器）；候选合并 `candidates(registry, credentials, route, targets, rules, windows)`（普通路由：registry 列出的全部 provider 的凭据合并为一个候选集；`load-balancers` 路由：每个目标取同名条目、按目标模型准入，`route_model` 为目标模型）；`route_match(registry, credentials, model, load_balancers)`（LB 名精确、其次小写匹配，D8：LB 名接管裸名）。迁入用例 3839（改：去掉 `proxy-url` 与代理断言——`proxy-url` 在 6.1 前启动拒绝；配置经 `ck_config::compat_entries` 与 `credentials::from_config`）、3863（改：ck-config 不读 `oauth`，按旧 `management::api::policy` 的做法以 `go_lower` 键构造通道表，凭据用 ck-provider `Credential::from_file`）、3884、3904、3467（Go fixture 只取 `cooldown` 段复制到 `crates/ck-provider/tests/fixtures/server_go_cooldown.json`）、3752，以及 2334 的 weight/admits 半（`weight_parsing_and_admission_match_baseline`，另加 Random 下 weight 0 不排除的断言）；新增 `token_fingerprint_matches_credentials_changed`（24 种改动两两组合与旧 `credentials_changed` 的判断逐一一致）、`token_fingerprint_hides_secrets`、`member_and_candidate_values_come_from_the_credential`。测试工具：旧 `Policy`/`Outcome`/`Scheduler` 为测试替身，`record` = `classify` → `select::observed(.., cooling_disabled)` → `Upstream::apply`。ck-quota `Upstream` 新增只读 `quota_cooling`（旧同名）与 `generation()`（旧测试用 `record` 传当前代数）。
- [x] ck-provider `classify`：上文照搬部分加 `error_action`/`classify` 完成。
- [x] ck-data-control `lcp::Matcher`：`Match`、`Limits`、`Group`、`Namespace`、`Matcher` 及辅助函数（`lcp.rs:850-1741`）照搬，只引用同模块契约与常量。`lcp_tests.rs:117`、`:209` 迁入 ck-data-control（照搬；fixture 引用 ck-provider 的 `tests/fixtures/lcp_go.jsonl.zst` 副本，不复制；新增 dev-dependency `serde_json`、`zstd 0.14`，均已锁定）；`:262`、`:282` 迁入 ck-provider（`Prepared::new` → `prepare`，驱动 ck-data-control `Matcher`）。全部通过。
- [x] ck-data-control `Candidate` trait（§2.3 字段，另加 `prefix()` 供 `excludes_direct`；`retry_limit` 为 `Option<usize>`，`None` 回退全局 `request-retry`）、`Failure`、`Outcome`、`observed(outcome, cooling_disabled) -> Observed`（映射）、`AcquireError`（去掉执行器的 `Prepare` 变体，属 ck-server）、`RouteMatch`（`model`、`providers`、`load_balancer: Option<Vec<目标条目名>>`、`retry_round`）、`SessionKeys`（`session`、`parent`、`fork`，加 `subagent`：由调用方用 ck-provider `is_subagent_session` 算出，ck-data-control 不能依赖 ck-provider）、`balance`（`matches`/`excludes`/`excludes_direct`/`out_of_scope`/`rank` 自 `provider_policy.rs:92-138`，`&Credential` → `Candidate::selector_names`/`prefix`/`priority`；`tiers`：LB 路由按目标从左到右分档，其余按 `rank` 降序分组）。`ck_config::routing::eq_fold` 改为 `pub` 供匹配使用。
- [x] ck-data-control `Selector`（重写，分支体照搬）：`pick(Selection{route, session, lcp, exclude}, candidates, now) -> Picked{index, pick: Sticky|Rebind|Fresh, id, model, revision, generation, seq, lcp}`——同一 `Selector` 锁内：旧 `ready` 的资格过滤（disabled、exclude、`out_of_scope`、`retry_limit >= retry_round`、`admits(member, 路由策略)`）→ `Upstream::ready`/`unavailable`（全不可用时旧 `ready` 的 429 冷却/503 形状）→ LCP 绑定（旧 `pick_session`）或会话绑定（旧 `pick_legacy`，`sweep`/`get_and_refresh`/fallback/subagent 规则原样）→ 命中时 `Upstream::acquire(Sticky)`，否则按 `balance::tiers` 依次 `acquire(Fresh)` → 写绑定。`load-balancers` 路由忽略 `session-affinity: false` 始终粘性、策略恒 `Random`。`accepted`（修订检查后 `accept_probe_picked`）、`record`（修订检查 → `Upstream::apply`（`observed(.., candidate.cooling_disabled())`）→ `session_result`，同一锁内）、`configure`（旧条件下 `reset_rotation` + 清绑定 + 重建 matcher，冷却不动）、`reset`（失效 affinity 与 LCP 绑定后 `Upstream::reset`）、`reconcile`、`clear_disabled`（由 `Candidate::disabled || cooling_disabled` 算布尔值）。与 §2.3 示意的差异（本地）：`pick`/`record` 的请求参数合为 `Selection<'_>` 结构；`record` 另需 `Selection`（旧 `session_result` 读 `selection`）。
- [x] `crates/ck-server/tests/selection.rs`（ck-server `src/` 未动；ck-server `Cargo.toml` 新增 dev-dependency `fastrand = "2"`，已锁定）。新增 §6.3 用例 11 个：`record_applies_cooldown_before_releasing_binding`、`stale_revision_result_is_ignored`、`per_account_cooling_override_reaches_the_quota_transition`、`reset_invalidates_bindings_and_clears_cooldowns`、`first_response_frees_the_probe`、`failure_between_pick_and_send_keeps_the_newer_cooldown`、`bare_and_prefixed_routes_keep_separate_rotation_cursors`、`load_balancer_tier_ignores_global_strategy_and_stays_sticky`（D8 接管裸名、档内随机、`session-affinity: false` 下仍粘性）、`excluded_provider_tier_is_empty`（D9）、`explicit_round_robin_rotates_and_unset_is_random`、`exhausted_candidates_answer_with_the_cooldown_shape`，用真实的 ck-config 路由视图（新增 `ck_config::routing(text)`，与 `compat_entries(text)` 同样不经过渡服务闸门）、ck-provider 凭据/registry/`ProviderCandidate`/`classify`、`Selector`、`Upstream` 组装。跨界组 13 个（2372、2410、3527、3640、3681、3720、4055、4115、4175、4195、4231、4250、4601）函数体照搬，测试工具在 `mod old` 中以真实 `Selector`/`Upstream`/`ProviderCandidate` 重建旧 `Scheduler`/`Policy`/`Selection`：`pick*` → `Selector::pick`（`Ranks` 写入 `Member::windows`、`tag` 的 provider 写入 `ProviderCandidate.provider`）、`session_result` → 新增的 `Selector::session_result`（`record` 的绑定半，旧同名为 `pub`）、`record` → `Upstream::apply`、`configure(prev, next)` → `Selector::configure(next)`、`reset_cooldowns` → `Upstream::reset_cooldowns`。改动：2410 的 `Config::parse` + `Providers::global` → `ck_config::routing(text).providers`；3527 的 `session::resolve`/`Format`/`lcp::Request::new` → ck-provider 的 `session::resolve`/`format::Format`/`session::lcp::lcp_request`，fixture 只取 `affinity` 段复制到 `crates/ck-server/tests/fixtures/server_go_affinity.json`；3640/3681/3720 对内部状态的断言（`s.lcp.find`、`s.affinity.get`、`s.rotations.is_empty`、`s.affinity.is_empty`）改经 `#[doc(hidden)]` 检查方法 `Selector::lcp_find`/`affinity_get`/`affinity_is_empty` 与 `Upstream::rotations_is_empty`（断言本身不变；`affinity::Cache::is_empty` 去掉 `#[cfg(test)]`）；4231 改预期：配置默认为 `Random`，显式 round-robin 仍交替且忽略 reset。登录文件的选择器名（`type`、`type/<file>`、`type/<file>.json`、`type/<account>`）由 `candidate::selector_names` 给出（旧 `Providers::matches`）。

§6.4 消融（续做；草稿副本 `/var/tmp/slice2S-abl/ws`，`batch2.sh`，每项单独改一处、跑后还原）：

| 项 | 改动 | 失败的命名用例 |
| --- | --- | --- |
| 37 | `Selector::record` 不调 `Upstream::apply` | `record_applies_cooldown_before_releasing_binding` 等 9 个 `selection.rs` 用例。附注：在同一把 `Selector` 锁内单纯颠倒 `apply` 与 `session_result` 的顺序不可观察（两者写互不相交的状态）；可观察的颠倒形式（先释放绑定、失败不冷却）同样使 `record_applies_cooldown_before_releasing_binding` 失败 |
| 39 | 无会话路径在 `fresh` 前 `drop(inner)`（释放 `Selector` 锁，`routing` 克隆后调用 `self.fresh`） | `pick_and_record_are_serialised_between_ready_and_distribution`（审查修复 4 移植自审查的 `review_pick_and_record_are_serialised_between_ready_and_distribution`；原记录“确定性用例无法区分”错误：候选在 tier 匹配内暂停即可观察） |
| 40 | `record` 去掉修订检查 | `stale_revision_result_is_ignored` |
| 41 | `observed` 丢弃 `credential_scoped` | ck-provider 3467 `cooldowns_match_go_mark_result` |
| 42（跨界半） | `configure` 不调 `reset_rotation` | 3720 `policy_change_resets_rotation_and_affinity_but_keeps_cooldowns` |
| 43 | 见上（ck-quota 半） | — |
| 44 | `distribute` 的 provider 分组顺序颠倒 | 4250 `soonest_reset_in_mixed_providers_stays_in_the_first_group` |
| 47 | `route_match` 不识别 LB 名 | `load_balancer_tier_ignores_global_strategy_and_stays_sticky` |
| 48 | `out_of_scope` 不对 LB 目标条目应用 exclude | `excluded_provider_tier_is_empty` |
| 50 | `Member::provider` 恒为 `"claude"` | `member_and_candidate_values_come_from_the_credential` |
| 55 | LB 路由的粘性跟随 `session-affinity` | `load_balancer_tier_ignores_global_strategy_and_stays_sticky` |
| 57 | `record` 传发送序号 0（未知）代替选择时取的序号 | `failure_between_pick_and_send_keeps_the_newer_cooldown` |
| 58 | `accepted` 不调 `accept_probe_picked` | `first_response_frees_the_probe` |
| 59 | `Request::from_parts` 不检查 `usable` | `from_parts_refuses_what_the_old_constructor_refused`（`cargo tree` 半见 45） |
| 60 | `Selector::reset` 不失效 affinity | `reset_invalidates_bindings_and_clears_cooldowns` |
| 61 | `record` 恒传 `cooling_disabled = false` | `per_account_cooling_override_reaches_the_quota_transition` |
| 63 | `Rules::cooling_disabled` 只看全局开关 | `per_account_cooling_override_reaches_the_quota_transition` |
| 64 | `field` 去掉长度前缀 | `namespace_and_session_hashes_match_baseline` |
| 66 | 指纹漏掉 `siwc.client_id` | `token_fingerprint_matches_credentials_changed` |
| 67（跨界半） | `Choice::Fresh.route` 用档内首个成员的模型 | `bare_and_prefixed_routes_keep_separate_rotation_cursors` |

未做：39（见表）；65/68 的跨界半（ck-quota 半已做：`each_candidate_is_checked_under_its_own_model_key`；`Selector` 不自行查询冷却，只经 `Upstream::ready`/`acquire`，二者按 `Member::model`）。

### S 续做收尾（2026-11-19 17:37 UTC）

- 全 workspace `cargo test --locked --offline --no-fail-fast`：649 通过，失败 35，全部是 `crates/cooker/tests/slice_route.rs`，原因同为 `cooker quota init … multiple upstream targets are not served`（B 的过渡服务闸门，属汇合轨道）；`slice_route` 通过 4 个：`disabled_entry_is_never_selected`、`same_provider_in_two_targets_refuses_to_start`、`invalid_load_balancers_refuse_to_start`、`slice_one_config_still_serves`。`quota_cli` 7/7 通过。
- 本轨道相关 crate：ck-quota lib 40、ck-config lib 31、ck-provider lib 92、ck-data-control lib 27、ck-server `tests/selection.rs` 24，全部通过。
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`（三 crate `await_holding_lock = "deny"`）、`cargo fmt --all -- --check`、`tools/check-crate-deps.sh` 通过。
- `Cargo.lock`：无新包、无版本变化；只在依赖表多出 `fastrand`（ck-quota、ck-provider、ck-server）与 `serde_json`、`zstd`（ck-data-control 的 dev-dependencies），均为已锁定版本。
- 接口补充（相对 §2.3，均为本地增加，不改汇合轨道的接缝）：`Candidate::prefix`；`SessionKeys.subagent`；`Selection<'_>` 请求参数结构；`Selector::session_result`（`record` 的绑定半）；`#[doc(hidden)]` 检查方法 `Selector::lcp_find`/`affinity_get`/`affinity_is_empty`、`Upstream::rotations_is_empty`；`Upstream::quota_cooling`/`generation`；`ck_config::routing(text)`；`ck_config::routing::eq_fold` 公开。
- 剩余：`clear_disabled`/`reconcile` 无旧用例（9.x 接线时补）。（39、65/68、`eq_fold` 已由下方审查修复处理。）

### S 审查修复（2026-11-19 18:25–18:38 UTC；审查 gpt-6.1-sol 对 47e44bc 判 FIX FIRST）

先写回归，在 47e44bc 上全部失败（日志 `/var/tmp/slice2S-fix/red-47e44bc.log`），再修；每项修复在 `/var/tmp/slice2S-abl/ws` 单独回退（`batch3.sh`，日志 `log3.txt`），命名用例均失败。

1. **`eq_fold` 改为基线简单折叠，Go 字符串助手只留一份。**
   - 移动（`git mv`，内容不改）：`crates/ck-provider/src/gostr.rs` → `crates/ck-config/src/gostr.rs`（`pub mod gostr`），`gostr_tables.rs` → `crates/ck-config/src/gostr_tables.rs`。`go_eq_fold`、`simple_fold`、`CASE_ORBIT` 已于轨道 B 从 546ca49d `ck-core/src/gostr.rs` 恢复，与基线逐字相同（本次 diff 核对），无需再改。
   - 改动：模块注释的 `ck_wire` 一句改为“移入 ck-config”的说明；`trim_space`、`lower_bytes`（来自 546ca49d `ck-wire/src/gostr.rs`）调用 ck-provider 的 `crate::json::decode_rune`，故留在 ck-provider `gostr.rs`，该文件现为 `pub use ck_config::gostr::*;` 加这两个函数（函数体不变）。ck-provider 原有的 `gostr::{GoStr, quote, …}` 调用点不变。`matches_go_case_rules` 测试随文件到 ck-config（ck-provider lib 92 → 91，ck-config +1）。
   - `routing::eq_fold` 体改为 `a.go_eq_fold(b)`（原为 Rust 全大小写展开取交，ß/s、İ/i、ı/I 判等）。
   - `openai_compat_provider` 改用 `name.trim().go_lower()`，即 546ca49d `credentials.rs` 原体；关闭 owner 2026-11-19 延后到 2.x/6.1 的 go_lower 项（见 M1 记录）。
   - 归属：ck-config 是 ck-provider（已依赖它）与 ck-data-control（不得依赖 ck-provider/ck-stream）共同可依赖的最低 crate，且自身无 workspace 依赖，移入不加边；design §4 内没有更合适的现成位置：ck-quota 必须零依赖且不涉配置名称，ck-utils 只放存储辅助且本轨道禁改，ck-stream 禁改。不新建 crate。
   - 回归：ck-config `eq_fold_is_go_simple_folding`（ß/s、ß/ss、İ/i、ı/I、İ/I、ı/i 为假；K/k/K（U+212A）、Σ/ς、σ/ς 为真）、`load_balancer_targets_match_entry_names_by_simple_folding`（目标 `s`/`i`/`I` 不匹配条目 ß/İ/ı；`K` 匹配条目 `K`；`K` 与 `K` 同 tier 视为同一 provider 拒绝）、`the_upstream_carries_the_credential_type_and_attributes` 加 `İX` → `openai-compatible-ix`、`K` → `openai-compatible-k`；ck-data-control `select::balance::tests::selectors_match_by_simple_folding`（exclude `[s,i,I]`、order `[K]` 对 ß/İ/ı 不生效，对 S/i/I、K/k 生效）。
   - 消融：回退 `eq_fold` 旧体 → 前两者与 balance 用例失败；回退 `go_lower` → `the_upstream_carries…` 失败（`openai-compatible-İx`）。
2. **路由布尔值用 `go_bool`。** `bool_at` 对字符串走 ck-config `yaml::go_bool`（546ca49d schema.rs `coerce_typed_scalars`，与 `compat::boolean` 同），其他类型仍报 `must be a boolean`。覆盖全部路由布尔：`force-model-prefix`、`session-affinity`、`session-affinity-subagents`、`cooldown.disable-cooling`。回归 `routing_booleans_take_the_yaml_1_1_spellings`（yes/no、On/Off、Y/n、YES/NO、true/false 被接受；`yEs`、`'true'`、`1`、`[]` 对四项均拒绝）。消融：恢复只收 YAML bool → 该用例失败。
3. **LB 子代理退出不再被改回 true。** `normalize`：`session_affinity_subagents = raw.unwrap_or(true)`，不再是 `!session_affinity || …`（旧公式在普通 affinity 关闭时无人读取该值；切片 2 的 `load-balancers` 路由始终粘性并读取它，plan :402/§4.2）。用例 2215 的显式 `Some(false)` 断言随之改为“保留”（第二次改预期，原因同上）。回归 ck-config `subagent_setting_survives_ordinary_affinity_off`；`selection.rs` `load_balancer_subagent_opt_out_holds_with_affinity_off`（两项皆 false 时子会话 `Pick::Fresh`；只关普通 affinity 时子会话 `Sticky` 到父账户），移植自审查的 `review_lb_respects_explicit_subagent_opt_out`。消融：恢复旧公式 → 这两个与 2215（`normalization_matches_go_runtime_not_example_config`）、`routing_booleans…` 失败。
4. **消融 39 用例。** 审查 scratch 的 `review_pick_and_record_are_serialised_between_ready_and_distribution` 移入 `crates/ck-server/tests/selection.rs`，名为 `pick_and_record_are_serialised_between_ready_and_distribution`（只做格式化与改名）。消融 39（无会话路径在 `fresh` 前释放 `Selector` 锁）→ 失败于 “record must wait until pick finishes”。审查对 65/68 跨界半的复现（`ProviderCandidate::model()` 返回 `route_model` → `bare_and_prefixed_routes_keep_separate_rotation_cursors` 失败）在本轨道重跑同样失败；已记入消融表。

收尾（本次）：workspace `cargo test --locked --offline --no-fail-fast` 656 通过、35 失败（全部 `cooker --test slice_route`，35 条 “multiple upstream targets are not served”）；ck-config lib 36、ck-data-control lib 28、ck-provider lib 91、`selection.rs` 26 全过；clippy `-D warnings`、fmt、`tools/check-crate-deps.sh` 通过；`Cargo.lock` 相对 47e44bc 无变化。

## 2 切片 汇合（2026-11-19）

计划 §10 汇合行（§9 第 6–8 步）。输入：master 76a3a21（轨道 A 的 39 个 `slice_route` 用例、轨道 B 的共同基础、轨道 S 经审查的 scheduler 拆分）。

- [x] M1 ck-quota `Admission`（不可 Clone；`Admission::scope()` 不重复准入；单次结算与饱和不变）、单元测试与消融 51–53；ck-data-control 调用方更新
  证据：`crates/ck-quota/src/lib.rs:145`（`Admission { record }`，只 `#[derive(Debug)]`，无 Clone）、`:156`（`scope()` 不查余额与保存状态）、`:401`（`Quota::admit` 是唯一检查点，返回 `Result<Admission, Refusal>`）；单元用例 `crates/ck-quota/tests/quota.rs:513` `admitted_request_mints_attempt_scopes_after_exhaustion`、`:529` `storage_fault_after_admission_still_mints_and_settles`、`:544` `each_attempt_scope_settles_once`；调用方 `crates/ck-data-control/src/lib.rs:226`（准入）、`:255`（每个 attempt 经 `Admission::scope` 取新 scope）；消融 51–53 见下表。
- [x] M2 移除轨道 B 的服务闸门；请求流改走 registry/Selector（路由匹配、ck-provider 候选、`Selector::pick`、提交点 `accepted`、每 attempt `record` 含 `cooling_disabled`、session/LCP 键：控制 key 用 `ref`、旧 key 用 key 值）；`DataRef` 在 ck-data-control，`Attempt` 不再携带 `Store`；按计划替换精简 `types::Credential`
  证据：闸门移除：`crates/ck-config/src/lib.rs` 去掉 `Upstream`/`Upstream::single`，`crates/ck-config/src/tests.rs:270` `every_target_is_served_and_none_is_required`；请求流 `crates/ck-server/src/flow.rs:89-95`（`Registry::build`、`Rules`）、`:393` `candidate::route_match`、`:411` `candidate::candidates`、`:520` `Selector::pick`、`:845` 提交点 `lease.accepted()`、`:932` `Lease::note` → `Selector::record`（`crates/ck-data-control/src/select.rs:494` `observed(outcome, candidate.cooling_disabled())`）、`:164` session/LCP 范围（控制 key 用 `ref`，旧 key 用 key 值，开放访问为空）；`DataRef` 在 `crates/ck-data-control/src/lib.rs:115`，flow 在 `flow.rs:371`（请求输入）与 `:737`（attempt 输出）解析为流句柄；`crates/ck-provider/src/types.rs:1`、`:56`（`Attempt` 携带完整 `credential::Credential`，无 `Store`）；DataRef 回放用例 `flow::tests::data_ref_replay_matches_the_in_memory_request`（本 worker 新增，见下）。
- [x] M3 ck-server failover 循环（首个可交付字节前换下一候选，之后不换）；每 attempt 一个 finalizer 与一个 `Completion`；RequestId 持有到最后一个 finalizer；客户端完成门只等已提交 attempt（保留切片 1 的 D1–D3）；失败 attempt 的 usage 结算一次；每 attempt 一行日志（不含秘密）
  证据：`crates/ck-server/src/flow.rs:495`（`attempts`：旧 `run_loop` 轮次，`:550` `selection.exclude`，`:584` 提交前失败换下一候选）、`:1246` `Delivery::first`（首个可交付字节即提交，之后的失败只结束已提交的响应体）、`:823` 每 attempt 一个 finalizer、`:1201-1209`（一次 `complete`、`log::settled` 一行、开门、再释放 `attempt.request` 持有的 RequestId）、`:838` 客户端完成门只取已提交 attempt 的门；用例 `no_failover_after_commitment`、`each_attempt_is_charged_once_across_failover`（含本 worker 补的完成门段）、`ordered_targets_fail_over_and_send_the_fallback_model`（同一 request_id 两行、attempt 1/2）、`secrets_and_sessions_stay_out_of_logs`、ck-data-control `attempts_share_the_request_and_each_settles_its_own_scope`（三个 attempt 序号 1–3 共享 RequestId，各结算一次，最后一个释放后才归还）、切片 1 `the_client_finishes_only_after_the_in_memory_debit`。
- [x] M4 `slice_route` 39 个与 `slice_chat` 24 个全部通过；核对轨道 A 的假设（1.5 s 冷却等待；耗尽候选的错误体与 546ca49d 一致）
  证据：`slice_route` 39/39 连续 5 次通过（每次 3.41–3.45 s；M5 补强用例后在 podman 构建并行占用同一组 CPU 时再连续 5 次 39/39，3.67–3.74 s）、`slice_chat` 24/24；耗尽候选的 429 响应体与 546ca49d 逐字节相同，记录见下方 “M4 与旧服务对照”。
- [x] M5 §6.4 汇合项消融（含 51–53）
  证据：下方 “M5 消融表” 第 1–36、51–53 项，每项一个失败的命名用例；为此补强的用例见表后。
- [x] M6 §7 人工运行；Docker check/test/runtime 构建
  证据：下方 “M6 人工运行” 与 “M6 Docker 构建”：§7 各步预期全部符合；podman `check`（76 s）、`test`（105 s，容器内 41 个测试二进制 701 通过 0 失败，其中 `slice_route` 39/39）、`runtime`（118 s，镜像 96.8 MB，`--network=none` 下 `--help` 正常）三个目标都退出 0，镜像已 `podman rmi`，未推送、未打 registry 标签。
- [x] 收尾：fmt、`clippy --workspace --all-targets -D warnings`、全 workspace 测试、`tools/check-crate-deps.sh`
  证据：`cargo fmt --all -- --check` 通过（DataRef 回放用例先经 `cargo fmt` 重排一次）；`cargo clippy --workspace --all-targets --locked --offline -- -D warnings` 无输出；`cargo test --workspace --locked --offline --no-fail-fast` 701 通过 0 失败；`tools/check-crate-deps.sh` 输出 “crate dependency directions hold”；`Cargo.lock` 与 546ca49d 共有的 208 个包版本全部相同（只有三个 workspace crate 的 0.0.0/0.4.1 不同），相对 master 只多 2 行。

### M4 与旧服务对照（2026-11-20）

546ca49d 服务由 `/var/tmp/slice2M-base-src`（546ca49d 检出）构建到 `/var/tmp/slice2M-base-target/debug/cooker`；探针 `/var/tmp/slice2M-probe/probe.py OLD NEW` 对两个服务用等价配置（旧 key `legacy-key`、无 quota、两个 Python mock）跑同一组场景，逐行比较输出（最后一次运行 `out4.txt`，8 个场景全部逐字相同）：

- `exhausted`：A、B 各回一次 429 后第二个请求，两边都是 `429`、`Retry-After: 1`，响应体逐字节为 `{"error":{"message":"All credentials for model fast are cooling down (last error: rate_limit_error: slow down)","type":"rate_limit_error","param":null,"code":"model_cooldown","reset_seconds":1,"last_upstream_error":"rate_limit_error: slow down","reset_time":"1s","model":"fast"}}`；两个 500 之后为 `503`、`Retry-After: 1`、`auth_unavailable: … last upstream error: server_error: boom`。**轨道 A 用例 `exhausted_candidates_answer_like_the_old_service` 原先期望的成员顺序不对**（不是旧服务的顺序），按旧服务改为上面的顺序（用例注释写明来自 M4 观测）；服务代码未改。
- `prefix`：`team-b/fast` 在 B 冷却时两边都是 `503 auth_not_found`（只列 `openai-compatible-up-b`）、无 `Retry-After`；此前的 worker 已把 `account_prefix_limits_the_target_set` 改成这一形状。
- `cooldown_wait`：A 429 → B 服务；1 s 内的下一次仍到 B；1.5 s 后回到 A，两边相同，故轨道 A 的 1.5 s 等待（`COOL`）成立；`slice_route` 连续 5 次 39/39 通过（3.41–3.45 s）。
- `anonymous`：开放访问两轮同目标、不同首条消息轮流，两边相同（`conversation_without_session_header_binds_by_prefix` 的注释据此）。
- M5 补强用例用的场景（`unbind`、`scope`、`lcp`、`nocool`）也在旧服务上跑过，两边相同，见 M5 表后。

### M5 消融表（2026-11-20）

每项在 scratch 副本 `/var/tmp/slice2M-abl`（工作树快照的独立 git 仓库，目标目录 `/var/tmp/slice2M-abl-target`）里单独改动、构建并只跑列出的用例，跑完 `git checkout` 复原。第 37–50、54–68 项由轨道 S 完成（见上）。

| 项 | 回退/改动 | 失败的用例 |
| --- | --- | --- |
| 1 | `Selector::pick` 的会话分支恒走 `fresh`（`session_keys(..)` 结果丢弃，等同直接 `pick_unbound`） | `session_stays_on_its_account` FAILED |
| 2 | 粘性复用前先按 `balance::tiers` 的首档过滤绑定帐号（高档恢复即抢回） | `recovered_priority_does_not_take_back_a_bound_session`、`load_balancer_recovery_does_not_take_back_a_session` FAILED |
| 3 | `Selector::record` 不调 `session_result` | 原用例未失败（每次 failover 的新选择都会重绑）；用例补一段（s3 绑 A，A、B 同一请求先后 500，冷却后 s3 应回到 A，546ca49d 实测同样回到 A）后 `failed_bound_account_rebinds_the_session` FAILED |
| 4 | affinity 键去掉路由范围（`session_keys` 的 provider 范围与模型置空，绑定跨路由继承） | 原用例未失败（前缀路由的候选里没有 B，无从继承）；用例补一句（前缀路由选 A 之后，裸名路由上 s1 仍在 B；546ca49d 实测相同）后 `bound_account_out_of_prefix_scope_is_not_inherited` FAILED |
| 5 | ck-server 的 session 键改为每请求的 `RequestId`（`session: Some(format!("{id:?}"))`） | `session_stays_on_its_account` FAILED |
| 6 | ck-server 不构造 LCP 请求（`lcp` 恒为 `None`） | 原用例未失败（两轮的首条用户输入相同，派生 session 同样把两轮绑在一起）；用例补一段无用户文本的对话（无派生 session，只有前缀绑定；546ca49d 实测两轮同目标，消融版本轮流）后 `conversation_without_session_header_binds_by_prefix` FAILED |
| 7 | 路由匹配前去掉 `x/` 前缀（帐号前缀范围失效） | `account_prefix_limits_the_target_set` FAILED |
| 8 | `Registry::build(false, ..)`（忽略 `force-model-prefix`） | `force_model_prefix_hides_the_bare_name` FAILED |
| 9 | 上游模型用路由公开名代替 `execution_models` 的结果 | `public_alias_sends_the_targets_own_model_name` FAILED |
| 10 | alias 池不轮转（去掉 `rotate_left`） | `alias_pool_rotates_the_upstream_model` FAILED |
| 11 | `balance::tiers` 对普通路由恒返回一档（忽略 `providers.order`） | `explicit_order_uses_the_first_available_tier` FAILED |
| 12 | (a) 不把已试凭据放进 `selection.exclude`；(b) failover 时不重新选择（第一个候选失败即回答） | (a) 原用例未失败（失败的 A 已进入冷却，不会被再选）；用例补一段（`disable-cooling: true` 时 A 的 500 之后仍换到 B，546ca49d 实测相同，消融版本回到 A）后 FAILED；(b) `ordered_targets_fail_over_and_send_the_fallback_model` FAILED |
| 13 | `Lease::report` 不回写失败结果（不记录冷却） | `cooling_target_is_skipped_until_it_recovers` FAILED |
| 14 | 提交点移到 `done`（首个可交付字节后仍可 failover） | `no_failover_after_commitment` FAILED |
| 15 | 失败 attempt 结算时丢弃其 usage（按未上报处理） | `each_attempt_is_charged_once_across_failover` FAILED |
| 16 | 客户端完成门改为等第一个 attempt（失败的那个）的结算门 | 原三个金钱用例与切片 1 用例均未失败（失败 attempt 的结算早于提交）；`each_attempt_is_charged_once_across_failover` 补一段（余额 10，A 失败计 3，B 长流计 7，客户端读到 `[DONE]` 后立即的请求必须被 429 拒绝）后连续 3 次 FAILED（未消融连续 3 次通过） |
| 17 | (a) 冷却文本 “are cooling down” 改为 “are cooling”；(b) 去掉 `errors::sorted`（成员顺序变化） | (a)(b) `exhausted_candidates_answer_like_the_old_service` FAILED |
| 18 | 未知模型不再以 400 拒绝，改为把全部 provider 当作路由 | `unknown_model_is_refused_without_an_upstream_call` FAILED |
| 19 | ck-provider `credentials::from_config` 不跳过 `disabled` 条目 | `disabled_entry_is_never_selected` FAILED |
| 20 | ck-server 在会话解析后把 session 原文写进日志 | `secrets_and_sessions_stay_out_of_logs` FAILED |
| 21 | (a) ck-data-control 加 `ck-stream` 依赖（lock 随之更新）；(b) `rebuild` 从请求流的第 1 条记录之后读（存储源与内存源不一致） | (a) `tools/check-crate-deps.sh` 退出 1（“ck-data-control depends on: ck-stream”）；(b) ck-server `flow::tests::data_ref_replay_matches_the_in_memory_request` FAILED |
| 22 | (a) 未设置 strategy 映射为 `SoonestReset`；(b) 映射为 `RoundRobin` | (a)(b) `unset_strategy_and_affinity_are_random_and_sticky`、ck-config `routing::tests::unset_routing_is_random_and_sticky`、`normalization_matches_go_runtime_not_example_config` FAILED |
| 23 | 未设置 `session-affinity` 为关闭 | `unset_strategy_and_affinity_are_random_and_sticky`、ck-config 上述两个 FAILED |
| 24 | 显式 `session-affinity: false` 当作未设置（开启） | `explicit_round_robin_without_affinity_keeps_old_behaviour`、ck-config `unset_routing_is_random_and_sticky` FAILED |
| 25 | (a) 未知字符串回退为 `Random`；(b) 显式 `round-robin` 映射为 `Random` | (a) `explicit_round_robin_without_affinity_keeps_old_behaviour`、ck-config 上述两个 FAILED；(b) `explicit_round_robin_without_affinity_keeps_old_behaviour`、`normalization_matches_go_runtime_not_example_config` FAILED |
| 26 | (a) soonest-reset 多 provider 时不限首组（全部就绪成员一起排）；(b) 无已知重置的帐号不记录一次探测 | (a) `explicit_soonest_reset_keeps_old_behaviour`、跨界组 4250 `soonest_reset_in_mixed_providers_stays_in_the_first_group` FAILED；(b) 跨界组 4115 `soonest_reset_probes_unknown_accounts_once_then_ranks_them` FAILED（端到端用例未失败：两个帐号轮流本来就满足其断言） |
| 27 | `route_match` 不识别 `load-balancers` 名（照普通路由） | `load_balancer_uses_targets_left_to_right`、`load_balancer_route_owns_its_bare_name` FAILED |
| 28 | (a) LB 档位反向；(b) LB 全部目标合为一档 | (a)(b) `load_balancer_uses_targets_left_to_right` FAILED |
| 29 | (a) LB 候选的路由模型用路由名而非该档目标的模型；(b) `fresh` 只试第一档 | (a) `load_balancer_falls_through_to_each_tiers_model` FAILED；(b) 未失败——档位只由就绪候选构成，冷却或已试的档本来就不在列，`take(1)` 与原行为等价（只在 `acquire` 因探测占用返回空时不同），不算行为回退 |
| 30 | LB 路由的上游模型取该帐号配置的全部模型（`*` 展开为 provider 全部模型） | `star_target_means_the_route_name` FAILED |
| 31 | LB 路由档内策略改为 `FillFirst`（固定取第一个帐号） | `load_balancer_tier_is_random_and_sticky` FAILED |
| 32 | 同第 2 项的消融（粘性复用前按首档过滤） | `load_balancer_recovery_does_not_take_back_a_session` FAILED |
| 33 | 配置了全局 `providers.order` 时 LB 路由改用全局顺序分档 | `load_balancer_overrides_global_order_only_for_its_route` FAILED |
| 34 | LB 目标不再回退到带前缀条目的前缀名（`force-model-prefix` 下目标不可达） | `load_balancer_name_survives_force_model_prefix` FAILED |
| 35 | (a) 全局 exclude 不作用于 LB 路由；(b) ck-config 对全部条目停用的目标拒绝启动 | (a) `excluded_provider_tier_is_empty` FAILED；(b) `disabled_target_falls_through` FAILED |
| 36 | §4.2 启动校验逐条删去：1 非列表 / 项非映射 / 未知键；2 name；3 重名；4 空 targets；5 非字符串目标 / 非 `<provider>/<model>` / provider 空、`*`、模型空、thinking 后缀；6 未知条目 / 无该模型 | ck-config `load_balancer_shapes_and_targets_are_checked` 对每一条都 FAILED；端到端 `invalid_load_balancers_refuse_to_start` 对 1（未知键）、2、3、4、5（非 `<provider>/<model>`）FAILED，其余由后续校验兜住仍拒绝启动。原单元用例对第 5 条的 `*`、空 provider、thinking 与非字符串目标不失败（错误由后续规则产生，断言只查前缀），已补用例并改为断言第 5 条本身的报错 |
| 51 | (a) ck-quota：`Admission::scope` 先重新 `admit`，`Exhausted` 时给出不可结算的 scope；(b) ck-data-control `attempt` 对 fallback 重新调用 `Quota::admit`（被拒则无 scope） | (a) `admitted_request_mints_attempt_scopes_after_exhaustion`、`fallback_after_a_failed_attempt_exhausts_the_balance` FAILED；(b) `fallback_after_a_failed_attempt_exhausts_the_balance` FAILED |
| 52 | ck-quota：第二次起的 `Admission::scope` 交回已结算的 scope（等同复用第一个 `Scope`） | `each_attempt_scope_settles_once`、`admitted_request_mints_attempt_scopes_after_exhaustion`、`fallback_after_a_failed_attempt_exhausts_the_balance`、`each_attempt_is_charged_once_across_failover`、`storage_fault_after_admission_lets_the_fallback_finish` FAILED |
| 53 | ck-quota：`Admission::scope` 在保存故障时给出不可结算的 scope | `storage_fault_after_admission_still_mints_and_settles`、`storage_fault_after_admission_lets_the_fallback_finish` FAILED |

为消融补强的用例（只加断言或场景，不改原有期望；新增的期望都先在 546ca49d 服务上观测过）：

- `failed_bound_account_rebinds_the_session`（第 3 项）：s3 先绑 A；A、B 在同一请求里先后 500；冷却后 s3 回到 A（B 的失败释放了 failover 时重绑的 B）。旧服务：同样回到 A（探针 `unbind`）。
- `bound_account_out_of_prefix_scope_is_not_inherited`（第 4 项）：前缀路由选 A 之后，裸名路由上 s1 仍在 B。旧服务相同（`scope`）。
- `conversation_without_session_header_binds_by_prefix`（第 6 项）：首条用户消息为空的两轮对话（无派生 session）仍在同一目标；旧服务相同，去掉 LCP 的版本轮流（`lcp`）。
- `ordered_targets_fail_over_and_send_the_fallback_model`（第 12 项）：`disable-cooling: true` 时 A 的 500 之后换到 B，不再试 A。旧服务相同（`nocool`）。
- `each_attempt_is_charged_once_across_failover`（第 16 项）：余额 10，A 失败计 3、B 长流计 7，客户端读到 `[DONE]` 后立即的请求被 429 `insufficient_quota` 拒绝（客户端完成门等已提交 attempt 的扣减；设计 §6、§8，切片 1 D1–D3 的 failover 版本）。
- ck-config `routing::tests::load_balancer_shapes_and_targets_are_checked`（第 36 项）：第 5 条的四种写法改为断言第 5 条本身的报错，并加非字符串目标与 `up-a/`、`/fast` 两例。
- ck-server `flow::tests::data_ref_replay_matches_the_in_memory_request`（§6.3 DataRef 回放，第 21 项）：新用例。同一请求体以 1、3、7、64 字节与整体分片送入 Chat 请求 ingress；内存文档（第一个 attempt）与按请求流重建的文档（后续 attempt 的 `rebuild`，即请求输入 `DataRef` 指向的流）编码出的上游字节相同，各分片之间的规范化请求与上游字节也相同。计划写的“内存测试源”在本切片就是 ingress 交回的内存文档；ck-stream 没有单独的内存后端。

### M6 人工运行（2026-11-20，§7）

`CARGO_TARGET_DIR=/var/tmp/slice2M-target cargo build --release --locked --offline`（1 m 30 s）后由脚本 `/var/tmp/slice2M-manual/run.sh` 按 §7 执行：示例配置 `docs/examples/slice-2.yaml` 原样复制，只把 `quota.directory` 换成磁盘目录 `/var/tmp/slice2M-manual/data`（worker 规则：scratch 只放 `/var/tmp/slice2M-*`）；两个 `tools/mock-openai.py` 实例（18081 `--model model-a`、18082 `--model model-b`），按步骤以 `--status 429` 重启；请求用 §7 的 curl 形状（非流式、`X-Session-ID`），输出 `.model` 与 `X-Ck-Routed-Provider`。与 §7 的差异：`quota init --tokens 1000` 而不是 100——本次比 §7 多发了请求（s4–s11 用来看分布），第一次以 100 运行时第 15 个请求起按预期被 `insufficient_quota` 拒绝；另外每步各用新的 session 名。实际输出：

```text
19:  directory: /var/tmp/slice2M-manual/data
## step 1: unset strategy/affinity
cooker: quota record demo created with 1000 tokens in /var/tmp/slice2M-manual/data/quota.json
quota init exit=0
s1: model-a
s1: model-a
s1: model-a
s2: model-a
s2: model-a
s3: model-b
more sessions:
s4: model-b
s5: model-b
s6: model-a
s7: model-b
s8: model-b
s9: model-b
s10: model-b
s11: model-a
quota.json: {"format":1,"revision":15,"records":{"demo":{"remaining":902}}}
cooker exit=0
mock A auth/model lines:
      7 authorization='Bearer sk-mock-a'
      7 "model":"model-a"
mock B auth/model lines:
      7 authorization='Bearer sk-mock-b'
      7 "model":"model-b"
## step 2: load-balancers [up-b/fast, up-a/*]
l1: model-b x-ck-routed-provider: up-b
l2: model-b x-ck-routed-provider: up-b
l3: model-b x-ck-routed-provider: up-b
l4: model-b x-ck-routed-provider: up-b
B restarted with --status 429
l5: model-a x-ck-routed-provider: up-a
l6: model-a x-ck-routed-provider: up-a
l7: model-a x-ck-routed-provider: up-a
cooker exit=0
bad target:
cooker: config /var/tmp/slice2M-manual/config-bad.yaml: load-balancers[0].targets[0]: no openai-compatibility entry is named "up-x"
exit=1
## step 3: providers.order [up-a, up-b]
o1: model-a x-ck-routed-provider: up-a
o2: model-a x-ck-routed-provider: up-a
o3: model-a x-ck-routed-provider: up-a
A restarted with --status 429
o4: model-b x-ck-routed-provider: up-b
A recovered
o4: model-b x-ck-routed-provider: up-b
o4: model-b x-ck-routed-provider: up-b
o4: model-b x-ck-routed-provider: up-b
o5 (new): model-a x-ck-routed-provider: up-a
quota.json: {"format":1,"revision":30,"records":{"demo":{"remaining":797}}}
cooker exit=0
```

服务日志（每个 attempt 一行；不含 key 与 session 原文，`grep -cE 'sk-mock|demo-key|legacy-key|session=|\bs1\b|\bl5\b|\bo4\b'` 为 0；31 行 = 29 个请求 + 2 次 failover）：

```text
cooker: listening on 127.0.0.1:9100
cooker: request request_id=0 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=1 usage=7 charged=7 live_revision=2 saved_revision=1
cooker: request request_id=1 ref=demo route=fast attempt=1 selection=sticky target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=3 saved_revision=2
cooker: request request_id=2 ref=demo route=fast attempt=1 selection=sticky target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=4 saved_revision=3
cooker: request request_id=3 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=5 saved_revision=4
cooker: request request_id=4 ref=demo route=fast attempt=1 selection=sticky target=up-a/model-a status=200 elapsed_ms=43 usage=7 charged=7 live_revision=6 saved_revision=5
cooker: request request_id=5 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=1 usage=7 charged=7 live_revision=7 saved_revision=6
cooker: request request_id=6 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=8 saved_revision=7
cooker: request request_id=7 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=9 saved_revision=8
cooker: request request_id=8 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=0 usage=7 charged=7 live_revision=10 saved_revision=9
cooker: request request_id=9 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=11 saved_revision=10
cooker: request request_id=10 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=12 saved_revision=11
cooker: request request_id=11 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=42 usage=7 charged=7 live_revision=13 saved_revision=12
cooker: request request_id=12 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=14 saved_revision=13
cooker: request request_id=13 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=1 usage=7 charged=7 live_revision=15 saved_revision=14
cooker: shutting down
cooker: listening on 127.0.0.1:9100
cooker: request request_id=0 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=1 usage=7 charged=7 live_revision=16 saved_revision=15
cooker: request request_id=1 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=42 usage=7 charged=7 live_revision=17 saved_revision=16
cooker: request request_id=2 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=18 saved_revision=17
cooker: request request_id=3 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=200 elapsed_ms=41 usage=7 charged=7 live_revision=19 saved_revision=18
cooker: request request_id=4 ref=demo route=fast attempt=1 selection=fresh target=up-b/model-b status=429 elapsed_ms=1 usage=unreported charged=0 live_revision=19 saved_revision=19
cooker: request request_id=4 ref=demo route=fast attempt=2 selection=fresh target=up-a/model-a status=200 elapsed_ms=3 usage=7 charged=7 live_revision=20 saved_revision=19
cooker: request request_id=5 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=21 saved_revision=20
cooker: request request_id=6 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=22 saved_revision=21
cooker: shutting down
cooker: listening on 127.0.0.1:9100
cooker: request request_id=0 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=1 usage=7 charged=7 live_revision=23 saved_revision=22
cooker: request request_id=1 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=24 saved_revision=23
cooker: request request_id=2 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=41 usage=7 charged=7 live_revision=25 saved_revision=24
cooker: request request_id=3 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=429 elapsed_ms=1 usage=unreported charged=0 live_revision=25 saved_revision=25
cooker: request request_id=3 ref=demo route=fast attempt=2 selection=fresh target=up-b/model-b status=200 elapsed_ms=3 usage=7 charged=7 live_revision=26 saved_revision=25
cooker: request request_id=4 ref=demo route=fast attempt=1 selection=sticky target=up-b/model-b status=200 elapsed_ms=1 usage=7 charged=7 live_revision=27 saved_revision=26
cooker: request request_id=5 ref=demo route=fast attempt=1 selection=sticky target=up-b/model-b status=200 elapsed_ms=42 usage=7 charged=7 live_revision=28 saved_revision=27
cooker: request request_id=6 ref=demo route=fast attempt=1 selection=sticky target=up-b/model-b status=200 elapsed_ms=42 usage=7 charged=7 live_revision=29 saved_revision=28
cooker: request request_id=7 ref=demo route=fast attempt=1 selection=fresh target=up-a/model-a status=200 elapsed_ms=1 usage=7 charged=7 live_revision=30 saved_revision=29
cooker: shutting down
```

对照 §7 的预期：未设置 strategy/affinity 时同一 session 同一上游模型（s1 三次 model-a、s2 两次 model-a），不同 session 分到两侧（14 个请求 A 7、B 7）；两个 mock 只看到各自的 key 与模型名。`load-balancers: [up-b/fast, up-a/*]` 时新 session 都得到 model-b；B 以 429 重启后得到 model-a（日志 attempt 1 up-b 429、attempt 2 up-a 200，同一 request_id）；目标引用不存在的条目时启动失败并指出 `load-balancers[0].targets[0]`（退出码 1）。`providers.order: [up-a, up-b]` 时新 session 都到 model-a；A 以 429 重启后同一请求得到 model-b，响应头 `X-Ck-Routed-Provider: up-b`；A 恢复后 o4 仍得到 model-b（`sticky`），新 session o5 回到 model-a。`quota.json` 按实际 usage 扣减（mock 每次 7：1000 → 902 → 797，即 29 次成功各 7，两个 429 未上报 usage、计 0）。三次 `kill -TERM` 退出码都是 0。本次没有出现 `rebind`（该路径由 `failed_bound_account_rebinds_the_session` 等覆盖）。日志里 `elapsed_ms=41` 的请求是同一连接上的后续请求：Python mock 分两次写头与体，Nagle 与客户端延迟确认叠加约 40 ms，不是网关造成的：curl（默认 `TCP_NODELAY`）直接对同一 mock 在一条 keep-alive 连接上连发两次，第二次同样是 0.040 s（第一次 0.002 s）。

### M6 Docker 构建（2026-11-20）

`TMPDIR=/var/tmp/slice2M-tmp taskset -c 0-3 podman build --target <stage> --build-arg BUILD_JOBS=3 -t localhost/cooker-next-slice2:<stage> .`，按 check、test、runtime 顺序：

| 目标 | 结果 | 用时 |
| --- | --- | --- |
| check | 退出 0 | 76 s |
| test | 退出 0；容器内 `cargo test --workspace --locked` 41 个二进制 701 通过、0 失败（`slice_route` 39/39，3.10 s） | 105 s |
| runtime | 退出 0；镜像 96.8 MB；`podman run --rm --network=none … --help` 正常输出用法 | 118 s |

三个镜像随后 `podman rmi` 删除；未推送，未打 registry 标签。

### 汇合：本 worker 与此前 worker 的分工、与计划的差异、未验证项

- 此前的 worker（同一轨道）已完成 M1–M3 的代码（`Admission`、`DataRef`/`Attempt` 去掉 `Store`、闸门移除、failover 循环、每 attempt finalizer 与日志、`failure.rs`/`sanitize.rs`），构建了 546ca49d 服务与探针，并把 `account_prefix_limits_the_target_set` 改成旧服务的 503 形状。
- 本 worker：核对 M1–M3 并写证据；按旧服务改正 `exhausted_candidates_answer_like_the_old_service` 的成员顺序（用例期望错误，服务未改）；新增 DataRef 回放用例；完成第 1–36、51–53 项消融，补强 7 个用例（新期望均先在 546ca49d 上观测）；§7 人工运行与 Docker 构建；收尾检查。
- 与计划的差异：§7 的 quota 目录改在 `/var/tmp/slice2M-manual/data`、`--tokens 1000`（理由见 M6）；“内存测试源”按本切片实际结构解释为 ingress 交回的内存文档（ck-stream 无内存后端）；第 29(b)、26(b) 端到端未失败的原因见表。
- 未验证：docker buildx/aarch64；RequestId 与流存储计数回到基线的直接断言、413/zstd/超时端到端、取消结尾用例、`eq_fold` 非 ASCII 跟进（沿用此前列出的后续项）；THIRD-PARTY-NOTICES 发布前补齐。

## 2 切片结论（2026-11-20）

第二个纵向切片（design §15 第 4 步）完成并通过汇合后独立审查（gpt-6.1-sol，badd7d3 READY）。按计划 §1，tasks.md 中涉及的 2.1、4.1、5.1、5.2、5.3、5.4 只完成了本切片路径所需的部分，在完整范围完成前都不勾选。

| 结束条件 | 证据 |
| --- | --- |
| 计划经独立审查 | slice-2-plan.md：d3ff2ed FIX FIRST（5 项）→ eec49c2 FIX FIRST（2 项）→ 179f5c7 FIX FIRST（1 项）→ b9f9a8c READY；owner 决定记入 design §3（2026-11-19 各行） |
| 先失败的端到端用例 | 轨道 A（2999c13）：`slice_route` 39 个，38 个在多目标配置被拒处失败，`slice_one_config_still_serves` 保持通过 |
| 共同基础 | 轨道 B（2f5e996）：父代理核验；字段类型检查与 546ca49d 一致（含 YAML 1.1 布尔） |
| scheduler 四处拆分 | 轨道 S（47e44bc、76a3a21）：独立审查 FIX FIRST（3 项）后 READY；64 个旧 scheduler 用例各出现一次 |
| 汇合 | badd7d3：`slice_route` 39/39、`slice_chat` 24/24；全 workspace 701 passed、0 failed、6 ignored（基线既有）；release `slice_route` 多次 39/39；耗尽候选的错误体与 546ca49d 服务逐字节一致 |
| 消融 | 计划 §6.4 第 1–68 项分属 S 与汇合，均有对应失败用例；29(b)、26(b) 的端到端不可区分已由审查确认（26(b) 由 scheduler 单元测试覆盖） |
| 人工运行与 Docker | 两个 mock 的人工运行记录在“2 切片 汇合”；podman 上 check、test（容器内 701 passed）、runtime 构建通过 |

未验证（不阻断本切片，记入后续）：docker buildx（BuildKit）与 aarch64；断连后请求 ID 与流存储计数回到初值的直接断言；413、zstd、超时与 `cancelled` 结束的端到端用例；性能对照。THIRD-PARTY-NOTICES 在任何发布或镜像分发前生成。

## 审查台账（迁移通道）

每个合入 master 的通道部分记一行。High 风险通道在整条通道完成时由不同模型族（gpt-6.1-sol）对其全部部分做一次独立审查；Medium 通道做一次全新上下文 diff 审查。拆分的通道不另设审查点，审查覆盖本台账中该通道的所有行。

| 合入 | 通道部分 | 风险 | 审查状态 | 尚未测试或待后续的部分 |
| --- | --- | --- | --- | --- |
| 215c6a1（合并 9ec160d） | L2 领域部分：基线 ck-config、schema、resources、config_diff；ck-utils 的配置 ↔ SQLite 持久化；原生续接排除列表与条目开关；`binary_strings_go` | High | 未审查（待 L2 全部完成后一并审查） | ck-utils `config_db` 自身无测试，`open_in` 拆分与 `create_new` 改动待 M4b 的 store 测试覆盖；临时访问器块与 `compat.rs` 待 L2 后续删除 |
| cc9f19d（合并 d5c886b） | L1：内部格式、上游侧 codec 与共用语法进 ck-provider::codec；完整 boundary/json/gostr；signature、cache、mime、headers、schema、gemini_schema；ck-wire 集成测试 | Medium | READY（gpt-6.1-sol，d5c886b；唯一 Low 为 continuation-design 放置表过时，已加按实际迁移为准的说明） | 客户端专属判断依据编译器可达性，L4 须按 ck-server 真实调用方核对移除清单（`/var/tmp/L1-work/removed/`）；`go_upper` 未迁入 ck-config |
| lane-L3（001f308 + L3a，合并入 integ） | L3a：Runtime、routes、http、body limit/zstd、passthrough、访问日志、logging/usage、C6 观测类型（`ck-provider/src/exec.rs`）、`percent_decode`、请求控制测试 | High | 未审查（待 L3c/L3b 完成后整条 L3 一并审查） | 关停顺序消融待 L2f/L5 加入 Runtime 字段；`stream_usage`/`stream_redaction` 待 L3c/V3；断开后上游 attempt 保持到 body 结束已由 `flow::tests::a_client_disconnect_keeps_the_upstream_attempt_until_its_body_ends` 证明（取代未移植的两个 Completing 测试） |
| 8411bea | L2c：`config/credentials.rs` 其余部分（OAuth 别名与排除、auth_index、parse_weight、api-key 条目解析、扫描与合成），各 api-key 族与 OpenAI-compatible 凭据从基线 Config 合成 | High | 未审查（与 L2 全部一并审查） | 12 个消融中 6 个（A1 A3 A4 A5 A9 A11）在本单元无测试捕获，对应基线测试随 L6b1（4 个 registry 测试）、L2f（auth_index 存储与 resources 测试）、L5（Codex 测试）迁入；审查须等这些测试迁入后复核这 6 项 |
| L6b1（合并于 master） | 完整基线 `registry/dynamic.rs` 取代切片期精简版；candidates/admission 接收 OAuth 别名表；L2c 留下的 4 个凭据测试与 scheduling/registry 的 3 个测试迁入 | High | 未审查（与 L6 全部一并审查） | 未捕获：A3/L2/L4 冗余同名检查（大小写不同的别名无 fixture）、A4（别名列表含非对象元素无 fixture）、F1（flow 传空别名表，待 L5 的 OAuth 执行器）；L2c 的 A5 待 L2f、A11 待 L5 |
| lane-L4（M0–M4、M6、M7） | 新 crate ck-translate：各协议客户端侧请求解析与响应渲染（33 个整文件、17 个拆分文件的客户端项）、62 个基线测试文件；Chat 路由改用 `ck_translate::chat`；force-mapped 别名在 Chat/Anthropic/Gemini egress 显示为客户端看到的模型 | Medium | 未审查（L4 完成 M5 后一次 diff 审查） | M5（Meta 非 Responses 客户端 apply_patch 规范化）待 ck-provider 整体迁入合并；ck-provider 158 个条目由私有改为 `pub`，审查可收窄；codec 不认识的 Chat 透传事件按原文转发、不改写模型名（旧臂按字节改写），须在最终兼容对照中确认或补齐；Anthropic/Gemini 路由接入时须同样调用 `show_model` |
| int-provider 阶段一（39262bc，合并入 master） | ck-provider 整体迁入：250 个新文件（139,007 行）与 196 个数据/fixture 文件；接缝修复：单一 ExecError/FailureScope、在基线 types/pipeline 上重新落 DataRef 接缝（Attempt 不带 Store）、slice-1 辅助函数换成基线 API、删除 CompatEntry/`compat.rs`；删除 8 个 `Counted::Local` 分支与 Claude message_start 本地估算（E1） | High | 接缝审查（gpt-6.1-sol，2b1acd3）：FIX FIRST，唯一阻塞项为 `config_warnings` 只扫 openai-compatibility 条目（cooker/src/lib.rs:50–68，误报原生族选择器、把禁用条目算作已知）；修复交给 L2f（在 Runtime 构造与发布时调用移植的基线 `Providers::problems`，删除 `config_warnings`）；其余接缝（ExecError、DataRef、辅助函数替换、计数拒绝与 E1、代理继承、磁盘 failover 扣费）复核通过：全 workspace 1886 通过，release slice_route 三次 41/41，Cargo.lock 257 个外部条目均为基线版本 | 旧执行臂片段与 64 个协议对文件仍在（阶段二删除）；四个接缝消融只在编译期失败；`config_warnings` 仍是 master 的窄范围（只数带 base-url 的 openai-compatibility 条目），与基线数全部凭据族不同，须补齐；`resolved_model` 在 ck-server 中暂为 None；19 个测试函数与 50 个 E1 fixture 值（审查复核：50 处都只把 message_start 早期输入计数改为上游值或 0）按规则改动（`count.tsv`、`e1.tsv`） |
| 事故：测试流量到达真实上游（2026-11-21，P2C） | P2C 第一版 Vertex Imagen 服务账号测试向真实的 `https://us-central1-aiplatform.googleapis.com/...:predict` 发出 2 个 POST（假 token `ya29.vertex-test`、测试提示词），Google 均以 401 `ACCESS_TOKEN_TYPE_UNSUPPORTED` 拒绝，未生成内容、未发送真实凭据。原因：Gemini 路由上的服务账号按基线行为忽略 `base_url`、总是访问 Google 主机，而测试没有把该主机留在本地。修复：该测试改经本地 CONNECT 代理（用 `vertex_go.json` 中的证书终止 TLS），resolve hook 把 Google 主机指向本机关闭的端口。防护：此后所有 worker 的测试、消融与探针都经 `tools/netless.sh`（只有回环、无 DNS、以普通 uid 运行）执行；Docker 测试阶段本已 `RUN --network=none` 且以普通用户运行 | 违反硬限制 1（未经 owner 批准不得有到真实上游的测试流量），已告知用户 | — | 待做：在最终验证中列出所有默认主机路径（Vertex 服务账号、OAuth token 与刷新端点、模型列表拉取）并确认每个测试都指向 mock；在 netless 的全量运行日志中检索 DNS/连接错误，找出仍会尝试外连的测试 |
| lane-P2Afix（P2A 审查三项） | 在汇合点 `codec/anthropic` 统一 Anthropic 格式上游的规则（migration-map §8）：后来显式的 0 不抹掉先前报告的计数（审查用例 17 而非 7，quota 扣 17 一次）；到达 `message_stop` 而无 stop reason 的流完整结束、不补造用量，没有 `message_stop`、内容块未关闭或只有 ping 的仍算截断；replay 不再有 9 MiB 整体上限，只缓存顶层 `content`（受解析器体积上限约束）；9 个录制的 Go replay 调用永久在契约臂上运行；第一方 Claude 录制流计数不变；12 个 hunk 消融 11 个捕获（1 个按等价接受）；全 workspace 2168 通过（在只有回环的网络命名空间中运行） | High | 复审（gpt-6.1-sol，2d9ca27）：READY——零值更新用例两臂都为 17、扣费 17 一次，9 个录制 replay 调用结果不变（12/12 捕获的 replay 响应被接受），填充信封回归通过，较低的非零计数替换先前值、TTL 缺省与显式 0 与基线合并一致，截断流仍被拒且不补造用量，扫描器通过 216 个分片/转义/嵌套/重复成员用例；全 workspace 2168 通过。Low：下列“46/45/1”的 fixture 统计不可复现（复审在同一语料中还发现工具块关闭后才到的 citation 等既有严格生命周期拒绝，非本次回归），须给出 fixture id 与选取规则（integration-obligations 行 P2Afix-4）；首次全量运行中一个启动测试超时、单独与全量重跑均通过，记为可能的不稳定测试 | 46 个以无 stop reason 结束的 Go 转换 fixture 中 45 个现在完整、1 个因孤立的 server tool 结果仍被拒（统计待按上条复核）；cloak 测试的“被拒轮次”输入改为内容块未关闭的流；`stop_reason: null` 的缓冲响应仍不缓存（审查已接受）；计费测试经 usage 读取与 ck-quota，未经 cooker HTTP 路由 |
| lane-L2f（存储编排、实时配置发布） | 基线 ConfigStore 编排（ck-utils `config_db` 之上）、CredentialStore（不含调度器，调度归 ck-data-control）、cooldown 存储与单线程 Writer、config_publication（订阅/发布/安装）、`request_snapshot`；`DataControl::configure` 在发布时替换配置视图、key 表与选择器路由，已接纳的请求保持其快照与 Admission 作用域；ck-quota 的冷却规则在锁内替换；Runtime 基于 CredentialDb 构建，cooker 按基线在配置旁打开配置数据库（`--db`/`CK_DB`），只在首个修订前导入 YAML；移植基线 `Providers::problems` 取代 `config_warnings`；补回基线关停时结算凭据存储的一步；全 workspace 2157 通过 | High | 独立审查（gpt-6.1-sol，80dc4c1）：FIX FIRST，三项都违反 design §11（请求取一份不可变配置版本，每次尝试读当前凭据可用性）：(1) High：候选凭据在请求开始时取一次，A 进行中删除 B 后 failover 仍打到 B（`flow.rs:303–304,337–351,459–465,670–672`）——每次选择/派发须检查当前存在、修订/token 变化、禁用与吊销；(2) Medium：`configure` 替换选择器的全局路由，先前请求的 `Selector::pick` 用了新发布的排除/顺序/策略/重试策略（`ck-data-control/src/lib.rs:255–260`、`select.rs:276–287`），先前请求返回 503 `auth_not_found`——路由与结果策略须随请求快照传入，共享的只有可用性与冷却状态；(3) Medium：读完请求体后无参 `rt.registry()` 按当前安装的配置构建，开启 `force-model-prefix` 后先前请求返回 400 `model_not_found`——registry 须来自请求快照的配置。D1–D3、failover 只扣一次、删除控制 key 的结算、未初始化 ref 拒绝、quota 文件不变均复核通过 | 15 个绑定 `Management::new` 的 `ordered.rs` 用例随 L10 迁移；Codex 刷新的关停（基线 `state.rs:658-675`）待 provider/服务端单元；S11b 消融未捕获（按等价接受，理由见通道记录）；`Runtime::finish_shutdown` 签名与基线不同；基线名差异与留给其他单元的安装效果见通道记录 |
| lane-P2A（阶段二 2a：核心、OpenAI-compatible、Claude、Codex） | 这组 provider 唯一退回旧臂的情形（Anthropic 客户端落在 is-compat、无 OAuth 的 Claude API key 上的 thinking replay）改走契约臂：缓存的签名轮次在准备前恢复，Claude 自身 ingress 确认响应完整后才存储，上游拒绝恢复的 thinking 时清除缓存；上游请求体与旧臂逐字节相同，Go 的 6 个 replay 步骤照旧到达上游；删除 `contract_path`；这组 provider 的基线 exec 测试迁到 ck-translate/tests 在契约臂上运行；全 workspace 2036 通过 | High | 独立审查（gpt-6.1-sol，c7f2554）：FIX FIRST。(1) High：replay 流的 usage 合并与基线不同——完整流报告 input 5、output 1、cache-read 3、cache-write 2 后再来 input 0、output 7 的 delta，基线合并为 17，新路径的规范快照为 7（`claude/execute.rs:248,274–283`、`codec/anthropic/usage.rs:15–31`），quota 按新值扣费，须恢复基线的合并语义并加扣费对照测试；(2) Medium：`go_unit.json` 中两条以 `message_stop` 结束、没有 `message_delta` 的录制流，旧臂成功，新路径 502 “Invalid boundary input”，首个签名轮次也不缓存——须接受这类完整流而不接受真正截断的响应，并把 9 个录制 replay 调用永久改指向契约臂、断言客户端结果、签名恢复与 usage；(3) Medium：新的 9 MiB 整体上限让带大量合法空白的响应不再缓存 replay，基线只限制可 replay 的内容——改为按现有内容上限；隔离、拒绝后清除、只结算一次与 D1–D3 复核通过 | 与基线的行为差异须在审查中判定：只存 ingress 接受的响应（旧臂不检查）、缓冲上限 9 MiB、客户端看到由规范事件渲染的响应而非原样转发的字节（按 design §3 的语义等价）、usage 改由契约臂 ingress 报告（钱的路径，须与旧臂在 Go replay 向量上相同）；经旧 executor 的 Go 单元向量未改指向契约臂（任务要求的证明，缺）；Kimi 仍用 `claude_chat_*`、Meta 仍用 `codex_*` 协议对，2b 须在 P2C 合入后删除；`exec_media.rs` 也覆盖 xAI |
| lane-L6m7（目录兜底层） | ck-model-catalog `metadata` 兜底：顶层 `metadata: {chain, models[{match, chain?, overrides?}]}`（AI-gateway 名称），默认链 `@self`→models.dev→modelparams.dev，`chain: []` 关闭且各注册表行与 546ca49d 逐字节相同；只补注册模型缺失的上下文、最大输出、模态与 thinking 档位，不新增模型；数据为编译进二进制的静态表（+1.23 MB，启动时间与内存不变，首次列表 2.8 ms/150 行并按配置快照缓存）；与 pi 扩展 88 个调用和 111 个 id × 3 条链结果一致；19 个行为逐项消融均失败 | Medium | 未审查（与 L6 其余部分一起一次 diff 审查） | 与 AI-gateway 的偏差：glob 不支持 `{a,b}`、`?` 与字符类（沿用 model-catalog glob；已决定改为 minimatch 语义，见 migration-map §8 “`metadata` 的 glob 语义”，待接入单元完成），`include_models` 与 `sync_max_context_window` 未移植，歧义 `@creator` 只让该模型失败；默认链下 94 个静态模型中 2 个新增字段（只增不改）；`/v1/models` 端到端接入与测量属于 L6b2；THIRD-PARTY-NOTICES 已加入两份 MIT 数据许可的生成段，尚未实际生成 |
| lane-L6（L6a，合并入 integ） | ck-provider::registry（基线 registry、Devin、两个目录 JSON）、thinking、payload、`for_each_model_name`；新 crate ck-model-catalog（Codex 目录构建） | Medium | 未审查（待 L6 全部完成后一次 diff 审查） | `registry/dynamic.rs` 仍是精简版（L6b1）；AI-gateway 兜底层（M7）待新 worker；服务端模型文件（L6b2） |

## 通道 L2（配置、凭据与配置持久化）

风险：High（配置状态持久化、凭据、秘密）。worktree `/var/tmp/cnx-L2`（lane-L2，基于 master `d40e492`）。迁移图 §4 行 C1 C3 C4 V13 V14 与 X1 X7。父代理 2026-11-20 的追加与裁定：
- 追加：基线 `runtime/state.rs` 的 `CredentialStore`（约 :1743-4136：凭据文件、锁、metadata patch、提交）和 Runtime 的配置发布扇出（约 :168-1293：`ConfigChanges`、`publish_config*`、`install_*`）归 L2，连同其在 state.rs 84 个测试中的对应部分。
- 裁定一，crate 位置：
  - ck-config：baseline `Config`、`resources`（导入导出、脱敏、秘密解析）、`config_diff`。
  - ck-provider::credentials：完整的基线 `credentials.rs`，取代 `compat.rs`/`CompatEntry`，不保留重复。
  - ck-utils：配置 ↔ SQLite 持久化（db schema、Config 与行的编解码、`Disk`、commit/history 的持久化部分），以及通用效果（私有目录/文件、所有权锁、原子替换与目录 sync、SQLite open/configure；rusqlite 0.41 bundled）。
  - ck-server::store：持有 management/runtime 类型的 `ConfigStore` 编排（含 `HeldLogin` 的 state、notifications、credential_store），以及需要 Runtime 的测试。
- 裁定二，依赖边：新增 `ck-utils → ck-config`（单向）。ck-utils 不依赖 ck-quota/ck-provider/ck-data-control；冷却 SQLite 写入只持久化 ck-utils 自定义的普通记录，由 ck-server 映射。
- 裁定三，V14：`management/watching.rs` 转给 L10。
- 裁定四，Runtime 上的部分：发布扇出与 runtime CredentialStore 写成我自有新文件 `ck-server/src/runtime/{config_publication,credential_store}.rs` 中的 `impl Runtime` 块；测试待 L3 合并。
- 裁定五，未知键：加载时忽略未知键，与 546ca49d 相同（`schema::validate(.., false)`，`config.rs:576@546ca49d`）。只有原生 api-key 分组与管理写入（strict）拒绝。切片时期“一律拒绝未知键”的规则取消。
- 编码、提交、历史若需要真正改写逻辑（不只是可见性与一个窄函数边界），先停下，带具体函数问父代理。

### 清单（完成 / 剩余）

父代理 2026-11-20 的顺序调整：先做只涉及领域的部分（ck-config、ck-utils、ck-provider::credentials 类型）。L3 合并后，再做 Runtime 胶水、ck-server::store 编排和 CompatEntry 调用方替换，作为后续短补充。

- [x] M1 ck-config 换为基线 Config（2026-11-20）
  - 复制 `ck-core/src/config.rs` → `src/lib.rs`，`config/{binary,document,go_url,model_catalog,realtime,schema(.rs+.json+generate_schema.py),timestamp,trusted,upstream_timeouts,validate}.rs` → `src/*.rs`，各带来源头；fixture `scalar_settings_go.json` 也一并复制。
  - 删除切片时期的 `yaml.rs`（基线函数的副本）、旧 `upstream_timeouts.rs`、`known_settings`/“not part of this slice”。
  - cooker-next 字段：`control_keys`、`quota_directory`（按原样保存；相对路径由组装层 `cooker::load_config` 解析）、`policy`（`routing.rs`）、`load_balancers`、`native_continuation_exclude`（父代理裁定的形态，见下）。新文件 `control.rs` 存放 control-keys/quota 读取，正文取自切片 1 的 `Access::read`/`quota_directory`。
  - `routing.rs` 的重复 `parse_duration` 改用 `validate::parse_duration`。`read`/`load_balancers` 改读已解码的 document，load-balancers 不再依赖 `CompatEntry`。
  - `save-cooldown-status` 照常读取（切片时期固定为 false 的写法去掉）。
- [x] M1′ C9 `ck-core/tests/binary_strings_go.rs` 迁到 `ck-config/tests/`，连同 fixture 和 Go 记录程序 `tests/reference/binary_strings`（父代理 2026-11-20 裁定归 L2）。
- [x] M3 ck-config::resources（`resources.rs` 与 `resources/{annotations,document,io,secrets,tests}.rs`）与 `config_diff.rs`（含测试），fixture `config_diff_go.json` 一并复制。
- [ ] M2 ck-provider::credentials 换为完整基线 `credentials.rs`，删除 `compat.rs`/`CompatEntry` 与 `Config` 上的切片时期访问器（`access()`、`server()`、`routing()`、`load_balancers()`、`quota_directory()`、`compat_entries()`、两个片段读取函数）。
  - 这些访问器在 `lib.rs` 里集中成一段，并有注释说明由后续补充删除。
  - 调用方 `flow.rs`/`candidate.rs`/`ck-data-control`/`cooker` 在 L3 合并后再改。
  - 同时迁入 `scalar_settings_keep_their_yaml_text` 的后半段（registry 与 credentials 部分，暂存于 `/var/tmp/L2-old/scalar_settings_registry_half.rs`）。
- [x] M4a ck-utils（2026-11-20；只测持久化的单元测试不存在：基线的存储测试都经 `ConfigStore` 的公开命令驱动，随 M4b 迁入后才会运行到这里的代码）：配置 ↔ SQLite（`State` 数据与 `decode`/`encode`/`write_rows`、db schema/initialize/configure/user_version/check_schema/private_files/delete_journal/stored_kind/head/all）与通用效果（`Disk`、所有权锁、私有目录/文件、原子替换与目录 sync、install、open_live/open_database、publish_bootstrap）；rusqlite 0.41 bundled。加入 `ck-utils → ck-config` 依赖边，并更新 `tools/check-crate-deps.sh`：ck-config 不依赖任何 workspace crate；ck-utils 只依赖 ck-config。
  - JsonFile 与 config_db 共用的私有目录/文件、属主检查与锁函数抽到 `src/fs.rs`，拒绝信息由参数 `what` 给出；JsonFile 的报错文本不变。
- [ ] M4b（L3 合并后）ck-server::store 的 `ConfigStore` 编排（含 state 的 Writer/HeldLogin、commit、history、notifications、persist/publish、open_in）、credential_store、冷却 SQLite 记录映射、`store/config_store/tests/*` 与 credential_store 测试。
- [ ] M5（L3 合并后）`ck-server/src/runtime/{config_publication,credential_store}.rs`：state.rs 的发布扇出与 CredentialStore 及其测试。
- [ ] M6 消融表、fmt、clippy、全 workspace 测试、依赖检查。

### 函数体改动记录（相对 546ca49d）

- `lib.rs` `Config`：新增 cooker-next 字段（见 M1），`parse_as` 末尾读取它们。`api_keys` 先归一化，供 control-keys 的重复检查使用。`Debug` 加上 `control_keys`（只输出 ref）和 `quota_directory`。新增 `open_access()`。
- `lib.rs` 测试 `scalar_settings_keep_their_yaml_text`：后半段依赖 ck-provider 的 registry 与 credentials，移出（见 M2）。
- `document.rs` `group_error`：`xai` 分组允许 `native-continuation`（原生续接的条目级开关）。
- `wildcard.rs`（新文件）：基线 `registry/dynamic.rs:511-545` 的 Go `matchWildcard` 及其测试，从 ck-provider 的 registry 移来。ck-provider 改为 `pub use ck_config::wildcard::wildcard;`，以便 `Config::native_allowed` 使用。
- `control.rs`：新增 `native_continuation_exclude`、`entry_native_continuation`；`lib.rs` 新增 `Config::native_allowed`。
- ck-utils（M4a）：
  - `config_db/schema.rs` 来自 `db.rs`，`impl ConfigStore` 部分不搬，`head` 不再限于 `cfg(test)`。
  - `config_db/state.rs` 来自 `state.rs:1-123` + `encode.rs` + `config_store.rs` 的 `Revision`，字段与函数改为 `pub`。
  - `config_db/disk.rs` 来自 `published.rs` 与 `config_store.rs` 的 `StoreConnection`：
    - `open_in` 在 `ConfigStore::init` 处切开。前半段为 `open_workspace`，返回 `Workspace`；由店方在发布引导快照后交给 `Disk::new`，因此失败时与基线一样不删除工作目录。
    - `Disk::connection` 去掉未使用的 `_store` 参数，新增 `directory()`/`storage()` 访问器。
    - `install`/`publish_bootstrap` 改为 `pub`。
    - `ownership` 的锁改用本 crate 的 `fs::open_lock_file`/`try_lock`（基线取自 ck-exec 的 `codex_siwc_bind`，锁名同样是 `<db 名>.lock`）。
    - 测试用的发布故障钩子 `installation`（基线 `testing::installation_effects` 的 BeforeReplace/AfterReplace）放在 `cfg(any(test, feature = "testing"))` 下。
    - 去掉 Windows 的 `replace` 分支（工程只构建 Linux）。
  - `private_file` 统一为 `create_new`（JsonFile 原本如此）：基线的每个调用点（临时快照名为新 uuid；`live.db` 在 VACUUM INTO 之前已确认不存在或已删目录）都只会创建新文件。
- `schema.json`/`generate_schema.py`：新增 `access.control-keys`、`quota`、`load-balancers`、`responses.native-continuation-exclude`（列表，成员 opaque，由读取函数逐项检查），以及 `api-keys.{openai-compatibility,xai}[].native-continuation`。
- `schema.rs`、`model_catalog.rs`、`validate.rs`、`resources/*`：`crate::config::`/`ck_core::config::` 改为 `crate::`（路径）。
- `config_diff::log`：`pub(crate)` 改为 `pub`（调用方在 ck-server）。
- `resources/tests.rs`：fixture 路径改为 `../../tests/fixtures/`。
- 切片时期测试的调整（基线规则优先）：
  - `control_tests.rs`（原 `tests.rs`）删去与基线测试重复的 4 个，以及 `weights_and_field_types_are_checked`（基线 schema/document 的检查与报错文本先生效）。
  - “不在切片内一律拒绝”改为 `unknown_settings_are_ignored_at_load`。
  - quota 相对路径测试改为 `the_quota_directory_is_kept_as_written`，组装层解析由 `cooker/tests/quota_cli.rs` 的 `a_relative_quota_directory_resolves_beside_the_config_file` 继续覆盖。
  - 缺少 `keys` 的条目按基线 `group_error` 拒绝，相关 fixture 补上 `keys: []`：`ck-provider/src/credentials_tests.rs`、`cooker/tests/slice_chat.rs`、`control_tests.rs`。
  - `quota_cli.rs` 的“非法配置”改用 `routing: [a]`，因为 `model-routers` 是基线已知键。
- `ck-data-control/src/lib.rs:217`、其 `tests.rs`、`cooker/src/{lib,tests}.rs`：`Config::parse(text)` 恢复为基线签名，读取 `control_keys` 字段；`cooker::load_config` 解析相对的 `quota.directory`。

### `responses.ignore-client-store-false` 的基线行为（证据）

- 546ca49d 的 `schema.json` 没有 `responses` 段。加载时的 schema 检查不拒绝未知键（`config.rs:576`，`reject_unknown=false`），`coerce_typed_scalars` 也不碰它，所以值原样留在 document 中。
- 读取方 `inference/responses_state.rs:586-591` `Keep::new` 用 `as_bool`，非布尔一律按 false。
- 新 schema 把它列为 `opaque`，读法不变，测试 `ignore_client_store_false_keeps_its_old_reading` 覆盖：`true`/`false` 照读，`yes`/`3`/`[a]` 读不到布尔，加载也不拒绝。
- 唯一差异：管理 strict 写入从此接受这个已文档化的键（父代理已知悉，见进度通知）。

### 原生续接开关（父代理 2026-11-20 裁定的形态，仅配置面与运行视图；行为属 L9）

- `responses.native-continuation-exclude`：模式列表。
  - 缺省、null 或 `[]`：不排除任何目标；`["*"]`：全局关闭。
  - 其余每项与目标的 provider 键、实际上游模型、`provider/model` 比较，两侧都先转小写，再用 Go `matchWildcard`，任一项匹配即关闭。
  - 非列表由 schema 拒绝，报 `config.responses.native-continuation-exclude must be a list`；非字符串成员按位置拒绝，报 `responses.native-continuation-exclude[1]: must be a string`。
  - 未加引号的 `no`/`off` 在 yaml.v3 与本读取里都是文本，所以算模式，不被拒绝。
- `api-keys.openai-compatibility[].native-continuation` 与 `api-keys.xai[].native-continuation`：bool，缺省为开，按基线 schema 的 YAML 1.1 拼写读取，非布尔在加载时拒绝。读取函数为 `ck_config::entry_native_continuation(entry)`。
- 运行视图：`Config::native_allowed(provider_key, real_model, entry) -> bool`，供 L9 与 ck-provider 的候选合并使用。
- `responses.ignore-client-store-false` 仍不在 schema 中，与基线相同：
  - 加载时按未知键忽略，读取取 YAML 布尔、非布尔按 false；
  - 管理 strict 写入照旧拒绝。唯一差别是报错路径，从 `unknown setting config.responses` 变为 `unknown setting config.responses.ignore-client-store-false`，因为 `responses` 段现在因 exclude 键而存在。
  - 测试：`ignore_client_store_false_keeps_its_old_reading`。

### 需要消融的行为 hunk（与基线不同或新增）

1. 原生续接开关的解析：缺省为开；全局 false；条目 false；非布尔拒绝。
2. `control-keys` 要求 `quota.directory`。
3. `load-balancers` 的校验（沿用切片 2 的测试）。
4. 未知键在加载时被忽略（这条与基线相同，但相对当前代码是行为变化）。
5. ck-utils 与 ck-server 拆分边界上的持久化：
   - 发布持久；
   - 陈旧写入被拒；
   - pending recovery；
   - 有序通知；
   - 秘密不进日志或错误；
   - 旧快照不能复活被撤销的凭据。

   这些按基线测试逐 hunk 回退验证。

### 消融（ck-config 与组装层部分，2026-11-20；脚本 `/var/tmp/L2-ablate.py`，每次只回退一处，跑指定测试后恢复）

| # | 回退的 hunk | 失败的测试 |
| --- | --- | --- |
| A1 | exclude 缺省时为空（改成 `["*"]`） | `native_continuation_is_on_unless_excluded` |
| A2 | 条目 `false` 优先（删去） | 同上 |
| A3 | 匹配 `provider/model`（删去） | 同上 |
| A4 | 目标转小写（删去） | 同上 |
| A5 | 非字符串成员拒绝（改为按文本读取） | 同上 |
| A6 | 条目开关读取（恒为 true） | 同上 |
| A7 | xai 分组允许该字段（删去） | 同上 |
| A8 | schema 中的 exclude 键（改名） | 同上 |
| A9 | control-keys 需要 quota.directory | `control_keys_need_a_quota_directory` |
| A10 | 加载时忽略未知键（改为 strict） | `unknown_settings_are_ignored_at_load` |
| A11 | load-balancer 只认有 base-url 的条目 | `routing::tests::load_balancer_shapes_and_targets_are_checked` |
| A12 | `save-cooldown-status` 进入 policy | `save_cooldown_status_reaches_the_policy` |
| A13 | 组装层解析相对的 quota.directory | `cooker` `quota_cli::a_relative_quota_directory_resolves_beside_the_config_file` |
| A14 | control key 的值不得与 api-keys 重复 | `a_key_value_appears_once_across_both_lists` |

存储部分（发布持久、陈旧写入拒绝、pending recovery、有序通知、秘密不进日志、旧快照不复活撤销）的消融随 M4b 迁入基线存储测试后做。

### 完成命令

- `cargo test -p ck-config -p ck-utils`
- `cargo test -p ck-provider --lib credentials registry candidate`
- `cargo test -p ck-server --lib store`（需要 Runtime 的部分待 L3）
- `cargo test --workspace`
- `tools/check-crate-deps.sh`
- fmt、clippy

## 通道 L1（内部格式与上游侧 codec、ck-wire 共用模块）

迁移图 §4 L1：行 C7 C9 W1 W2 W3 W5 T1a T1c T3b 与替换项 X8；目标 ck-provider。风险 Medium（signature 来源隔离单独核对）。基线 546ca49d，worktree `/var/tmp/cnx-L1`（lane-L1，起点 4a3f14f）。

### 开工核查（与基线逐文件 diff，`/var/tmp/L1-work/cmp.tsv`）

| 行 | 基线行数 | 已在 cooker-next 且相同 | 有差异 | 缺 |
| --- | --- | --- | --- | --- |
| C7 Format、gostr | 1,344 | 1,139 | `gostr.rs`（ck-core 版与 ck-wire 版合并在 `ck-provider/src/gostr.rs`）、`lib.rs` | — |
| C9 `binary_strings_go` | 103 | — | — | 测的是基线 `Config::parse`（ck-core 配置解码），属 L2 |
| W1 json/redact/session/gostr | 7,477 | 1,500 | `json.rs`（772 行差异）、`gostr.rs`、`lib.rs` | `json_go_vectors.rs`；`session.rs` 已在 `session/mod.rs` |
| W2 signature、thinking | 6,518 | — | — | 全部 |
| W3 payload、gemini_schema、mime、schema、headers、cache、idle | 5,140 | — | — | 全部 |
| W5 ck-wire tests | 625 | — | — | 全部（`json`、`query`、`gemini_schema`、`payload`） |
| T1a codec 框架 | 7,327 | 7,220 | — | `codec/live.rs` |
| T1c Chat 上游侧与共用 | 6,336 | 5,780 | `chat/response.rs`（20 行差异） | — |
| T3b 原生协议上游侧、`boundary.rs`（X8） | 16,845 | — | `boundary.rs`（只有 `enter`） | 其余全部 |

依赖：codec（T1a/T3b）只用 `crate::{codec,boundary,gostr,json}`、`ck_stream` 与 `ck_wire::signature`（`responses/request/write.rs:10`）；signature 只用 `gostr`、`json`；thinking 需要 `ck_core::registry::{ModelInfo, ThinkingSupport, lookup_model}`（`thinking/mod.rs:24,201`，L6 的注册表与内置目录）；payload 需要基线 `ck_core::config::Config`（`payload.rs:20,80,200-210`，L2 正在替换 ck-config）。

### 放置

- 原生协议目录（`anthropic/`、`gemini/`、`responses/`、`images/`、`audio/`、`video/`、`search/`）放到 `ck-provider::codec::<协议>`（迁移图 T3b 目标）；路径改动只有 `crate::responses` → `crate::codec::responses`（`responses/request/write.rs:11`、`fields.rs:30`），逐条记录。
- 混合文件按角色拆：`anthropic/request.rs`、`gemini/request.rs`、`responses/request.rs` 的 `Ingress`（`RequestIngress`）与 `audio/response.rs` 的 `Egress`、`search/response.rs` 的 `ResultEgress`（`ResponseEgress`）不进 ck-provider，留给 L4；其余函数体不变。只被这些客户端角色使用、拆分后成为死代码的私有辅助一并留给 L4，逐项记录。
- Responses 按 `continuation-design.md` §2.1：上游侧（`request.rs:299-396`、`request/{write,fields,meta,results}.rs`、`response*`、共用子模块、`boundary.rs`）进 ck-provider；`write_echo`、`append_fragment` 留在 ck-provider。
- 只经过两侧的文件内测试（需要客户端角色才能编译）随 L4，逐个列出。
- `idle.rs` 不进 L1（见父代理裁定 4）。

### 父代理裁定（2026-11-20）

1. thinking（`ck-wire/src/thinking/` 全部及其测试）整体移到 L6：它依赖注册表查找 `lookup_model`（已注册覆盖层，再到内置目录；`ck-core/src/registry.rs:733-741`），属 C5；L1 不留半个模块。
2. payload（`payload.rs`、`payload/baseline.rs`、`tests/payload.rs`）留在 L1，作为 L2 的 ck-config 合并后的后续里程碑：父代理提交 L1 的进行中工作并把 master 合入 lane-L1 后继续。
3. C9 `binary_strings_go` 只测基线 `Config::parse`，移到 L2。
4. `idle.rs` 不进 L1：调用方只有 `cooker/src/main.rs` 与 `ck-server/src/realtime/websocket.rs`，随服务端（L3 或接入 realtime/main 的 L9/L10）迁移；不放 ck-provider。
5. （L2 合并后）payload 依赖 `crate::thinking::parse_suffix`（`payload.rs:820@546ca49d`，`thinking/mod.rs:213-228`），thinking 已按裁定 1 移到 L6：payload（`payload.rs`、`payload/baseline.rs`、`tests/payload.rs` 与 fixture `payload_go.json`）随 thinking 移到 L6，L1 不做。ck-config 的 `go_upper` 只留记录（M5 不需要）。

### 清单

- [x] M0 小计划（本节）与父代理裁定（上节 1–4）
- [x] M1 codec：`codec/live.rs`、`boundary.rs` 全量（X8）、`chat/response.rs` 差异、T3b 原生协议上游侧（含 Responses 的 `request/{write,fields,meta,results}.rs`），文件内测试
- [x] M2 signature（`signature/` 全部及测试）、`json_go_vectors.rs`、`json.rs`/`gostr.rs` 补齐到基线、测试辅助 `go_calls`/`recorded_bytes`/`recorded_value` 与 fixtures
- [x] M3 `gemini_schema`、`schema`、`mime`、`headers`、`cache`（及 `cache_tests.rs`）、W5 的 `json`、`query`、`gemini_schema` 集成测试（`idle.rs` 不在 L1）
- [x] M4 thinking：移到 L6（裁定 1），L1 不做
- [x] M5 payload：随 thinking 移到 L6（裁定 5），L1 不做
- [x] M6 收尾（合并 master 后的树 fd83622 上再跑一次，见“验证（合并后）”）：fmt、clippy `-D warnings`、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`、角色检查（ck-provider 中无新的 `RequestIngress`/`ResponseEgress` impl）、函数体改动表、偏差

### 完成命令

`cargo test -p ck-provider --lib`；`cargo test -p ck-provider --test json --test query --test gemini_schema`（`--test payload` 随 L6）；公共检查。C9 不在 L1。

### 实际放置与偏差（按编译器的调用关系复核）

- 原生协议目录放在 `ck-provider::codec::<协议>`，模块声明从 ck-translate `lib.rs:60-124@546ca49d` 移到 `codec/mod.rs`（`gemini` 照旧 `#[path = "gemini/boundary.rs"]`）；`codec/live.rs` 加入 `codec/mod.rs`。
- 与迁移图 T3a 不同、留在 ck-provider 的文件：`anthropic/request_schema.rs`、`gemini/request_schema.rs`（上游请求编码要用：`anthropic/request_encode.rs:143,233`、`gemini/request_encode.rs:33,57,62,98,401,434`、`gemini/request_calls.rs:5`@546ca49d）。
- 与 continuation-design §2.1 不同：`responses/request/{validate,native,reasoning}.rs` 留在 ck-provider（`ResponsesCapability` 调 `validate`，`request.rs:200-208`；`write.rs:3-4` 用 `native`、`reasoning`）；`write_echo`（`fields.rs:30`）在 ck-provider 没有上游侧调用者，只服务客户端写回，留给 L4。`append_fragment` 有上游侧调用者，留在 ck-provider。
- 留给 L4 的客户端侧部分（未迁入 ck-provider，L4 从基线复制；删除文本存于 `/var/tmp/L1-work/removed/`）：
  - 整文件：`anthropic/{egress.rs,egress/,request_stream.rs}`、`gemini/{egress.rs,egress/,request_stream.rs,request_config.rs,request_names.rs}`、`responses/{count.rs,egress.rs,egress/,content.rs,opaque.rs,request/input.rs,request/normalize.rs}`、`images/{request_form.rs,response_egress.rs}`、`video/egress.rs`、`realtime/`（T3a）、`codec/multipart.rs`（T1b）；`responses/history`（T2，L9）。
  - 拆分文件中的项：`anthropic/request.rs` 的 `Ingress`（及其 `RequestIngress`）、`normalize`、`envelope`、`controls`、`messages`、`tools`、`tool_choice`、`capture`、`preserve`、`Component`、`fields`；`anthropic/content.rs` 的 `normalize`、`tool_use`、`normalize_part`、`known_fields`、`media_part`、`result_part`、`replay`、`cache`、`register_media`、`walk`、`register_source`、`MediaRegistration`；`gemini/request.rs` 的 `Ingress`、`normalize`、`envelope`、`ROOT_KNOWN`、`function_calling`、`messages`、`normalize_tools`、`capture`、`preserve`、`Component`、`fields`；`gemini/request_content.rs` 的 `normalize`、`Place`、`CANONICAL_PART`、`normalize_part`、`replay`、`tool_call`、`tool_result`、`Calls`、`Call`、`media_part`、`timing`、`seconds`、`register`；`responses/request.rs` 的 `Ingress`、`bindings`、`Component`、`publish_fields`、`publish_field`；`responses/request/validate.rs` 的 `ingress`；`responses/request/fields.rs` 的 `write_echo`；`responses/mod.rs` 的 `move_field`；`responses/audio.rs`、`responses/image.rs` 的 `Projection`；`responses/usage.rs` 的 `project`、`overlay`、`overlay_ttl`、`cache_details`、`NATIVE_COUNTS`；`audio/response.rs` 的 `Egress`；`search/response.rs` 的 `ResultEgress`；`boundary.rs` 的 `end_request`。判定依据：拆出客户端角色后 rustc 报为死代码（只被客户端角色使用），逐轮删除至无死代码。
- 基线中 native 协议的测试主要在 `ck-translate/tests`（T7，同时经过两侧，随 L4）；文件内测试（如 `anthropic/index.rs`）全部保留且通过。
- ck-config 的 `gostr.rs`（ck-core `gostr.rs` 的去处，C7）缺基线的 `go_upper`（`ck-core/src/gostr.rs:78-79,89-92,182@546ca49d`）；ck-config 归 L2，由 L2 换入完整基线文件时恢复，L1 不改 ck-config。
- 已有的切片 2 接缝保留：`codec/chat/response.rs` 的 `reading`（slice-2 D6，DataRef）。

### 函数体改动

| 文件 | 改动 | 原因 |
| --- | --- | --- |
| `codec/responses/request/fields.rs:31`、`write.rs` | `pub(in crate::responses)` → `pub(in crate::codec::responses)` | 模块移到 `codec` 下 |
| `codec/images/response.rs:24` | `video::Ledger` → `codec::video::Ledger` | 同上 |
| `codec/responses/request/write.rs:10` | `ck_wire::signature` → `crate::signature` | ck-wire 并入 ck-provider |
| `codec/responses/response.rs:107` | `ck_wire::json::get` → `crate::json::get` | 同上 |
| 拆分文件的 `mod`/`pub use` 行 | 删去客户端侧子模块与再导出（`anthropic/mod.rs`、`gemini/boundary.rs`、`responses/mod.rs`、`images/mod.rs`、`video/mod.rs`、`audio/mod.rs`、`search/mod.rs`、`anthropic/request.rs`、`gemini/request.rs`、`responses/request.rs`）；随之未用的 `use` 由 `cargo fix` 去掉 | 按角色拆分 |
| `gostr.rs:8` | `pub use ck_core::gostr::{GoStr, is_print, quote, to_lower_rune, to_upper_rune}` → `pub use ck_config::gostr::*` | 沿用切片 2 的一份 gostr（ck-config）；其余与 `ck-wire/src/gostr.rs` 相同（补回 `query_escape`、`values_encode` 及测试） |
| `json.rs`、`json/splice.rs` | 换成基线全文（此前是子集） | W1 完整迁入 |
| `lib.rs` | `gostr`、`json` 改为 `pub mod`（基线 ck-wire 中为 pub）；加 `cache`、`gemini_schema`、`headers`、`mime`、`schema`、`signature`、`json_go_vectors`（测试）；加测试辅助 `go_calls`、`recorded_bytes`、`recorded_value`（`ck-wire/src/lib.rs:52-90`） | 迁入 |
| `tests/json.rs`、`query.rs`、`gemini_schema.rs` | `ck_wire::` → `ck_provider::`；kimi 向量路径 `../../ck-exec/tests/device_fixtures/kimi/vectors.json` → `device_fixtures/kimi/vectors.json` | ck-exec 的测试落在 ck-provider/tests（L8 迁入其余 device_fixtures） |
| `Cargo.toml` | dev-dependency `flate2 = "1"`（锁内 1.1.11，与 546ca49d 相同） | `go_calls` 读 gz fixture |

fixtures：`tests/fixtures/{go_calls.jsonl.gz,go_signature_matrix.jsonl.gz,sjson_go.json,json.json,query_go.json,gemini_schema.json.gz}`、`tests/device_fixtures/kimi/vectors.json`。

### 验证（M5 之前）

| 命令 | 结果 |
| --- | --- |
| `cargo test -p ck-provider --lib --test json --test query --test gemini_schema --offline` | lib 120 passed；gemini_schema 8；json 6；query 1；0 failed |
| `cargo clippy --workspace --all-targets --offline -- -D warnings` | 通过 |
| `cargo fmt --all --check`（fmt 后复制文件与基线只差文件头） | 通过 |
| `cargo test --workspace --offline --no-fail-fast` | 743 passed，0 failed，6 ignored |
| `tools/check-crate-deps.sh` | crate dependency directions hold |
| 角色检查 `grep 'impl .*(RequestIngress\|ResponseEgress) for' crates/ck-provider/src` | 只有既有的 `codec/chat/{request.rs:174,egress.rs:365}`（X15，L4 移走），无新增 |

### 验证（合并后，lane-L1 fd83622 上）

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all --check` | 通过 |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | 通过 |
| `cargo test --workspace --locked --offline --no-fail-fast` | 797 passed，0 failed，6 ignored |
| `tools/check-crate-deps.sh` | crate dependency directions hold |
| `cargo test -p ck-provider --lib --test json --test query --test gemini_schema --locked --offline` | lib 119（L2 合并后）、gemini_schema 8、json 6、query 1；0 failed |
| 角色检查 | 只有既有的 `codec/chat/{request.rs:174,egress.rs:365}`（X15，L4） |

signature 来源隔离：`signature/` 与基线逐字相同（只多文件头），其测试（`signature::tests` 含 Go 矩阵回放 `replays_go_signature_matrix` 与 `go_calls` 回放、`signature::wire`）通过；本通道没有改动行为，不需要消融。

L1 剩余：无。交给其他通道的：thinking 与 payload（L6）、`idle.rs`（服务端通道）、C9（L2）、客户端侧 codec（L4，见“实际放置与偏差”）、ck-config `go_upper`（记录）。

## 通道 L2c（`config/credentials.rs` 其余部分）

来源：`546ca49d` `crates/ck-core/src/config/credentials.rs`（1,981 行，其中测试 1626-1981）。目标：`crates/ck-provider/src/credentials.rs` 与 `credentials_tests.rs`（本单元独占）。依据：`lane-schedule.md` §6.2 行 L2c、迁移图 §8（完整基线 `credentials.rs` 取代 `compat.rs`/`CompatEntry`）。

### 清单

- [x] M1 生产代码整体迁入：`Ids`、YAML 读取辅助、`normalize_prefix`/`normalize_excluded`、`Key`/`expand`/`decode`/`sanitized`（七个家族的清洗）、`excluded_models_from_metadata`、`excluded_union`、`rules_json`、`Draft`、`base_draft`、`openai_compat_provider`、`from_config(&Config)`、`config_key_location`、`entry_names`、`KeyLocation`、`synthesize`、`openai_compat_names`、`openai_compat`、`ApiKeyEntry`/`api_key_entries`/`resolve_api_key_entry`/`api_key_config_proxy`、`raw_models`、`normalize_metadata`、`parse_weight`、`from_file`/`file_credential`/`upload_fallback`、`oauth_aliases`/`go_alias_entries`、Kimi 属性、`codex_plan`、`oauth_excluded`、`from_auth_dir`/`AuthScan`/`scan_auth_dir`/`scan_documents`/`read_regular`/`load`、`access_token_sha256`、`auth_index`、`clean`。读 `Config.document`（L2 已迁入的基线 `Config`），不经 `CompatEntry`。
- [x] M2 调用方：ck-provider 内的 `candidate_tests.rs`、`registry_tests.rs` 改为 `from_config(&Config)`；ck-server 与 cooker 的调用方见“需父代理处理”。
- [x] M3 测试：基线测试中不依赖完整 registry 的 5 个（`resolve_api_key_entry_prefers_the_matching_config_index`、`api_key_config_proxy_takes_the_first_matching_entry`、`excluded_models_read_from_credential_metadata`、`file_type_and_exclusions_lowercase_like_go`、`file_credentials_store_only_their_own_excluded_models`）迁入；切片 2 新增的 `credentials_tests.rs` 用例改读 `Config`，去掉切片字样。
- [x] M4 `openapi_models`（调用 L6a 的 `registry::dynamic::for_each_model_name`）：最后做；L6a 未合并时联系父代理。
- [x] M5 消融与完成检查。

M1/M3 状态：生产代码 1,601 行原样迁入（只改 `Config`、`AsJson`、`go_url` 的路径），ck-provider 新增依赖 `serde_yaml_ng`（workspace 版本，Cargo.lock 只多一行依赖边）。`credentials_tests.rs` 共 11 个用例全部通过（3 个原 OpenAI-compatible 合成用例改读 `Config::parse`、去掉切片字样并把 `the_slice_one_upstream_is_one_credential` 更名为 `the_example_upstream_is_one_credential`；5 个基线用例原样迁入）。`from_config` 现在合成全部七个家族与 OpenAI-compatible 的凭据：ck-server 的注册表在相应执行器迁入前已经持有 gemini/claude/codex/xai/meta/vertex/interactions 的候选（父代理确认中间状态可接受）；各 provider 单元迁入执行器时，这些候选已存在。

父代理裁定（a）后改动的调用方：`crates/ck-server/src/flow.rs:91` `from_config(&config)`；`crates/ck-server/tests/selection.rs:31-32` `with(text, ..)` 用 `Config::parse(text)` 合成凭据。ck-provider 内：`candidate_tests.rs` 三处、`registry_tests.rs` 一处同样改为 `Config::parse`。`Rules::new(.., compat_entries())`、`compat_cooling` 与 cooker 的 `config_warnings` 仍读 `CompatEntry`，由 L2 后续单元替换。

### 随后续单元迁入的测试

依赖完整 `registry::dynamic`（`global_aliases`、三参数 `models_for`、`execution_models`、`account_info`、`auth_kind`）的 4 个基线测试随 L6b1 迁入：`config_models_reach_the_registry_like_go`、`vertex_openapi_models_follow_go`、`vertex_config_models_follow_go`、`scalar_model_names_keep_their_yaml_text`（L2 暂存的 `scalar_settings_keep_their_yaml_text` 后半段同理）。

### 相对基线的行为改动（每项需消融）

无。生产代码与基线 `credentials.rs:25-1625` 逐行比对（difflib）只差两处路径：`super::AsJson` → `ck_config::AsJson`（`raw_models`）、`super::go_url::parse` → `ck_config::go_url::parse`（`kimi_url_domain`）；`super::Config` 改为 `use ck_config::Config`。`openapi_models` 调用 master 上 L6a 迁入的 `crate::registry::dynamic::for_each_model_name`，路径与基线相同。

合并 master（1b52034）后：`crates/ck-server/src/runtime/state.rs:42` 是 L3a 移来的凭据合成位置，改为 `from_config(config)`（clippy `needless_borrow`）。

### 高风险消融（行为保持项，逐项单独回退）

脚本 `/var/tmp/L2c-work/ablate.py`：在 `/var/tmp/L2c-abl` 副本中每次只回退一处，运行 `cargo test -p ck-provider --lib -- credentials`。

| # | 回退 | 本单元失败的测试 | 未捕获时由哪个基线测试捕获（随哪个单元迁入） |
| --- | --- | --- | --- |
| A1 | `oauth_excluded` 不做 `normalize_excluded` | 无 | `scalar_model_names_keep_their_yaml_text`（`oauth-excluded-models` 断言，L6b1） |
| A2 | `excluded_union` 不按 Go 小写 | `file_credentials_store_only_their_own_excluded_models`、`file_type_and_exclusions_lowercase_like_go` | — |
| A3 | `oauth_aliases` 保留与名字相同的别名 | 无 | `vertex_openapi_models_follow_go`（属性断言，L6b1） |
| A4 | `go_alias_entries` 跳过无法解码的元素而不是丢弃整表 | 无 | `vertex_openapi_models_follow_go` 的 `bad_models_array`（L6b1） |
| A5 | `auth_index` 的 API key 种子去掉 key | 无 | 基线 `store/credential_store.rs:1083` 与 resources 测试（L2f）；本单元无基线用例 |
| A6 | `resolve_api_key_entry` 跳过 `config_index` 优先 | `resolve_api_key_entry_prefers_the_matching_config_index` | — |
| A7 | 过期 `config_index` 后不再回退匹配 | `resolve_api_key_entry_prefers_the_matching_config_index` | — |
| A8 | `api_key_config_proxy` 取最后一个匹配 | `api_key_config_proxy_takes_the_first_matching_entry` | — |
| A9 | `openapi_models` 去重区分大小写 | 无 | `vertex_openapi_models_follow_go` 的 `openapi_string_dedup`（L6b1） |
| A10 | `normalize_metadata` 不归一 `excluded-models` | 无（`excluded_models_from_metadata` 自身也读该别名，结果相同） | 同表其他别名由 `vertex_openapi_models_follow_go`（`openapi-models`，L6b1）覆盖 |
| A11 | `codex_plan` 默认值改变 | 无 | 基线 `ck-exec/src/codex_tests.rs`、`codex_oauth_tests.rs`（L5） |
| A12 | `config_index` 属性偏一 | `every_key_is_a_credential_in_go_order`、`resolve_api_key_entry_prefers_the_matching_config_index` | — |

未捕获的 6 项（A1、A3、A4、A5、A9、A11）没有改动函数体，只是本单元暂无测试；它们的基线测试依赖尚未迁入的 registry（L6b1）、凭据存储（L2f）或 Codex 执行器（L5）。父代理应确认这些单元迁入对应测试后再关闭本单元的审查。

秘密：本单元的错误与日志字符串只有 `weight must …`、`invalid metadata weight: …`、`metadata {key}[{index}] must be a string, got {type}`、`ignoring invalid excluded models in auth file {file}`（只含文件名）、`cannot read auth dir`（目录与 io 错误）、`skipping auth file`（路径与上述错误），都不含 key、token 或元数据内容；与基线相同。

### 完成命令

- `cargo test -p ck-provider --lib credentials`
- `cargo test --workspace --locked`、fmt、clippy `-D warnings`、`tools/check-crate-deps.sh`

## 通道 L3：请求控制、HTTP 边界与观测（2026-11-20 起）

来源：migration-map.md 行 V1 V2 V6 V7 V8 V10（除 `scheduling/refresh.rs`、`scheduling/registry.rs`）V11 V18，替换项 X10 X11 X17。基线 546ca49d，文件清单由 `/var/tmp/map-work/rules.py` 对 `inv.tsv` 求得（V1 9,286；V2 4,656；V6 628；V7 2,328；V8 794；V10 8,633；V11 10,423；V18 8,581 行）。

### 开工核查（与迁移图的出入）

- **V18 的多数集成测试依赖其他通道。** `routes`、`scheduler_attempts`、`soonest_reset`、`quota_trust`、`quota_observation`、`cooldown_races`、`alloc_budget`、`body_limit_go`、`stream_pipeline` 使用 `ck_exec::claude::ClaudeExecutor`/Codex/Gemini 执行器（L5/L7）与 `management::api`（L10）；`usage_dimensions` 用各协议 codec（L1/L4）；`execution_flow` 用旧执行契约。与 provider 无关的只有 `upstream_harness`（11）、`stream_redaction`（3，需流注册表 V3/L9）、`stream_usage`（5，需 `http::egress::Framing`）。
- **`runtime/state.rs` 不是单一职责。** 第 168-1293 行 `Runtime` 主要是配置发布扇出（`ConfigChanges`、`publish_config*`、`install_*`）、凭据准备与刷新（`prepare_credential*`、`refresh_after_unauthorized`、`start_auto_refresh`、Codex refresh 文件锁）与 OAuth 回调；第 1743-4136 行是 `CredentialStore`（凭据文件、锁、元数据 patch、提交）。与请求控制相关的是 `acquire`/`lease_credential`、`Lease`/`Outcome`/`Completing`/`Reservation`、`begin_shutdown`/`finish_shutdown`。
- **L3 依赖 L1/L2/L5 的类型。** V1 V2 V7 V8 V11 的文件引用 `ck_core::config`（L2，并行中）、`ck_core::exec` 与 `ck_exec::*`（L5）、`ck_wire::{json,gostr,redact,session,thinking}`（L1；cooker-next 的 ck-provider 已有 json/gostr/redact/session，缺 `thinking`）、`ck_translate::codec`（`http/egress.rs`、`inference/media.rs`）。
- **dispatch 的旧执行臂。** `inference/dispatch.rs` 的 `run_loop`/`attempt` 有两条臂：新契约（cooker-next `flow.rs` 已实现 Chat）与旧臂（`Executors::execute` → 字节流 `Done`、`rewrite_model`、按字节的 `track_usage`），后者服务直接协议对（design §3“2026-11-20：直接协议对转换”，正在审计）。

### 清单（完成 / 剩余）

- [x] M0 小计划与开工核查（本节）；父代理 2026-11-20 接受 A/B/C：
  - A：集成测试随带来执行器的通道迁入 —— L5：`routes`、`scheduler_attempts`、`soonest_reset`、`quota_trust`、`quota_observation`、`cooldown_races`、`alloc_budget`、`body_limit_go`、`stream_pipeline`；L7：其中的 Gemini 用例；L4：`usage_dimensions`；`execution_flow`：协议对答复后或最终验收。L3 只迁这些文件所测服务接缝在基线中已有的 provider 无关单元用例，不另造替代。
  - B：L3 取 `runtime/state.rs` 的请求控制部分（`acquire`/`lease_credential`、`Lease`/`Outcome`/`Completing`/`Reservation`、`begin_shutdown`/`finish_shutdown` 及其测试）；`CredentialStore`（1743-4136）与配置发布扇出归 L2；refresh、Codex refresh 文件锁、OAuth 回调归 L5。不为未取部分留桩。
  - C：对现有 ck-config/ck-provider 类型编译；只在请求控制需要字段时以可并集合并的方式扩展 ck-provider 类型；`net/capabilities.rs` 等 L1（`thinking`）；旧执行臂等协议对答复；dispatch 的协议无关部分现在并入 `flow.rs`。
- [x] M0b 父代理 2026-11-20 再裁定：
  - `Runtime`：`ck-server/src/runtime/state.rs` 的 `pub struct Runtime`（基线名称与模块）取代 `flow::Server`，作为唯一 axum state，持有各模块句柄、任务与关闭顺序；领域规则留在各自类型与 crate（design §4、§14：“不搬整个 Runtime”）。L3 拥有结构体定义与请求控制字段；L2、L5 各自加字段行与构造行，父代理并集合并；不留占位字段，`Server` 删除。
  - 配置先后：L3 先做不读配置的部分，不新增配置键；做到读配置的部分（body-limit 中间件、`passthrough_headers`、logging/request_logging/usage_record/error_events、X17）时通知父代理“ready for L2 base”，L2 合并后由父代理提交 L3 的进行中工作并合入 master，再继续。
- [~] M1a/M2a（2026-11-20，已完成部分）：
  - `http/gojson.rs`（整文件）、`http/respond.rs`（除 `passthrough_headers` 与旧执行臂的 `Writer`/`stream`/`resume`/`ensure_frame`）、`http/errors.rs`（整文件）、`observability/api.rs`（第 1-124 行：`RequestId`、task-local、`current_request_id`、`Clock`、`Received`）。
  - `inference/errors.rs`（整文件，加 cooker-next 的额度与请求 ID 拒绝）、`inference/dispatch.rs`（`Failure` 全部变体、`unavailable_text`、`ceil_seconds`、`upstream_summary`、`route_base_name`、`jitter` 及其测试）、`inference/sanitize.rs`（由 `src/sanitize.rs` 移入）。
  - 删除切片时期的部分副本 `src/errors.rs`、`src/failure.rs`（以及其中 gojson/dispatch 函数的重复）；fixture 子集 `sanitize_go.json`、`server_go_affinity.json` 换回整份 `server_go.json`。
  - ck-provider：`json.rs` 补基线 `quote`、`quote_all`、`GoValue::from_json`（原样），`json` 模块改为 `pub`。
  - X10：错误体经 Go 编码器（HTML 转义）；新增 `inference::errors::tests::openai_errors_html_escape_like_go`。
  - `flow.rs`：`refused`/`stored` 改回基线形状（返回 `Failure`/`ExecError`），本地错误经 `errors::openai`；`jitter` 用 dispatch 的。
- [~] M4a（2026-11-20）：`runtime/state.rs` 的 `Runtime` 取代 `flow::Server`（字段：data control、流存储、执行器、凭据、registry、rules、任务、body 限额；`new`、`begin_shutdown`、`finish_shutdown`）；`routes.rs`（X11：`router`、`gin`、`api`、`head_only_healthz`、`no_route_allow`、`go_framing`、`healthz`、`root`，基线函数体不变）；`MAX_REQUEST_BYTES` 回到 lib.rs；cooker 组装改用 `Runtime`/`router`/`finish_shutdown`。
- [x] M0c 父代理 2026-11-20 告知（design §3“2026-11-20：去掉旧执行臂”，master 4a3f14f）：旧执行臂（`Executors::execute`、`dispatch.rs:1436-1475`、字节流 `Done`、按字节的 `rewrite_model` 与 `track_usage`）及只为它服务的代码不迁移，从本通道清单删去；force-mapped 别名的响应模型改写归 L4 的 codec egress；`runtime/state.rs:215,412` 的 Antigravity 签名缓存调用点留给 L7（Antigravity 在其 ck-provider 适配器内保留自己的协议对转换）。`http/respond.rs` 的 `Writer`/`stream`/`resume`/`ensure_frame` 因此不迁移。
- [~] M2b/M4b（2026-11-20）：
  - `inference/keepalive.rs`（整文件，含测试；ck-server 加 `subtle`、dev `tower-service`、tokio `test-util`）。
  - `inference/dispatch.rs` 加 `MediaKind`、`check_route_only`（改签名：取 media kind，返回 `Failure`）、`SPEECH_ONLY`/`IMAGE_ONLY`、`canonical_model_raw`；`flow.rs` 在路由匹配前执行 `check_route_only`（基线 `route` 中的检查，切片 2 遗漏）。新增 `slice_route::image_and_speech_only_models_are_refused_on_the_chat_route`。
  - 测试支持：`tests/support/stream_upstream.rs`、`tests/upstream_harness.rs`（整文件，11 个用例）。
  - 断连回收：`Runtime::streams()`（基线访问器名）；新增 `cooker` 单元测试 `a_client_disconnect_releases_the_request_id_and_streams`（真实 TCP 客户端在首个事件后断开；请求 ID 回到 0，流存储已计帧回到请求前）。
- [x] M3a `runtime/state.rs` 请求控制测试（裁定 B）的去向：
  - 迁入 `ck-server/tests/selection.rs`（经 ck-data-control `Selector` 与真实 ck-provider 候选，各带 Source 头与 Changed 说明）：`retry_wait_skips_cooldowns_beyond_the_cap_and_non_retryable_statuses`、`retry_wait_obeys_exact_cap_and_attempted_quota_floor`、`a_stale_probe_cancellation_keeps_the_newer_reservation`（探针保留期失效改为在 `PROBE_HOLD` 30 s 之后再取，而非改写内部时刻）、`a_late_success_keeps_a_newer_window`、`successes_dispatched_before_a_cooldown_keep_it`（不含 credits 回退那一段：`lease_credential` 只服务 Antigravity credits，随 L7 执行器）。
  - 迁入 `ck-data-control/src/tests.rs`：`pool_offsets_rotate_per_key_like_go`（`next_pool_offset` 已在切片 2 迁到 data control）。
  - 不迁：`every_lease_reports_exactly_once`、`leases_end_after_the_upstream_body_closes` 测的是包住 `Result<Bytes, ExecError>` 字节流的 `Completing`，属于父代理 2026-11-20 去掉的旧执行臂；计数用的 `AttemptStats` 只是 `CredentialStore` 的测试计数（无产品使用者，L2）。新流程中对应的是 `flow::Lease::report` 的一次性保护与 `Finalizer` 的释放顺序，由 `slice_chat::client_disconnect_still_settles_once`、`slice_route::each_attempt_is_charged_once_across_failover` 与 `cooker::tests::a_client_disconnect_releases_the_request_id_and_streams` 覆盖。`stale_lease_cannot_poison_deleted_and_recreated_credential` 断言的同样是 `AttemptStats` 与 `CredentialStore::reconcile`（L2）；选择侧同义的 `selection::stale_revision_result_is_ignored` 已存在。`acquire`/`lease_credential` 中的 `prepare_credential` 属 L5（刷新），credits 回退属 L7。
- 待 L2 合并后（读配置部分）：`http/body_limit.rs` 与中间件、`observability/api.rs` 其余部分（access log，需 `TrustedProxies` 与 `percent_decode`）、`routes::app`、`respond::passthrough_headers`、`observability/{logging,request_logging,request_logging_spool,usage,usage_record,error_events}` 与 X17、`net/access.rs` 其余部分（`require_client_key` 等）、`dispatch::Trace`/`request_id`/usage 客户端；删除 `body.rs`（`decode_body` 回到其基线位置 `inference/openai.rs`）。
- 依赖他通道后再做：`net/capabilities.rs`（L1 `thinking`）；V6 的 Messages/Gemini 处理函数（L4 客户端侧 codec）与 `codex_models.rs`（L6 目录）；`dispatch::Call`/`Media`/`Socket`（L5 的 `Caller`/`Operation`，L9 的 Socket）与 `route` 的 `auto` 解析（L6 registry）。
- [ ] M1 HTTP 边界（V7）：`http/{body_limit,respond,gojson,errors,egress}`、`routes.rs`（X11 路由表）、`testing` 支持；删除 cooker-next 的 `body.rs` 重复实现；X10（错误体 Go 编码 HTML 转义）
- [ ] M2 推理错误与辅助（V2 部分）：`inference/{errors,keepalive,sanitize}`、`Failure` 渲染、`unavailable_text`、`upstream_summary`、路由检查（`check_route_only`/`prompt_model`/`model_required`/`route`/`adjust_for_entry`）、`rewrite_model`、`jitter`/`Credits` 与 `flow.rs` 合并（不留两套）
- [ ] M3 观测（V11 + X17）：`observability/{logging,request_logging,request_logging_spool,usage,usage_record,error_events}` 及其测试；删除 `log.rs`；attempt 序号、公开路由、实际目标、usage scope、额度结果并入请求日志与 usage 记录；改写 `slice_route`/`slice_chat` 读日志的断言
- [ ] M4 生命周期（V1 请求控制部分 + V2）：`Lease`/`Outcome`/`Completing`/`Reservation` 语义、`acquire`、关闭顺序（停准入 → 结束 producer → 收 usage → 排空额度保存 → 释放）对照 `flow.rs`/ck-data-control；断连后 RequestId 与流存储计数回到初值的断言
- [ ] M5 入口 key 与能力（V8）、V10 余项（`provider_policy` 等）、V6 路由（Messages、Gemini、Codex models 处理函数，协议部分随 L4）
- [ ] M6 V18：随本通道可运行的测试迁入新位置
- [ ] M7 消融、fmt、clippy、全 workspace 测试、`tools/check-crate-deps.sh`

### HANDOFF（2026-11-20）：下一位 L3 worker 的确切步骤

本 worker 在 L2 合并前结束；父代理提交免配置部分并在 L2 的 ck-config 合并后另起 L3 worker。基线均为 `/var/tmp/cooker-baseline-546ca49d/crates/ck-server/src/`（下称 B），目标均为 `crates/ck-server/src/`（下称 T）。

1. 读配置部分（依 L2 的 ck-config 类型；整文件复制并带 Source 头，函数体改动记到本节）：
   - B `http/body_limit.rs` → T `http/body_limit.rs`，并在 `routes.rs` 挂中间件；B `http/egress.rs` → T `http/egress.rs`。
   - B `inference/openai.rs` 的 `decode_body` → T `inference/openai.rs`（基线位置），删除 T `body.rs`。
   - B `http/respond.rs` 的 `passthrough_headers` → T `http/respond.rs`。
   - B `observability/api.rs` 第 125 行起（access log 中间件，需 `TrustedProxies` 与管理侧 `percent_decode`）→ T `observability/api.rs`；B `routes` 的 `app`（带 request_logging 层）→ T `routes.rs`。
   - B `observability/{logging,logging_url_tests,request_logging,request_logging_url_tests,request_logging_spool,usage,usage_record,error_events}.rs` → T 同名文件（`usage_snapshot.rs` 已在切片中迁入；`pprof.rs` 归 L10）。
   - X17：把尝试序号、公开路由、实际目标、usage scope、额度结果作为字段并入上述请求日志与 usage record；删除 T `log.rs` 及其调用（`flow.rs` 的 `log::Line`/`log::settled`）；把 `cooker/tests/slice_route.rs`、`slice_chat.rs` 中读旧日志行的断言改读新字段。
   - B `net/access.rs` 其余部分（`require_client_key` 等，V8 入口 key）→ T `access.rs` 原位或 `net/access.rs`（与 L2 的 key 配置对齐）。
   - B `inference/dispatch.rs` 的 `Trace`、`request_id`、usage 客户端部分 → T `inference/dispatch.rs`。
   - B `scheduling/provider_policy.rs`（V10 余项，含 1 个测试）→ 按迁移图 V10 放 ck-data-control 或 ck-server（先核对 L2 是否已带走其配置读取）。
2. clippy `-D warnings` 现只因以下基线项暂无调用者而失败，随第 1 步的调用者消失：`http::errors::{local, ANTHROPIC_MAX_REQUEST_BYTES}`、`observability::api::{current_clock, Received, Clock::finish}`（access log 用）；`http::respond::{sse, write_upstream_headers, write_error_headers}` 与 `inference::errors::{compact_json, openai_stream_body}` 的调用者属 L4/L5 处理函数——若届时仍无调用者，向父代理要裁定（不得加 `allow(dead_code)` 当过渡）。
3. 依赖他通道（不在 L3 内补替身）：`net/capabilities.rs`（L1 `thinking`）；Messages/Gemini 处理函数（L4 codec）；`codex_models.rs`（L6 目录）；`dispatch::Call`/`Media`/`Socket` 与 `route` 的 `auto` 解析（L5 `Caller`/`Operation`、L6 registry、L9 Socket）；credits 回退 `lease_credential`（L7）；`prepare_credential`（L5）。
4. 不迁的测试与理由见上方 M3a。
5. 消融尚待：第 1 步的每个行为 hunk（body limit 413、access log 字段、X17 每个新字段、passthrough headers）各回退一次并记下失败用例；关闭顺序（停准入 → 结束 producer → 收 usage → 排空额度保存 → 释放）在 `Runtime::finish_shutdown` 接上 L2/L5 字段后再消融一次。
6. 收尾：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`；共享包版本对照 546ca49d 的 Cargo.lock（本 worker 加了 `subtle 2.6.1`，并把 `h2` 固定回 0.4.19）。

### L3a / L3b 拆分（父代理 2026-11-20 裁定，接手的 L3 worker）

合并后的树先修一处编译错误：`cooker/src/tests.rs` 的 `Config::parse` 按 L2 恢复的基线签名只取一个参数。之后 workspace 788 通过、0 失败。

依赖核对（546ca49d）：`usage_record.rs` 需要 C6 的 `UsageSink`/`UsageObserver`/`UpstreamStage`/`ClaudeCacheTelemetry`、`ck_wire::thinking`（L6）与完整 `Credential`（L2 M2）；`request_logging.rs` 需要 C6 的 `Capture*`、`codex_live::redact_sdp`（L5）、`management::api`（L10）、测试里的 `ConfigStore::memory_with`（L2 M4b）与 `inference::streams::STREAM_ID_HEADER`（L9）；`error_events.rs` 需要 `store::cooldown_store::Record`（L2 M4b）。父代理裁定：

1. C6 的观测类型整项迁入 ck-provider 新模块 `exec.rs`（`Operation`、`Caller`、`UsageObserver`、`UpstreamStage`、`UsageSink`、`CacheFingerprint`/`CacheBreakpoint`/`ClaudeCacheTelemetry`、`UpstreamRequest`、`CaptureEvent`/`CaptureObserver`/`CaptureSink`）；旧执行臂的 `ExecRequest`/`ExecStream`/`ResponseBody`/`ExecResponse` 不迁；`ExecError`/`FailureScope` 沿用 `ck-provider/src/error.rs`；`ResolvedModel`/`ResolvedSource` 需要 `registry::ModelInfo`，随 L6/L5。此后 L5 拥有该文件。
2. `percent_decode`（基线 `management/api.rs`）移入 ck-server 的 `http` 模块，L10 从那里调用。
3. L3a = 现在能编译的部分 + 1、2 + `net/access` 的 `client_caller`/`require_client_key` + access log + body limit 等，按完整完成条件收尾。L3b = `usage_record`、`request_logging`、`error_events`、X17（以及届时仍缺的 `redact_sdp`/`STREAM_ID_HEADER`），在 L6 与 L2 M4b 合并后进行。`log.rs` 保留到 L3b 用基线请求日志替换它为止。
4. 调用者属 L4/L5 处理函数的五项从 ck-server 删除，由 L4/L5 随调用者以基线副本带回：`respond::{sse, write_upstream_headers, write_error_headers}`、`inference::errors::{compact_json, openai_stream_body}`。不加 `allow`。

L3a 清单：

- [x] A1 ck-provider `exec.rs`（裁定 1）：`Operation`、`Caller`、`UsageObserver`、`UpstreamStage`、`UsageSink`、`Cache*`、`UpstreamRequest`、`Capture*`，文件头注明来源；`ResolvedModel`/`ResolvedSource` 需要 `registry::ModelInfo`，随 L6a（见下方 L3c 表）。证据：`cargo build -p ck-provider`、全 workspace clippy/test 通过。
- [x] A2 `http::percent_decode`（裁定 2，基线正文）。证据：新增 `http::tests::percent_decode_matches_the_decoded_url_path`；消融 L3a-H14。
- [x] A3 `http/body_limit.rs`：`MESSAGE`、`TooLarge`、`Limit`、`is_too_large`、`too_large`、`layer`、`limit`、`Capped` 及 crossing-frame 测试；`Read`/`FirstJson`/`Tee`/`GoScan` 随管理 API 与请求日志（L10、L3b）。证据：`slice_chat::a_declared_body_over_the_limit_is_refused_before_admission`（声明长度 413 在 key 检查与准入之前；chunked 超限走 `read_failed` 的 413）；消融 L3a-H3、H4、H15。
- [x] A4 `inference/openai.rs`（`decode_body`、`decode_zstd`，另加 `completions`）与 `inference/claude.rs`（`read_failed`、`read_error`）；`body.rs` 已删；`flow` 用 axum `Bytes` 提取 + `read_failed` + `decode_body`，`Runtime.limit` 字段删除。证据：`slice_chat::a_zstd_body_is_decoded_and_its_decoded_size_is_limited`、`openai::tests::legacy_completions_are_refused_behind_the_client_key`；消融 L3a-H4、H11、H17。
- [x] A5 `net/access.rs`：`require_client_key`、`client_caller`、`CONFIG_PROVIDER`，`authenticate` 返回带 `source` 的 `Caller`；`flow` 从扩展取 `Caller` 并按其 `principal` 解析记录。偏差：`query_error`/`escape_error` 的唯一调用者是 `inference/videos.rs`（L8），随 L8 迁入。证据：`net::access::tests::client_keys_record_the_config_provider_and_refuse_with_401`、`slice_chat::invalid_key_and_uninitialized_record_are_refused`；消融 L3a-H1、H2、H13。
- [x] A6 `observability/api.rs`（基线文件，去掉 `hide_key` 与 `current_clock`：调用者是请求日志与 dispatch `Trace`，L3b）与 `dispatch::request_id`（UUIDv7）；`Runtime::config`。证据：`observability::api::tests::{go_access_and_redaction_goldens, health_status_levels_and_stream_completion_follow_go, cancellation_before_headers_and_body_end_log_exactly_once}`、新增 `dispatch::tests::request_ids_are_fresh_uuid_v7`；消融 L3a-H5、H12。
- [x] A7 组装：`cooker::app` = `ck_server::router` → `http::body_limit::layer` → `observability::api::router`（基线 `main.rs:1310-1312` 的顺序），`into_make_service_with_connect_info::<SocketAddr>`；`main` 接上 `logging::init`（基线 `main.rs:411`）、`logging::configure`（`:598-599`）与关闭时的 `stop_cleaner`（`:1421-1425`）。证据：`slice_chat::the_access_log_reaches_stdout_and_main_log`（stdout 与 `logging-to-file` 的 `main.log` 都有 Go access 行）；消融 L3a-H3、H5、H6、H7。
- [x] A8 `observability/logging.rs`（含 `logging_url_tests.rs`，11 个测试）与 `observability/usage.rs`（3 个测试）整文件迁入，只改路径。偏差：`request_logging_spool.rs` 用 `request_logging::trim`，与 `request_logging` 一起归 L3b；`usage_snapshot` 已在 ck-provider（V11）。新增依赖：workspace `tracing-subscriber 0.3`（`env-filter`，基线同版本 0.3.23，新增锁项 `matchers 0.2.0` 等都与基线锁一致）、ck-server `chrono 0.4`（`clock`）、cooker `tracing`、cooker dev `zstd 0.14`。
- [x] A9 裁定 4 的五项已删（`respond::{sse, write_upstream_headers, write_error_headers}` 连同其测试 `upstream_and_error_header_writes_follow_go`，`inference::errors::{compact_json, openai_stream_body}`），文件头写明随 L4/L5 带回；不加 `allow`。`respond::passthrough_headers` 迁入并接在 `flow` 的提交点（基线 `attempt.rs` `sent` 与 `egress::deliver` 的头合并：过滤后的上游头在前，响应自身头覆盖），证据 `slice_chat::upstream_headers_reach_the_client_only_with_passthrough`，消融 L3a-H8、H9、H10。`provider_policy` 余项核对：`parse`/`global` → ck-config `routing`（L2 已带走配置读取）；`matches`/`excludes`/`excludes_direct`/`rank` → ck-data-control `select/balance.rs`；`within`（模型路由的 providers 块）随 L6b2；`login` 与登录文件选择器随登录文件凭据（L2f/L5）；`global` 的 `entry_names` 依赖 L2c；`problems` 完整覆盖归 L10（X12）；`is_set` 无独立调用者（`Routing` 直接判断 `exclude`/`order`）。
- [x] A10 消融（下表 L3a-H1–H17，全部被测试抓到）、`cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`（无 `allow`）、`cargo test --workspace --locked`（814 通过、0 失败、6 忽略）、`tools/check-crate-deps.sh`（通过）。关闭顺序消融仍开放：要等 L2f/L5 把字段接到 `Runtime::finish_shutdown`（`stop_cleaner` 的位置一并在那时消融）。

#### L3a 消融记录（2026-11-20，脚本 `/var/tmp/L3-ablate.py`：每次只改一处，跑所列用例，恢复原文件；恢复后与改前副本逐文件比对一致）

| # | 回退 | 用例 | 结果 |
| --- | --- | --- | --- |
| L3a-H1 | `require_client_key` 的 401 改为直接放行 | `slice_chat::invalid_key_and_uninitialized_record_are_refused` | 失败（抓到） |
| L3a-H2 | `flow` 按空 principal 解析记录 | `slice_chat::stream_reaches_client_then_debits_reported_total` | 失败 |
| L3a-H3 | `cooker::app` 去掉 `body_limit::layer` | `slice_chat::a_declared_body_over_the_limit_is_refused_before_admission` | 失败 |
| L3a-H4 | `flow` 的读失败不走 `read_failed`（固定 400） | 同上（chunked 段） | 失败 |
| L3a-H5 | `cooker::app` 去掉 `observability::api::router` | `slice_chat::the_access_log_reaches_stdout_and_main_log` | 失败 |
| L3a-H6 | `main` 去掉 `logging::init` | 同上 | 失败 |
| L3a-H7 | `serve` 去掉 `logging::configure` | 同上 | 失败 |
| L3a-H8 | `flow` 的 passthrough 判断恒假 | `slice_chat::upstream_headers_reach_the_client_only_with_passthrough` | 失败 |
| L3a-H9 | 提交点不再用响应自身头覆盖上游头 | 同上（`cache-control`） | 失败 |
| L3a-H10 | `passthrough_headers` 恒真 | 同上（关闭时） | 失败 |
| L3a-H11 | `flow` 跳过 `decode_body` | `slice_chat::a_zstd_body_is_decoded_and_its_decoded_size_is_limited` | 失败 |
| L3a-H12 | `request_id` 版本位写 4 | `dispatch::tests::request_ids_are_fresh_uuid_v7` | 失败 |
| L3a-H13 | `client_caller` 不记 `CONFIG_PROVIDER` | `net::access::tests::client_keys_record_the_config_provider_and_refuse_with_401` | 失败 |
| L3a-H14 | `percent_decode` 不解码 `%XX` | `http::tests::percent_decode_matches_the_decoded_url_path` | 失败 |
| L3a-H15 | `Capped` 不截断跨界帧 | `http::body_limit::tests::the_crossing_frame_keeps_its_permitted_prefix` | 失败 |
| L3a-H16 | `Delivery` 被丢弃时 `finish(Cancelled)`（客户端断开即停上游） | `flow::tests::a_client_disconnect_keeps_the_upstream_attempt_until_its_body_ends` | 失败 |
| L3a-H17 | 去掉 `/v1/completions` 路由 | `openai::tests::legacy_completions_are_refused_behind_the_client_key` | 失败 |
| 开放 | 关闭顺序（停准入 → 结束 producer → 收 usage → 排空额度保存 → 释放 → `stop_cleaner`） | — | 等 L2f/L5 的 `Runtime` 字段 |

#### 槽位释放跟随实际执行结束（design §16）

新流程用 `flow::tests::a_client_disconnect_keeps_the_upstream_attempt_until_its_body_ends` 代替不迁的两个 `Completing` 测试：客户端读到第一个事件后断开；300 ms 后上游仍在发送，attempt 任务（持有上游 body 与选择侧 `Lease`，`Lease` 在任务结束时报告结果）仍在 `Runtime.tasks` 中；任务只在上游写完最后一个 body 块之后结束，上游的投递记录为完整。消融 L3a-H16 证明它能抓到“断开即释放”。

#### 范围调整：留给 L3c 及其他单元的条目（lane-schedule.md §6.2，master `2d171a3`）

依赖图（`/var/tmp/depgraph`，`schedule.py` 的 deferred 输出）列出 L3a 文件中依赖 P0、L2c、L2f、L6a、L6b1、L6b2 或 L3c 的使用。按所在条目归并（基线 546ca49d 行号；括号内为阻塞单元）：

- `ck-core/src/exec.rs`：`ResolvedModel` 509-519、`ResolvedSource` 530-538（L6a，`ModelInfo`）。旧执行臂 `ExecRequest`/`ExecStream`/`ResponseBody`/`ExecResponse` 不迁（裁定 1）。
- `http/egress.rs`：`Failed`、`Prepared`、`prepare`、`deliver`（L3c 流核心 `Exchange`/`Replay`/`Cursor`/`Registry`）；`Protocol`、`Framing` 只有这些及 L3c/L4 的调用者，随 L3c。
- `inference/dispatch.rs`：`Socket`/`started`/`interrupt`（P0 `TurnCancel`）、`route`（L6b1/L6b2）、`run_routed_models`（L6b2）、`Trace::selected`（L2c）、`Trace::served_by_kimi`（P0）、`run`/`run_exchange`（L6b2）、`run_routed`（P0 `Executors`）、`run_loop`（L6b1/L6b2）、`Credits` 与 `Credits::fallback`（L6b1/L6b2）、`Target`（L6b1）、`attempt`（L6b1/L6b2）。只被这些条目调用的 `Call::socket_key`、`serve_exchange`、`traced`、`kimi_proof`、`upstream_headers`、`Served`、`attempt_request`、`Socket::session`/`cancel` 随 L3c；`Trace` 族与 `usage_client`/`request_client`/`track_usage`/`Tracked`、`route_path` 随 L3b（请求日志与 usage 记录）；`Peer`/`peer` 随使用它的处理函数（L8/L9/L10）；`Done`、`RunError`、`Fault::into_run_error`、`rewrite_model`/`MODEL_PATHS`/`rewrite_json`/`rewrite_body`/`rewrite_event`/`rewrite_lines`、`prompt_model`/`model_required`/`adjust_for_entry`、`Trace::routed_provider` 属旧执行臂，不迁。Chat Completions 的新路径是 `crate::flow`。
- `inference/dispatch/attempt.rs`：`Arms` 及其 `ck_exec::Executors` 实现、`run`、`Begun`、`old_arm`、`log_withheld`、`skip`（P0/L2c）；`Codec`、`Arm`、`settle_spawn`、`uncommitted_error`、`stopped`、`rebuild`、`withhold`（L3c `Exchange`/`Settled`）；`Arm::operation`、`Committed`、`abandoned` 随这些条目。新路径中对应的 `skip`/`failed`/`stored`/`ended`/`defective`/`producer_lost`/`uncommitted_error`/`stopped` 已在 `flow.rs`。
- `inference/dispatch/exchange.rs`：`select`（L6b2）、`Decoded`/`Decoded::new`（L3c）；`Decoded::codec`、`random_id` 随之。
- `inference/media.rs`：`Decoded`/`Decoded::new`（L3c）。
- `inference/openai.rs`：`responses`（L6b2/P0）、`compact`（P0）；`call`（旧 `Call` 构造）与 `ChatSse`/`chunk_has_finish_reason`（旧臂 `Writer`）不迁；`sanitize_error_text`/`sensitive_key`/`sanitize_node`/`redact`/`truncate` 随调用者 `responses`（L3c）与实时 websocket（L9）；`input_tokens` 处理函数随 Responses（L3c/L4）。
- `net/capabilities.rs`：`configured_routing`、`Configured`、`entry_models`、`compat_models`、`candidates`、`fallback_matches`、`configured`、`unlisted_codex`、`codex_oauth`、`resolve_model_info`、`set_flag`（L2c/L6a/L6b1）；`resolve_attempt`、`attr` 随之。
- `runtime/state.rs`（L3a 行段）：`Runtime` 结构体 92-131 的 `Executors`/`Registry`/`Session` 字段（P0/L6b2/L3c）、`new`/`with_cooldown_backend`（L2c/L2f/P0）、`streams`（L3c）、`set_cooldown_backend`（L2f）、`start_catalogs`（L6b2）、`suspension`（L6b1）、`registry`（L2c/L6a/L6b1）、`acquire`（L6b1/P0）、`lease_credential`（P0）、`finish_shutdown`（L2f）、`ready`（L6b1）、`standalone_admission`（L6b1）、`admission`（L6b1/P0）；`CodexRefreshes`/`shutdown_codex_refreshes`（L5r）、`usage_queue`（L3b 的 usage 记录接入）、`set_local_model`/`local_model`/`policy`/`publish_policy`/`Selection::provider_keys`/`unchanged`/`Admit`/`PatchError` 随上述条目或 L2f。
- `scheduling/classify.rs`：`is_count_endpoint_missing`（L6b1）。
- `scheduling/lcp.rs`：`Request::namespace`（L6b1）。
- `scheduling/provider_policy.rs`：`Providers::global`（L2c）、`excludes_direct` 的前缀剥离（L6b1）；其余见 A9。
- `scheduling/scheduler.rs`：`session_keys`、`quota_cooling`、`wait`、`cooling`、`last_error`、`retry_eligible`、`accept_probe_picked`、`reserve_probe`、`pick_unbound`、1346-1371（L6b1 `canonical_model`）；`records`/`restore` 冷却持久化 1730-1919（L2f）；`affinity`、`pick_legacy` 随之。新路径的选择与冷却在 ck-data-control/ck-quota。
- V18：`stream_usage.rs` 与 `stream_fixture/` 需要 `inference::streams::{Exchange, Owner, StreamId}` 与 `http::egress`（L3c）；`stream_redaction.rs` 等 V3。

### 新增或改变的行为 hunk（待消融）

| # | hunk | 消融后应失败的用例 |
| --- | --- | --- |
| H1 | X10：`openai_body` 经 `gojson`（HTML 转义） | `inference::errors::tests::openai_errors_html_escape_like_go` |
| H2 | `flow.rs` 路由前的 `check_route_only` | `slice_route::image_and_speech_only_models_are_refused_on_the_chat_route` |
| H3 | 回归检查（非新行为）：finalizer 结算后释放请求 ID 与流份额 | `cooker::tests::a_client_disconnect_releases_the_request_id_and_streams` |


消融记录（scratch 副本 `/var/tmp/L3-abl`，单独回退一处后运行，2026-11-20）：

| # | 回退 | 结果 |
| --- | --- | --- |
| H1 | `openai_body` 换回切片时期的 serde 实现 | `openai_errors_html_escape_like_go` 失败（`a <b> & c` 未转义）；基线 `errors` 其余 8 个用例仍过 |
| H2 | 删去 `flow.rs` 的 `check_route_only` 调用 | `image_and_speech_only_models_are_refused_on_the_chat_route` 失败（上游被调用并返回 200 流） |
| H3a | finalizer 中 `drop(attempt.request)` 改为 `std::mem::forget` | `a_client_disconnect_releases_the_request_id_and_streams` 失败：“1 request IDs live” |
| H3b | finalizer 中 `drop(streams)` 改为 `std::mem::forget` | 同一用例失败：“3 frames charged (before: 0)” |

### 完成的命令

`cargo test -p ck-data-control -p ck-quota -p ck-server -p cooker`；`cargo test -p cooker --test slice_chat --test slice_route --test quota_cli`；随本通道迁入的 V18 文件；全 workspace fmt/clippy/test 与 `tools/check-crate-deps.sh`。

2026-11-20 本 worker 实际运行（`CARGO_TARGET_DIR=/var/tmp/L3-target CARGO_BUILD_JOBS=2 TMPDIR=/dev/shm taskset -c 0-3`，均在 `timeout` 下）：

- `cargo fmt --all --check`：通过。
- `cargo test --workspace --locked`：734 通过、0 失败、6 忽略。
- `tools/check-crate-deps.sh`：`crate dependency directions hold`。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：失败，仅为 HANDOFF 第 2 步所列 10 个 dead-code 项。
- 消融 H1、H2、H3a、H3b：在 `/var/tmp/L3-abl` 中各单独回退，所记用例均失败（见上表）。

## 通道 L6：路由、目录与 ck-model-catalog（2026-11-20 起）

范围：迁移图 §4 L6 行（C2 C5 C8 V4 V21 N2 W4b、V10 的 `scheduling/registry.rs`、X6）与 §8“L1 开工核查”裁定（`thinking/` 整体移到 L6）。C2 `config/model_catalog.rs` 已由 L2 迁入 ck-config（`crates/ck-config/src/model_catalog.rs`），L6 只在使用处读取。

### 开工核查（证据）

1. **静态目录被执行器在请求时读取。** 基线 `ck_core::registry::pinned().lookup` / `lookup_model` / `registry::devin` 的调用方多在执行器里：`ck-exec/src/codex_request/headers.rs:38`、`claude/execute.rs:97,100,159`、`gemini_payload.rs:132`、`antigravity_request.rs:204`、`devin.rs:445`、`devin_models.rs:136-140`（`devin::global()`、`devin::Store`），以及 `ck-wire/src/codex_client.rs:736,758`、`thinking/mod.rs:201`。动态注册表直接组合静态层：`registry/dynamic.rs:591,631,683,694,805,1115,1183,1810`（`pinned().channel/lookup`、`devin::models()`），`ck-core/tests/devin_catalog_sigma.rs` 用 `devin::global().load` 加 `Registry::build` 检查准入。若 `models.json`/`devin.rs` 进 ck-model-catalog（迁移图 C5/N2 行），ck-provider 的执行器与动态注册表都要经注入调用它（`pinned()`、`devin::global()`、`Store`、`validate` 等整组 API）。
2. **AI-gateway 目录合成不是基线 Rust 行为。** 基线 Rust 的“目录”是 CLIProxyAPI 的 `models.json`、Devin 目录、Codex 客户端目录及其远程刷新（`ck-server/src/inference/model_updater.rs`）；`config/model_catalog.rs` 只有 `default-max-tokens`。AI-gateway（`8fa23434`）`services/routing/model-catalog` 是独立服务：成员由 CPA/AISIX/`static_models` 与 Lua 脚本决定，元数据来自打包的 models.dev / modelparams.dev 快照、`@self`、`@cpa-upstream` 的来源链（`docs/model-catalog.md` “Configuration reference”“Membership”），链逻辑来自 openai-api-pi-extension 的 `metadata-core`（`src/metadata-*.ts` 约 2.3k 行，另有 npm 数据包）。
3. **V4 的服务端文件依赖未合并的通道。** `model_router.rs` 需要 `Runtime`、`dispatch::Call/Failure`、`ClaudeExecutor`、`Executors`（裁判请求，`:555-747`）；`model_updater.rs` 需要 `antigravity_version::start`、`ClaudeExecutor`、devin `PROVIDER`；`codex_alpha.rs` 需要 `ck_translate::search`、codec、`dispatch`、`images`、`media`；`models.rs` 需要 `inference::claude`、`codex_models`（V6，L3 行）与 `model_router::listed`；`scheduling/registry.rs` 是 `impl Overlay` 于 `Runtime`（L3）。
4. **`thinking/` 依赖 L1 的 `signature::thinking_block_text`**（`thinking/mod.rs` 引用 `crate::signature`，基线 `signature/claude.rs:706`）与测试辅助 `go_calls`/`recorded_bytes`（L1 已在 ck-provider 加入，未合并）。
5. **完整 `dynamic.rs` 依赖 L2 后续里程碑**：`credentials::oauth_excluded`（基线 `config/credentials.rs:1417`，C1 由 L2 迁入）与 `Registry::build(cfg: &Config, ..)`、`execution_models(cfg_aliases, ..)`、`selection_model(cfg_aliases, ..)` 的签名，调用方在 `flow.rs`（L3）、`candidate.rs`、`tests/selection.rs`。

### 提议（待父代理裁定，见 contact_supervisor）

- **P1 放置**：基线 `registry.rs`（`ModelInfo`、`ThinkingSupport`、`Catalog`、`pinned`、刷新/校验、`Overlay`、`lookup_model`）、`registry/devin.rs`、`registry/dynamic.rs`、`models.json`、`devin_models.json` 整体进 **ck-provider::registry**（provider 信息层：每个 provider 的静态模型定义与能力，design §4 优先级中的“ck-provider 接口信息”），不做注入。**ck-model-catalog** 承担组合与展示：Codex 客户端目录（W4b，连同 `codex_client_models.json` 与 `CLIENT_MODELS_JSON`，基线只有 `codex_catalog` 与 `model_updater` 用它）、目录刷新逻辑（`model_updater` 的来源、抓取、校验与应用，调用 ck-provider 的 `refresh_catalog`/`devin` 加载）、`/v1/models` 各协议的列表投影（`models.rs` 的 `openai_list`/`grok_list`/`claude_list`/`gemini_entry`/`select_detail`）、读取用户 `model-catalog` 覆盖，以及 P2 定下的兜底来源。ck-server 保留 HTTP 处理函数、`model_router`（含 `aa.rs`，请求路径上的路由功能，字节启发式原样保留）、`codex_alpha` 与 `scheduling/registry.rs` 的 `Overlay` 实现。替代方案（迁移图原行）：`models.json`/`devin.rs` 进 ck-model-catalog，ck-provider 定义静态目录 trait 并由组装层安装，执行器与动态注册表经 trait 调用；ck-provider 中依赖真实目录数据的测试移到 ck-model-catalog 的集成测试。
- **P2 AI-gateway 合成的范围**（owner 级，若父代理认为需要则问 owner）：建议 ck-model-catalog 移植来源链解析（`metadata-core` 的链、glob 规则、`@id` 候选、合并补丁）与打包的 models.dev / modelparams.dev 快照，作为只填补已注册模型缺失字段（上下文、输出上限、模态、thinking）的兜底层；成员只来自注册表（不移植 Lua 成员脚本、CPA/AISIX 读取、`static_models` 造目标、`@cpa-upstream`），用户 `model-catalog` 覆盖最高。
- **P3 次序**：下列依赖未合并的部分作为 L6 的后续里程碑，在依赖合并后进行；`model_router` 的裁判请求、`model_updater` 的 Antigravity 版本与 Claude 部分、`codex_alpha` 若届时仍缺执行器/search，随带来它们的通道（L5/L7/L8/L4）或作为 L6 再后续。

### 父代理裁定（2026-11-20）

- P1 采用 (A)：`registry.rs`、`registry/devin.rs`、`registry/dynamic.rs` 与两份目录 JSON 整体进 ck-provider::registry（provider 信息层），不做注入；ck-model-catalog 负责组合与展示；ck-server 保留处理函数、`model_router`（字节启发式保留）、`codex_alpha`、`scheduling/registry.rs` 的 `Overlay` 实现。
- P2 不问 owner：按建议移植来源链解析与打包的 models.dev / modelparams.dev 快照，只填补已注册模型缺失的字段；成员只来自注册表（无 Lua、无 CPA/AISIX 读取、`static_models` 不造目标；我们的 provider 信息担任 `@cpa-upstream` 的角色）；用户覆盖最高。配置键沿用 AI-gateway / pi 扩展已有的名字与形状；缺省时与基线行为相同（兜底数据不改变 546ca49d 已返回的字段；若 `/v1/models` 有可见差异，记录并告知父代理）。快照在构建时打包，运行时不抓取；打包前核对并记录每个数据源的许可证（供 THIRD-PARTY-NOTICES），许可证禁止再分发则停止。新行为：先失败后通过的用例与消融。
- P3 次序按提议。
- 追加：基线 `payload`（`ck-wire/src/payload.rs`、`payload/baseline.rs`、`tests/payload.rs` 与 fixture `payload_go.json`）从 L1 移到 L6，排在 thinking 之后（`payload.rs:820` 调用 `thinking::parse_suffix`）；需要已在 master 的基线 Config、`TIMESTAMP_TAG`，以及 L1 合并后的 ck-provider `json`、`gostr`、`headers`。
- 由 P1 推出（L6 决定，按同一原则）：`codex_catalog.rs` 按角色拆成两处——**store**（`:26-181`：`Store`、`snapshot`、`load`、`validate`，连同 `codex_client.rs:32-34` 的 `CLIENT_MODELS_JSON` 与 `codex_client_models.json`）进 `ck_provider::registry::codex_client_models`（Go `internal/registry/codex_client_models.go`），因为请求整形读它（基线 `codex_client.rs:577` `codex_catalog::snapshot()`，随 L5 迁入 ck-provider）；**模板与构建器**（`:1-25`、`:182-` 结尾）进 ck-model-catalog `codex_catalog`。三个测试都留在 ck-model-catalog（共用同一份 Go fixture），`validation_matches_go` 经 `ck_provider::registry::codex_client_models::validate` 测 store。L5 迁入 `codex_client.rs` 时改用 `crate::registry::codex_client_models::{snapshot, CLIENT_MODELS_JSON}`，不再定义 `CLIENT_MODELS_JSON`。

### 清单

- [x] M0 小计划（本节）
- [x] M1 ck-provider::registry：`registry/mod.rs` = 基线 `registry.rs`（8 个测试）、`registry/devin.rs`（2 个测试）、`registry/{models,devin_models}.json`；现有精简 `registry.rs` 移为 `registry/dynamic.rs`（去掉其中重复的 `ThinkingSupport`，改用 `super::ThinkingSupport`；M3 换完整版），`registry_tests.rs` 移为 `registry/dynamic_tests.rs`；调用方只改导入路径（`flow.rs:54`、`candidate.rs:24`、`candidate_tests.rs:161`、`tests/selection.rs:13,758`）。`cargo test -p ck-provider --lib registry`：16 passed。`devin_catalog_sigma` 随 M3（需要完整 `Registry::build(&Config, ..)`）
- [x] M2 新建 ck-model-catalog（`ck-provider`、`serde_json`；dev `flate2 = "1"`，锁定 1.1.11 与基线同）：`codex_catalog.rs` 构建器 + `codex_catalog_tests.rs`（3 个测试）+ fixture `codex_catalog_go.json.gz` + `tests/reference/codex_catalog/`（Go 录制程序与 README）；ck-provider `registry/codex_client_models.rs`（store）；ck-provider `lib.rs` 中 `gostr`、`json` 改为 `pub`（与 L1 的同一改动一致）。构建器用到的 `GoValue::into_array`、`marshal_no_html` 由 L1 的 `json.rs` 补齐：在叠加 L1 `json.rs` 的草稿副本（`/var/tmp/L6-scratch`）中 `cargo test -p ck-model-catalog` 3 passed；本通道须在 L1 之后合并。`tools/check-crate-deps.sh`：ck-model-catalog 不依赖 ck-server/ck-translate/ck-utils/cooker；除 ck-server、cooker 外任何 crate 不依赖 ck-model-catalog
- [ ] M3 完整 `dynamic.rs`（X6，全部 13 个测试）替换精简版；改 `flow.rs`、`candidate.rs`、`tests/selection.rs` 的调用签名 —— 依赖 L2 的 credentials 后续（`oauth_excluded`）与 L3 合并
- [x] M4 `thinking/`（基线 `ck-wire/src/thinking/` 9 个文件）进 `ck-provider/src/thinking/`，`lib.rs` 加 `pub mod thinking;`；`ck_core::registry::{ModelInfo, ThinkingSupport, lookup_model}` 改指 `crate::registry`；fixture `go_thinking_matrix.jsonl.gz`、`thinking_level_snap.json` 进 `ck-provider/tests/fixtures/`；Kimi 向量 `tests/device_fixtures/kimi/vectors.json` 已在树中（与基线逐字节相同），`tests.rs:389` 的路径改为 `../../tests/device_fixtures/kimi/vectors.json`。`cargo test -p ck-provider --lib thinking`：12 passed（基线 9 + 3 alloc）
- [x] M4b payload：`ck-provider/src/payload.rs`、`src/payload/baseline.rs`、`tests/payload.rs`、`tests/fixtures/payload_go.json`；`lib.rs` 加 `pub mod payload;`；ck-provider 新增依赖 `serde_yaml_ng.workspace = true`（版本同基线 lock）；`ck_core::config::{Config, TIMESTAMP_TAG}` → `ck_config::{Config, TIMESTAMP_TAG}`，`ck_wire::{headers, payload}` → `ck_provider::{headers, payload}`，两处文档注释 `ck_wire::json` → `crate::json`。`--test payload` 4 passed，`--lib payload::baseline` 3 passed
- [x] M4c（父代理追加，供 L2c 的 `openapi_models`）：`registry/dynamic.rs` 加入基线 `for_each_model_name`（`dynamic.rs:1124-1144@546ca49d`，原样）；基线无直接测试，由 L2c 的调用方测试覆盖
- [ ] M5 ck-server：`scheduling/registry.rs`（`Overlay` 与 3 个测试）、`models.rs`（列表投影进 ck-model-catalog，处理函数留 ck-server）、`model_updater`（来源与应用进 ck-model-catalog，生命周期与处理函数留 ck-server）、`model_router` + `aa.rs`、`codex_alpha` —— 依赖 L3 合并，执行器部分依赖 L5/L7/L8/L4
- [ ] M6 V21 集成测试 `catalog_sources`、`model_updater`、`codex_models`、`codex_alpha`：不依赖执行器的部分在 L6 迁入，其余按 §8 规则随带来执行器的通道
- [ ] M7 P2 的目录兜底层（由新的 worker 按下文“M7 子计划”进行）：先失败后通过的用例（用户配置 > provider > 目录、未知与 0/false 区分、目录不创造可用目标）与逐 hunk 消融
- [ ] M8 收尾：fmt、clippy `-D warnings`、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`

### M7 子计划（目录兜底层，全部为新行为）

来源（只读）：
- `~/Code/ai/openai-api-pi-extension`（`efd65ed`）：`src/model-metadata.ts`（1,621 行：链条目解析 `parseChainEntry`、`querySegment`/`idCandidates`、`CREATOR_ALIAS_GROUPS`、`mergePatch`、`fieldIsValid`/`fieldIsMissing`/`normalizeFields`、`compileCatalog`、`resolveChainFields`、`makeResolver`、`DEFAULT_CHAIN = [models.dev/@creator/api_key, modelparams.dev/@creator/api_key, @self]`）、`metadata-config.ts`（配置解析与字段路径错误）、`metadata-glob.ts`（`matchRules`、`selectModels`，minimatch 语义）、`metadata-tables.ts` + `metadata-packages.ts`（`buildSourceTables`：两份 npm 数据包到 SourceTables 的转换）、`metadata-core.ts`（`neededSites`、`effectiveChainFor`）；测试 `tests/model-metadata.test.ts`、`metadata-core.test.ts`、`metadata-packages.test.ts`、`metadata-replay.test.ts`。
- AI-gateway `8fa23434` `services/routing/model-catalog`：`src/build.ts`（prepare/project）、`src/postprocess.ts`、`src/project.ts`、`src/config.ts`、`scripts/build-tables.mjs`；`docs/model-catalog.md`“Configuration reference”；fixture `tests/fixtures/membership-golden.json`（只取元数据部分，成员规则不移植）。
- 数据：`@opencode-ai/models` **0.0.117**（AI-gateway 的精确版本，`dist/snapshot.js`）与 `modelparams` **0.0.72**（`dist/index.js`），两者 `package.json` 均为 `"license": "MIT"`，包内有 LICENSE（pi 扩展 node_modules 中为 0.0.113/0.0.72 可作核对）。打包前把两份 LICENSE 原文与版本记入本节，供 THIRD-PARTY-NOTICES；若取包需要 npm registry 而不是本地已有副本，先问父代理（brief 只许 crates.io）。

做法：
1. 构建期数据：在 ck-model-catalog 放一份由 `buildSourceTables` 等价逻辑生成的 SourceTables JSON（或其 Rust 端转换器在 `build.rs` 中读入打包数据），运行时不抓取；记录生成命令、两包版本与 `modelsDevGeneratedAt`。体积：models.dev `dist` 约 1.1 MB、modelparams 约 0.45 MB，压缩后嵌入，首次使用时解码；不常驻原始表（扩展用短命 Worker 达到同样目的，`metadata-core.ts` `runCompileWorker` 注释）。
2. 来源链解析移植为 Rust：链条目、`@id` 候选、`@creator` 经 models.dev 命名空间映射、`@default` 展开、按规则分层的链、`overrides` 合并补丁（RFC 7396）、字段校验与“缺失”判定。`@self` 由 ck-provider 的注册信息（`Spec`/`ModelInfo`）充当；`@cpa-upstream` 不移植（我们的 provider 信息就是上游行）。
3. 配置键：沿用扩展/AI-gateway 的形状，放在 ck-config 的新段（例如 `model-catalog-metadata:` 或扩展的 `metadata:`，名字在子计划实施前与父代理确认，因为 ck-config 属 L2）：`chain`、`models[]: {match, chain?, overrides?}`、`sync_max_context_window`。缺省（键不存在）时不加载数据、不改变任何输出，与 546ca49d 相同；`model-catalog`（`default-max-tokens`）保持原义。
4. 优先级与边界（design §4、§3）：用户配置（`models[]` 的 `overrides`、凭据 `models[]`、`model-catalog`）> ck-provider 信息（注册表 `Spec`、静态目录、上游列表）> 兜底来源；兜底只填补已注册模型的缺失字段（上下文、输出上限、模态、thinking），已有字段（含显式 0/false）不覆盖；不新增成员、不使未注册的模型可路由、不影响准入。输出位置：`/v1/models` 各协议投影与 Codex 客户端目录（M5 之后接入），以及需要这些字段的请求期读取（若有，先与父代理确认）。
5. 先失败后通过的用例（至少）：未知与显式 0/false 区分；用户覆盖 > provider > 兜底；兜底不创造成员/目标；缺省配置下 `/v1/models` 与基线逐字节相同；`@creator`/`@id` 候选与日期/大小写变体；规则分层与 `@default`；合并补丁中 `null` 删除；数据包缺失或损坏时降级而不失败启动（与扩展 `degraded` 相同）。移植扩展测试中适用的向量。
6. 逐 hunk 消融并记表；风险 Medium（不涉及金钱与凭据），但输出影响客户端可见目录，独立审查一次。

### 与基线不同的行为 hunk（需消融）

- P1 替代方案下的注入点（若采用）
- M7 的目录兜底层（全部为新行为）
- 其余为原样搬移；函数体改动逐条记于下文“函数体改动”

### 完成命令

- `cargo test -p ck-model-catalog`
- `cargo test -p ck-provider --lib registry`、`cargo test -p ck-provider --test devin_catalog_sigma`
- `cargo test -p ck-provider --lib thinking`
- `cargo test -p ck-server --test catalog_sources --test model_updater --test codex_models --test codex_alpha`（依赖执行器的用例按 §8 随相应通道）
- `cargo test --workspace --locked`、fmt、clippy、`tools/check-crate-deps.sh`

### 函数体改动（L6a）

| 位置 | 改动 | 原因 |
| --- | --- | --- |
| `registry/mod.rs:19` | `include_str!("registry/models.json")` → `include_str!("models.json")` | 文件从 `registry.rs` 移为 `registry/mod.rs`，相对路径变化 |
| `registry/dynamic.rs` | 删除精简版自带的 `ThinkingSupport`，改 `use super::ThinkingSupport` | 基线中 `ThinkingSupport` 在 `registry.rs`，避免两份类型 |
| `registry/dynamic_tests.rs:47` | fixture 路径多一级 `../` | 文件下移一级目录 |
| `registry/codex_client_models.rs` | `crate::codex_client::CLIENT_MODELS_JSON` → 本模块的 `CLIENT_MODELS_JSON` | store 与常量放在一起（父代理裁定 P1 推出的拆分） |
| `ck-model-catalog/src/codex_catalog.rs` | 导入改为 `ck_provider::{registry::ThinkingSupport, registry::codex_client_models::snapshot, gostr::GoStr, json::GoValue}`；去掉 store 段后不再用的 `RwLock` 导入 | 跨 crate 引用 |
| `ck-model-catalog/src/codex_catalog_tests.rs` | 导入 `ck_provider::registry::codex_client_models::{CLIENT_MODELS_JSON, validate}` | store 在 ck-provider |
| `thinking/*.rs` | `ck_core::registry::*` → `crate::registry::*`；`tests.rs` 中 Kimi 向量路径 | 跨 crate 引用 |
| `payload.rs`、`payload/baseline.rs`、`tests/payload.rs` | `ck_core::config` → `ck_config`，`ck_wire` → `ck_provider`；两处文档注释 | 跨 crate 引用 |
| `flow.rs:54`、`candidate.rs:24`、`candidate_tests.rs:161`、`tests/selection.rs:13,758` | 导入路径加 `dynamic` | 基线路径 `registry::dynamic::*` |

### 验证（L6a，ed93e89 之上的工作树）

- `cargo fmt --all --check`：通过
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：通过，无警告
- `cargo test --workspace --locked --offline`：829 passed，0 failed，6 ignored（基线既有）
- 分项：`-p ck-provider --lib registry` 16 passed；`-p ck-model-catalog` 3 passed；`-p ck-provider --lib thinking` 12 passed；`-p ck-provider --test payload` 4 passed；`--lib payload::baseline` 3 passed
- `tools/check-crate-deps.sh`：通过。消融：草稿副本中给 ck-utils 加上对 ck-model-catalog 的依赖后，脚本报 `ck-utils depends on ck-model-catalog` 并失败
- 与基线行为不同的 hunk：本单元没有（均为搬移与路径改动），故无行为消融

### 仍阻塞（L6b1、L6b2、M7）

- M3/L6b1 完整 `dynamic.rs`（`auth_kind`、`account_info`、`Suspension`、完整 `canonical_model`、全局别名、`models_for` 全部分支）与 `devin_catalog_sigma`：需要 L2c 的 `credentials::oauth_excluded`，以及 L3 合并后改 `flow.rs`、`candidate.rs`、`tests/selection.rs` 的调用签名
- M5/M6、L6b2 服务端文件（`scheduling/registry.rs`、`models.rs`、`model_updater.rs`、`model_router.rs`、`aa.rs`、`codex_alpha.rs`）与 V21 集成测试：需要 L3 的 `Runtime`/`dispatch`；裁判请求、Antigravity 版本、Claude、devin 抓取需要 L5/L7/L8；`codex_alpha` 需要 L4 的 search
- M7：由新的 worker 按“M7 子计划”进行

## 通道 P1：ck-provider 整合第一阶段（2026-11-20 起）

计划（先于实现记录）：

1. 脚本复制：`/var/tmp/P1-work/p1_copy.py` 把其余应进 ck-provider 的 546ca49d 文件复制进 `crates/ck-provider/src`（带来源头），`fix_a.py`（依赖、gjson vendor、数据文件）、`fix_r3.py`（codec 路径、xlate 对偶文件、registry 路径）、`fix_r4.py`（剩余机械路径）、`copyx.py`（被 `#[path]` 引用的 xlate 文件）；`replay.sh` 可按顺序重放。不复制 `registry/dynamic.rs`（L6b1 负责）、tokenizer.rs、codex_tokens*.rs、tiktoken-rs。
2. 去掉本地 token 计数：删 8 处 `Counted::Local` 分支；无计数端点的目的地一律以 `pipeline::local_count_refused`（400 `LOCAL_COUNT`）拒绝；旧执行臂的计数路径同样拒绝，留待第二阶段随旧臂删除。
3. 接缝修复：ExecError/FailureScope 只留一份；在基线 types.rs/pipeline.rs 上重做 DataRef 接缝（Attempt 不带 Store，读者由调用方传入）；用基线 API 替换 `OpenAICompatExecutor::new` / `include_usage`；CompatEntry 用户改用基线 Config，删除 ck-config compat.rs 与临时访问器块（若不再使用）；ck-config 保留 `go_upper` 及测试。
4. 达标：`cargo build --workspace --all-targets --locked`、`cargo test --workspace --locked`、fmt、`tools/check-crate-deps.sh`、Cargo.lock 共享版本对齐基线；clippy 只允许未接线复制代码的 dead-code 警告（按文件计数）。
5. 消融：四个接缝修复各自单独回退必须让一个具名测试失败，表格记录在本节。

结果（合并 master/L6b1 之后的树，2026-11-20）：

- 复制：ck-provider 新增 250 个 `.rs` 文件（139,007 行，均带 `// Source: prep-cook/cooker 546ca49d ...` 头），196 个数据/夹具文件；其中 xlate 对偶翻译器 64 个文件 48,531 行；被覆盖的 master 部分副本 11 个（exec.rs、openai_compat*.rs、pipeline.rs、proxy.rs、types.rs、upstream.rs、xai_url.rs 等，原件存于 /var/tmp/P1-work/master-partials/）。脚本：`/var/tmp/P1-work/replay.sh`（p1_copy、fix_r3、fix_r4、headers、copy_tests、testmods、fixtures、tests_fix）。
- 达标：`cargo build --workspace --all-targets --locked` 通过；`cargo test --workspace --locked` 50 个测试二进制 1463 通过、0 失败、7 忽略（slice_route 40、slice_chat 28、quota 25、quota_cli 7、selection 31、exec_openai_compat 8、pipeline 18）；`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过（dead-code 警告 0）；`tools/check-crate-deps.sh` 通过；Cargo.lock 非 ck 包版本均为 546ca49d 版本的子集（brotli 9.0.0、brotli-decompressor 6.0.1、zerocopy/zerocopy-derive 0.8.59 已 `--precise` 对齐）。

接缝修复与证据：

1. ExecError/FailureScope：只保留基线位置 `ck_provider::exec`（ck-core exec.rs 的副本）；删除 `ck_provider::error`（与 exec.rs 尾部逐字相同）；12 个文件改路径（classify、candidate、xai_url_tests、ck-server flow/dispatch/errors、selection 及 ck-provider 集成测试）。ck-server 失败分类代码未改。
2. DataRef 接缝：基线 types.rs 的 `Attempt` 去掉 `store`；`Streams` 带 `published: Reader`；新增 `ResponseReaders{producer, ingress}`，`pipeline::start/start_turn`、`Executors::start/start_turn` 接收调用方解析好的读者；openai_compat_exec、kimi_exec、antigravity_exec 用 `chat::response::Ingress::reading`；vertex `with_model` 不再复制 store。
3. 辅助函数换成基线 API：`OpenAICompatExecutor::new(client)` → 基线 `Default`（按凭据代理选客户端）/测试用 `with_client`；`include_usage` 按基线放回 ck-server（546ca49d `inference/streams/protocol.rs:247-259` 的副本放进 flow.rs），其断言随函数移到 `flow_tests::include_usage_reads_the_client_opt_in`。ck-server 用基线 `Attempt{cfg, headers, resolved_model: None}` 和 `Request::owned(fenced, Client{…})`（route `/v1/chat/completions`；session 为 LCP 选中时的 `bound_session_identity`，否则解析出的 session；derived_session；`UsageSink::default()`；original 为解码后的请求体）。超时改由 `attempt.cfg.upstream_timeouts()` 取（默认值与原 `UpstreamTimeouts::default()` 相同）。
4. CompatEntry → 基线 Config：`Rules::new(routing, &Config)`，`compat_cooling` 换成 546ca49d scheduler.rs:744-770 的副本（读 `cfg.document`）；cooker `config_warnings` 从 document 读 openai-compatibility 条目名（保持 master 现有范围：仅有 base-url 的兼容条目）；删除 ck-config compat.rs、`compat` 字段、`compat_entries()`/`ck_config::compat_entries`；临时访问器块其余（access/server/routing/load_balancers/quota_directory）仍有调用方，保留。随 compat 视图删除的 ck-config 测试 5 个：every_target_is_served_and_none_is_required、an_entry_without_a_base_url_is_ignored、every_entry_key_and_model_parses、yaml_1_1_bools_and_float_ints_read_as_before、names_are_trimmed_and_an_unset_alias_stays_empty；`the_example_config_parses_into_the_runtime_view` 改读 document。ck-config 保留 `go_upper` 及其测试断言。

消融（每项单独回退后运行，结果 /var/tmp/P1-work/abl/*.log；树已复原）：

| 接缝修复 | 回退内容 | 失败的具名测试目标 | 失败方式 |
|---|---|---|---|
| ExecError 合并 | 恢复 `ck_provider::error` 并让 master 用户改回它 | cooker `--test slice_chat` | 编译失败：ck-server lib E0308 mismatched types（两个 ExecError） |
| DataRef 接缝 | `Attempt` 加回 `store`，`Streams` 去掉 `published` | ck-provider `--test pipeline` | 编译失败：E0609/E0560 `published`、E0063 missing `store` |
| 辅助函数替换 | ck-server 改回 `OpenAICompatExecutor::new(default_client())` 与 `openai_compat_exec::include_usage` | cooker `--test slice_chat` | 编译失败：E0425、E0599（基线 API 无这两个辅助函数） |
| CompatEntry 切换 | 恢复 compat.rs 与 `Rules::new(&[CompatEntry])` | ck-server `--test selection` | 编译失败：ck-server lib E0308 |

四项都是类型层面的接缝，回退只会在编译期失败；没有行为层面的消融（一个保留旧 API、编译通过的包装与新代码行为相同）。

本地 token 计数移除（owner 决定）：8 处 `Counted::Local` 分支删除；无计数端点的目的地返回 `pipeline::local_count_refused()`（400 `LOCAL_COUNT`）；旧执行臂计数路径（codex.rs、meta.rs、xai.rs、openai_compat.rs、claude.rs）同样拒绝；`tokens::count`、`xai::count_input_tokens`、`openai_compat_payload::count_chat_tokens`、`openai_compat_exec::count` 及其辅助函数删除；`gemini_stream::ClaudeInputTokens` 不再估算（E1：message_start 用上游早期计数，否则 0）；`Request::upstream_count()` 删除（没有本地计数后不再起作用，基线 ck-server 迁移时去掉对它的调用）。日志 /var/tmp/P1-work/tok.log。

测试期望变更（规则：owner 移除 tokenizer / E1；逐项见 /var/tmp/P1-work/count.tsv、e1.tsv）：

- 计数改为期望 `local_count_refused`：claude `custom_origin_counts_locally_without_sending_credentials` → `custom_origin_count_is_refused_without_sending_credentials`（仍断言不连上游）；claude 场景运行器的本地计数场景（tool_search_scenarios_match_go、v8_0_35_payload_barrier_scenarios_match_go）；claude go_exec 回放：Go 没发上游请求的 count_tokens 调用，当 Rust 拒绝时期望拒绝（m1_0086 16 次调用、v8_0_27 1 次）；codex/openai_compat `count_tokens_sees_the_payload_rules` → `count_tokens_is_refused_with_or_without_payload_rules`；xai_go.json count_tokens_responses/claude/chat，openai_compat_go.json count_tokens_default_encoding/gpt4o_encoding/empty/numeric_parts，vertex_go_v8.0.35.json oa_sa_count，meta count-tokens.json：输出由计数改为 400 错误。删除：claude `count_defaults_read_the_original_request`（只比较本地计数数值）；tokens.rs 两个 tokenizer 测试；openai_compat_cases 的 `token_counts` 循环。
- E1 message_start：gemini `claude_input_tokens_match_go` → `claude_input_tokens_keep_the_upstream_count`（期望块原样通过）；以下 fixture 场景 message_start `input_tokens` 由 Go 估算值改为 0（上游早期计数不为 0 的场景 claude_stream_gemini_model、stream_client_drop_after_terminal_claude 保持原值）：

| fixture | 场景 | 原期望 | 新期望 |
|---|---|---|---|
| antigravity_v8_0_27_go.json | stream_backend_error_claude | 3 | 0 |
| antigravity_v8_0_27_go.json | stream_backend_error_quota | 3 | 0 |
| antigravity_v8_0_27_go.json | stream_split_payload_claude | 3 | 0 |
| antigravity_v8_0_27_go.json | caqs_turn1_stream | 3 | 0 |
| aistudio_go.json | stream_claude_bare | 3 | 0 |
| aistudio_go_v8.0.35.json | stream_claude_bare | 3 | 0 |
| aistudio_go_v8.0.35.json | stream_claude_malformed | 3 | 0 |
| aistudio_go_v8.0.35.json | stream_claude_malformed_then_relay_error | 3 | 0 |
| codex_go.json | apikey_claude_compat_from_config | 13 | 0 |
| codex_go.json | apikey_claude_not_compat | 13 | 0 |
| gemini_go.json | models/gemini-2.5-flash | 7 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 4 | 0 |
| gemini_go.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 58 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 58 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 12 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 12 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 58 | 0 |
| gemini_go.json | models/gemini-3-pro-preview | 8 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| gemini_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| claude-stream.json | claude-stream | 74 | 0 |
| vertex_go.json | models/gemini-2.5-flash | 4 | 0 |
| vertex_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| vertex_go_v8.0.35.json | oa_sa_claude_stream | 3 | 0 |
| vertex_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| vertex_go_v8.0.35.json | sa_claude_stream_eof_without_finish | 3 | 0 |
| vertex_go_v8.0.35.json | models/gemini-2.5-flash | 3 | 0 |
| xai_go.json | claude_stream_message_start_tokens | 8 | 0 |
| xai_go.json | reasoning_to_claude_stream | 3 | 0 |
| xai_go.json | replay_claude_turn1 | 3 | 0 |
| antigravity_go.json | claude_stream_claude_model | 6 | 0 |
| antigravity_go.json | replay_claude_turn1 | 40 | 0 |
| antigravity_go.json | go_stream_claude_read_error | 3 | 0 |
| claude-stream-input-estimate.json | claude-stream-input-estimate | 13 | 0 |
| openai_compat_go.json | claude_stream_message_start_input_tokens | 13 | 0 |
| openai_compat_go_v8.0.35.json | claude_eof_without_finish_reason | 3 | 0 |
| openai_compat_go_v8.0.35.json | claude_eof_after_finish_reason | 3 | 0 |
| openai_compat_go_v8.0.35.json | claude_eof_blank_finish_reasons | 3 | 0 |
| openai_compat_go_v8.0.35.json | claude_eof_second_choice_finishes | 3 | 0 |
| openai_compat_go_v8.0.35.json | claude_done_without_finish_reason | 3 | 0 |

- 测试隔离：xlate `web_search_request_matches_go` 最后一个断言的模型 gemini-3-flash → gemini-0-unlisted（合并为一个测试二进制后共享 antigravity_tests 安装的 registry overlay）。

其他记录（正文改动）：registry/dynamic.rs 用 master（L6b1）全文件；antigravity_models_tests 三个依赖完整 dynamic.rs 的测试在合并后恢复；ck-provider `go_url.rs` 删除（与 ck_config::go_url 同源，后者是完整副本）；`xlate/boundary.rs` 删除（与 `crate::boundary` 同源）；ck-wire 内联 `alloc_count` 换成 ck-exec `alloc_count.rs`（超集，加 `bytes` 别名，一个 crate 只能有一个全局分配器）；ck-wire `codex_client_tests.rs` 改名 `wire_codex_client_tests.rs`（与 ck-exec 的同名测试文件冲突）；`xlate/history_tests.rs` 删除（单元 L9，不归 ck-provider）；`wire_codex_client.rs` 用 `registry::codex_client_models::snapshot()`；ck-provider dev-dependencies 加 tokio-btls 0.5.6、http2 =0.5.20、axum ws。

第二阶段（旧执行臂与直接对偶翻译器，将删除）：带旧臂片段的文件按 provider：aistudio 1（aistudio.rs）；antigravity 1（antigravity_compaction.rs）；claude 6（claude.rs、claude/execute.rs、replay.rs、settings.rs、stream.rs、tool_search.rs）；codex 10（codex.rs、codex_capture.rs、codex_client.rs、codex_replay.rs、codex_request.rs、codex_response.rs、codex_response/processor.rs、codex_response/transport.rs、codex_shape.rs、codex_sse.rs）；devin 5（devin.rs、devin_models.rs、devin_payload.rs、devin_request.rs、devin_wire.rs）；exec.rs；gemini 2（gemini.rs、gemini_payload.rs）；kimi 9（kimi.rs、kimi/chat.rs、kimi/policy.rs、kimi/responses.rs、kimi/transport.rs、kimi_http.rs、kimi_http/capture.rs、kimi_http/usage.rs、kimi_replay.rs）；meta 3（meta.rs、meta_request.rs、meta_response.rs）；openai_compat 5（openai_compat.rs、openai_compat_chat.rs、openai_compat_http.rs、openai_compat_payload.rs、openai_compat_stream.rs）；replay.rs；translate.rs；vertex.rs；wsrelay.rs；xai 5（xai.rs、xai_replay.rs、xai_request.rs、xai_response.rs、xai_shape.rs）。直接对偶翻译器：`crates/ck-provider/src/xlate/`（64 文件；Antigravity 留用的辅助函数按 owner 决定迁入其适配器）。上面改了期望的旧臂测试（各 go_reference_scenarios、claude go_unit、meta 录制、gemini_stream 状态）随旧臂一起处理。

## 通道 L6b1（`registry/dynamic.rs` 其余部分）

来源：`546ca49d` `crates/ck-core/src/registry/dynamic.rs`（2,199 行，含测试 1757-2199）。目标：`crates/ck-provider/src/registry/dynamic.rs`（取代切片期的 900 行精简版）。依据：`lane-schedule.md` §6.2 行 L6b1、迁移图 §8“L6 开工核查”、“通道 L6”的 M3、“通道 L2c”留下的 4 个测试。

### 清单

- [x] M1 整文件迁入：基线 `dynamic.rs` 原样（含 13 个测试中的 12 个，见下），带来源头。替换的精简版内容全部由基线文件取代；切片期 `registry/dynamic_tests.rs`（6 个按切片签名改写的基线测试）删除，由基线原测试取代。
- [x] M2 调用方按基线签名调整（ck-provider 内）：`candidate::admission` 与 `candidate::candidates` 增加 OAuth 别名表参数（与基线 `runtime/state.rs:1600-1621` 的 `admission(registry, aliases, ..)` 一致）；`candidate_tests.rs` 一处。
- [x] M3 ck-provider 外的调用方（列给父代理）：
  - `crates/ck-server/src/runtime/state.rs:46`：`Registry::build(config, &credentials)`（基线读 `&Config`）。
  - `crates/ck-server/src/flow.rs`：每个请求按配置算一次 `registry::global_aliases(config)`（基线 `inference/dispatch.rs:931`），传给 `candidate::candidates`，并放进 `Run.aliases` 供 `execution_models`/`selection_model` 使用；加 `use std::collections::HashMap`。
  - `crates/ck-server/tests/selection.rs`：`World` 持有 `aliases`，`Registry::build(&cfg, ..)`；移植的 scheduler 用例（无配置）以空表调用 `selection_model`（同基线 `runtime/state.rs:1559` 的 `HashMap::new()` 用法）。
- [x] M4 L2c 留下的 4 个基线测试迁入 `credentials_tests.rs`：`config_models_reach_the_registry_like_go`、`vertex_openapi_models_follow_go`、`vertex_config_models_follow_go`、`scalar_model_names_keep_their_yaml_text`；fixture `vertex_openapi_models_go.json`、`vertex_models_go.json`、`scalar_model_names_go.json` 与其 Go 录制程序 `tests/reference/{vertex_openapi_models,vertex_models,scalar_model_names}/` 从 `ck-core/tests` 移入 ck-provider；`crate::config::config_value` → `ck_config::config_value`，fixture 路径少一级。L2 暂存的 `scalar_settings_keep_their_yaml_text` 后半段（registry 部分）迁入为 `scalar_settings_keep_their_yaml_text_in_the_registry`（fixture 读 ck-config 的同一份 `scalar_settings_go.json`；ck-config 不依赖任何 workspace crate，故不放回原测试）。
- [x] M5 `ck-core/tests/devin_catalog_sigma.rs` → `crates/ck-provider/tests/devin_catalog_sigma.rs`（只改路径）。
- [x] M6 基线 `ck-server/src/scheduling/registry.rs` 的测试模块（`auth_kind_matches_go`、`available_by_provider_matches_go`、`availability_matches_go_projections`）移到 `registry/availability_tests.rs`：它们直接测本注册表（`auth_kind`、按 provider 列出、挂起列出规则），放在被测代码旁；L6b2 的 `Overlay` 适配器文件不再带测试。`server_go_v8.0.35.json` 只此处使用，移入 ck-provider；`server_go.json` 用 ck-server 已有的同一份（与基线逐字节相同）。
- [x] M7 消融与完成检查（下文）。

### 与切片期副本的重叠（基线文件为准）

- 删除：精简版 `dynamic.rs` 的全部实现；`registry/dynamic_tests.rs`；基线测试里的 `wildcard_matches_go`（同一测试已随 `wildcard` 在 `ck-config/src/wildcard.rs`）。
- 保留单一定义并重导出：`canonical_model` 在 `ck_quota::upstream`（ck-quota 的上游状态以它为键，且 ck-quota 不依赖任何 workspace crate），`wildcard` 在 `ck_config::wildcard`（ck-config 读 `responses.native-continuation-exclude` 时用）。两者函数体与基线逐字节相同（`diff` 核对）；`dynamic.rs` 以 `pub use` 提供基线路径 `registry::dynamic::{canonical_model, wildcard}`，不是第二份实现。
- 未动：ck-data-control 的 `select`/`balance`、ck-quota 的档内策略、`candidate::route_match`（切片 2 由基线 `runtime/state.rs` 选择构造改来，不与 `dynamic.rs` 重叠）。`classify.rs` 的私有 `strip_prefix` 是基线 `scheduling/classify.rs:460` 的另一个函数。

### 函数体改动

| 位置 | 改动 | 原因 |
| --- | --- | --- |
| `dynamic.rs` 导入 | `crate::config::Config` → `ck_config::Config`；`crate::config::credentials::*` → `crate::credentials::*`（4 处）；文档注释 `ck_core::registry::pinned()` → `crate::registry::pinned()` | 跨 crate 路径 |
| `dynamic.rs` `canonical_model`、`wildcard` | 定义改为 `pub use` 重导出 | 单一定义（见上） |
| `candidate.rs` `admission`、`candidates` | 增加 `aliases` 参数并传给 `selection_model` | 基线签名 |

除上表外 `dynamic.rs` 与基线逐行相同（`diff <(tail -n +4 …) 基线` 只差上述行与 rustfmt 对导入的排序）。

### 相对 master 的行为变化（与基线一致）

注册表现在按基线注册全部 provider 的静态渠道、排除、OAuth 别名与 fork、前缀副本、Codex/xAI 内置模型与 web search 提示；`force-model-prefix` 由 `Registry::build` 从配置读取；执行与选择使用当次请求配置的 OAuth 别名表。OpenAI-compatible 路径的端到端用例（`slice_route` 39、`slice_chat`）全部通过，行为未变。

### 消融（每次只改一处，脚本 `/var/tmp/L6b1-work/ablate.py`，副本 `/var/tmp/L6b1-abl`）

| # | 改动 | 失败的测试 |
| --- | --- | --- |
| A1（L2c） | `oauth_excluded` 不做 `normalize_excluded` | `scalar_model_names_keep_their_yaml_text` |
| A3（L2c） | `oauth_aliases` 保留与名字相同的别名 | 无：注册表的 `sanitize_aliases` 同样丢弃该项（`!e.name.go_eq_fold(&e.alias)`），输出不变 |
| A4（L2c） | `go_alias_entries` 跳过非对象元素而保留整表 | 无：`vertex_openapi_models_follow_go` 的 `bad_models_array` 是 `name` 类型错误（走字段检查分支），fixture 没有非对象元素的用例 |
| A9（L2c） | `openapi_models` 去重区分大小写 | `vertex_openapi_models_follow_go` |
| S1 | `listable` 去掉“只因额度冷却仍列出” | `availability_matches_go_projections`、`available_by_provider_matches_go` |
| S2 | 额度挂起按其他原因计 | 同上两项 |
| S3 | 其他原因上的 `quota_exceeded` 被忽略 | 无：等价变异——`expired` 与 `quota_and_other` 同增 1，`effective` 不变，第二子句因 `other > 0` 恒假 |
| C1 | `canonical_model` 保留 thinking 后缀 | `vertex_openapi_models_follow_go`、ck-quota `canonical_model_drops_only_a_terminal_thinking_suffix`、`cooldown_deadlines_floor_backoff_and_sibling_success`、`rotation_tracks_previous_identity_and_provider_model_keys` |
| C2 | `canonical_model` 不修剪基名 | ck-quota `canonical_model_drops_only_a_terminal_thinking_suffix` |
| L1 | fork 不再保留原模型 | `vertex_openapi_models_follow_go`、`exclusions_aliases_forks_and_prefixes_follow_go` |
| L2 | `apply_aliases` 暴露与模型同名的别名 | 无：同 A3，`sanitize_aliases` 先丢弃 |
| L3 | 别名副本不带 `metadata_model_id` | `vertex_openapi_models_follow_go` |
| L4 | `sanitize_aliases` 保留与名字相同的别名 | 无：`apply_aliases` 的同名检查（L2）兜住 |
| L2+L4 | 两处同名检查同时去掉 | 无：只在别名与模型名大小写不同的情况下改变暴露的拼写，基线 fixture 与测试没有这种用例（覆盖缺口，代码与基线相同，未自造期望值） |
| L5 | `sanitize_aliases` 保留重复别名 | `scalar_model_names_keep_their_yaml_text` |
| E1 | OAuth 凭据忽略别名表 | `vertex_openapi_models_follow_go`、`exclusions_aliases_forks_and_prefixes_follow_go`、`oauth_aliases_fold_per_credential_and_key_globally` |
| E2 | compat 池不再优先 | `api_key_aliases_use_lowercase_keys_before_fold`、`compat_pools_rotate_through_every_name` |
| E3 | 跳过 API key 的小写键表 | `api_key_aliases_use_lowercase_keys_before_fold` |
| E4 | 未匹配的 API key 模型不修剪 | `vertex_config_models_follow_go` |
| F1 | `flow.rs` 执行时用空别名表（调用方接缝） | 无（全 workspace）：只有 OpenAI-compatible 执行器，OAuth 别名表只作用于 OAuth 凭据；该接缝的端到端用例随带来 OAuth 执行器的单元（L5）。单元层由 E1 覆盖 |

L2c 未捕获的 6 项中，A1、A9 现在被捕获；A3、A4 见上表理由；A5（`auth_index` 存储与 resources 测试，L2f）与 A11（Codex 测试，L5）仍待相应单元。

### 完成命令与结果

- `cargo test -p ck-provider --lib -- registry credentials`、`--test devin_catalog_sigma`
- `cargo test -p ck-provider --lib -- registry credentials`：全部通过（dynamic 12、availability 3、credentials 14）；`--test devin_catalog_sigma` 1 passed
- `cargo test --workspace --locked --offline`：908 passed，0 failed，6 ignored（基线既有）；fmt、clippy `-D warnings` 无警告；`tools/check-crate-deps.sh` 通过；`git diff --check` 干净

## 通道 L2f（存储编排、凭据存储与配置发布）

风险：High（凭据存储、配置持久化）。worktree `/var/tmp/cnx-L2f`（lane-L2f，基于 master `eac6df3`）。范围：lane-schedule §6.2 行 L2f，迁移图 §8 的 state.rs 拆分、Runtime、配置存储放置与合并次序各行；接手“通道 L2”的 M2/M4b/M5/M6 与“通道 L2c”的消融 A5。

### 开工核查

- 基线来源（546ca49d）：`ck-server/src/store/{config_store.rs, config_store/{commit,history,notifications,state(:124-483),db(impl ConfigStore 部分),published(impl ConfigStore 部分)}.rs, credential_store.rs, cooldown_store.rs}`，测试 `config_store/tests.rs`、`config_store/tests/{database,encoding,operation_resources,ordered}.rs`、`credential_store.rs` 内测试、`cooldown_store.rs` 内测试；`runtime/state.rs` 的 L2f 行段 31-91、305-479、1695-3694、4136-4204 与测试段 4287-4375、4598-5254、5491-5553、5582-6065；`management/api/oauth.rs` 的 `LoginRejected`、`login_render_error`、`LoginRenderer`、`HeldLogin`、`normalize_callback_provider`（`oauth_provider_key`）。
- 已在 master：ck-utils `config_db`（schema、State 编解码、Disk、install、publish_bootstrap）；ck-config `resources`、`config_diff`；ck-provider `credentials`（含 `AuthScan`、`scan_documents`）与完整 `Credential`；ck-quota `upstream::records`（冷却记录的数据部分）及 `Upstream::records/restore`。
- 基线 `CredentialStore` 持有 `policy` 与 `scheduler: Mutex<Scheduler>`；切片 2 已把旧 scheduler 拆为 ck-data-control 的 `Selector` 与 ck-quota 的 `Upstream`，见下“待裁定”。
- 基线 `install_config_and_policy` 的安装效果涉及未迁入单元：目录刷新（L6b2）、AI Studio relay（L7）、Antigravity 签名缓存（L7）；`Runtime` 当前的配置在 `DataControl` 中不可替换。

### 清单（完成 / 剩余）

- [x] M1 ck-utils `cooldown`：基线 `cooldown_store.rs` 的 `Record`/`Quota`/`LastError`（serde 与 Go 时间编码）、`Backend` trait、合并写入的 `Writer` 及其测试；ck-server 中 ck-quota 记录 ↔ ck-utils 记录的映射函数。
- [x] M2 ck-server::store::config_store 编排：`config_store.rs`、`commit.rs`、`history.rs`、`notifications.rs`、`state.rs`（Pending/Writer/登录持有/授权源）、`db.rs` 与 `published.rs` 中 `impl ConfigStore` 部分，持久化调用 `ck_utils::config_db`；`management::api` 只带 `LoginRejected`、`login_render_error`、`HeldLogin`、`oauth_provider_key`；`testing` 的存储辅助函数；测试 `config_store/tests.rs` 与 `tests/{database,encoding,operation_resources}.rs`（同时覆盖 ck-utils `config_db` 的 `open_in` 拆分与 `create_new` 改动）。
- [x] M3 `store/credential_store.rs`（`CredentialDb`、`CredentialCommand`、冷却 `Backend` 实现）及其测试。
- [ ] M4 `runtime/credential_store.rs`：基线 `CredentialStore` 的凭据集合、持久化、来源、注册、401 拒绝、活动统计与冷却持久化部分（见待裁定 D1）；`runtime/config_publication.rs`：`ConfigChange`/`ConfigChanges`/`ConfigFanout` 与发布、绑定、安装（见 D2）；Runtime 的字段与构造行；state.rs L2f 测试段中能在模块化 Runtime 上运行的用例；`ordered.rs` 中不需要 Management/Executors 的用例。
- [ ] M5 消融表、fmt、clippy、全 workspace 测试、依赖检查。

### 待裁定（已发父代理）

- D1 `CredentialStore` 不复制 `policy`、`scheduler` 字段，也不复制只包装 scheduler 的方法（`select*`、`suspension`、`blocked`、`retry_wait*`、`accept_probe`、`record*`、`cooldowns`）；需要它们的位置改调 `DataControl::selector()`（`reconcile`、`reset`、`clear_disabled`），冷却持久化读写 ck-quota `Upstream` 的记录。
- D2 配置发布需要可替换的配置视图：`DataControl` 加 `configure(Arc<Config>)`（重建键表、`selector.configure(routing)`），新 control-key 的 ref 若无额度记录仍按现有规则拒绝（403 `quota_not_initialized`），不隐式建额度；未迁单元的安装效果由各单元加入。

### 需要消融的行为 hunk

持久发布、陈旧写入拒绝、pending recovery、有序通知、秘密不进日志或错误、旧快照不复活被撤销凭据、`auth_index` 稳定（L2c A5）、配置恢复不恢复额度 JSON；以及与基线不同的改动（冷却记录映射、ck-utils 边界、D1/D2 的接缝）。

### 完成命令

- `cargo test -p ck-utils`
- `cargo test -p ck-server --lib store runtime`
- `cargo test --workspace --locked`
- `tools/check-crate-deps.sh`，fmt，clippy `-D warnings`

### 进度（2026-11-17，M1–M3 完成；M4、M5 未开始，见交接）

- 父代理裁定：D1、D2 均按提案 (a) 接受。D2 附加的额度路径要求（每条要有测试与消融）：换配置前已准入的请求保留其快照与 Admission 作用域到结束；被换掉的控制键的在途 usage 仍记回原控制记录（design §16）；新列出而无额度记录的 ref 拒绝 403 `quota_not_initialized`，不隐式建额度；配置恢复从不动额度 JSON。未迁单元的安装效果列给各单元。
- 依赖 P1：凭据文档锁用 `ck_provider::codex_siwc_bind::{lock_file, open_lock_file, try_lock, unlock}`（与基线一样；P1 把该文件带进 ck-provider）。父代理同意：本通道不带该文件，P1 合入 master 后由父代理把 master 合进 lane-L2f，再跑真实构建。本地构建用的临时垫片（只含锁函数）已在交回前删除，因此 **lane-L2f 当前不能编译**，缺的只有 `ck_provider::codex_siwc_bind`。

#### 落点

| 基线（546ca49d） | 新位置 |
|---|---|
| `store/cooldown_store.rs`（记录、Go 时间编码、`Backend`、`Writer`、2 个测试） | `ck-utils/src/cooldown.rs` |
| `store/mod.rs`、`store/config_store.rs`、`config_store/{commit,history,notifications}.rs` | `ck-server/src/store/` 同名文件 |
| `config_store/state.rs:124-483`（`Pending`、`Writer`、持有登录、授权源、`accept`） | `ck-server/src/store/config_store/state.rs` |
| `config_store/db.rs` 的 `impl ConfigStore`、`published.rs` 的 `impl ConfigStore` 与 `open`/`open_in` | `ck-server/src/store/config_store/{db,published}.rs` |
| `store/credential_store.rs`（含 12 个测试，Linux 上 11 个） | `ck-server/src/store/credential_store.rs` |
| `config_store/tests.rs`、`tests/{database,encoding,operation_resources}.rs` | 同名位置；`tests/ordered.rs` 需要 Runtime 与 Management，随 M4 |
| `management/api/oauth.rs` 的 `normalize_callback_provider`、`LoginRejected`、`login_render_error`、`LoginRenderer`、`HeldLogin`；`management/api.rs:37-39` 的重导出；`management/mod.rs` | `ck-server/src/management/{mod.rs,api.rs,api/oauth.rs}` |
| `testing.rs` 的存储辅助（`config_store`..`seed_database`、`publication_effects` 及其测试）、`testing/installation_effects.rs` | `ck-server/src/testing.rs`、`testing/installation_effects.rs` |
| `runtime/state.rs` 的 `sha256` | `ck-server/src/runtime/credential_store.rs`（M4 在此文件续写 CredentialStore） |

#### 正文改动

- `ck_utils::fs::private_file` 恢复可读（`read(true)`，保留 `create_new`）。L2 改成只写后，店方 `persist` 从 `install` 返回的句柄 `io::copy` 快照时得到 EBADF，43 个存储测试失败。这正是“`create_new` 改动待 store 测试覆盖”那一项：`create_new` 本身经测试无问题，去掉 `read` 是错误，已修。
- `ck_utils::config_db::open_workspace` 返回 `(Workspace, Connection)`，`Workspace` 不再含 `conn` 字段：店方要把连接交给 `ConfigStore::init`，再把整个 `Workspace` 交给 `Disk::new`，结构体里的连接移不出来。`open_in` 拆分的其余部分经测试与基线一致（74 个存储测试通过；消融 S5）。
- 冷却 `Writer` 及其方法改为 `pub`，`flush` 在 `testing` 特性下也构建（ck-server 测试跨 crate 驱动它）。
- 存储代码里的 `#[cfg(any(test, feature = "testing"))]` 改为 `#[cfg(test)]`：ck-server 没有 `testing` 特性，`testing` 模块只在单元测试中构建。
- `testing/installation_effects.rs` 只留 `RuntimeDerivedTail`；`BeforeReplace`/`AfterReplace` 用 ck-utils `config_db::installation`（发布在那里执行），`CredentialBatchProbed`/`LoginRepairBusy` 随 L10。
- 店内 `State`、`HistoryChange`、`initialize`、schema 常量的路径改为 `ck_utils::config_db::*`；`resources` 改为 `ck_config::resources` 的重导出。
- 新依赖：ck-utils 加 `chrono`（冷却时间编码）；ck-server 加 `anyhow`、`ck-utils`、`rusqlite`、`sha2`，开发依赖 `libc`、`ck-utils`（`testing`）。`tools/check-crate-deps.sh` 通过。

#### 测试结果

- `cargo test -p ck-utils cooldown`：2 通过。
- `cargo test -p ck-server --lib store`：74 通过，0 失败（基线这些文件在 Linux 上共 74 个）。`testing::publication_effects` 计数测试 1 通过。
- `cargo clippy -p ck-server -p ck-utils --all-targets`：只有 dead_code 警告，都是等待调用方的条目（`hold_login`、`login_render_error`、`install_configuration*`、`CredentialDb` 的命令方法、`RuntimeDerivedTail` 等）。调用方随 M4（运行时）与 L10（management）到来；M4 结束时需复查剩余警告。

#### 消融（每项只回退一处，在 `/var/tmp/L2f-abl` 副本中跑 `cargo test -p ck-server --lib store`）

| # | 回退 | 失败的测试（节选） |
|---|---|---|
| S1 持久发布 | `persist` 不再安装 `--db` 快照 | `database::published_main_file_is_a_standalone_backup_after_each_commit`、`database::failed_publication_can_be_retried_without_a_new_revision` 等 12 个 |
| S2 陈旧写入拒绝 | `expect_rev` 忽略修订号不符 | `preconditions_are_per_resource` |
| S3 pending recovery | `writer()` 不再重放保留的 pending | `database::failed_publication_can_be_retried_without_a_new_revision`、`credential_store::tests::consumed_grant_survives_a_checkpoint_error_and_merges_the_next_result`、`credential_store::tests::failed_publication_keeps_the_newer_grant_until_an_owner_retry` |
| S4 秘密不进历史 | `history` 不再 `redacted` | `stored_history_is_masked_on_read` |
| S5 引导发布（`open_in` 拆分） | `open_in` 跳过 `publish_bootstrap` | `credential_store::tests::initialize_save_reopen_documents_round_trip`、`operation_resources::linux::bootstrap_schema_and_decode_errors_release_all_fixture_connections` 等 |
| S6 `private_file` 可读 | 去掉 `read(true)` | `database::failed_publication_can_be_retried_without_a_new_revision` 等 43 个 |

待 M4：有序通知（`ordered.rs`）、旧快照不复活被撤销凭据、`auth_index` 稳定（L2c A5）、配置恢复不恢复额度 JSON、D2 的四条额度路径要求、冷却记录映射。

### 交接（M4、M5 的确切下一步）

1. 父代理把含 P1 的 master 合进 lane-L2f，然后跑 `cargo test -p ck-server --lib store`，确认 74 个测试仍过（P1 的 `codex_siwc_bind` 替代垫片）。
2. `runtime/credential_store.rs`：从基线 `runtime/state.rs` 取 1695-1912（`PatchError`、`RefreshFence`、`AttemptStats`、`Inner`、`Rejections`、`CredentialStore`、`Registered`、`register_change`、`removed_ids`、`marked`、`Provenance`、`Commit`、`go_typed`）、1913-3604（`impl CredentialStore`）、3606-3694（活动统计、`reset_cooldowns`、`recover_unauthorized`）、4136-4204（`credentials_changed`）。按 D1 删去 `policy`、`scheduler`、`clock` 中只服务调度的部分，以及 `select*`、`suspension`、`blocked`、`retry_wait*`、`accept_probe`、`record`、`record_model`、`cooldowns`。需要调度器的地方改调：`reconcile` → `DataControl::selector().reconcile(ids)`；`reset_cooldown(s)` → `selector().reset(id)` / `selector().upstream().reset_cooldowns(id)`；`clear_disabled_cooldowns` → `selector().clear_disabled(..)`；`clear_replaced_unauthorized` → `upstream().clear_unauthorized(id, now)`；`restore_cooldowns`/`persist_cooldowns` → `upstream().restore(id, &record, has_models, now, wall)` / `upstream().records(id, provider, now, wall)`，在 ck-server 中写 ck-quota `upstream::records::Record` ↔ `ck_utils::cooldown::Record` 的字段映射（两者字段同源于基线 `cooldown_store.rs:8-63`）。`cooling_disabled(c)` 的判断要在 ck-data-control 的 Selector/Candidate 里找对应（`select.rs` 的 `observed(.., cooling_disabled)`、`clear_disabled(&[&dyn Candidate])`）。`note_activity`/`stats` 保留为方法，flow 的结果点调用它们（基线由 `record` 调用）：把调用点（`flow.rs` 记录 Outcome 处）列给 flow 的属主。`ExecError` 用 `ck_provider::error::ExecError`，`GoValue`、`json_float`、`parse_float` 用 `ck_provider::json`。
3. `runtime/config_publication.rs`：基线 31-91（`ConfigChange`、`ConfigChanges`、`ConfigFanout`）与 305-479 中的 `accepts_config`、`subscribe_config`、`notify_config`、`publish_config`、`publish_config_and_policy`、`bind_configuration`、`install_service_configuration`、`install_config_and_policy`、`service_configuration_installed`、`request_snapshot`、`store` 作为 `impl Runtime`。`Policy` 由 Selector 的 routing 取代：安装调用新的 `DataControl::configure(Arc<Config>)`（换配置视图、重建键表、`selector.configure(routing)`）。未迁单元的安装效果（目录 `catalogs.configure` → L6b2；AI Studio relay `stop` → L7；`set_antigravity_signature_cache_config` → L7；`provider_policy::Providers::problems` 警告 → 归属待查）列给各单元。
4. `Runtime` 字段与构造行（`runtime/state.rs`）：`store: Arc<CredentialStore>`、`config_changes: Mutex<ConfigFanout>`、`config_commit: Mutex<()>`、`managed_config: AtomicBool`。现有 `credentials: Vec<Arc<Credential>>` 与 `registry` 是 L3a/L6b1 的字段，其改为从 store 快照取属 flow 编辑，与 int-provider 协调。
5. D2 额度路径的四个测试与消融（见上“父代理裁定”）。
6. 测试：基线 state.rs 4287-4375（钩子）、4598-5254、5491-5553、5582-6065 中不依赖 Executors/scheduler 的用例；`config_store/tests/ordered.rs` 中不需要 `Management` 的用例（需要 `Management` 的随 L10）。补上 L2c A5（`auth_index` 种子丢键）的捕获测试。
7. M5：fmt、`cargo clippy --workspace --all-targets --locked -- -D warnings`（复查 dead_code）、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`；补完消融表；高风险整通道审查。

### 进度（M4 第二个 worker，进行中）

父代理补充裁定（本 worker 期间）：(a) `Runtime::new` 与基线一样接收 `CredentialDb`；把基线 `db_path`（`--db`/`CK_DB`/配置旁 `cooker.db`）与 `load_config`（打开配置库，只在首个修订前导入 YAML，从库中已发布配置服务）连同其测试移到 `crates/cooker/src/lib.rs`；(b) Runtime 的固定 `credentials`/`registry`/`rules` 字段改为凭据存储快照、基线带缓存的 `registry()`（键：配置 Arc、存储 epoch、目录与能力代数）和存储持有、安装时替换的 `Rules`；flow 在开头取一次 `request_snapshot()`；(c) 用基线 `Providers::problems` 取代 slice 期的 `cooker::config_warnings`，Runtime 构造与每次发布时记录。

已完成（编译通过，`cargo test --workspace` 1965 通过后再加 cooker 改动，cooker 92 通过）：

- ck-data-control：`View`（一个不可变配置版本：配置与按 `access` 建的键表）；`DataControl::view()`、`DataControl::configure(Arc<Config>)`（换视图、`Upstream::set_rules`、`Selector::configure(routing)`）；`requires_key`/`resolve` 移到 `View`，`config()` 返回 `Arc<Config>`。
- ck-quota：`Upstream` 的 `CoolingRules` 移进锁内并可由 `set_rules` 替换（基线每次发布重建 Policy，旧实现只在构造时定）；新增 `tokens_rejected_for(id, fingerprint)`（存储扫描时没有 Member）。
- `ck-server/src/runtime/credential_store.rs`：基线 :1694-3694 与 :4136-4204，另加 :1527-1537 `unchanged`、:3995-4059（`codex_patched`、`save_codex_refresh`、`CodexAdmission`、`publish_metadata_proxy`）、:4260-4268 `effective_access_token`。按 D1 删去 `policy`、`scheduler`、`attempts`、`error_events` 字段与 `select`/`select_with`/`select_ranked`/`suspension`/`blocked`/`retry_wait`/`retry_wait_at`/`accept_probe`/`record`/`cooldowns`。`record_model` 改为 `record_result(credential, outcome, select)`：保留计数、活动、修订检查、401 待刷新、记录变化才持久化冷却与凭据规范化，中间调用 flow 传入的 `Selector::record`（旧 `record_dispatched`+`session_result`）。`names_unauthorized` 改为读分类后的 `Failure`（同一 `go_status` 与 `error_text`）。冷却记录 ck-quota ↔ ck-utils 映射为 `stored`/`restored`。`reconcile` 等改调 `DataControl::selector()`。
- `ck-server/src/runtime/config_publication.rs`：`ConfigChange`/`ConfigChanges`/`ConfigFanout`、`accepts_config`、`subscribe_config`、`notify_config`、`publish_config`、`bind_configuration`、`install_service_configuration`、`service_configuration_installed`、`request_snapshot`（返回 `(Arc<View>, Arc<Rules>)`）、`registry(&config)`、`cooldown_dir`、`warn_problems`。`publish_config_and_policy` 不再存在（没有 `Policy` 参数，`publish_config` 从配置派生 `Rules`）。
- `Runtime`：字段 `store`、`registry`（缓存）、`config_changes`、`config_commit`、`managed_config`；`Runtime::new(control, streams, credentials, db)`。
- flow（交给 flow 下一属主记录）：开头 `rt.request_snapshot()`，键解析、路由、候选、规则都用这一份；`Lease` 带 `store`，`note` 经 `store.record_result` 调 `Selector::record`；`Finalizer` 带 `rules`。
- ck-provider `candidate::problems`（基线 provider_policy.rs:147-175），ck-config `routing::parse_providers` 公开，ck-config 不再自己发 “listed twice” 警告；删 `cooker::config_warnings` 与 main 的调用。
- cooker：`db_path`、`FirstImport`、`load_config`（基线）与 `read_config`（`quota init` 读已发布库映像，服务运行时也可读，然后照旧由额度锁拒绝）；main 加 `--db`，`--config` 缺省为 `config.yaml`+`Defaults`；`serve` 扫描库中凭据并 `note_loaded`。基线 `load_config` 四个测试移入 `cooker/src/tests.rs`（不断言 `cloud_config_present`，随 CLI 模式）。`quota_cli.rs` 改配置后删除旁边的 `cooker.db*`（基线语义：库存在即配置，后续启动不读 YAML）。
- testing：`SchedulerClock`（基线）；`runtime(text)` 夹具建临时库。

未迁单元的安装效果（列给各单元）：目录 `catalogs.configure`（L6b2）；AI Studio relay key 变化时 `relay.stop()`（L7）；`set_antigravity_signature_cache_config`（L7，随协议对）；`executors.models_registered` 与 `for_executor`/`deny_external`（Executors 进入 Runtime 的单元）；`session_closer` 由 Executors 进入 Runtime 时设置；Go 错误事件 `publishErrorEvent`（observability error_events 的单元，原在 `record_model` 中）。

#### 基线名与本通道的替代（父代理命名要求）

| 基线 | 现在 |
|---|---|
| `Runtime::new(config, credentials, executors, db)` | `Runtime::new(control, streams, credentials, db)`（配置在 `control` 的视图里，须已带库的 `auth-dir`；Executors 由其单元加入） |
| `Runtime::request_snapshot() -> (Arc<Config>, Arc<Policy>)` | `-> (Arc<View>, Arc<Rules>)`（`View::config()` 即配置；路由部分在 Selector） |
| `Runtime::publish_config_and_policy(config, policy)` | 无；`publish_config(config)` 自己派生 `Rules`，路由随视图安装 |
| `Runtime::install_service_configuration(config, policy, previous)` | `install_service_configuration(config, previous)` |
| `Runtime::policy()` / `publish_policy(policy)` | `store().rules()`；安装在 `install_config` 内（`DataControl::configure` + 存储的 `rules`） |
| `Runtime::registry()`、`store()`、`subscribe_config()`、`config()`、`bind_configuration()`、`service_configuration_installed()`、`accepts_config()` | 同名同签名 |
| `CredentialStore::new(credentials, db)` | `new(credentials, db, control, rules)` |
| `CredentialStore::record`/`record_model`（私有，由 Lease 调） | `record_result(credential, outcome, select)`，`select` 为 flow 的 `Selector::record` |
| `CredentialStore::select*`/`suspension`/`blocked`/`retry_wait*`/`accept_probe` | ck-data-control `Selector::{pick, blocked, retry_wait, accepted}` |
| `CredentialStore::cooldowns(id)` | `DataControl::selector().upstream().cooldowns_of(id, now)` |
| `CredentialStore::set_cooldown_backend(Arc<dyn store::cooldown_store::Backend>)` | 同名，参数为 `ck_utils::cooldown::Backend` |
| 其余 `CredentialStore` 方法 | 同名同签名 |

#### 测试与消融（本 worker）

新测试：ck-data-control `a_request_admitted_before_a_swap_keeps_its_view_and_admission`、`a_control_key_removed_by_a_swap_settles_its_in_flight_usage`、`a_newly_listed_ref_without_a_record_is_refused`、`configure_installs_the_cooling_rules`；ck-quota `set_rules_applies_to_later_results`；cooker `a_config_restore_never_touches_the_quota_file`（目录在 `/var/tmp`，导入编辑后的修订再恢复原修订并发布，`quota.json` 字节不变、余额与修订不变）与基线 `load_config` 四个测试；ck-server `selector_problems_are_logged_on_construction_and_publish`、`publication_swaps_the_view_for_later_requests_only`；ck-provider `problems_know_native_entries_logins_and_router_blocks`（原生族 `claude-main` 已知、禁用的 compat 条目 `parked` 报告、登录选择器 `claude/me` 与 router 中的 `claude` 已知、`kimi` 报告、`LIVE` 重复报告）、`api_key_auth_indexes_are_per_key_and_stable`。

基线 provider_policy.rs 没有针对 `problems` 的测试（`selectors_tiers_and_names` 只测 matches/rank/name，已随 ck-data-control `balance`），故只有上面的回归测试。

| # | 回退（`/var/tmp/L2f-scripts/ablate.sh`，就地替换后恢复） | 失败的测试 |
|---|---|---|
| V1 | `DataControl::configure` 不换视图 | `a_newly_listed_ref_without_a_record_is_refused`、`a_request_admitted_before_a_swap_keeps_its_view_and_admission` |
| V2 | `configure` 不调 `Upstream::set_rules` | `configure_installs_the_cooling_rules` |
| V3 | `Upstream::set_rules` 不生效 | `configure_installs_the_cooling_rules`（及 ck-quota `set_rules_applies_to_later_results`） |
| P1 | `install_config` 不记 problems | `selector_problems_are_logged_on_construction_and_publish` |
| P2 | `Runtime::new` 不记 problems | 同上 |
| P3 | `problems` 不认登录文件 | `problems_know_native_entries_logins_and_router_blocks` |
| P4 | `problems` 不读 `model-routers` | 同上 |
| P5 | `problems` 不报重复 | 同上 |
| R1 | `record_result` 不调 `select`（不记 Selector 结果） | cooker `slice_route` 6 个（`cooling_target_is_skipped_until_it_recovers` 等） |
| A5 | （L2c）`auth_index` 的 API key 种子去掉 key | `api_key_auth_indexes_are_per_key_and_stable`（ck-provider） |

额度路径第 2、4 条（被移除的控制键在途 usage 记回原记录；恢复配置不动额度 JSON）在本设计下没有可回退的代码：`complete` 只按 Admission 作用域里的 record 结算，`configure`/`install_config` 不接触 `Quota`。测试固定了这两条；对应的“回退”只能是新写一段错误代码（例如按当前视图查键再结算），未做。

#### 命令（本 worker 最后一次）

- `cargo fmt --all --check`：通过
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过
- `cargo test --workspace --locked --no-fail-fast`：1977 通过，0 失败
- `tools/check-crate-deps.sh`：通过；`Cargo.lock` 非 ck 包均为 546ca49d 版本

dead_code：等待 L5/L10 调用方的条目加了 `#[expect(dead_code, reason = …)]`（在非测试构建中，调用方到来后该期望不成立会报警，须随之删除）；等待本通道尚未移植的基线存储测试的辅助函数加了 `cfg_attr(test, expect(dead_code, …))`，移植后删除。

### 交接（第二个 worker → 下一个）

1. 移植基线 `runtime/state.rs` 测试段 4598-5254、5491-5553、5582-6065 中不依赖 Executors/refresh 循环的存储用例到 `runtime/credential_store_tests.rs`（钩子与 `stall_next_write` 已在），以及 `config_store/tests/ordered.rs` 不需要 `Management` 的用例；用 `testing::runtime`/`SchedulerClock`（`store.clock`）。移植后删掉 reason 为 “used by the baseline store tests still to be ported” 的 `expect`。
2. 为存储侧行为补消融：冷却记录 `stored`/`restored` 映射、`record_result` 的 401 待刷新与“记录变化才持久化”、`clear_disabled_cooldowns` 用 `Rules`、`reconcile_selection`、旧快照不复活被撤销凭据、有序通知。
3. 再跑完成命令，写最终报告。


### 第三个 worker：结果（2026-11-21）

清单（全部完成）：

- [x] W1 基线 `runtime/state.rs` :4598-5254 的 11 个存储用例移入 `runtime/credential_store_tests.rs`。
- [x] W2 :5491-5553 的 2 个用例移入 `runtime/config_publication_tests.rs`。
- [x] W3 :5582-6065 的 6 个用例移入；补上基线 `finish_shutdown` 的存储结算（见下“行为 hunk” H9）。
- [x] W4 `config_store/tests/ordered.rs` 中不需要 `Management` 的 5 个用例移入（`callback_errors_…`、`registering_concurrently_…`、`destroying_callback_…`、`dispatch_pins_…`、`explicit_shutdown_…`；计划里漏数了最后一个，它只用 Runtime 与存储，没有 Management）。其余 15 个通过 `Management::new` 绑定配置属主或断言 Management 发布的修订，随 L10 迁移：`service_commit_updates_bound_runtime_before_returning`、`runtime_consumers_receive_each_owner_commit_in_order_with_its_view`、`rejected_dry_run_and_other_domain_commands_do_not_notify_configuration`、`storage_faults_do_not_publish_and_retained_configuration_retries_once`、`readers_keep_complete_old_views_while_storage_is_blocked`、`binding_refuses_volatile_ports_without_effects_but_preserves_standalone_ports`、`initial_binding_wins_over_a_racing_volatile_publication`、`resume_publishes_an_unacknowledged_checkpoint_before_initial_delivery`、`required_runtime_views_precede_even_preexisting_change_subscribers`、`configuration_and_public_credential_patch_complete_coherently`、`pending_configuration_recovers_inside_public_credential_patch`、`grant_merge_preserves_the_original_incomplete_configuration_event_once`、`required_projection_failure_retains_recovery_and_withholds_ordinary_success`、`management_retries_an_interrupted_projection_before_success_notifications`、`last_management_pin_outlives_admission_and_joins_same_owner_cooldown`（其中 `runtime_consumers_…` 与 `readers_keep_…` 的 Fixture 构造 Management，且依赖其属主安装把提交送到 Runtime）。
- [x] W5 reason 为 “used by the baseline store tests still to be ported” 的 `expect` 全部删除或改写：随移植用例变为使用的直接删除（`stall_next_write`、`seed_credentials`、`flush_cooldowns`、`install_configuration`、`admit_work`、`unauthorized`/`pin_configuration_owner` 改为只在非测试构建中期待未用）；仍无调用方的改写为真实去向：`SchedulerClock::advance`（`quota_trust` 集成测试，随 provider 执行器，§8 V18）、`testing::working_directory` 与 `ConfigStore::working_directory`（cooker main 测试，L10）、`installation_effects::{Guard, once}`（management API 测试与上述 15 个用例，L10）。基线 `testing::seed_database` 在 546ca49d 中无调用方，不复制（已删）。
- [x] W6 消融，见下表。
- [x] W7 完成命令，见末尾。

#### 本 worker 的文件与函数体改动

- `runtime/credential_store_tests.rs`：移植用例。函数体改动（全部为适配，不改断言）：lease 由 `testing::select`（flow 的 `Selector::pick`，结果经 `CredentialStore::record_result` + `Selector::record`，同 flow.rs `Lease::note`）取得，代替 `CredentialStore::select`；`complete(Outcome::Failure(error))` 改为 `fail(error)`，按 flow 的 `candidate::classify` 分类；`Runtime::new(config, creds, executors, db)` / `with_cooldown_backend` 改为 `testing::runtime_new`（无 Executors；`deny_external`/`set_local_model` 随 Executors 不存在而删去）；`scheduler.wait/quota_cooling/records` 改为 ck-quota `Upstream` 同名方法（参数为 id 而非 Credential）；`store.cooldowns(id)` 改为 `Upstream::cooldowns_of`；`cooldown_store::{Backend, Record}` 改为 `ck_utils::cooldown`；`shutdown_codex_refreshes()` 改为 `Runtime::finish_shutdown()`（Codex 刷新的关停属 L5）。新增用例：`a_codex_401_marks_its_revision_for_a_background_refresh`、`only_a_result_that_changes_cooldowns_persists_them`、`a_removed_credential_forgets_its_cooldown`、`publishing_disable_cooling_clears_existing_cooldowns`、`shutdown_settles_only_after_queued_normalization_drains`。
- `runtime/config_publication_tests.rs`：移植 2 个用例，`policy()` 读法改为 `Selector::routing()` 与 `request_snapshot().1`（`Rules::request_retry`）。修复测试间干扰：tracing 的 callsite interest 缓存是进程级的，并行线程先到达 `warn_problems` 的 callsite 时缓存为 “never”，捕获日志的用例偶发拿不到；本文件用例改为持有同一把 `LOGGING` 锁并在捕获前 `rebuild_interest_cache()`（10 次连续通过；修复前 10 次中 5 次失败）。
- `store/config_store/tests/ordered.rs`（新）与 `tests.rs` 的 `mod ordered;`：见 W4；Fixture 不建 Management 与 Executors。
- `flow_tests.rs`：新增 `a_publication_during_the_body_read_leaves_the_request_on_its_snapshot`（见 F1）。
- `testing.rs`：`control`/`control_blocking`/`runtime_new`/`runtime_with_db`（基线 :355-390，去掉 Executors 与流池目录设置）/`select`/`Lease`（旧存储侧 lease 的测试替身，走 flow 同一路径）；删除未用的 `seed_database`。
- `ck-data-control/src/select.rs`：`Selector::routing()`（`#[doc(hidden)]` 检视，代替旧 `Runtime::policy()` 的读法，供迁入的测试）。
- 行为改动：`runtime/credential_store.rs` 新增 `CredentialStore::finish_shutdown`（基线 `Runtime::finish_shutdown` :676-700 的存储部分，逐行照搬）；`runtime/state.rs` 的 `Runtime::finish_shutdown` 调用它并改为返回 `anyhow::Result`（基线签名），流存储关停失败报 “stream storage shutdown failed”；`cooker/src/lib.rs` 的上下文文字改为 “shut the runtime down”。

#### 行为 hunk 总账（整个 L2f 通道，审查用）

“回退”均为单处修改后跑所列测试再恢复；H 行为基线行为在新落点的移植，N 行为本通道新加。脚本：`/var/tmp/L2f-scripts/ablate.sh`（前两个 worker 与 P/V/R/A 行）、`/var/tmp/L2f-scripts/ablate_w6.py`（S 行，每次测试 `timeout 300`）；S 行日志 `/var/tmp/L2f-work/ablate_w6.log`。

| # | hunk（文件） | 回退 / 植入 | 结果（失败的测试） |
|---|---|---|---|
| V1 | N `DataControl::configure` 换视图（ck-data-control lib.rs） | 不换视图 | `a_newly_listed_ref_without_a_record_is_refused`、`a_request_admitted_before_a_swap_keeps_its_view_and_admission` |
| V2 | N `configure` 装冷却规则 | 不调 `Upstream::set_rules` | `configure_installs_the_cooling_rules` |
| V3 | N `Upstream::set_rules`（ck-quota） | 不生效 | `configure_installs_the_cooling_rules`、`set_rules_applies_to_later_results` |
| M1 | N 被交换移除的控制键在途 usage 记回原记录（ck-data-control `complete`） | 植入：结算前按当前视图查键，键已不在则不结算 | `a_control_key_removed_by_a_swap_settles_its_in_flight_usage`、`a_request_admitted_before_a_swap_keeps_its_view_and_admission` |
| M2 | N 恢复配置不动额度 JSON（`install_config`） | 植入：安装时向 `<quota.directory>/quota.json` 写 `{}` | cooker `a_config_restore_never_touches_the_quota_file` |
| M3 | N 同上（`DataControl::configure`） | 植入：配置时对每个控制键准入并结算 1 token | cooker `a_config_restore_never_touches_the_quota_file` |
| F1 | N flow 只取一次 `request_snapshot()`（flow.rs `serve`） | 植入：路由前改读 `rt.config()`（准入与尝试之间第二次读配置） | `a_publication_during_the_body_read_leaves_the_request_on_its_snapshot` |
| P1 | H `install_config` 记 problems | 不记 | `selector_problems_are_logged_on_construction_and_publish` |
| P2 | H `Runtime::new` 记 problems | 不记 | 同上 |
| P3–P5 | H `problems` 认登录文件 / 读 `model-routers` / 报重复 | 各去掉一项 | `problems_know_native_entries_logins_and_router_blocks` |
| R1 | H `record_result` 调 `select`（Selector 结果） | 不调 | cooker `slice_route` 6 个（`cooling_target_is_skipped_until_it_recovers` 等） |
| A5 | H（L2c）`auth_index` 的 API key 种子含 key | 去掉 key | `api_key_auth_indexes_are_per_key_and_stable` |
| S1 | H 冷却记录 `stored` 映射（ck-quota → ck-utils） | `reason` 置空 | `cooldowns_persist_restore_and_reset_through_sqlite` |
| S2 | H 冷却记录 `restored` 映射（ck-utils → ck-quota） | `quota.exceeded` 恒 false | 同上 |
| S3 | H `record_result`：Codex 401 记待刷新 | 不记 | `a_codex_401_marks_its_revision_for_a_background_refresh` |
| S4a | H 记录变化才持久化冷却 | 恒持久化 | `only_a_result_that_changes_cooldowns_persists_them` |
| S4b | 同上 | 恒不持久化 | `only_a_result_…`、`cooldowns_persist_restore_and_reset_through_sqlite`、`cooldown_sqlite_constructor_flushes_on_shutdown`、`a_failed_final_cooldown_checkpoint_makes_shutdown_incomplete` |
| S5 | H `clear_disabled_cooldowns` 用 `Rules::cooling_disabled` | 只看 `disabled` | `publishing_disable_cooling_clears_existing_cooldowns` |
| S6 | H `reconcile_selection`（`Selector::reconcile`） | 不调 | `a_removed_credential_forgets_its_cooldown` |
| S7 | H 旧扫描快照不覆盖之后的写入（`reconcile_scanned` 的字节比对） | 去掉比对 | `a_stale_scan_cannot_undo_a_later_write` |
| S8a | H 有序通知：序号递增 | 序号不加 | `runtime_consumers_receive_every_publication_in_order`、`publication_swaps_the_view_for_later_requests_only` |
| S8b | H 有序通知：`latest` 前移 | 不前移 | `runtime_consumers_receive_every_publication_in_order` |
| S9 | H `Runtime::finish_shutdown` 结算存储 | 不调 `CredentialStore::finish_shutdown` | `cooldown_sqlite_constructor_flushes_on_shutdown`、`a_failed_final_cooldown_checkpoint_makes_shutdown_incomplete`、`ordered::explicit_shutdown_drains_normalization_queued_behind_the_owner_before_cleanup` |
| S10 | H 最终冷却检查点失败使关停不完整 | 忽略 `Writer::stop` 的错误 | `a_failed_final_cooldown_checkpoint_makes_shutdown_incomplete` |
| S11 | H 结算前关闭并等待 `persistence_tasks` | 去掉开头的 `close`+`wait` | 挂起（300 s 超时）：`cooldown_sqlite_constructor_flushes_on_shutdown`、`a_failed_final_cooldown_…`、`cooldown_credential_normalization_…`、`ordered::explicit_shutdown_…`（末尾的 `wait` 永不返回，因为追踪器未关闭）。未修改的树上同一组 30 个用例 0.92 s 通过（连续 4 次），故计为“捕获（挂起）”；挂起只出现在植入后，不是有序通知代码的缺陷 |
| S11b | 同上，更细 | 保留 `close`，只去掉开头的 `wait` | **未捕获**。原因：结算的阻塞任务先调 `admit_work`，它要等正在写入的归一化放开存储属主，所以已在写的归一化总在检查点之前结束；只有已排队但尚未开始的归一化会与检查点换序，末尾的 `wait` 仍等它完成，结束状态相同。新增的 `shutdown_settles_only_after_queued_normalization_drains` 固定了可观察的那一半（写入中的归一化先于检查点），排队未开始的那一半没有可观察差异，接受为等价变体 |
| S12 | H 恢复冷却（`restore_cooldowns` 调 `Upstream::restore`） | 不恢复 | `cooldowns_persist_restore_and_reset_through_sqlite` |

`request_snapshot` 由同一把 `rules` 锁同时读视图与规则（H，`install_config` 在该锁下同时换视图与规则）：F1 与 `publication_swaps_the_view_for_later_requests_only` 覆盖视图；规则随视图换的回退由 V2/S5 覆盖。

#### 基线名差异

见上一节“基线名与本通道的替代”表；本 worker 增加：`Runtime::finish_shutdown(self: Arc<Self>) -> anyhow::Result<()>`（基线 `&self`；新签名沿用 slice 期的按值 `Arc`，以便最后一份引用时关停流存储）；存储结算在 `CredentialStore::finish_shutdown`（基线写在 `Runtime::finish_shutdown` 内）；`Runtime::shutdown_codex_refreshes` 不存在（Codex 刷新属 L5，L5 加入时在 `finish_shutdown` 的存储结算之前取消并等待刷新任务，与基线 :672-675 同序）。

#### 留给其他单元的安装效果与调用点

- 目录 `catalogs.configure`（L6b2）；AI Studio relay key 变化时 `relay.stop()`、`set_antigravity_signature_cache_config`（L7）；`executors.models_registered`、`for_executor`/`deny_external`、`session_closer`（Executors 进入 Runtime 的单元）；Go 错误事件 `publishErrorEvent`（observability error_events 单元）。
- flow 的下一属主：flow.rs 已在开头取一次 `request_snapshot()`，`Lease` 带 `store` 并经 `record_result` 调 `Selector::record`；`note_activity`/`stats` 由 `record_result` 记录，不需要另接调用点。
- L5：`Runtime::finish_shutdown` 中在 `self.store.finish_shutdown()` 之前加入 Codex 刷新的 admission 关闭、取消与等待（基线 :658-675）。
- L10：上面 15 个 Management 用例；`bind_configuration`/`install_service_configuration`/`service_configuration_installed` 与 `ConfigStore` 的 Management 接口的 `expect(dead_code)` 随之删除。

#### 完成命令（本 worker，最终）

- `cargo fmt --all --check`：通过
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过（0 警告）
- `cargo test --workspace --locked --no-fail-fast`：2007 通过，0 失败，7 忽略（上一 worker 为 1977）
- `cargo test -p ck-server --lib -- runtime:: store::config_store::tests::ordered`：30 通过，0.92 s（连续 4 次）
- `tools/check-crate-deps.sh`：通过；`Cargo.lock` 未改，非 ck 包均为 546ca49d 版本
- 树为绿；未提交（父代理提交）

## 通道 L4：ck-translate 客户端侧 codec（2026-11-20 起）

单元 L4（Medium）：新建 ck-translate = 协议 codec 的客户端侧（客户端请求解析 `RequestIngress`、写回客户端的 `ResponseEgress`、协议选择）。依赖方向 ck-translate → ck-provider，ck-provider 不依赖 ck-translate（design §3“2026-11-20：协议转换代码按方向划分”）。

### 范围与目标文件

| 来源 | 内容 | 目标 |
| --- | --- | --- |
| X15 | cooker-next `ck-provider/src/codec/chat/` 的客户端侧：`request.rs` 的 `Ingress`（`:47-237`）、`egress.rs`、`egress_media.rs`、`request_{consume,messages,string,tree}.rs`，以及编译器判定只被客户端侧使用的 `request_{index,publish,records,schema}.rs` 项；`Egress`、`ChatCapability` 留在 ck-provider | `ck-translate/src/chat/`；`ck-server/src/flow.rs`、`flow_tests.rs` 的 Chat codec 调用改指 ck-translate |
| T1b | 基线 `ck-translate/src/codec/multipart.rs` | `ck-translate/src/multipart.rs` |
| T3a（整文件） | 基线 `anthropic/{egress.rs,egress/,request_stream.rs}`、`gemini/{egress.rs,egress/,request_stream.rs,request_config.rs,request_names.rs}`、`responses/{count.rs,egress.rs,egress/,content.rs,opaque.rs,request/input.rs,request/normalize.rs}`、`images/{request_form.rs,response_egress.rs}`、`video/egress.rs`、`realtime/` | `ck-translate/src/<协议>/` |
| T3a（拆分文件中的项） | 通道 L1 “留给 L4 的客户端侧部分”所列各项（`anthropic/request.rs` 的 `Ingress` 等、`anthropic/content.rs`、`gemini/request.rs`、`gemini/request_content.rs`、`responses/request.rs` 的 `Ingress`/`publish_fields` 等、`validate.rs::ingress`、`fields.rs::write_echo`、`responses/mod.rs::move_field`、`responses/{audio,image}.rs::Projection`、`responses/usage.rs` 的投影项、`audio/response.rs::Egress`、`search/response.rs::ResultEgress`、`boundary.rs::end_request`） | 同名 ck-translate 模块；函数体原样复制 |
| X16、T6、T7 | ck-provider 已迁的 `tests/{boundary_codec.rs,chat_codec.rs,semantic/}`；基线 `ck-translate/tests` 的 codec 语义/边界/原生协议测试及其 fixtures | `ck-translate/tests/` |
| 新行为 1 | force-mapped 别名的响应 model 改写（旧臂 `rewrite_model` 的职责，design §3“2026-11-20：去掉旧执行臂”） | Chat/Anthropic/Gemini egress |
| 新行为 2 | Meta 非 Responses 客户端的自定义 `apply_patch` 规范化（规格：基线 `apply_patch.rs`、`codex_chat_input.rs` 与对应 pair goldens） | codec |

ck-provider 中被客户端侧调用的私有项改为 `pub`（只改可见性，逐项记录）。不迁移协议对与其测试（`golden`、`sdk_translator`、`registry_overlay`；`apply_patch_responses` 测试随 P0 的 `apply_patch_responses.rs`）；需要 Antigravity goldens 的测试随 L7。

### 清单

- [x] M0 迷你计划（本节）
- [x] M1 建 crate，X15：Chat 客户端侧移入 ck-translate，ck-server 改调；X16 测试移入；全工程编译、测试通过
- [x] M2 T1b、T3a 整文件与拆分项；ck-provider 可见性调整
- [x] M3 T6、T7 测试与 fixtures；记录未迁移的测试及原因
- [x] M4 新行为 1：force-mapped 响应 model 改写（先失败的测试 + 消融）
- [ ] M5 新行为 2：Meta 非 Responses 客户端 `apply_patch`（先失败的测试 + 消融）
- [x] M6 `usage_dimensions`（输入齐备时）；respond/errors 五项按调用方归属判定
- [x] M7 `tools/check-crate-deps.sh`（ck-translate 边与角色检查）；fmt、clippy、全工程测试

### 完成命令

- `cargo test -p ck-translate`（文件内测试与 `tests/` 下的 codec 测试）
- `cargo test -p cooker --test slice_chat --test slice_route`
- 角色检查：`grep -rn 'impl .*\(RequestIngress\|ResponseEgress\) for' crates/ck-provider/src` 无结果
- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`、`tools/check-crate-deps.sh`

### M1–M3 结果（2026-11-20）

- **X15**：`ck-translate/src/chat/{egress,request,request_consume,request_messages,request_publish,request_string,request_tree}.rs` 从 ck-provider `git mv` 而来；`request.rs` 拆分：`Ingress` 及其实现、`initialize` 和文件内测试在 ck-translate，`Egress`、`ChatCapability`、`require_string`/`require_array`、`read_request` 及 glm/gemini/json_schema/write 留在 ck-provider；`request_messages.rs` 的 `validate` 留在 ck-provider（上游编码使用）。`reduction.rs`、`egress_media.rs` 由响应侧使用，留在 ck-provider。`request_records.rs` 的测试模块移为 `ck-translate/tests/chat_request_records.rs`。ck-server `flow.rs`、`flow_tests.rs` 改调 `ck_translate::chat::{request::Ingress, egress::Egress}`。
- **T1b/T3a**：33 个整文件（含 `realtime/`、`multipart.rs`）原样复制；17 个拆分文件只带 L1 留下的客户端侧项（脚本按顶层项比对基线与 ck-provider 得出清单，与 L1 列表一致，另含各协议 `mod.rs` 的 `mod` 声明）。拆分文件以 `pub(crate) use ck_provider::codec::<同名模块>::*;` 取得原 `super::` 可见的上游侧/共享项。逐项比对（去掉路径改写后）只有两处差异：`multipart.rs` 中 `super::DATA_CHUNK_BYTES` → `ck_provider::codec::DATA_CHUNK_BYTES`（仅路径）；`responses/request.rs` 新增 `mod fields;`（基线由 `request/write.rs` 以 `#[path]` 声明，现在 `write.rs` 在 ck-provider）。`responses/request/fields.rs::write_echo` 中 `super::instructions` 改为 `ck_provider::codec::responses::request::write::instructions`（仅路径）。
- **按基线 ck-server 真实调用方核对 L1 的客户端侧清单**：基线 ck-server 使用的客户端侧入口是 `{anthropic,gemini,responses}::request::Ingress`、`codec::chat::request::Ingress`、`images::from_form`/`Delivery`、`realtime::{Session,Admission,Events,Start}`，以及 `streams/protocol.rs` 的 `ProtocolEgress` 所列 `chat::egress::Egress`、`anthropic::egress::Egress`、`responses::egress::Egress`、`responses::count::CountEgress`、`gemini::egress::Egress`、`audio::Egress`、`images::Egress`、`search::ResultEgress`、`video::JobEgress`——全部在 ck-translate 且为 `pub`；基线 ck-server 使用的 `*::response::Ingress`、`*::request::{Egress,*Capability}`、`video::{Ledger,Dialect}`、`search::{Decoder,Phase}` 留在 ck-provider。清单与调用方一致。
- **函数体改动**：只有路径；另在 ck-provider `codec/media.rs` 为 `Registry` 新增 `is_empty`（`len` 因 ck-translate 调用改为 `pub` 后 clippy `len_without_is_empty` 要求；无调用方）。
- **测试（X16/T6/T7）**：基线 `ck-translate/tests` 中 62 个文件与 fixtures/reference 复制到 `ck-translate/tests`（加 Source 头）；`boundary_codec.rs` 恢复 `semantic/multipart.rs` 模块。测试代码只改路径：`ck_translate::codec` → `ck_provider::codec`（`codec::multipart` → `ck_translate::multipart`），上游侧项指向 `ck_provider::codec::<协议>`，客户端侧项指向 `ck_translate::<协议>`；11 个测试目标原先以 `#[path = "../src/..."]` 把 crate 源码编进测试（基线注释“Test-only inclusion until the framework owner declares the production modules”），现在模块已是 `pub`，改为 `use ck_provider::codec; use ck_translate::{...};`。fixtures 中只被未迁测试引用的 13 个文件未复制（`apply_patch_responses.json`、`claude_tool_search.json`、`sdk_registry.json`、`codex_chat_go.json`、`go_helpers.json`，以及 `pairs/` 下 `interactions-{openai,codex,antigravity,interactions}`、`openai-{antigravity,interactions,codex,openai}`）。
- **未迁测试**：`golden.rs`、`sdk_translator.rs`（协议对字节 goldens）、`registry_overlay.rs`、`web_search_overlay.rs`（经 `translate_request` 协议对）、`apply_patch_responses.rs`（随 P0）。`anthropic/golden.rs`、`gemini/golden.rs`、`responses/golden.rs` 是 codec 语义 goldens，已迁；其中 Antigravity 那一行读 `fixtures/pairs/*-antigravity.json` 作为输入 oracle，走 codec，不需要 Antigravity 适配器，保留。
- **ck-provider 可见性调整**（只改可见性；逐行记录在 `/var/tmp/L4-work/vis.log`），共 47 个文件：
- `codec/chat/reduction.rs`: `Reduction`, `new`, `has_open_media`, `refresh_metadata`, `project`, `fold`, `Reduction::document`
- `codec/table.rs`: `Table`
- `codec/chat/request_content.rs`: `normalize_part`
- `codec/internal.rs`: `Binding`, `new`, `decode`, `refuse_uri_media`, `committed`, `next`
- `codec/media.rs`: `use decode::{Base64Fragments, InputDecoder, decode_bas`, `len`, `at`, `validate_registrations`, `relocate_ingress`, `retain`, `retain_record`, `Publisher`, `begin`, `append`, `end`, `DataUriPrefix`, `data_uri_prefix`, `update_mime`, `raw_bytes`, `media_id`, `start`, `collect`
- `codec/chat/mod.rs`: `request_provenance`
- `codec/json.rs`: `use decode::{StringDecoder, Utf8}`, `not_json`, `name`, `advance_document`, `bind_key`, `key_is`, `raw_floor`
- `codec/provenance.rs`: `write_pointer_segment`, `capture_xai`
- `codec/event.rs`: `write_field_value`, `emit_field`, `FieldSpans`, `data_capacity`
- `codec/chat/request_controls.rs`: `cache`, `message`, `declarations`
- `codec/chat/request_schema.rs`: `validate`, `client`, `only`
- `codec/document.rs`: `streaming`, `input`, `push_input`, `import_completed`, `published`, `mark_published`, `unpublished_from`, `mark_published_through`, `release_input_before`, `release_input_range`, `rebind_keys`, `raw_floor`, `pending`, `Document::parse_internal`
- `codec/media/decode.rs`: `new`, `complete`, `push`, `(re-exported) pub(crate) -> pub`
- `codec/json/decode.rs`: `complete`, `push`, `(re-exported) pub(crate) -> pub`, `fragment`
- `codec/document/edit.rs`: `bind_field`, `retire_scratch`, `retain_text`, `clone_tree`
- `codec/chat/request_provenance.rs`: `capture`, `preserved`
- `codec/chat/response.rs`: `mapped_document`, `equal`
- `lib.rs`: `boundary`
- `codec/anthropic/mod.rs`: `content`, `request_schema`, `server_result`, `error_type`, `index`
- `codec/audio/mod.rs`: `response`, `request`
- `codec/gemini/boundary.rs`: `request_content`, `request_schema`, `array`, `object`, `same`, `origin`
- `codec/responses/mod.rs`: `audio`, `image`, `usage`, `snapshot`, `merge`
- `codec/chat/request.rs`: `gemini`, `json_schema`
- `codec/responses/request.rs`: `validate`, `write`, `meta`, `PROVEN`
- `codec/search/mod.rs`: `response`
- `codec/responses/response.rs`: `use tools::Server`, `append_fragment`
- `codec/responses/response/tools.rs`: `Server`, `from_item`, `fields`
- `boundary.rs`: `mapped`, `reported`, `enter`, `string`, `is`, `chat_effort`, `member`, `object`, `failure`
- `codec/document_pending.rs`: `Pending`
- `codec/chat/request_gemini.rs`: `Outcome`, `outcome`, `json_mode`
- `codec/video/mod.rs`: `wire`, `table`, `response`
- `codec/images/mod.rs`: `request`, `response`
- `codec/gemini/request.rs`: `CONFIG`
- `codec/gemini/request_content.rs`: `modality`
- `codec/responses/usage.rs`: `TTL`, `ttl_count`
- `codec/responses/request/validate.rs`: `check`, `validate`
- `codec/images/request.rs`: `PROTOCOL`, `Control`, `CONTROLS`
- `codec/responses/request/write.rs`: `write_request`, `fields`, `originals`, `instructions`
- `codec/video/table.rs`: `WIRE_STATUS`, `known`, `Shape`, `shape`
- `codec/video/wire.rs`: `write_fraction`
- `codec/anthropic/request_schema.rs`: `validate`
- `codec/gemini/request_schema.rs`: `validate`
- `codec/responses/snapshot.rs`: `equal`
- `codec/media/retained.rs`: `adopt`
- `codec/responses/request/fields.rs`: `write_member`, `natives`
- `codec/anthropic/index.rs`: `Index`
- `codec/encode.rs`: `measure`

- **依赖**：ck-translate 依赖 ck-provider、ck-stream、serde_json、base64、nostd-multipart（=0.1.1，与基线锁一致）、sha2；ck-provider 新增 feature `testing`（`provenance::COMPARED`、`Document::source_count` 在 `cfg(any(test, feature = "testing"))` 下为 `pub`，供 ck-translate 测试）。`tools/check-crate-deps.sh` 增加：ck-translate 的直接工作区依赖只能是 ck-provider/ck-config/ck-stream；除 ck-server、cooker 外任何 crate 不得依赖 ck-translate。消融：临时让 ck-model-catalog 依赖 ck-translate，脚本报 “ck-model-catalog depends on ck-translate” 并退出 1；已还原。
- **命令**：`cargo test -p ck-translate --locked`：639 通过（含 `boundary_codec` 27，其中 `semantic/multipart.rs` 3 个）；`cargo test --workspace --locked`：1307 通过、0 失败、6 忽略；`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo fmt --all --check`、`tools/check-crate-deps.sh` 通过；角色检查在 ck-provider 无结果（`RequestIngress`/`ResponseEgress` 客户端实现只在 ck-translate）。

### M4：force-mapped 别名的响应 model（新行为）

- **规格**：基线旧执行臂 `rewrite_model`（546ca49d `ck-server/src/inference/dispatch.rs:1406,1773-1846`，Go `rewriteModelInResponse`）：`force_mapping` 且 `original_alias` 非空时，客户端收到的每个 JSON 文档（缓冲体或每个流事件）中已存在的 `model`、`modelVersion`、`response.model`、`response.modelVersion`、`message.model` 设为别名，其余字节不变。基线 codec 臂只对 Responses 客户端做（`exchange.model` → `responses::egress::Egress::show_model`）。
- **实现**：`ck-translate/src/alias.rs`（新）按上述五条路径写对象；`chat::egress::Egress`、`anthropic::egress::Egress`、`gemini::egress::Egress` 各加 `alias` 字段与 `pub fn show_model(&mut self, model: &str)`（与 Responses 同名）。Chat：流式投影、媒体属性投影、JSON 格式的透传 opaque 值、缓冲聚合经 `alias::write`；Anthropic：`write_base`（`message_start.message` 与缓冲消息）在 `model` 存在时写别名；Gemini：`record` 写响应身份时以 `identity_fields` 替换已有的 `modelVersion`（流式每条与缓冲体同一路径，成员顺序不变）。ck-server `flow.rs`：候选循环取 `registry::execution_models` 的 `AliasResult`（原先丢弃为 `_alias`），`force_mapping && !original_alias.is_empty()` 时经 `models` → `attempt` 传入，Chat egress 构造后调用 `show_model`。
- **函数体改动**（相对基线/现状）：`chat/egress.rs` 的 `deliver_projection`、`deliver_opaque`、`deliver_done` 各把 `Document::write` 换成 `crate::alias::write`；`anthropic/egress.rs::write_base` 增加 `alias` 参数（两处调用方 `begin`、`envelope.rs::buffered` 传 `self.alias`）；`gemini/egress.rs::record` 改用新函数 `identity_fields`；`flow.rs` 的 `attempts`（取 alias）、`models`、`attempt` 增加 `shown` 参数。
- **偏差（记录，不静默收窄）**：Chat 透传的 `text` 格式 opaque 事件（codec 不认识的上游 SSE 事件，以原始文本行转发）不改写；Go 会解析其中的 `data:` JSON 行再改写。只有 `json` 格式的透传值经别名改写。
- **先失败的测试**：`ck-translate/tests/shown_model.rs`（3 个）：Chat 上游（流式/缓冲）→ Chat/Anthropic/Gemini 客户端（流式/缓冲）四种组合，oracle 为同一 egress 无别名输出套用 Go 规则；嵌套 `response.*`/`message.*` 路径；无别名时上游 model 原样到达。`show_model` 只存值不使用时 `a_forced_alias_replaces_every_model_path_the_client_body_has` 失败（Chat Streaming->Streaming）。端到端 `cooker/tests/slice_route.rs::force_mapped_alias_is_the_response_model_the_client_sees`：流式各块与缓冲体 `model` 为别名，未 force 的别名仍见上游 `up-model`。
- **消融**（均已还原，还原后通过）：

| 消融 | 失败的测试 |
| --- | --- |
| A1 `alias::write` 忽略别名 | `a_forced_alias…`（Chat Streaming->Streaming）、`nested_response…` |
| A2 关闭嵌套路径 | `nested_response_and_message_models_carry_the_alias_too` |
| A3 Anthropic `write_base` 忽略别名 | `a_forced_alias…`（Anthropic Streaming->Streaming） |
| A4 Gemini `identity_fields` 忽略别名 | `a_forced_alias…`（Gemini Streaming->Streaming） |
| A5 `flow.rs` 不调用 `show_model` | `force_mapped_alias_is_the_response_model_the_client_sees`（各块为 `up-model`） |

### M5：Meta 非 Responses 客户端的 `apply_patch`（未做）

规格文件基线 `ck-translate/src/apply_patch.rs`（568 行）、`apply_patch_responses.rs`（1614 行）、`codex_chat_input.rs`（269 行）在依赖图中属单元 P0，P0 未在 master；测试 `tests/apply_patch_responses.rs` 与 fixture `apply_patch_responses.json`、`codex_chat_go.json` 也随 P0。是否由 L4 先复制这三份文件（与 P0 的归属冲突）或等 P0 合入，需父代理决定；本通道未写 M5 代码。

### M6：判定

- `usage_dimensions`（基线 `ck-server/tests/usage_dimensions.rs`）：只用上游侧 ingress 与 `usage_snapshot::read`；`read` 不在 ck-provider（`usage_snapshot.rs` 迁入时已裁掉），输入不齐，不迁；随带来 `usage_snapshot::read` 的通道（L3b/V11）。
- `respond::{sse, write_upstream_headers, write_error_headers}`、`inference::errors::{compact_json, openai_stream_body}`：基线调用方是 ck-server 的 `inference/{claude,gemini,openai,dispatch}.rs` 与 `realtime/websocket_requests.rs`，均不在 ck-translate 范围，留给 L5。

### 最终命令（M4 之后）

`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets --locked -- -D warnings` 通过；`cargo test --workspace --locked`：1311 通过、0 失败、6 忽略（ck-translate 642）；`tools/check-crate-deps.sh` 通过；角色检查 0 行。
