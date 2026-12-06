# 首个纵向切片实施计划（任务 1.4）

本文是任务 1.4 的实施计划，不是实现证据。来源基线为 prep-cook/cooker `546ca49d`（下文 `@546ca49d`），只读副本在 `/var/tmp/cooker-baseline-546ca49d`。

## 1. 范围

### 纳入

- 入口：`POST /v1/chat/completions`，客户端协议与出口协议都是 OpenAI Chat Completions。
- 首版采用 `stream: true`。它同时覆盖 SSE 透传和“usage 在末尾到达”：上游最后一个 chunk 才带 usage，客户端已收到正文后才结算。
- `stream: false` 作为本任务内紧随其后的下一步（§8 第 9 步）。它不只是客户端成帧不同：上游请求为 `stream: false`（`ChatEgress.upstream_stream = false`，不加 `stream_options`），响应 ingress 为 `BodyMode::Buffered`，客户端为 `Framing::Json` 与 `respond::json`（来源 `openai_compat_exec.rs:271-293`；`Relay::chat` 只在流式时加 `include_usage`）。
- 一个控制 key，以新的控制键记录引用关联额度；一个 OpenAI-compatible 上游实例（测试与人工运行都用本地 mock）；一条固定路由：公开模型名 → 一个目标。
- 早期准入：key 有效性、额度余额、额度保存故障状态，在读取 body 与任何上游请求之前完成。
- ck-quota 内存扣减、单 owner 后台原子 JSON 保存、保存失败暂停准入、重启恢复、正常关闭排空。
- provider 转换：Chat 请求 egress 编码、上游模型名替换、流式时向上游强制 `stream_options.include_usage: true`（用于结算）、上游 bearer key 与 base URL。客户端自己的 usage 选择在改写前保留：只有原请求带 `stream_options.include_usage: true` 的客户端才收到聚合 usage chunk（来源 `openai_compat_exec.rs:441-442`、`ck-server/src/inference/streams/protocol.rs:247-258` 读原客户端请求且默认 false、`codec/chat/egress.rs:137-139` 无选择时不输出 usage chunk）。
- 每请求一行脱敏日志；请求 ID 为 u64，可回绕但不复用活动值。

### 不纳入（各自归属后续任务）

- 其他 provider 与协议、Anthropic/Gemini/Responses 入口（6.x、7.x）；E1 不涉及本切片，因为本切片没有 Claude 客户端经非 Claude 上游的路径。
- 目录合成、前缀/别名全量规则、候选合并、随机与 session 粘性、显式优先级（5.1–5.5）；本切片只有一条配置写死的路由。
- 上游凭据配额观察、冷却、并发槽位（4.1 的上游域）、重试与 failover（3.3）；单目标失败直接返回。
- 充值、重置、换值、删除恢复（4.6）；只做显式初始化。
- 流续传、`StreamId` 注册表、Responses 状态、session、管理 API、dashboard、TUI、配置 SQLite 持久化（2.x 续传部分、8.x、9.x）。
- OpenAI-compatible 的 thinking 后缀、兼容改写、prompt cache key、payload rules、GLM 适配（6.1 余下部分）。
- 本地 tokenizer 与 `Counted::Local`：不迁移（4.7、决定 E1 不适用）。

### 触及但不勾选的 acceptance.md 行

本切片只迁移这些行的一部分，全部保持 `[ ]`：3.1 的 OpenAI-compatible 行（只含 Chat 文本生成）、3.2 的 Chat Completions 入口行、3.3 的 streaming/non-stream 行、3.10 的日志与脱敏行、3.11 的 ck-stream 存储行（随 ck-stream 整体迁入，测试同行）。tasks.md 的 2.1、3.1–3.4、4.1–4.5、5.1、6.1 同样不勾选，只在 verification.md 记录已迁入的部分。

## 2. crate 与依赖边

按 design §4，只为本切片真正有代码的模块建 crate。新 crate 均为 workspace 成员，版本沿用 `0.0.0`。

| crate | 本切片拥有 | 来源@546ca49d | 迁移方式 | 理由 |
| --- | --- | --- | --- | --- |
| `ck-stream` | append 流、租约、scratch、帧池 | `crates/ck-stream` 全部 | 整体复制，连同其 15 个测试文件与 `bench/stream` | Chat codec 的读写全部经过 `ck_stream::{Store, Writer, Reader, ScratchLease}`；2.1 迟早整体迁入，切成子集反而要改 PR #174 的门禁 |
| `ck-provider` | Chat codec（规范化请求视图、egress、ingress、usage）、OpenAI-compatible 适配器、上游 HTTP 发送、attempt producer、规范化 usage 快照 | `ck-translate/src/codec/{mod,document*,encode,event,identity,internal,json*,source*,sse,table,usage,provenance*}.rs` 与 `codec/chat/`、`ck-translate/src/boundary.rs`；`ck-exec/src/openai_compat_exec.rs` 的 `chat`、`send`、`Relay::{new,prepare,chat}` 精简版；`ck-exec/src/openai_compat_payload.rs` 用到的写字段函数；`ck-exec/src/upstream.rs`、`openai_compat_http.rs`、`openai_compat_headers.rs`；`ck-exec/src/pipeline.rs` 的 `Producer`；`ck-server/src/observability/usage_snapshot.rs` 的 `CanonicalUsage`、`observe`、`snapshot` | 复制后删除未用分支，函数体不改写；保留各文件内单元测试 | design §4：codec 与规范化视图随转换实现归 ck-provider 的 codec 边界，provider 标准化 usage 一次 |
| `ck-quota` | 控制键余额、`live_revision`/`saved_revision`、准入判定、结算、故障状态、单 writer 调度 | 新代码（旧工程没有客户端额度）；结构遵循 design §7–§8 | 新增，附单元与集成测试 | 额度算法唯一 owner |
| `ck-utils` | `atomic_json`：私有目录/文件、临时文件 + `sync_all` + 同目录 rename + 目录 sync、进程文件锁 | `ck-server/src/store/config_store/published.rs` 的 `install`、`replace`、`sync_directory`、`private_dir`、`private_file`、`owned`；`ck-exec/src/codex_siwc_bind.rs` 的 `try_lock`/`open_lock_file` | 复制函数与相关测试（含 `credential_store.rs` 的 `save_replaces_fifo_symlink_without_reading_target` 思路），改为 JSON 字节入参 | design §11：ck-utils 只做技术存储 |
| `ck-data-control` | `RequestId` 分配与占用集合、`RequestContext`/`AttemptContext`、准入编排、固定路由结果、结算顺序的决定与完成令牌 | `dispatch/attempt.rs` 的结算顺序（精简）；`RequestId` 为新代码（3.1） | 新写，按旧顺序 | 数据控制编排的唯一 owner；名称按 2026-11-18 决定为 `ck-data-control` |
| `ck-server` | 接入边界：axum 路由、body 读取与限制、控制 key 提取、客户端 SSE egress、请求日志与脱敏；`flow` 模块中的服务所有 finalizer 与 `Settled` | `inference/streams.rs` 的 `Exchange`/`Settled`（含 `Settlement.discard: Vec<ck_stream::Writer>`，`streams.rs:115-117`）与 `dispatch/attempt.rs:459-510` 独立 spawn 的 finalizer；`ck-server/src/net/access.rs` 的 `authenticate`、`bearer`、`query_get`；`inference/openai.rs` 的 `chat_completions`、`read_body`/`decode_body`、`ChatSse`；`http/egress.rs`、`http/respond.rs` 的 `sse`/`stream`/`error_detail`；`ck-wire/src/redact.rs`、`redact_scan.rs` | 复制函数与 `access.rs`、redact 的现有测试 | 接入边界不拥有选择算法与额度 |
| `ck-config` | 本切片配置结构、YAML 解析与校验、不可变运行视图 | `ck-core/src/config.rs` 中 `server`、`access.api-keys`、`api-keys.openai-compatibility` 的解析与其测试 | 复制相应解析段，删去其他节 | design §4：配置结构 owner；SQLite 持久化不在本切片 |
| `cooker`（已有） | 组装层：读配置、构造各模块、注入 ck-utils 适配器、启动与关闭顺序、`quota init` 子命令 | `crates/cooker/src/main.rs` 的启动/关闭骨架 | 改写骨架 | 应用组装层 |

不建 `ck-translate`：本切片是 Chat → Chat，没有可编排的协议对。第二个协议对出现时（design §15 第 4 步、任务 2.2）再建，届时依赖方向为 `ck-translate -> ck-provider`。不建 `ck-model-catalog`、`ck-wire`、`ck-core`：本切片不需要目录，用到的 `ck-wire::json` 写字段函数随 `openai_compat_payload` 一起进 ck-provider。

依赖边（箭头指向被依赖者，无环）：

```text
cooker -> ck-server, ck-data-control, ck-provider, ck-quota, ck-utils, ck-config
ck-server -> ck-data-control, ck-provider, ck-quota, ck-config, ck-stream
ck-data-control -> ck-quota, ck-config
ck-provider -> ck-stream
ck-quota -> (无 workspace 依赖)
ck-utils -> (无 workspace 依赖)
ck-config -> (无 workspace 依赖)
```

ck-data-control 不依赖 ck-provider 与 ck-stream（design §4：它产生决定，应用驱动调用 provider，再提交结果）。`Settled` 持有具体的 `ck_stream::Writer`，因此留在 ck-server 的 `flow`，由驱动方做具体流清理；ck-data-control 只发出并接收不透明的完成令牌。驱动一次请求的应用流程本切片放在 `ck-server` 的 `flow` 模块：它读 ck-data-control 的决定、调用 ck-provider、把 provider 的 `CanonicalUsage` 换成 ck-quota 的结算输入后提交。该模块变大或出现第二个入口时再移入组装层。

服务所有的 finalizer（沿用 `dispatch/attempt.rs:459-510` 的独立 spawn，纳入关闭用的 `TaskTracker`）是 producer 结束、usage 结算和所持守卫（`RequestId` 占用、请求/响应流租约、`Settled`）的唯一 owner。它不依附 HTTP 响应 body：客户端断开只关闭 reader，finalizer 照常等 producer 结束、读 usage、结算一次后再释放守卫。

ck-quota 定义保存接口（一个 `save(snapshot) -> io::Result<()>` 与 `load()`），组装层用 ck-utils 实现它；ck-quota 与 ck-utils 互不依赖（design §4）。外部依赖沿用旧 `Cargo.lock` 版本：tokio、axum、hyper、bytes、futures-util、serde、serde_json、serde_yaml_ng、wreq、libc、parking_lot、tracing、tracing-subscriber、zstd、uuid。

## 3. 单个请求的数据流

| 步 | 动作 | owner | 来源/要点 |
| --- | --- | --- | --- |
| 1 | 接收请求，取控制 key，候选顺序同旧工程：`Authorization`（`Bearer` 前缀可选）、`x-goog-api-key`、`x-api-key`，然后 `?key=`、`?auth_token=` | ck-server | `net/access.rs::authenticate`（`:61-66`）；缺少/无效 key 返回旧工程的 401 OpenAI JSON 错误信封与原文本，不读 body |
| 2 | key 值 → 控制键记录引用；分配 `RequestId`（u64，原子递增可回绕，在占用集合中取得占用权，冲突则取下一个，集合满则拒绝） | ck-data-control | design §10；占用由一个 RAII guard 持有，最后持有者释放时归还 |
| 3 | 早期准入：启用额度的记录要求 余额 > 0 且保存无故障；记录未初始化则拒绝；未启用额度的旧式 key 按原准入 | ck-quota 判定，ck-data-control 编排 | 拒绝发生在消费 body 之前、不等待 body 字节，无上游请求。状态码（2026-11-18 决定，均用现有 OpenAI 错误信封）：余额不足 429 `insufficient_quota`，存储故障 503 `quota_storage_unavailable`，未初始化 403 `quota_not_initialized`；旧鉴权与上游错误不变 |
| 4 | 读 body（含 zstd 与 `server.max-request-body-bytes` 限制），取 `model` 与 `stream` | ck-server | `openai.rs::read_body`、`decode_body` |
| 5 | Chat 请求 ingress 解码到请求流，按 `"client"` 能力 fence；非法请求本地 400，不发送 | ck-provider（codec） | `dispatch/exchange.rs::prepare`/`fence` 的顺序；请求与响应流都在 ck-stream |
| 6 | 固定路由：公开模型名等于配置的 `alias` 则得到唯一 `BoundTarget`（上游实例、上游 key 引用、实际模型名、适配器 = openai-compatible）；不匹配则本地拒绝 | ck-data-control | design §5 的固定结果；不按斜杠猜 provider；5.1 完整规则后续替换此处 |
| 7 | 建 `AttemptContext #1`；目标 fence；先从原客户端请求记下 `stream_options.include_usage`（缺省 false），再 Chat egress 编码上传；设置上游模型名；流式时向上游强制 `stream_options.include_usage: true` | ck-provider | `openai_compat_exec.rs::chat`、`Relay::chat`（只保留模型名与 include_usage 两步，`:441-442`）；客户端选择由 `streams/protocol.rs:247-258` 的读法保留，交给步 9 的 egress |
| 8 | POST `<base-url>/chat/completions`，上游 bearer key，自定义头不在本切片；非 2xx 按旧 `status_error` 成为 attempt 失败 | ck-provider | `openai_compat_exec.rs::send`、`upstream.rs`；客户端 key 永不到达上游 |
| 9 | producer 把上游 body 送入 Chat ingress，写响应流；客户端 reader 用 Chat SSE egress 写给客户端，首个可交付字节即 commit；客户端未选择 usage 时 egress 不输出聚合 usage chunk | ck-provider（producer、egress 编码），ck-server（HTTP 响应） | `pipeline.rs::Producer`、`http/egress.rs::deliver`、`openai.rs::ChatSse`、`codec/chat/egress.rs:137-139`；producer 不因慢客户端暂停，不随客户端断开停止 |
| 10 | 响应流终态后，服务所有的 finalizer 用独立于客户端的 usage reader 读最后的规范化 usage，形成自持有快照 | ck-server `flow` 的 finalizer，usage 解析归 ck-provider | `usage_snapshot.rs::observe`/`snapshot`；累计快照替换不求和 |
| 11 | 结算：扣减量 = 上游 `total_tokens`；未报告 total 但报告了输入与输出时取二者之和；都未报告则扣 0 并标记 `unreported`。余额按 `remaining.saturating_sub(charged)` 更新，`live_revision += 1`，该 attempt 的 scope 标记已结算 | ck-quota（算法），finalizer（提交） | design §7；失败 attempt 若已产生 usage 同样结算一次；客户端断开不影响结算 |
| 12 | 客户端响应不等待保存结束；内存扣减完成即可让客户端完成门放行 | ck-data-control | design §6 的完成门，不等 fsync |
| 13 | 后台唯一 writer：取 `live_revision` 的完整镜像，在 `spawn_blocking` 中编码 JSON → 私有临时文件 → `sync_all` → 同目录 rename → 目录 sync，成功后推进 `saved_revision`；写入期间有新修订则再存最新状态 | ck-quota 调度，ck-utils 执行 | design §8；不为每个请求排队一次写入 |
| 14 | 保存失败：标记故障，启用额度的新请求在步 3 拒绝；在途请求继续收尾并更新内存；writer 按退避重试，成功保存当前状态后解除故障 | ck-quota | design §8；退避 1 s 起翻倍、上限 30 s，由 writer 拥有，可被关闭取消，时钟可注入以便测试不真实睡眠 |
| 15 | 每请求写一行日志：请求 ID、控制键记录引用（不含 key 值）、公开路由、上游实例与实际模型、状态、耗时、usage 或 `unreported`、扣减量、`live_revision`/`saved_revision`；错误文本经脱敏 | ck-server | design §13；`redact.rs`；请求 ID 不作指标标签 |
| 16 | 请求结束：finalizer 结算后释放响应流与请求流租约，归还 `RequestId` 占用 | finalizer 释放，ck-data-control 拥有占用集合 | 不等额度落盘；不依附 HTTP body 的生命周期 |

重启：组装层启动时取额度文件的进程锁，载入最后完整镜像；`live_revision = saved_revision = 文件修订`。文件损坏或格式不支持时拒绝启动；配置引用了但文件中没有的记录保持“未初始化”，该 key 被拒绝，不自动补满。

正常关闭：SIGTERM/SIGINT 后停止接受连接与新准入 → 等待在途 producer 与 usage reader 结束（`TaskTracker`）→ 排空额度 writer，包括正在运行的 blocking 写入 → 释放文件锁。未能保存则以非零退出码报告未完成的关闭，不声称已保存。

## 4. 配置

沿用旧工程 v8 YAML 的键名（`docs/CONFIGURATION.md@546ca49d` 的 `server`、`access`、`api-keys.openai-compatibility`）。本切片只识别下列键，其他键拒绝并报错，不静默忽略。

```yaml
server:
  host: 127.0.0.1
  port: 9100
  max-request-body-bytes: 67108864
access:
  api-keys: [legacy-key]          # 旧形式：不启用额度，按原准入
  control-keys:                   # 新增（2026-11-18 决定）：启用额度的控制键记录
    - ref: demo                   # 稳定记录引用，额度文件按它关联
      key: demo-key
quota:
  directory: /var/tmp/cooker-slice1/data   # 必填绝对路径；相对路径按配置文件所在目录解析
api-keys:
  openai-compatibility:
    - name: mock
      base-url: http://127.0.0.1:18081/v1
      keys:
        - api-key: sk-mock-upstream
      models:
        - name: up-model
          alias: fast
```

- 本切片只接受一个 `openai-compatibility` 条目、一个上游 key、一个 `models` 条目；多于一个时启动报错并指向后续任务，不静默取第一个。
- `alias` 是公开路由名，`name` 是实际上游模型名；没有 `alias` 时公开名等于 `name`，与旧 `compat_models` 一致。
- 校验（2026-11-18 决定）：`ref` 与 `key` 都不能为空；`ref` 唯一；同一 key 值不能重复出现，包括同一列表内与两个列表之间。余额按 `ref` 存档。旧 `access.api-keys` 不变且不限额。
- 额度目录必须显式配置，没有默认目录；存在 `control-keys` 而未配置 `quota.directory` 时启动报错。相对路径按配置文件所在目录解析。
- 目录内文件：`quota.json`（完整镜像）与相邻的固定锁文件 `quota.json.lock`；锁文件的 inode 在保存期间从不替换或删除，只有 `quota.json` 经同目录 rename 替换；临时文件为 `.quota-<uuid>.tmp`。
- 两个列表都为空时沿用旧行为（任何人可访问），并在启动时警告。
- 与旧工程的差异：旧工程首次启动把 `config.yaml` 导入配置数据库，之后不再读 YAML。本切片没有配置 SQLite，每次启动只读 YAML；这是临时状态，由 9.1 恢复旧语义，verification.md 须写明。
- CLI：服务仍用 `cooker --config <path>` 启动（旧入口形式）；新增 `cooker quota init --config <path> --ref <ref> --tokens <u64>`，在服务未运行时（持有同一文件锁）建立记录。记录已存在时拒绝，充值与重置属于 4.6。旧 `config_cli.rs` 已用 clap 子命令，新增子命令与其并存。

额度文件内容（只含引用与余额，不含 key 明文或身份）：

```json
{"format": 1, "revision": 7, "records": {"demo": {"remaining": 93}}}
```

## 5. 测试计划

网络只用本地 mock；文件用真实私有临时目录（`TMPDIR` 下新建、权限 0700）。mock 上游沿用 `ck-server/tests/openai_compat_routes.rs@546ca49d` 的 `upstream`/`serve` 写法（axum fallback、记录路径/鉴权/body、可配置 SSE）。

### 5.1 先失败后通过的端到端测试（`crates/cooker/tests/slice_chat.rs`）

在当前骨架上先提交并运行，记录失败输出（骨架没有路由，连接被拒或 404），实现后通过。每个用例启动一个进程内组装的服务。

| 用例 | 断言 |
| --- | --- |
| `stream_reaches_client_then_debits_reported_total` | 余额 100，mock 末块 usage total 7：客户端收到正文、`data: [DONE]`；上游收到实际模型名、`stream_options.include_usage`、上游 key，且未收到客户端 key；余额变为 93；最终文件 `remaining` 为 93 |
| `client_without_usage_opt_in_gets_no_usage_chunk_but_is_charged` | 客户端请求不带 `stream_options`：上游仍收到 `include_usage: true`，客户端流中没有聚合 usage chunk，余额照样按上游 usage 扣减 |
| `client_with_usage_opt_in_gets_the_usage_chunk` | 客户端请求带 `stream_options.include_usage: true`：客户端收到 usage chunk，扣减一次 |
| `non_stream_uses_a_buffered_upstream_and_debits_usage` | `stream: false`（§8 第 9 步加入）：上游收到 `stream: false` 且无 `stream_options`，mock 返回 JSON 与 usage，客户端得到 JSON；余额按上游 usage 扣减；保存被屏障阻塞时响应仍完成 |
| `refusal_does_not_wait_for_the_body` | 发送完整请求头与不完整 body（保持连接不发剩余字节）：余额耗尽、记录未初始化、保存故障三种情况都立即得到 429/403/503 的 OpenAI 错误信封，mock 未收到请求 |
| `client_disconnect_still_settles_once` | 客户端收到第一个内容 chunk 后断开，mock 随后发送最终 usage：恰好一次扣减、一次保存；之后 `RequestId` 占用与流租约都已释放（占用集合与 `Store` 计数回到基线） |
| `zero_balance_is_refused_without_upstream_call` | 余额 0：返回本地错误，mock 未收到任何请求，日志含记录引用而不含 key 值 |
| `invalid_key_and_uninitialized_record_are_refused` | 无效 key → 401；配置了 `ref` 但未 `quota init` → 拒绝；均无上游请求 |
| `legacy_key_keeps_original_admission` | `access.api-keys` 的旧 key 不受额度限制，请求成功且额度文件不变 |
| `missing_usage_charges_zero_and_is_marked` | mock 不发 usage：余额不变，日志标记 `unreported` |
| `overspend_reaches_zero_then_refuses` | 余额 5，两个并发请求在 mock 处用屏障同时准入，分别返回 8 与 3：余额为 0，第三个请求被拒绝（design §7 例） |
| `upstream_failure_is_not_charged_or_retried` | mock 返回 500：客户端得到旧工程形状的错误，mock 只收到一次请求，余额不变 |
| `usage_before_truncation_is_charged_once` | mock 发出带 usage 的 chunk 后重置连接：客户端以错误帧结束，usage 只结算一次 |
| `response_does_not_wait_for_a_blocked_save` | 保存接口用测试屏障阻塞：响应完成，第二个请求按最新内存余额准入，`saved_revision < live_revision`；放行后两者相等 |
| `save_failure_pauses_admission_until_recovered` | 真实目录改为 0500 使临时文件创建失败：新请求得到存储不可用错误（不是余额不足），在途请求完成；恢复 0700 后重试成功，准入恢复，余额未重复扣减 |
| `restart_restores_saved_balance` | 正常关闭后重建服务：余额为关闭前值 |
| `crash_before_persistence_restores_the_last_saved_balance` | 服务作为子进程运行：已保存余额 7，保存被屏障阻塞期间内存扣减到 4，然后 `SIGKILL` 子进程（不经正常关闭）；用同一真实私有目录重启：余额为 7，既不是 4，也不是新授额 |
| `shutdown_waits_for_the_running_save` | 保存阻塞时触发关闭：关闭未完成；放行后关闭完成且文件为最新修订 |
| `secrets_stay_out_of_logs` | 捕获日志：不含客户端 key 与上游 key，含请求 ID、`ref`、路由、扣减量与两个修订 |

### 5.2 ck-quota 单元与集成测试

- 并发扣减：16 个任务各结算 1000 次，总扣减等于上报之和（未达下限时）或余额停在 0（超额时），无丢失更新、无下溢。
- 同一 scope 重复结算被拒绝；累计快照只取最后一个。
- 扣减量规则：only total、only input+output、都缺失（扣 0 且 `unreported`）、total 与明细并存（只用 total）。
- 余额为 0 时已准入请求的结算仍可提交，不会拒绝已准入请求。
- writer：旧保存完成只推进 `saved_revision`，不覆盖内存；写入期间的多次扣减合并为一次后续保存；任何时刻只有一个 blocking 写入。
- 故障：注入写入、rename、目录 sync 失败，各自进入故障状态；目录 sync 失败不假设已持久。
- 恢复：损坏 JSON、未知 `format`、缺少已启用记录均不恢复满额；第二个进程取锁失败。
- 重试：注入时钟验证退避为 1、2、4… s、上限 30 s，不真实睡眠；关闭时取消等待中的重试，但不取消正在运行的 blocking 写入。
- 锁文件：连续多次保存前后 `quota.json.lock` 的 inode 不变且从未被删除；`quota.json` 的 inode 随每次替换改变。
- ck-utils：临时文件与目标文件权限 0600、目录 0700、不跟随符号链接、失败后清理临时文件（从 `published.rs` 的测试与 `testing::installation_effects` 注入点改写）。

### 5.3 RequestId（3.1 子集）

用泛型宽度或可注入上限形成小整数域（如 4 个值）：回绕后跳过仍占用的值；全部占用时明确拒绝；释放后可复用。

### 5.4 随迁移代码带来的旧测试

- `ck-stream` 全部测试（池测试需 `TMPDIR=/dev/shm`）与 `bench/stream` 的 `cargo test` 和 `gate.py --self-test`。
- ck-translate 的 Chat codec 测试：`tests/chat_codec.rs`、`tests/boundary_codec.rs`、`tests/request_fidelity.rs` 中只涉及 Chat 的用例，以及被迁移文件内的单元测试；不能迁移的用例在 verification.md 列出原因。
- ck-exec：`openai_compat_tests.rs` 与 `openai_compat_payload` 内与保留函数相关的单元测试；`pipeline.rs` 的单元测试。
- ck-server：`openai_compat_routes.rs` 的 `streaming_requests_usage_and_ends_with_done`、`a_stream_without_a_finish_reason_ends_with_an_error`（改写到新组装），`alias_routes_to_configured_upstream_with_its_key` 的 `up-model` 分支（GLM/effort 分支属 6.1）；`net/access.rs` 的鉴权测试；`stream_usage.rs` 中不依赖 `usage_record` 的用例。
- ck-core：`config.rs` 中 `server`、`access.api-keys`、`openai-compatibility` 解析测试。

### 5.5 额度相关 hunk 的逐一消融（High）

每项单独回退后至少一个列出的测试必须失败，结果记入 verification.md：

1. 早期准入不查余额 → `zero_balance_is_refused_without_upstream_call`。
2. 早期准入不查保存故障 → `save_failure_pauses_admission_until_recovered`。
3. 未初始化记录按满额或不限额处理 → `invalid_key_and_uninitialized_record_are_refused`。
4. 饱和减改为普通减 → `overspend_reaches_zero_then_refuses`、并发单元测试。
5. 去掉单次结算标记 → `usage_before_truncation_is_charged_once`、重复 scope 单元测试。
6. usage 缺失时不标 `unreported` 或扣非零 → `missing_usage_charges_zero_and_is_marked`。
7. total 与明细叠加 → 扣减量规则单元测试。
8. 响应等待保存完成 → `response_does_not_wait_for_a_blocked_save`。
9. 旧保存完成时把内存恢复成旧快照 → writer 单元测试。
10. 保存前跳过 `sync_all` 或目录 sync → ck-utils 注入测试（按失败注入点断言调用顺序）。
11. 损坏文件恢复成满额 → 恢复单元测试。
12. 关闭不等 writer → `shutdown_waits_for_the_running_save`。
13. 准入移到读 body 之后 → `refusal_does_not_wait_for_the_body`。
14. usage 结算挂在客户端 HTTP body 上而非服务所有的 finalizer → `client_disconnect_still_settles_once`。
15. 内存扣减后同步写盘或在崩溃前假装已保存（例如启动时以内存快照覆盖文件） → `crash_before_persistence_restores_the_last_saved_balance`。
16. 不保留客户端 usage 选择（总输出或总不输出 usage chunk） → 两个 usage 选择用例。
17. 非流式仍向上游请求流式或仍加 `stream_options` → `non_stream_uses_a_buffered_upstream_and_debits_usage`。

## 6. 人工运行

本切片新增 `tools/mock-openai.py`（只用 Python 标准库）：监听给定端口，`POST /v1/chat/completions` 对 `stream: true` 返回两个内容 chunk、一个只带 usage 的 chunk（`prompt_tokens` 5、`completion_tokens` 2、`total_tokens` 7）和 `data: [DONE]`，对非流式返回含同样 usage 的 JSON。它不访问网络。

```sh
cd /home/xz/Code/ai/cooker-next
cargo build --release --locked
mkdir -m 700 -p /var/tmp/cooker-slice1/data
cp docs/examples/slice-1.yaml /var/tmp/cooker-slice1/config.yaml   # 内容同 §4，quota.directory 为 /var/tmp/cooker-slice1/data
python3 tools/mock-openai.py 18081 &
target/release/cooker quota init --config /var/tmp/cooker-slice1/config.yaml --ref demo --tokens 100
target/release/cooker --config /var/tmp/cooker-slice1/config.yaml &
curl -sN http://127.0.0.1:9100/v1/chat/completions \
  -H 'Authorization: Bearer demo-key' -H 'Content-Type: application/json' \
  -d '{"model":"fast","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}'
cat /var/tmp/cooker-slice1/data/quota.json
```

预期：

- curl 输出 mock 的 SSE 内容 chunk（`"model"` 为 mock 返回值）、usage chunk（因为请求带了 `include_usage`；去掉它则没有 usage chunk，扣减不变），最后一帧为 `data: [DONE]`。
- 服务日志一行，含 `ref=demo`、`route=fast`、`target=mock/up-model`、`charged=7`、`live_revision`、`saved_revision`，不含 `demo-key` 与 `sk-mock-upstream`。
- 数秒内 `/var/tmp/cooker-slice1/data/quota.json` 为 `{"format":1,"revision":2,"records":{"demo":{"remaining":93}}}`（`quota init` 为修订 1）。
- 共 14 次请求后余额为 2（100 − 98）；第 15 次仍被准入（余额大于 0），上游报告 7，余额饱和到 0；下一次请求得到本地余额不足错误，mock 未收到该请求。
- `kill -TERM` 服务后退出码 0，重新启动后余额不变。

verification.md 记录上述命令的实际输出。附上的示例配置放在 `docs/examples/slice-1.yaml`。

## 7. 风险与已定事项

### 已定（2026-11-18，owner 决定与审查确认）

1. 数据控制 crate 名为 `ck-data-control`（design 与 proposal 已同步）。
2. 启用额度的 key 在新增的 `access.control-keys: [{ref, key}]` 中，余额按 `ref` 存档；旧 `access.api-keys` 不变且不限额；空 `ref`/`key` 与重复 key 值（含两列表之间）拒绝（§4）。
3. 拒绝码：余额不足 429 `insufficient_quota`，存储故障 503 `quota_storage_unavailable`，未初始化 403 `quota_not_initialized`，均用现有 OpenAI 错误信封；旧鉴权与上游错误不变。
4. 保存重试：1 s 起指数退避、上限 30 s，由 writer 拥有，可取消，时钟可注入。
5. 额度目录必须显式配置，无默认目录；`quota.json` 加相邻固定锁文件 `quota.json.lock`，保存期间锁文件 inode 从不替换或删除（§4）。
6. 扣减量：`total_tokens` 优先，否则输入 + 输出，否则 0 并标记 `unreported`（design §7）。

### 风险

- **codec 体量**：Chat codec 与其共用部分约 15k 行，只依赖 `ck_stream`（加 `crate::boundary`）。按模块整体复制比逐函数裁剪更安全；裁剪只删除整个未引用模块（media、live、multipart 等），由编译器与迁移测试确认。
- **wreq 与构建依赖**：沿用 wreq 意味着 BoringSSL：Dockerfile 的 base 阶段要恢复 cmake、clang、libclang-dev、perl，构建时间与镜像体积增加。不换成其他 HTTP 客户端，因为这会改变上游 TLS 指纹与旧行为。
- **旧的 attempt 编排深度耦合 `Runtime`**：`dispatch/attempt.rs`、`streams.rs` 依赖 `runtime::state`、`usage_record::Tracker`、`responses_state`。本切片只搬 `Settled` 与结算顺序，其余在 3.3 完整迁移；实现时若发现必须搬更多，在 verification.md 记录而不并入新的 Runtime。
- **临时配置语义**：每次启动读 YAML 与旧的“首次导入数据库”不同，切片不能作为配置兼容证据。
- **THIRD-PARTY-NOTICES** 仍未生成，依赖增加后发布前必须补齐（已在 1.3 记录）。

## 8. 规模与实施顺序

估算（行数含测试）：

| 部分 | 方式 | 约行数 |
| --- | --- | --- |
| ck-stream | 整体复制 | 5,200 源码 + 测试与 bench |
| ck-provider codec（core + chat + boundary） | 复制后删除未用模块 | 13,000–15,000 |
| ck-provider OpenAI-compatible、发送、producer、usage 快照 | 复制并精简 | 2,000–2,500 |
| ck-server 入口、egress、日志、脱敏、`flow` | 复制 + 少量新写 | 1,800–2,200 |
| ck-config（子集） | 复制解析段 | 500–700 |
| ck-quota | 新写 | 700–1,000 |
| ck-utils `atomic_json` | 复制函数 | 300–400 |
| ck-data-control | `Settled` 复制 + 新写 | 500–700 |
| 组装层、CLI、端到端测试、mock 脚本、示例配置 | 新写 | 1,200–1,500 |

新写代码约 3,000–4,000 行，其余为可追溯到 `546ca49d` 的复制。每个复制文件头注明来源路径与 SHA。

实施顺序（每步一个可审查、可编译的签名提交）：

1. 提交 §5.1 的端到端测试与 mock 脚本，在骨架上运行并把失败输出写入 verification.md。
2. 迁入 ck-stream 整体，跑其测试与 bench gate self-test。
3. 迁入 ck-provider 的 codec（core + chat）及其测试。
4. 迁入 ck-utils `atomic_json` 与文件锁及其测试。
5. 实现 ck-quota（先写 §5.2 测试），由组装层注入的保存接口在测试中用假实现与真实 ck-utils 各跑一遍。
6. 迁入 ck-config 子集与 ck-data-control（`RequestId`、固定路由、`Settled`）。
7. 迁入 ck-provider 的 OpenAI-compatible 适配器、发送、producer 与 usage 快照。
8. ck-server 入口、SSE egress、`flow`、日志；组装层与 `quota init`；§5.1 的 stream 用例通过。
9. 非流式：上游请求 `stream: false` 且不加 `stream_options`（`ChatEgress.upstream_stream = false`），响应 ingress 为 `BodyMode::Buffered`，客户端为 `Framing::Json` 与 `respond::json`；先提交 `non_stream_uses_a_buffered_upstream_and_debits_usage` 并确认失败，再实现到通过。
10. Dockerfile 恢复 BoringSSL 构建依赖；§5.5 消融；§6 人工运行并记录输出；独立审查。

## 9. 执行轨道

§8 的步骤分成三条可并行的有界轨道，各自在独立 git worktree 中进行，每条轨道一个写入者；最后汇合。

| 轨道 | 内容（§8 步骤） | 输入 | 输出 | 结束状态 | 不得触碰 |
| --- | --- | --- | --- | --- | --- |
| A | 第 1 步：§5.1 端到端用例与 `tools/mock-openai.py`、`docs/examples/slice-1.yaml` | 本计划 §3–§6；`openai_compat_routes.rs@546ca49d` 的 mock 写法 | `crates/cooker/tests/slice_chat.rs`（只依赖 HTTP 与子进程，不依赖未来 crate 的类型）、mock 脚本、示例配置、verification.md 的失败输出 | 编译通过；用例全部按预期失败（连接拒绝或 404），失败原因写入 verification.md | 任何 `crates/*/src`；新 crate；Dockerfile |
| B | 第 4–5 步：`ck-utils` 的 `atomic_json` 与文件锁、`ck-quota` 及 §5.2 测试与 §5.5 中可在单元层面验证的第 4、5、7、9、10、11 项消融 | design §7–§8；本计划 §3 步 3、11–14 与 §4；`published.rs`、`codex_siwc_bind.rs@546ca49d` | `crates/ck-utils`、`crates/ck-quota` 与其测试；消融结果写入 verification.md | 两个 crate 单独 `cargo test`、`clippy -D warnings`、fmt 通过；不含 HTTP、tokio 网络或 ck-stream 依赖 | `ck-stream`、`ck-provider`、`ck-server`、`crates/cooker` |
| C | 第 2、3、7 步：整体复制 `ck-stream`；`ck-provider` 的 codec（core + chat）、OpenAI-compatible 适配器、发送、producer 与 usage 快照 | 本计划 §2 表中来源；§5.4 的旧测试清单 | `crates/ck-stream`、`crates/ck-provider` 与迁入测试；verification.md 记录未迁入的用例及原因 | `cargo test`（ck-stream 池测试用 `TMPDIR=/dev/shm`）、`bench/stream` self-test、clippy、fmt 通过；可以用 mock 上游的单元测试驱动一次 Chat 流 | `ck-quota`、`ck-utils`、`ck-server`、`crates/cooker` |
| 汇合 | 第 6、8、9、10 步：`ck-config` 子集、`ck-data-control`、`ck-server` 入口与 `flow`（finalizer、`Settled`）、组装层与 `quota init`、非流式、Dockerfile、§5.5 其余各项（第 1–3、6、8、12–17 项）消融、§6 人工运行 | A、B、C 的合并结果 | 首个可运行的 curl；轨道 A 的用例全部通过 | 全 workspace `cargo test`、clippy、fmt 通过；Docker check/test/runtime 构建通过；verification.md 记录人工运行输出 | 不重写 B、C 已审查的 crate 公共接口；需要修改时先在 verification.md 说明原因 |

A、B、C 互不依赖，可同时开始。审查力度按风险：轨道 B（额度与持久化，High）单独接受一次不同模型族的独立审查；轨道 A、C 由父代理核验（fmt、clippy、测试、来源路径抽查）；汇合后的切片整体接受一次独立审查。轨道审查只阻断本轨道交付物的缺陷。
