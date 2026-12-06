# 整体迁移图（migration map）

来源基线：prep-cook/cooker `546ca49d`（只读副本 `/var/tmp/cooker-baseline-546ca49d`）。目标：cooker-next master `8ecdd85`。依据：design.md §3（含 2026-11-20 各行；这些行目前只在 `/var/tmp/cnx-P3` 的未提交 design.md 中，行号 design.md:117-122 指该版本）、§4、§14、§15，tasks.md。

## 0. 用法与规则

本图是剩余迁移的唯一工作清单，取代按切片推进的计划（design §3“2026-11-20：不做渐进重构”：中间状态不必可运行或兼容，不保留过渡闸门、过渡视图或旧新两套类型，最后交付完整版本；既有功能完整兼容不变）。`slice-1-plan.md`、`slice-2-plan.md` 是已完成部分的记录；`continuation-design.md` 降为续接与 Responses 的设计输入（§5），不再作为单独切片执行。

每个通道（§4）按下列规则工作：

1. **搬，不重写。** 从 546ca49d 复制代码及其测试（单元测试模块、`crates/*/tests/*.rs`、fixtures），文件头写 `// Source: prep-cook/cooker 546ca49d <path>`（现有约定，例 `crates/ck-provider/src/types.rs:1`），只改接缝；函数体的改动在 verification.md 该通道小节逐条记录。
2. **完成的定义。** 本通道映射行的基线测试在新位置全部通过（§4 每通道列出命令），`cargo build --workspace`、fmt、clippy `-D warnings`、`tools/check-crate-deps.sh` 通过；本通道触及的过渡构造（§3）已删除。中间状态下其他通道的功能可以暂不可用。
3. **不缩小。** 基线有的 provider、协议、入口、配置键、调用方一律迁移；唯一删除项是本地 tokenizer/计数回退（§2 行 E0 与 `tokens.rs` 的 `count`）。保留 ck-translate 的 `token_count` 渲染、上游计数、`local_count_refused`、`tokens::first_party`、model_router 的字节启发式。
4. **审查与风险相称。** High 通道：开工前写一页小计划（接缝、行为 hunk 清单），逐 hunk 消融，换模型家族独立审查；Medium 通道：一次全新上下文的 diff 审查。不做逐通道的先失败端到端测试、人工运行或 Docker 构建；这些在 §6 对完成的整棵树做一次。
5. **依赖版本。** 新增第三方依赖的版本与 546ca49d 的 `Cargo.lock` 相同（`cargo update --precise`），合并时由父代理重新生成锁文件并核对。
6. **会话短。** 每个通道的 worker 先在 verification.md 写完成/剩余清单，按里程碑交接，不续用超大会话。

## 1. 目标 crate 布局与依赖边

基线 7 个 crate 的依赖是 `cooker → ck-server → ck-exec → ck-translate → ck-wire → ck-core`（各 `crates/*/Cargo.toml@546ca49d`）。design §4 要求反转其中两处：协议转换实现与规范化视图归 ck-provider，ck-translate 只编排并调用 ck-provider（“不能原样搬入现有 `ck-exec -> ck-translate` 依赖后，再添加相反依赖”）；ck-model-catalog 调用 ck-provider。

| crate | 拥有（design §4） | 主要来源@546ca49d | 现状@8ecdd85 |
| --- | --- | --- | --- |
| ck-stream | 流存储、租约、保留、限制 | `crates/ck-stream`（8,514 行） | 已整体迁入（8,550 行） |
| ck-quota | 控制 key 余额、上游帐号配额/冷却/并发、档内分发策略、内存结算、保存时机 | 新写额度；`ck-server/src/scheduling/scheduler.rs` 的状态部分、`store/cooldown_store.rs` | 已迁（`crates/ck-quota`，4,633 行） |
| ck-utils | 配置 SQLite 适配、额度 JSON/原子文件适配；不含政策 | `ck-server/src/store/config_store/{db,published,commit}.rs` 的效果部分；私有文件技术 | 只有 `JsonFile`（`crates/ck-utils/src/lib.rs:1-3`） |
| ck-config | 完整配置结构、控制键记录、校验、导入导出、不可变视图；配置资源的领域状态 | `ck-core/src/config.rs`、`config/`；`ck-server/src/store/config_store/{state,resources,encode,history,notifications}.rs` 的领域部分 | 子集（3,689 行），未知键拒绝（`crates/ck-config/src/lib.rs:229-300`） |
| ck-data-control | 请求/attempt 生命周期、准入、路由匹配结果、选择编排、续接与重建决定、DataRef | `ck-server/src/runtime/state.rs` 的决定部分、`scheduling/{session,affinity,lcp}`、`inference/responses_state.rs` 的索引与访问规则 | 部分（3,330 行） |
| ck-provider | 登录、套餐、默认值、能力、候选合并；内部格式 ↔ 上游协议（组装上游请求、标准化上游响应）；内部格式语法与同一协议两侧共用的语法（唯一所有者）；上游错误标准化、认证与传输 | `ck-exec` 全部（除 tokenizer）、`ck-wire`（除 `codex_catalog`）、`ck-translate/src/codec/` 框架与各协议的上游侧角色（`RequestEgress`、`ResponseIngress`、`Capability`）及共用语法、`ck-core/src/{exec,credential,format}.rs`、`registry/dynamic.rs` | 部分（42,730 行：OpenAI-compatible Chat、codec 核心、registry 子集；其中 Chat 客户端侧文件要移出，见 §3 X15） |
| ck-translate（新建） | 客户端协议 ↔ 内部格式：解析客户端请求（`RequestIngress`）、把响应写回客户端（`ResponseEgress`）、选择转换链；调用 ck-provider 的内部格式与共用语法 | 各协议客户端侧角色（`ck-translate/src/codec/chat/` 与原生协议目录中的请求解析与响应写回文件、`codec/multipart.rs`）、Responses 历史展开、`ck-server/src/inference/streams/protocol.rs` 的协议选择；`ck-translate/src/{lib,stream}.rs` 的注册表与 `translate_request` 待 owner 回答（协议对放置） | 不存在（design §3“2026-11-20：ck-translate”“协议转换代码按方向划分”） |
| ck-model-catalog（新建） | 调用 provider 能力接口、用户覆盖、目录兜底、目录视图与客户端投影 | `ck-core/src/registry/{models,devin_models}.json` 与 `devin.rs`、`ck-wire/src/codex_catalog.rs`（Codex 客户端模型目录）、`ck-core/src/config/model_catalog.rs`、`ck-server/src/inference/{model_updater,models}.rs`、AI-gateway 目录来源 | 不存在 |
| ck-server | 接入边界：HTTP/WS、全部路由、管理 API、观测出口、请求流程驱动、组装 | `ck-server` 其余部分 | 部分（4,285 行：Chat 入口与 flow） |
| cooker | 二进制、CLI、TUI、发现、组装 | `crates/cooker` | 装配与 `quota` 子命令（3,461 行） |

**ck-model-catalog 成为 crate 的理由。** 用户 2026-11-17 明确要求“还需要额外一个 ck-model-catalog”，并定下方向“ck-model-catalog 调用 ck-provider 接口，否则 ck-model-catalog 兜底……用户自定义配置优先级最高”（design §3“目录权威”）。它有独立的依赖方向（→ ck-provider）和独立数据（内置目录 JSON 与 AI-gateway fixtures），放进 ck-provider 会形成 provider → catalog 的反向依赖。observability、LLM 数据模块、负载均衡策略按 design §4“不因表中出现一个名称就自动新增一个 crate”分别留在 ck-server、ck-stream、ck-quota/ck-data-control。

**按方向划分（design §3“2026-11-20：协议转换代码按方向划分”）。** 基线 codec 的每种协议实现四个独立角色（`ck-translate/src/codec/mod.rs:5-7@546ca49d`）：`RequestIngress`（客户端请求 → 内部格式）、`ResponseEgress`（内部格式 → 客户端响应）、`RequestEgress`（内部格式 → 上游请求）、`ResponseIngress`（上游响应 → 内部格式），另有目的地 `Capability` 校验（fence）。划分规则：

| 代码 | 归属 | 依据 |
| --- | --- | --- |
| `RequestIngress`、`ResponseEgress` 的实现及只被它们使用的辅助 | ck-translate | 客户端协议 ↔ 内部格式 |
| `RequestEgress`、`ResponseIngress` 的实现及只被它们使用的辅助；目的地 `Capability`（`ChatCapability`、`GlmCapability`、`AnthropicCapability`、`GeminiCapability`、`ResponsesCapability`、`CodexCapability`、`AntigravityCapability`） | ck-provider | 内部格式 ↔ 上游协议；能力属 provider（design §4） |
| 内部格式语法（`codec/{document,event,internal,encode,source,sse,media,provenance,table,usage,identity,json,live}`）与同一协议两侧都用的语法（例 Chat 的 `request_content`/`request_controls`/`provenance`/`reduction`/`aggregate`） | ck-provider（唯一所有者），ck-translate 调用 | owner：共用语法只有一个所有者 |
| 一个文件里同时有两侧角色（`chat/request.rs:173,242`、`anthropic/request.rs:112,228`、`responses/request.rs:119,302`、`gemini/request.rs:111,156`、`audio/response.rs:111,283`、`search/response.rs:90,161`@546ca49d） | 按角色拆文件：客户端侧结构体与其 impl 进 ck-translate，其余留 ck-provider；记作函数体不变的文件拆分 | 只移动，不改写 |
| 直接协议对（`ck-translate/src/` 下 48 个 `<a>_<b>*.rs`，不经内部格式，客户端协议直转上游协议）及其注册表、`translate_request`、`StreamTranslator`/`RequestCtx`/`ResponseCtx` | **待 owner 回答（协议对放置）** | 规则未覆盖：一个函数同时做客户端解析与上游组装 |

§2 的文件级分配按文件名与角色 impl 做初判（T1a/T1b/T1c、T3a/T3b 行）；只被 `request.rs` 混合文件使用的辅助（例 `chat/request_gemini.rs`、`request_json_schema.rs`、`responses/request/` 下除 `write.rs` 外的文件）按实际调用者复核，两侧都用的留在 ck-provider。验收用依赖白名单与一条附加检查：ck-translate 里不得有 `RequestEgress`/`ResponseIngress` 的 impl，ck-provider 里不得有 `RequestIngress`/`ResponseEgress` 的 impl（`grep` 检查，加入 `tools/check-crate-deps.sh`）。

**执行器中的转换调用。** 基线执行器在 `execute` 内部调用 `ck_translate::translate_request` 与 `ck_translate::pair`（`ck-exec/src/translate.rs` 头注释；例 `ck-exec/src/claude.rs:276,936`、`kimi/chat.rs:5,58`）。ck-provider 不能依赖 ck-translate，所以这些调用必须改为由 ck-server 的请求流程在执行器前后调用、或经 ck-provider 定义的 trait 注入。具体形式取决于协议对放置，待 owner 回答。

**目标依赖边（取代 `tools/check-crate-deps.sh` 现有两条断言）：**

| crate | 允许依赖的 workspace crate |
| --- | --- |
| ck-stream、ck-quota、ck-config、ck-utils | 无 |
| ck-data-control | ck-config、ck-quota |
| ck-provider | ck-config、ck-data-control、ck-quota、ck-stream（现状 `crates/ck-provider/Cargo.toml:17-18` 等） |
| ck-translate | ck-provider、ck-stream、ck-config（ck-provider 不得依赖 ck-translate） |
| ck-model-catalog | ck-provider、ck-config |
| ck-server | 以上全部 |
| cooker | 以上全部 |

脚本改为白名单：对每个 crate 运行 `cargo tree -e normal,build -p <crate>`，任一不在白名单的 `ck-*`/`cooker` 即失败（含传递依赖）；另加上文的角色 impl 检查。由通道 L4 在建立 ck-translate 时改写，L6 建立 ck-model-catalog 时补一行。

## 2. 基线模块映射表

行按“文件组”给出：基线路径匹配规则在 scratch 脚本 `/var/tmp/map-work/rules.py`（按行号同名，未入库，可重跑核对；规则与本表一一对应）；行数用 `wc -l` 口径（含注释与文件内测试）。“代码/测试”列：`tests/` 下与 `*_tests.rs`/`tests.rs` 计为测试，其余计为代码（文件内 `#[cfg(test)]` 随文件计入代码）。“现状”列来自 cooker-next 文件头的 `Source: … 546ca49d <path>` 引用（179 个基线文件被引用）：被引用不等于整文件已迁，多数是部分迁移（例 `crates/ck-provider/src/boundary.rs:1-2` 只迁了 `enter`），所以只作上限；精确剩余由通道按函数核对。

| 行 | 通道 | 基线文件组 | 文件 | 代码行 | 测试行 | 目标 crate/模块 | 现状 | 随迁测试 | 任务 | 风险 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| S1 | — | `ck-stream` ck-stream 全部（src、tests） | 36 | 4310 | 4204 | ck-stream（同名） | 已迁（整 crate） | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.1 2.4 10.3 | Medium |
| C1 | L2 | `ck-core` config 凭据合成、可信字段 | 2 | 2194 | 0 | ck-config::credentials（合成）+ ck-provider::credentials（已部分） | 部分：被引用文件 1981/2194 行 | 文件内 `#[cfg(test)]` | 9.1 6.1 | High |
| C2 | L6 | `ck-core` config 目录配置 | 1 | 295 | 0 | ck-config（结构）；ck-model-catalog 读取 | 未迁 | 文件内 `#[cfg(test)]` | 5.2 | Medium |
| C3 | L2 | `ck-core` 上游超时配置 | 1 | 109 | 0 | ck-config::upstream_timeouts（已迁） | 已引用 109/109 行（多为部分迁移，见 §3） | 文件内 `#[cfg(test)]` | 9.1 | Medium |
| C4 | L2 | `ck-core` config 文档/schema/校验/realtime/二进制/时间戳/go_url | 8 | 3900 | 0 | ck-config（结构、校验、视图） | 部分：被引用文件 1971/3900 行 | 文件内测试 + C9；`ck-core/tests/fixtures` | 9.1 | High |
| C5 | L6 | `ck-core` registry（dynamic 前缀/别名/exclusions、devin/models 目录） | 3 | 4050 | 0 | ck-provider::registry（已部分）+ ck-model-catalog（内置目录） | 部分：被引用文件 2199/4050 行 | 文件内测试（已迁部分在 `ck-provider/src/registry_tests.rs`）+ C8 | 5.1 5.2 | Medium |
| C6 | L5 | `ck-core` 执行信封、运行时凭据 | 2 | 801 | 0 | ck-provider::types / credential（已部分） | 已引用 801/801 行（多为部分迁移，见 §3） | 文件内 `#[cfg(test)]` | 6.1 | High |
| C7 | L1 | `ck-core` Format、gostr | 4 | 1344 | 0 | ck-provider::format、ck-config::gostr（已迁） | 已引用 1328/1344 行（多为部分迁移，见 §3） | 文件内 `#[cfg(test)]` | 2.2 | Medium |
| C8 | L6 | `ck-core` devin 目录测试 | 1 | 0 | 25 | ck-model-catalog tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 5.2 | Medium |
| C9 | L1 | `ck-core` Go 二进制字符串向量 | 1 | 0 | 103 | ck-config tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 9.1 | Medium |
| W1 | L1 | `ck-wire` json/gjson、redact、session、gostr（两侧共用） | 9 | 6773 | 704 | ck-provider::{json,redact,session}（已迁） | 已引用 7415/7477 行（多为部分迁移，见 §3） | 已迁（`ck-provider/src/redact_tests.rs` 等）+ W5 | 2.2 | Medium |
| W2 | L1 | `ck-wire` Claude 签名来源、thinking 规则（上游组装与两侧共用） | 19 | 5301 | 1217 | ck-provider::{signature,thinking} | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 2.3 5.5 | Medium |
| W3 | L1 | `ck-wire` payload 规则、schema、mime、自定义头、idle、进程缓存 | 9 | 4897 | 243 | ck-provider::{payload,schema,mime,headers,cache}；idle→ck-server | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 5.5 6.1 | Medium |
| W4 | L5 | `ck-wire` Codex 客户端请求改写（执行器组装上游请求时用） | 2 | 831 | 171 | ck-provider::codex | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.3 | Medium |
| W4b | L6 | `ck-wire` Codex 客户端模型目录（写回客户端的目录投影） | 2 | 1009 | 144 | ck-model-catalog | 未迁 | `codex_catalog_tests.rs`、V21 `codex_models` | 5.2 6.3 | Medium |
| W5 | L1 | `ck-wire` ck-wire tests（json、payload、query、gemini_schema） | 4 | 0 | 625 | ck-provider tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 | Medium |
| T2 | L9 | `ck-translate` Responses 历史展开/截断/拼接（客户端历史 → 内部格式） | 4 | 1176 | 1099 | ck-translate::responses::history | 未迁 | `history_tests.rs`、V19 `responses_state` | 8.1 | High |
| T1b | L4 | `ck-translate` Chat 客户端侧：请求解析（RequestIngress 辅助）、响应写回（ResponseEgress）；图像编辑 multipart 解析 | 11 | 3969 | 0 | ck-translate::chat、ck-translate::multipart | 部分：被引用文件 3365/3969 行 | T6（经两侧的集成测试） | 2.2 | Medium |
| T1a | L1 | `ck-translate` codec 框架：内部格式语法（document、event、internal、encode、source、sse、media、provenance、table、usage、identity、json、live） | 26 | 6983 | 344 | ck-provider::codec（大部已迁） | 已引用 7220/7327 行（多为部分迁移，见 §3） | 文件内测试；集成测试见 T6 | 2.1 2.2 | Medium |
| T1c | L1 | `ck-translate` Chat 上游侧与共用语法：RequestEgress、ResponseIngress、ChatCapability/GlmCapability、content/controls/provenance/reduction/aggregate/accounting；混合文件 `request.rs` | 23 | 6336 | 0 | ck-provider::codec::chat（已迁） | 已引用 6336/6336 行（多为部分迁移，见 §3） | T6（`semantic/`、`boundary_codec`、`chat_codec` 已迁，移到 ck-translate） | 2.2 | Medium |
| T3a | L4 | `ck-translate` 原生协议客户端侧：Messages/Gemini/Responses 的响应写回与请求解析辅助、Responses count 写回、图像编辑表单、视频任务写回、Realtime 客户端事件检查 | 35 | 12101 | 127 | ck-translate::<protocol> | 未迁 | T7（含 goldens/fixtures） | 2.2 7.x | Medium |
| T3b | L1 | `ck-translate` 原生协议上游侧与共用语法：RequestEgress、ResponseIngress、Capability、content/usage/index/schema 名、混合入口文件 | 56 | 16845 | 0 | ck-provider::codec::<protocol> | 部分：被引用文件 189/16845 行 | T7；文件内测试 | 2.2 2.3 7.x | Medium |
| T4 | L4 | `ck-translate` 翻译注册表、translate_request、流适配、SSE 分帧、公共辅助 | 9 | 4022 | 298 | ck-translate（注册表与编排）；`StreamTranslator`、`RequestCtx`/`ResponseCtx` 的归属随协议对放置，待 owner 回答 | 未迁 | T8 | 2.2 | Medium |
| T5 | L4 | `ck-translate` 协议对转换（openai_*、claude_*、gemini_*、codex_*、antigravity_*、interactions_*、responses_*、apply_patch*），客户端协议 ↔ 上游协议直转 | 48 | 41569 | 0 | 待 owner 回答（协议对放置） | 未迁 | T8（`golden`、`sdk_translator`、`live_captures`） | 2.2 | Medium |
| T6 | L4 | `ck-translate` codec 语义/边界/fence 测试（同时经过客户端侧与上游侧） | 39 | 0 | 10916 | ck-translate tests（已迁部分从 ck-provider/tests 移来） | 部分：被引用文件 7799/10916 行 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 | Medium |
| T7 | L4 | `ck-translate` 原生协议 codec 测试与 goldens | 49 | 0 | 15397 | ck-translate tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 7.x | Medium |
| T8 | L4 | `ck-translate` pair/注册表/golden/live captures/overlay 测试 | 8 | 0 | 2505 | 随协议对放置，待 owner 回答 | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.2 | Medium |
| E0 | L5 | `ck-exec` 本地 tokenizer（tiktoken）——唯一删除项 | 3 | 186 | 163 | 删除（4.7） | 不迁（删除） | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 4.7 | Medium |
| E1 | L5 | `ck-exec` provider 核心：Executors、执行契约、pipeline、upstream 分类、代理、duplex、登录存储、OAuth、payload 终结 | 16 | 6478 | 735 | ck-provider（核心，已部分） | 部分：被引用文件 3675/7213 行 | E8（`pipeline/`、`support/` 已迁） | 6.1 3.3 4.7 | High |
| E2 | L5 | `ck-exec` OpenAI-compatible 全部（chat/stream/media/usage/headers/payload）与一次性媒体 | 14 | 4931 | 472 | ck-provider::openai_compat（已部分） | 部分：被引用文件 2568/5403 行 | E8（`exec_openai_compat` 已迁）、V23 | 6.1 7.2 | High |
| E3 | L5 | `ck-exec` Claude（含 login、cloak、utls、配额分类、签名回放） | 29 | 14741 | 3093 | ck-provider::claude | 部分：被引用文件 183/17834 行 | E9 `exec_anthropic*`、V23 `claude_passthrough` | 6.2 2.3 | High |
| E4 | L5 | `ck-exec` Codex（login/device/SIWC/refresh、Responses、compact、WS、图片、quota） | 48 | 14765 | 4485 | ck-provider::codex | 部分：被引用文件 546/19250 行 | E9 `exec_codex*`、V23 `codex_routed_images` | 6.3 7.5 | High |
| E5 | L7 | `ck-exec` Gemini/Vertex/AIStudio/Antigravity/wsrelay | 30 | 13952 | 5213 | ck-provider::{gemini,vertex,aistudio,antigravity,wsrelay} | 未迁 | E10、V24、V19 `aistudio_relay` | 6.4 6.5 6.6 | High |
| E6 | L8 | `ck-exec` xAI（auth/refresh、replay、deferred、WS、媒体） | 20 | 9009 | 2020 | ck-provider::xai（xai_url 已迁） | 部分：被引用文件 739/11029 行 | E11 `exec_xai*`、V22 `xai_usage_cancel` | 6.7 7.3 | High |
| E7 | L8 | `ck-exec` Kimi、Meta、Devin | 39 | 14408 | 2897 | ck-provider::{kimi,meta,devin} | 未迁 | E11 `exec_kimi*`/`exec_meta*`/`device_fixtures`、V23 `kimi_proof_headers` | 6.8 6.9 | High |
| E8 | L5 | `ck-exec` 执行契约/pipeline/OpenAI-compat/GLM/媒体测试 | 11 | 0 | 4311 | ck-provider tests（部分已迁） | 部分：被引用文件 1690/4311 行 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.1 7.2 | High |
| E9 | L5 | `ck-exec` Claude、Codex fixtures | 13 | 0 | 4450 | ck-provider tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.2 6.3 | High |
| E10 | L7 | `ck-exec` Gemini/Vertex/Antigravity fixtures | 8 | 0 | 3157 | ck-provider tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.4 6.5 | High |
| E11 | L8 | `ck-exec` xAI/Kimi/Meta fixtures | 14 | 0 | 5565 | ck-provider tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.7 6.8 6.9 | High |
| V1 | L3 | `ck-server` runtime/state（Lease/Outcome、Exchange/Settled、执行槽位、关闭） | 2 | 9286 | 0 | ck-data-control（决定）+ ck-server（驱动） | 已引用 9283/9286 行（多为部分迁移，见 §3） | V18 `execution_flow`/`stream_pipeline` | 3.1 3.3 3.4 | High |
| V2 | L3 | `ck-server` dispatch/attempt/exchange、错误、Chat 路由、keep-alive、一次性媒体分解 | 9 | 4656 | 0 | ck-server::flow（已部分） | 部分：被引用文件 4077/4656 行 | V18 `routes`/`body_limit_go`/`stream_*` | 3.2 3.3 7.1 | High |
| V3 | L9 | `ck-server` Responses 状态、流续传、live session | 6 | 2783 | 0 | ck-data-control::continuation + ck-server::responses | 部分：被引用文件 975/2783 行 | V19 `responses_state`/`stream_resume`、文件内测试 | 7.4 8.1-8.3 3.4 | High |
| V4 | L6 | `ck-server` model router/judge、模型更新、/v1/models、AA 基准、Codex Alpha Search | 5 | 3893 | 0 | ck-model-catalog + ck-server 路由 | 未迁 | V21 | 5.5 5.2 7.1 | Medium |
| V5 | L8 | `ck-server` 图像/语音/视频/xAI deferred 入口 | 5 | 1731 | 20 | ck-server::media | 未迁 | V22 | 7.2 7.3 | Medium |
| V6 | L3 | `ck-server` Messages、Gemini、Codex models 路由 | 3 | 628 | 0 | ck-server 路由 | 未迁 | V18 `routes`、V24 `gemini_routes` | 7.1 | Medium |
| V7 | L3 | `ck-server` HTTP 边界（body limit、respond、egress、gojson、errors）、路由表、测试支持 | 9 | 2328 | 0 | ck-server（已部分） | 未迁 | V18 `routes`/`body_limit_go` | 3.2 7.1 | Medium |
| V8 | L3 | `ck-server` 客户端 key 检查、逐 attempt 能力绑定 | 2 | 794 | 0 | ck-server::access（已迁）/ ck-provider 能力 | 部分：被引用文件 279/794 行 | 文件内 `#[cfg(test)]` | 3.2 5.2 | High |
| V9 | L10 | `ck-server` 监听器/TLS、RESP 协议、safe mode | 4 | 1318 | 0 | ck-server::net | 未迁 | V20 `resp_protocol` | 9.6 10.2 | Medium |
| V10 | L3 | `ck-server` scheduler、session/LCP/affinity、classify、refresh、registry 视图 | 10 | 8291 | 342 | ck-quota / ck-data-control / ck-provider（四处拆分，已迁大部） | 已引用 8216/8633 行（多为部分迁移，见 §3） | V18 `scheduler_attempts`/`soonest_reset`/`cooldown_races`（已迁为 ck-quota/ck-data-control 单元测试） | 5.3 5.4 4.1 | High |
| V11 | L3 | `ck-server` usage 记录/快照、请求日志、错误事件（唯一一套日志，加 attempt 序号、公开路由、实际目标等字段） | 10 | 9913 | 510 | ck-server::observability（usage_snapshot 已迁 ck-provider）；删除 cooker-next `log.rs`（§3 X17） | 部分：被引用文件 581/10423 行 | V18 `usage_dimensions`/`stream_usage`/`stream_redaction` | 10.1 10.2 | High |
| V12 | L10 | `ck-server` observability API、pprof | 2 | 1449 | 0 | ck-server::observability | 未迁 | V20 `usage_routes` | 9.6 10.2 | Medium |
| V13 | L2 | `ck-server` config_store（state/resources/encode/db/published/notifications/history/commit）、credential_store、cooldown_store、config_diff | 23 | 5149 | 4191 | ck-config（领域）+ ck-utils（SQLite/发布效果）；cooldown→ck-quota（已迁） | 部分：被引用文件 733/9340 行 | `store/config_store/tests/`（本组内） | 9.1 4.3 | High |
| V14 | L2 | `ck-server` 配置/凭据文件监视 | 1 | 584 | 0 | ck-server（驱动 ck-config 发布） | 未迁 | 文件内 `#[cfg(test)]` | 9.1 | High |
| V15 | L10 | `ck-server` admin/v1、v8/v0、OAuth/device/SIWC、session、配额探测、API-call、日志 | 22 | 15886 | 0 | ck-server::management | 未迁 | V20 | 9.2 9.3 | High |
| V16 | L9 | `ck-server` Realtime、Gemini Live、Responses WS、AIStudio relay | 19 | 7540 | 2699 | ck-server::realtime | 未迁 | V19 `realtime`/`stream_duplex` | 7.5 7.6 | High |
| V17 | L10 | `ck-server` build.rs、claude_latency 示例 | 2 | 876 | 0 | ck-server | 未迁 | 文件内 `#[cfg(test)]` | 9.6 11.3 | Medium |
| V18 | L3 | `ck-server` 路由/body limit/执行流/流管线/脱敏/usage/调度/配额观察测试 | 17 | 0 | 8581 | ck-server tests（support 已部分） | 部分：被引用文件 440/8581 行 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 3.x 4.1 5.3 10.1 | High |
| V19 | L9 | `ck-server` Responses 状态/续传/duplex/实时测试 | 5 | 0 | 4506 | ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 7.4-7.6 8.x | High |
| V20 | L10 | `ck-server` 管理 API/RESP/usage 路由测试 | 7 | 0 | 9429 | ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 9.2 9.3 10.2 | High |
| V21 | L6 | `ck-server` 目录/模型更新/Codex models 测试 | 4 | 0 | 863 | ck-model-catalog + ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 5.2 5.5 | Medium |
| V22 | L8 | `ck-server` 媒体/xAI 测试 | 3 | 0 | 1727 | ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 7.2 7.3 | Medium |
| V23 | L5 | `ck-server` Claude 透传、OpenAI-compat 路由、Codex 图片、Kimi proof 测试 | 4 | 0 | 2068 | ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 2.3 6.1-6.3 6.8 | High |
| V24 | L7 | `ck-server` Gemini 路由、Antigravity 能力/credits 测试 | 3 | 0 | 904 | ck-server tests | 未迁 | 本组内的 `*_tests.rs`/`tests/` 与文件内 `#[cfg(test)]` | 6.4 6.5 | High |
| K1 | L10 | `cooker` cooker 二进制：main、config_cli、dotenv、discovery、TUI 及测试 | 29 | 12615 | 1457 | cooker（已部分：main/lib 仅装配与 quota 子命令） | 未迁 | `cooker/tests/*`、`src/tui/{golden,e2e}.rs`、`discovery/tests.rs` | 9.4 | High |

**行级说明。**

- **E0 删除项**：`ck-exec/src/tokenizer.rs`（92 行）、`codex_tokens.rs`（94 行）与 `codex_tokens_tests.rs`（163 行），以及各执行器的 `Counted::Local` 分支（`ck-exec/src/openai_compat_exec.rs:190`、`claude/execute.rs:318`、`codex_exec.rs:139`、`vertex_exec.rs:159`、`xai_exec.rs:141`、`meta_exec.rs:170`）、`pipeline.rs:110-111,249,482` 的 `count_locally`、`codex.rs:529-538` 的 tiktoken 计数、`openai_compat.rs:354` 的本地估算。`tokens.rs`（E1，232 行）只删 `count`（`:24`）及其后的辅助函数（`content` `:91` 至 `invalid` `:175`），保留 `first_party`（`:7`）。依赖闭包去掉 `tiktoken-rs`（`ck-exec/Cargo.toml@546ca49d`）。删除后不支持上游计数的目标按 design §3“token 计量”明确拒绝，不发替代生成。归通道 L5 执行。
- **T5 协议对（待 owner 回答（协议对放置））**：48 个文件 41,569 行，按 Go 的 `translator/<上游>/<客户端>` 组织（例 `ck-translate/src/openai_claude.rs:1-2@546ca49d`“Claude Messages request -> OpenAI Chat Completions request”），一次转换同时做客户端解析与上游组装，不经内部格式。它们仍是基线的在用路径（执行器调用 `ck_translate::pair`/`translate_request`，非测试调用文件 27 个），不能删。在 owner 回答前不迁、不拆；T4 的注册表与 T8 的协议对测试随之等待。
- **T1b/T3a 与 T1c/T3b 的划分**：按 §1 的角色规则初判。客户端侧 15,197 行（T1b 3,969、T3a 12,228）进 ck-translate；上游侧与共用 30,508 行（T1a 7,327、T1c 6,336、T3b 16,845）进 ck-provider。T6/T7 的 codec 集成测试同时经过两侧，放在能同时看到两侧的 ck-translate。
- **V1 runtime/state.rs**（9,283 行，单文件）：已引用 9,283 行是因为 Lease/Outcome、结算顺序已有部分迁入（`crates/ck-data-control/src/lib.rs:22-23`）；执行槽位、关闭排空、live session 与媒体任务绑定仍未迁。
- **V10 scheduling**：四处拆分已完成主体（design §3“旧 scheduling 的拆分”；verification.md“2 切片结论”）；剩余 `refresh.rs`（225 行，后台刷新退避 → ck-provider，L5）与 `registry.rs`（182 行，注册表视图 → ck-provider registry，L6），通道在开工时把这两个文件转给对应通道。
- **C4/V13 配置与配置存储**：整套配置一次迁入（L2），不再沿用 slice 2 的“只认已知键”子集。
- **K1 cooker**：`main.rs`（2,798 行）的登录 flag、运行参数、发现与 TUI 归 L10；L2 合并后 `config_cli.rs` 依赖完整配置。

**非 Rust 资产。**

| 行 | 通道 | 基线路径 | 规模 | 目标 | 现状 | 任务 | 风险 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| N1 | 随各行 | `crates/*/tests/**` 非 `.rs` fixtures（ck-exec 260 个 2.2 MB、ck-server 61 个 921 KB、ck-translate 77 个 1.8 MB、ck-wire 30 个 2.0 MB、ck-core 18 个 94 KB） | 446 个文件 | 随所属测试行迁入同 crate 的 `tests/` | 部分（OpenAI-compat、codec semantic 已迁） | 各行 | 同所属行 |
| N2 | L6 | `crates/ck-core/src/registry/{models,devin_models}.json` | 2 个文件 14 KB | ck-model-catalog 内置目录 | 未迁 | 5.2 | Medium |
| N3 | L10 | `ui/`（`src` 316 个文件 31,608 行；页面 `ui/src/features/{accounts,config,connect,keys,logs,models,overview,payload,providers,system,usage,use}`） | 364 个文件 | 仓库根 `ui/`，原样迁入并改接管理 API | 未迁 | 9.5 | High（秘密存储） |
| N4 | L10 | `harness/`（`differential.py`、`fixtures.py`、`test_harness.py`、`tls_capture.py`、`rust/`、`run`） | 12 个文件 1,127 行 | 仓库根 `harness/` | 未迁 | 11.3 | Medium |
| N5 | 随 L1/L3/L10 | `bench/`（`codec/` 18、`flow/` 3、`stream/` 9、`load`、`messages`、`upstream`、`*.sh`/`*.py` 门禁） | 65 个文件 9,196 行 | 仓库根 `bench/`；`bench/stream` 已迁（`/var/tmp/cnx-map/bench/stream`） | 部分 | 10.3 10.4 11.3 | Medium |
| N6 | L10 | `tools/`（`changelog.py`、`check-crate-deps.py`、`check-rust-size.py` 与 ratchet、`third-party-notices.py` 及测试）、`scripts/check-requirements.py` | 10 个文件 2,376 行 | 仓库根；`check-crate-deps` 用 §1 白名单替换 Python 版，`third-party-notices.py` 已迁 | 部分 | 11.3 | Medium |
| N7 | L5 | `vendor/gjson`（gjson 0.8.1 的 SIMD 补丁，`Cargo.toml:61-64@546ca49d`；`gjson = "0.8.1"` 由 `ck-exec/Cargo.toml:40`、`ck-server/Cargo.toml:28` 直接使用，例 `ck-exec/src/{claude,codex_json,codex_shape,codex_ws}.rs`） | 16 个文件 3,972 行 | 仓库根 `vendor/`，`[patch]` 同基线；第一个用到 `gjson::` 的通道（L5）引入 | 未迁（cooker-next 各 `Cargo.toml` 无 gjson） | 6.2 6.3 | Medium |
| N8 | L10 | `Dockerfile`（231 行）、`about.toml`、`THIRD-PARTY-NOTICES`、`clippy.toml`、`rustfmt.toml` | — | 仓库根；cooker-next `Dockerfile` 127 行（check/test/runtime 三段） | 部分 | 9.6 11.3 | Medium |
| N9 | L10 | `docs/`（43 个文件 11,673 行，含 `CONFIGURATION.md`、`EXECUTION-CONTRACT.md`、`INTERNAL-STREAM.md`、`MULTI-ACCOUNT.md`、`CLIENTS.md`）、`README.md`、`REQUIREMENTS.md`、`CHANGELOG.md`、`changes/` | — | 仓库根；按新结构改写架构与运行说明 | 未迁 | 11.4 | Medium |


### 2.1 行数核对

`python3 /var/tmp/map-work/apply.py md` 把基线 863 个 `.rs` 文件逐一分配到第一条匹配的行，无文件落空，各 crate 映射行数与 `wc -l` 总数相等：

```text
UNMATCHED 0 []
CHECK ck-core: total=12821 mapped=12821 OK
CHECK ck-exec: total=115031 mapped=115031 OK
CHECK ck-server: total=112945 mapped=112945 OK
CHECK ck-stream: total=8514 mapped=8514 OK
CHECK ck-translate: total=123687 mapped=123687 OK
CHECK ck-wire: total=21915 mapped=21915 OK
CHECK cooker: total=14072 mapped=14072 OK
CHECK all: total=408985 mapped=408985
```

各通道的基线行数（上限：被引用文件整计为已迁）：

| 通道 | 映射行数 | 被引用文件行数 | 剩余（下限） |
| --- | --- | --- | --- |
| L1 | 51,715 | 22,488 | 29,227 |
| L2 | 16,127 | 4,794 | 11,333 |
| L3 | 45,329 | 22,876 | 22,453 |
| L4 | 90,904（其中 T4/T5/T8 共 48,394 待 owner 回答（协议对放置）） | 11,164 | 79,740 |
| L5 | 62,681 | 9,463 | 53,218 |
| L6 | 10,279 | 2,199 | 8,080 |
| L7 | 23,226 | 0 | 23,226 |
| L8 | 37,377 | 739 | 36,638 |
| L9 | 19,803 | 975 | 18,828 |
| L10 | 43,030 | 0 | 43,030 |
| ck-stream（已完成） | 8,514 | 8,514 | 0 |

## 3. cooker-next 中需被替换的已迁移/过渡代码

slice 2 的服务闸门（`Upstream::single`）、`Config::upstream()` 视图与精简的 `types::Credential` 已在汇合时删除（verification.md:780-781；`crates/ck-provider/src/types.rs:25` 现在用 `crate::credential::Credential`；全树 `grep 'fn upstream()\|types::Credential'` 无命中）。下列是仍在的“为切片裁剪”的构造：它们不是过渡闸门，但都是基线模块的子集，必须由完整迁入替换，不能与完整版本并存。

| # | 位置@8ecdd85 | 现状 | 替换为 | 通道 |
| --- | --- | --- | --- | --- |
| X1 | `crates/ck-config/src/lib.rs:1-2,228-300,347`；`compat.rs:1-2,59` | 只认切片用到的 v8 键，其余报 `unsupported setting … (not part of this slice)`；`compat.rs` 是 `openai-compatibility` 的子集结构 | 基线完整配置（`ck-core/src/config.rs`、`config/{document,schema,validate,...}.rs`）；未知键按基线处理；`routing.rs`（slice 2 新增 `load-balancers` 与未设置默认值）并入完整结构、保留其测试 | L2 |
| X2 | `crates/ck-provider/src/types.rs:9-11` | 执行契约裁到 Chat 生成：无 token count、compact、客户端事实（session、自定义头、usage sink）、配置快照 | `ck-exec/src/types.rs` 完整契约（去掉 `Counted::Local`） | L5 |
| X3 | `crates/ck-provider/src/openai_compat.rs:4,36`；`openai_compat_exec.rs:1,6,31,168` | 只有 Chat 生成；无 compact、Images、上游计数、thinking 后缀、每凭据代理 | `ck-exec/src/openai_compat*.rs` 全部（E2），加 `/responses` 线路（§5） | L5 |
| X4 | `crates/ck-provider/src/proxy.rs:10,384` | 只保留 OpenAI-compatible 中继所需；每凭据代理、声明式配额探测无调用方 | `ck-exec/src/proxy.rs` 全部及其调用方 | L5 |
| X5 | `crates/ck-provider/src/pipeline.rs:29` | 只跑生成 | `ck-exec/src/pipeline.rs` 全部，删除 `count_locally`（E0） | L5 |
| X6 | `crates/ck-provider/src/registry.rs:6,449,529` | 只有 OpenAI-compatible 分支；不读 OAuth 别名表，其他 provider 不登记 | `ck-core/src/registry/dynamic.rs` 全部 | L6 |
| X7 | `crates/ck-provider/src/credentials.rs:7`；`crates/ck-config/src/lib.rs:230` | 凭据合成不读 `headers`、`proxy-url`，只有 OpenAI-compatible | `ck-core/src/config/credentials.rs` 全部（C1）与凭据存储（V13） | L2 |
| X8 | `crates/ck-provider/src/boundary.rs:1-2` | 只有 `enter` | `ck-translate/src/boundary.rs` 全部（T3） | L1 |
| X9 | `crates/ck-provider/src/upstream.rs:1`（19 行） | 只有 `transport_error`、`scope_for` | `ck-exec/src/upstream.rs`（547 行） | L5 |
| X10 | `crates/ck-server/src/errors.rs:1-8` | 错误体用 serde_json 输出，**不做 HTML 转义**；基线经 `http::gojson` 用 Go 编码器转义 `<`、`>`、`&`（同文件注释）。这是兼容偏差，含这些字符的上游错误文本会与旧服务不同 | `ck-server/src/http/{gojson,respond,errors}.rs`（V7）与 `inference/errors.rs`；用 546ca49d 服务对照含 `<&>` 的错误体 | L3 |
| X11 | `crates/ck-server/src/flow.rs:1-2,112-116`（路由只有 `POST /v1/chat/completions`） | 单一入口 | 基线全部路由（`ck-server/src/lib.rs:56-131@546ca49d`）；路由表归 L3，其他通道各加一行（§4.1） | L3 |
| X12 | `crates/cooker/src/lib.rs:1,39`；`main.rs:2` | 组装只处理配置与额度；`config_warnings` 不含 model router 与登录文件的问题；CLI 只有 `quota init` | 基线 `cooker/src/main.rs` 全部 flag 与子命令，保留 `quota` 子命令；`provider_policy.rs::problems` 完整覆盖 | L10 |
| X13 | `crates/cooker/src/lib.rs:19-23` `SAVE_GATE_ENV` | 仅 debug 构建的测试接缝 | 保留（不是功能过渡，release 没有） | — |
| X14 | `crates/cooker/tests/slice_chat*.rs`、`slice_route.rs` | 以切片命名的端到端测试 | 保留为新增契约的回归（额度、多目标路由）；L10 按功能改名（例 `quota_flow.rs`、`route_targets.rs`） | L10 |
| X15 | `crates/ck-provider/src/codec/chat/` 的客户端侧：`request.rs:47-237`（`Ingress`，impl `:174`）、`egress.rs`（`ResponseEgress`，`:365`）、`egress_media.rs`、`request_{consume,index,messages,publish,records,string,tree,schema}.rs`；`crates/ck-server/src/flow.rs:357,766,1229` 与 `flow_tests.rs:52,70` 的调用 | 客户端协议的解析与写回放在 ck-provider，违反按方向划分 | 移到 ck-translate::chat（文件原样移动，记入 verification.md）；ck-server 改调 ck-translate；`request.rs` 的 `Egress`（`:239-254`）与 `ChatCapability`（`:255`）留在 ck-provider | L4 |
| X16 | `crates/ck-provider/tests/{boundary_codec.rs,chat_codec.rs,semantic/}`（已迁的 codec 集成测试） | 同时经过两侧，按方向划分后 ck-provider 看不到客户端侧 | 移到 ck-translate/tests | L4 |
| X17 | `crates/ck-server/src/log.rs`（79 行，每个 attempt 一行的独立日志，`Line` `:16-24`）及 `flow.rs` 的调用 | design §3“2026-11-20：请求日志只有一套”：不另设独立 attempt 日志 | 删除；attempt 序号、公开路由、实际目标、usage scope、额度结果作为新增字段并入基线的请求日志与 usage 记录（V11：`ck-server/src/observability/{request_logging,request_logging_spool,usage_record,usage_snapshot}.rs@546ca49d`）与 RESP 输出；同时改写读该行的端到端测试（`crates/cooker/tests/slice_route.rs:12,168` 与 `slice_chat.rs` 中读请求日志的断言，改为读基线请求日志的新增字段） | L3 |

**`ponytail:` 注释。** 全树约 20 处（`grep -rn 'ponytail:' crates`）。它们记录对基线的已知简化（例 `crates/ck-server/src/flow.rs:1055` 提交前取消/关闭的客户端状态、`crates/ck-provider/src/codec/internal.rs:286` 拒绝 URI 媒体载体、`crates/ck-provider/src/proxy.rs:29` 用 wreq 的 NO_PROXY 匹配代替 Go 的）。触及该文件的通道逐条判断：反映基线行为缺失的必须补齐；只是实现取舍且行为等价的保留。§6 的最终审查再核对一次全量清单。

## 4. 迁移通道（lanes）

十个通道，每个通道一个 writer、一个 worktree（`/var/tmp/cnx-L<n>`），只由父代理提交与合并。“剩余”取 §2.1 的下限。

| 通道 | 内容（§2 行） | 目标 | 剩余行 | 风险 | 审查 | 前置 |
| --- | --- | --- | --- | --- | --- | --- |
| L1 内部格式与上游侧 codec、ck-wire | C7 C9 W1 W2 W3 W5 T1a T1c T3b；X8 | ck-provider::{codec 框架, codec::<协议> 的 `RequestEgress`/`ResponseIngress`/`Capability`/共用语法, signature, thinking, payload, schema, mime, headers, cache, idle} | 29,227 | Medium | 一次全新上下文 diff 审查；`signature` 的来源隔离用例单独核对 | 无 |
| L2 配置、凭据与配置持久化 | C1 C3 C4 V13 V14；X1 X7 | ck-config（完整结构/校验/视图/领域状态）、ck-utils（SQLite、发布效果）、ck-provider::credentials | 11,333 | High | 小计划 + 逐 hunk 消融 + 异家族独立审查 | 无 |
| L3 请求控制、HTTP 边界与观测 | V1 V2 V6 V7 V8 V10（除 `refresh.rs`、`registry.rs`）V11 V18；X10 X11 X17 | ck-data-control（生命周期、槽位、关闭）、ck-server（flow、http、路由表、observability） | 22,453 | High | 同 L2 | 无 |
| L4 ck-translate：客户端侧 codec | T1b T3a T6 T7；X15 X16；T4 T5 T8 待 owner 回答（协议对放置） | 新建 ck-translate::{chat, <协议> 的 `RequestIngress`/`ResponseEgress`, multipart}；协议选择；白名单与角色检查脚本 | 31,346（不含待定的 48,394） | Medium | 一次 diff 审查；文件拆分只移动不改写，逐文件核对 | L1、L3 合并 |
| L5 provider 核心、OpenAI-compatible、Claude、Codex | C6 W4 E0 E1 E2 E3 E4 E8 E9 V23 N7；V10 的 `refresh.rs`；X2–X5 X9 | ck-provider::{types, pipeline, upstream, proxy, oauth, session, openai_compat, claude, codex, tls}；删除本地 tokenizer | 53,218 | High | 同 L2；登录/refresh/凭据与 cloak 原字节为消融重点 | L1、L2 合并；执行器内 `translate_request`/`pair` 调用的改法待 owner 回答（协议对放置），其余部分（登录、refresh、传输、上游组装、OpenAI-compatible 的 `/responses` 线路）不依赖它 |
| L6 路由、目录与 ck-model-catalog | C2 C5 C8 V4 V21 N2 W4b；V10 的 `registry.rs`；X6 | 新建 ck-model-catalog；ck-provider::registry；ck-server 模型路由 | 8,080 | Medium | 一次 diff 审查 | L2 合并 |
| L7 Gemini、Vertex、AIStudio、Antigravity | E5 E10 V24 | ck-provider::{gemini, vertex, aistudio, antigravity, wsrelay, google_wire} | 23,226 | High | 同 L2 | L5 核心合并 |
| L8 xAI、Kimi、Meta、Devin 与媒体入口 | E6 E7 E11 V5 V22；xAI 的原生续接线路（§5） | ck-provider::{xai, kimi, meta, devin}；ck-server::media | 36,638 | High | 同 L2 | L5 核心合并 |
| L9 Responses 资源、续接、WS 与实时会话 | T2 V3 V16 V19；原生续接的学到状态、探测与开关（覆盖 OpenAI-compatible `/responses` 与 xAI） | ck-data-control::continuation；ck-translate::responses::history；ck-server::{responses, realtime} | 18,828 | High | 同 L2；跨帐号原生引用与探测规则为消融重点（§5） | L1、L3、L4 合并；L5 的 OpenAI-compatible 与 Codex；L8 的 xAI 线路（xAI 部分） |
| L10 管理 API、CLI/TUI、dashboard、运维与交付 | V9 V12 V15 V17 V20 K1 N3 N4 N6 N8 N9；X12 X14 | ck-server::{management, net, observability API}；cooker；`ui/`、`harness/`、`tools/`、`docs/`、Dockerfile | 43,030（另 `ui/` 31,608） | High（秘密导出、管理 session、OAuth 回调） | 同 L2 | L2、L5、L7、L8、L9 合并 |

**L2、L3 与 codec 放置无关，可在本次修订后立即开工。**

- L2 只碰 ck-config、ck-utils、凭据合成与配置存储（C1 C3 C4 V13 V14），基线来源 `ck-core/src/`、`ck-server/src/store/`、`management/watching.rs` 都不引用 `ck_translate`（`grep -rl ck_translate` 无命中）。
- L3 迁移与协议无关的控制：`runtime/state.rs`、dispatch 生命周期、`http/`、observability、scheduling 余项。现有 Chat 路径在 L3 期间继续调用 ck-provider 里现有的 `codec::chat`（L4 的 X15 之后改为调用 ck-translate，由 L4 改这几处调用）。依赖协议的部分不归 L3：
  - 基线 `inference/dispatch/exchange.rs:145-147,175-183` 按协议选择 Anthropic/Gemini/Responses 的 ingress 与 egress，以及 `inference/streams/protocol.rs`，由 L4 接入 ck-translate 后补上；
  - `runtime/state.rs:215,412` 对 `ck_translate::set_antigravity_signature_cache_config` 的调用随协议对放置（T4 `replay_cache.rs`），待 owner 回答，L3 留一处标注 `pending(pairs)` 的调用点交接给 L4，不实现替代。
- L3 的 X10（HTML 转义）只用 ck-provider 已有的 Go JSON 编码（基线 `http/gojson.rs:9,27,32` 用 `ck_wire::json::{quote,GoValue,json_float}`；cooker-next `crates/ck-provider/src/json.rs` 已迁）。

**每通道完成命令**（都加 `--locked --offline`，在 `timeout` 下运行；依赖尚未合并通道的测试在 verification.md 列为“待 L<n>”，并在 §6 统一跑）：

| 通道 | 基线测试在新位置通过 |
| --- | --- |
| L1 | `cargo test -p ck-provider --lib`（codec 框架、上游侧角色、signature、thinking、payload、schema、mime、cache 的文件内测试）；`cargo test -p ck-provider --test json --test payload --test query --test gemini_schema`；`cargo test -p ck-config`（`binary_strings_go`）；角色检查：ck-provider 中无 `RequestIngress`/`ResponseEgress` 的新 impl（X15 的既有文件由 L4 移走） |
| L2 | `cargo test -p ck-config -p ck-utils`（基线 `ck-core/src/config*` 文件内测试；现有 `routing.rs`/`tests.rs` 用例保留）；配置存储测试（基线 `ck-server/src/store/config_store/tests/` 与 `tests.rs`、`credential_store.rs` 文件内测试）在其新位置；真实私有临时目录、磁盘上 `/var/tmp` |
| L3 | `cargo test -p ck-data-control -p ck-quota`；`cargo test -p ck-server --test` `routes body_limit_go execution_flow stream_pipeline stream_redaction stream_usage usage_dimensions scheduler_attempts soonest_reset cooldown_races quota_observation quota_trust alloc_budget upstream_harness selection`；`cargo test -p cooker --test slice_chat --test slice_route --test quota_cli`（既有额度与多目标回归） |
| L4 | `cargo test -p ck-translate`：文件内测试与 `--test` `boundary_codec chat_codec semantic anthropic_codec responses_codec gemini_codec images_codec audio_codec video_codec realtime_codec search_codec canonical_reader client_fence egress_binding egress_identity request_fidelity request_field_binding request_overreach chat_numeric_memory`（子目录 `tests/{anthropic,responses,gemini,overreach}/` 作为模块与 fixtures 随迁）；`cargo test -p cooker --test slice_chat --test slice_route`（X15 后 Chat 路径仍通）；`tools/check-crate-deps.sh`（白名单 + 角色检查）。协议对部分（`golden sdk_translator live_captures registry_overlay web_search_overlay apply_patch_responses openai_live`、`go_helper_tests.rs`）待 owner 回答（协议对放置） |
| L5 | `cargo test -p ck-provider --test` `exec_openai_compat exec_openai_compat_echo exec_glm exec_glm_effort exec_media exec_harness execution_contract api_key_user_agent pipeline exec_anthropic exec_codex`；`--lib`（openai_compat、claude、codex、oauth、proxy、tls、replay 单元测试）；`cargo test -p ck-server --test claude_passthrough --test openai_compat_routes --test codex_routed_images`；`cargo tree -p ck-provider -i tiktoken-rs` 报告找不到该包 |
| L6 | `cargo test -p ck-model-catalog`（`devin_catalog_sigma`、目录合成）；`cargo test -p ck-provider --lib registry`（基线 `registry/dynamic.rs` 全部测试）；`cargo test -p ck-server --test catalog_sources --test model_updater --test codex_models --test codex_alpha` |
| L7 | `cargo test -p ck-provider --test exec_gemini --test exec_vertex --test exec_antigravity`；`--lib`（gemini、vertex、aistudio、antigravity、wsrelay）；`cargo test -p ck-server --test gemini_routes --test antigravity_capabilities --test antigravity_credits` |
| L8 | `cargo test -p ck-provider --test exec_xai --test exec_kimi --test exec_meta`（`tests/device_fixtures` 随迁）；`--lib`（xai、kimi、meta、devin）；`cargo test -p ck-server --test media_go --test stream_media --test xai_usage_cancel --test kimi_proof_headers`；`videos_tests.rs` |
| L9 | `cargo test -p ck-server --test responses_state --test stream_resume --test stream_duplex --test realtime --test aistudio_relay`；`cargo test -p ck-data-control --lib continuation`；`cargo test -p ck-provider --lib history`（基线 `history_tests.rs`）；§5 列出的新增行为用例 |
| L10 | `cargo test -p ck-server --test admin_contract --test management --test manage_go --test legacy_go --test quota_probe_go --test resp_protocol --test usage_routes`；`cargo test -p cooker`（`config_cli removed_flags shutdown_signal working_dir`、TUI golden/e2e、discovery）；`ui/`：`npm ci && npm run typecheck && npm test && npm run lint && npm run check:api && npm run check:i18n && npm run check:ui`；`python3 -m pytest tools scripts harness`（只用本地 mock） |

**禁止区域。** 每个通道只改本表列出的目标文件与 §4.1 允许的共享行；一律不改 ck-quota 的额度规则（design §3 额度各行）与 ck-stream；不发真实上游流量；不提交。发现别的通道的缺陷时记入 verification.md 并告知父代理，不跨区修改。

### 4.1 共享文件归属

| 文件 | 归属 | 其他通道可做的事 | 冲突处理 |
| --- | --- | --- | --- |
| 根 `Cargo.toml`（`[workspace.dependencies]`、`[patch]`） | 父代理 | 加自己用到的依赖行（版本与 546ca49d 相同）；`members = ["crates/*"]` 自动收录新 crate | 合并时取并集 |
| `Cargo.lock` | 父代理 | 不提交自己的锁文件改动 | 合并后重新生成，对非 ck 包执行 `cargo update --precise <546ca49d 版本>` 并核对 |
| `crates/<crate>/Cargo.toml` | 该 crate 的主通道：ck-provider→L5、ck-server→L3、ck-config/ck-utils→L2、ck-translate→L4、ck-model-catalog→L6、cooker→L10 | 加依赖行 | 并集 |
| `crates/ck-provider/src/lib.rs` | L5 | 每个通道只加自己的 `pub mod` 行 | 并集 |
| `crates/ck-provider/src/error.rs`（`ExecError`） | L5 | L7/L8 在 L5 合并后开工，需要新变体时加在末尾 | 顺序合并，无并发 |
| `crates/ck-provider/src/codec/mod.rs` | L1 | L4 移走 X15 的客户端侧文件时删去对应 `mod` 行 | 顺序合并 |
| `crates/ck-server/src/lib.rs`、路由表（现 `flow.rs:112-116` `router`，L3 拆出为 `routes.rs`） | L3 | L6/L8/L9/L10 在 L3 合并后，处理函数写在自己的模块，路由表各加一行 | 并集 |
| `crates/ck-data-control/src/lib.rs` | L3 | L9 加 `continuation` 模块与 `RequestContext`/`Attempt` 的续接字段 | 顺序合并 |
| ck-config 全部 | L2 | 不改：L2 一次迁入完整配置。后续通道发现缺键则是 L2 缺陷，告知父代理 | — |
| `tools/check-crate-deps.sh` | L4（改白名单） | L6 加 ck-model-catalog 一行 | 顺序合并 |
| `crates/ck-server/src/flow.rs` 中 Chat codec 的调用（`:357,766,1229`）与 `flow_tests.rs:52,70` | L3 拥有 `flow.rs` | L4 在 L3 合并后只改这几处调用为 ck-translate（X15） | 顺序合并 |
| `crates/ck-translate/` 全部、`Cargo.toml`、`lib.rs` | L4 | L9 加 `responses::history` 模块（T2） | 顺序合并 |
| `openspec/.../verification.md` | 父代理 | 每个通道只写自己的小节「通道 L<n>」（追加） | 小节各自独立 |
| `tasks.md` | 父代理 | 不改；任务只在 §6 全树验证后勾选 | — |

### 4.2 依赖次序与批次

本机 30 GB 内存、构建绑定 4 核，同时最多 3 个通道构建（各自 `CARGO_TARGET_DIR=/var/tmp/cnx-L<n>-target`、`CARGO_BUILD_JOBS=3`、`taskset -c 0-3`）。

```text
批次 1   L1 内部格式+上游侧 codec      L2 配置/凭据/持久化      L3 请求控制/HTTP/观测
            │                          │                         │
批次 2   L4 ck-translate 客户端侧 ←─(L1、L3)   L6 目录 ←─(L2)     L5 provider 核心/OpenAI-compat/Claude/Codex ←─(L1、L2)
批次 2′  协议对与执行器内转换调用 ←─ owner 回答“协议对放置”
批次 3   L7 Google 系      L8 xAI/Kimi/Meta/Devin/媒体      L9 Responses/续接/实时 ←─(L1、L3、L4、L5)
批次 4   L10 管理/CLI/TUI/UI/运维 ←─(L2、L5、L7、L8、L9)
批次 5   §6 全树验收
```

| 批次 | 并行通道 | 开始条件 | 结束条件 |
| --- | --- | --- | --- |
| 1 | L1、L2、L3 | 本图通过审查（L2、L3 不依赖 codec 放置与协议对问题，见 §4“L2、L3 与 codec 放置无关”一段） | 三者各自完成并合并 |
| 2 | L4（客户端侧 codec 部分）、L6，随后 L5 | L4：L1 与 L3 合并。L6：L2 合并。L5：L1、L2 合并（L5 不碰执行器内的 `translate_request`/`pair` 调用，那部分等 owner 回答） | L4、L6 合并后 L5 独占一个槽；L5 先合并“核心 + OpenAI-compatible”里程碑，再合并 Claude、Codex |
| 2′ | 协议对（T4 T5 T8）与执行器内转换调用的改法 | owner 回答“协议对放置” | 归入 L4（或回答指定的 crate），执行器侧改动归 L5；在批次 3 的 L7/L8 开工前合并，因为 Gemini/Antigravity/Kimi/xAI 执行器也调用 `pair` |
| 3 | L7、L8、L9 | L5 核心里程碑与批次 2′ 合并；L9 另需 L5 的 OpenAI-compatible 与 Codex 合并 | 三者合并 |
| 4 | L10 | 批次 3 合并（`ui/`、`docs/`、`tools/` 的复制可在批次 2–3 有空槽时提前做，不占 cargo 构建） | 合并 |
| 5 | §6 全树验收 | 全部通道合并 | §6 各项通过，独立审查 READY |

关键路径是 L1 → L4/L5 核心 → owner 对协议对的回答（批次 2′）→ L7/L8/L9 → L10；协议对的回答越早，批次 3 越早开工。L5（54k 行、High）最大，允许父代理在 L5 核心合并后把 Claude 与 Codex 拆成两个 worker 顺序交接（同一 worktree 仍只有一个 writer）。

## 5. 续接与 Responses 设计在通道中的位置

设计输入：`continuation-design.md`（另一 writer 修订中，以合并时的版本为准）的 §2–§5，以及 design §3 的 2026-11-20 各行（design.md:117-125；其中 xAI 与开关见“xAI 加入原生续接与开关”行：按 provider 能力加运行时自动探测、OpenAI-compatible 先试 `/responses`、Responses 含 background/cancel、建立 ck-translate、续接其余规则）。切片计划里的轨道、批次与“本切片不含”清单作废，由下表取代。

| 设计部分 | 来源@546ca49d / 设计 | 通道 | 说明 |
| --- | --- | --- | --- |
| Responses codec：上游侧（`RequestEgress`、`ResponseIngress`、`ResponsesCapability`/`CodexCapability`/`AntigravityCapability`、共用语法、`responses/request/write.rs`）、`boundary.rs` 其余函数、`signature` | `ck-translate/src/responses/`、`boundary.rs:15-186`、`ck-wire/src/signature/` | L1（T3b、W2） | 普通迁移 |
| Responses codec：客户端侧（`RequestIngress` 的请求解析、`ResponseEgress`、`count.rs`） | `ck-translate/src/responses/{request.rs:119 的 Ingress,request/*（除 write.rs）,egress*,count.rs}` | L4（T3a） | 普通迁移 |
| 入口/出口协议选择与转换链（Responses 客户端 → Chat 或 Responses 线路） | `ck-server/src/inference/streams/protocol.rs:13-40`、`ck-translate/src/lib.rs` | L4 建立 ck-translate；L9 接入 | design §3“2026-11-20：ck-translate” |
| OpenAI-compatible 的 `/responses` 线路、`RelayIngress`、“端点不存在（404/405/501）”与“引用被拒”两个标准化原因 | `ck-exec/src/openai_compat_exec.rs:110-152,195-231`、`ck-provider/src/classify.rs:259-275`（`CompactClass::Unsupported`）；引用被拒的识别移植自扩展（slice-3-plan §5.2） | L5 | 只给出线路事实与标准化原因；不持有学到的状态 |
| 本地历史展开、截断、拼接 | `ck-translate/src/responses/history*.rs`、`history_tests.rs` | L9（T2）→ ck-translate::responses::history | 8.1；客户端历史 → 内部格式，按方向划分属 ck-translate |
| 续接索引、`HistoryScope`、绑定与失效、学到的事实（`wire = Chat`、验证冷却、`ignores`）、重建决定 | `ck-server/src/inference/responses_state.rs` 的索引与访问规则；扩展 `src/responses-websocket-fetch.ts`、`src/response-checkpoints.ts` | L9 → ck-data-control::continuation | 8.2 8.3；只在内存，与基线一致不跨重启 |
| `POST /v1/responses`、`GET`/`DELETE /v1/responses/{id}`、background、cancel、流续传、发布屏障 | `responses_state.rs`、`inference/streams/`、`inference/openai.rs:224-397` | L9（V3） | 7.4；已发布的轮不得在请求结束时丢弃（改 ck-server 的 `Upload`/`Streams` Drop，slice-3-plan §2.4 末行） |
| flow 的续接分支：每 attempt 编码选择（完整/增量）、回显确认、`Ran::Rebuild`（不计重试、不冷却、不释放 session） | slice-3-plan §2.4、§3 | L9（在 L3 合并后改 `flow.rs` 的对应 hunk；§4.1 顺序合并） | 新行为，High |
| Responses WS、Codex/xAI 上游 WS turn、Realtime、Gemini Live、AIStudio relay | `ck-server/src/realtime/`、`ck-exec/src/{codex_ws,xai_ws,wsrelay}*` | L9（V16）；上游半边在 L5/L7/L8 | 7.5 7.6 |
| xAI 的原生续接 | design §3“xAI 加入原生续接与开关”；基线删除该字段（`ck-exec/src/xai_shape.rs:167-169`），另有下游 WS 的回放（`xai_replay.rs:54`）与 `xai_replay_{items,key,store}.rs` | L8 改上游组装；L9 的学到状态与探测规则覆盖 xAI | 与 OpenAI-compatible `/responses` 一样参与自动探测：本轮需要保留时发 `store: true`，学到支持后发 `previous_response_id` 加新输入；`xai_shape.rs:167` 的删除改为“编码决定为完整历史时删除”。`xai_replay*` 与探测并存时的先后由 L8 小计划给出（High，逐 hunk 消融） |
| Codex 的 `previous_response_id` | 基线删除（`ck-exec/src/codex_shape.rs:133-138`）；Codex 后端强制 `store: false`（`ck-exec/src/codex_upload.rs:17`） | L5 保持基线 | 永远完整历史，不参与探测（design §3 同一行） |
| 原生续接开关 | design §3“xAI 加入原生续接与开关”：默认开启，可全局关闭或按 provider/上游条目关闭；关闭时不发 `store: true` 与 `previous_response_id`，每次完整历史 | 配置键归 L2（ck-config）；读取与生效归 L9（编码决定前检查）；L5/L8 只按编码决定组装 | 键名由 L2 小计划提出并写进配置文档（建议全局 `responses.native-continuation: false`、条目级 `native-continuation: false`，对 OpenAI-compatible 条目与 xAI 帐号同名）；不改变已定行为 |

**新行为的验证。** 续接中基线没有的部分（原生增量、自动探测、`/responses` 先试与回退、验证冷却、一次修复）是新增契约，按 task 11.1 需要先失败后通过的回归与逐 hunk 消融：L9 沿用 slice-3-plan §6.1（端到端）、§6.3（接缝）、§6.4（消融）中属于这些新行为的部分；从基线搬来的部分（资源、续传、展开、作用域）以基线测试（`responses_state`、`stream_resume`、`history_tests`）为准。跨帐号引用不混用、历史淘汰使绑定失效（design §15 第 5 步）是 L9 的必测项；另测 xAI mock 目标上的探测与增量、Codex 永远完整历史、全局与条目级开关关闭时不发 `store: true`/`previous_response_id`。

## 6. 最终验收（11.1–11.5）

全部通道合并后，对同一提交只做一次。结果、命令与缺失项写入 verification.md「最终验收」，之后由父代理按证据勾选 tasks.md。

| 项 | 内容 | 任务 |
| --- | --- | --- |
| V-1 基线测试全量 | `cargo test --workspace --locked --offline --no-fail-fast`；用脚本核对 §2 每个测试行（基线 `#[test]`/`#[tokio::test]` 名）在新树中都存在且未被 `#[ignore]` 或删除；例外只有 E0 的 tokenizer 测试与逐条记录的改写 | 11.1 11.2 |
| V-2 兼容矩阵 | design §14 的每个功能族，用本地 mock 与构建好的 546ca49d 服务同配置对照（沿用 `/var/tmp/slice2M-probe/probe.py` 的做法：同一请求发给两边，比较状态码、头与字节）；覆盖文本入口、Responses 资源、媒体、管理 API、错误体（含 X10 的 HTML 转义）、登录回调 fixtures | 11.2 |
| V-3 新行为回归 | 额度（`quota_cli`、原 `slice_chat`）、多目标路由（原 `slice_route`）、续接（§5）的端到端用例；七份规格的场景逐条关联到测试名 | 11.1 |
| V-4 门禁 | fmt、clippy `--workspace --all-targets -D warnings`、`tools/check-crate-deps.sh`（白名单）、`harness/`、`bench/` 的 size/idle/alloc 与 stream 门禁（决定 80 同机对照）、`scripts/check-requirements.py`、`ui/` 全部 check、THIRD-PARTY-NOTICES 重新生成 | 11.3 10.4 |
| V-5 Docker | podman 构建 check/test/runtime 三段；runtime 镜像无网络启动、`--help`、用 mock 配置跑一次请求；镜像用后删除，不推送 | 9.6 11.3 |
| V-6 人工运行 | 完整配置示例下的启动、登录 fixtures、dashboard、TUI、正常关闭与重启（额度保留、损坏状态拒绝）；文档命令与实现一致 | 11.4 |
| V-7 独立审查 | 异家族模型对整棵树做最终审查，重点是 High 通道的接缝、§3 清单与 `ponytail:` 清单、依赖白名单；READY 后才向 owner 交付 | 11.5 |
| V-8 交付 | 向 owner 给出可直接运行的命令与完整功能说明；部署、替换 Core 代理、发布与推送镜像仍须另行批准 | 11.5 |

未验证遗留项（verification.md“2 切片结论”）在 V-1/V-2/V-4/V-5 中收口：docker buildx 与 aarch64、断连后请求 ID 与流存储计数回到初值、413/zstd/超时与 `cancelled` 结束、性能对照。

## 7. 需 owner 确认的架构/功能问题

2026-11-20 已答复并记入 design §3 的三项不再列出：协议转换按方向划分（§1）、xAI 加入原生续接与开关（§5）、请求日志只有一套（§3 X17）。

**Q1 直接协议对放在哪里（父代理已向 owner 提问，本图不预设答案）。** 基线 `ck-translate/src/` 下 48 个协议对文件（41,569 行，§2 行 T5）把客户端协议直接转成上游协议，不经内部格式，例 `openai_claude.rs:1-2@546ca49d`“Claude Messages request -> OpenAI Chat Completions request”、`gemini_chat_response.rs`“Gemini generateContent responses -> OpenAI Chat Completions”。一次转换同时做客户端解析与上游组装，按方向划分的规则覆盖不到。它们仍是在用路径：执行器在 `execute` 内调用 `ck_translate::pair`/`translate_request`（例 `ck-exec/src/claude.rs:276,936`、`kimi/chat.rs:5,58`、`kimi/responses.rs:20`）。受影响：T4、T5、T8（48,394 行）、L4 的协议对部分、L5/L7/L8 中执行器调用转换的那些 hunk、批次 2′；其余通道不受影响。

**已确认不是问题的点。** 基线没有依赖外部辅助进程的 provider 能力（`Command::new` 只用于打开浏览器，例 `ck-exec/src/claude_login.rs:163`；`management/api/oauth.rs:2716` 是测试重新执行自身），单进程 Tokio 模型无需例外；ck-model-catalog 建 crate 有用户原话依据（§1）；配置一次完整迁入、学到的续接事实不跨重启，均由 design §3 与基线行为决定；原生续接开关的键名属 L2 小计划，不改变已定行为。

## 8. 开工后的父代理裁定（2026-11-20）

以下裁定在 L2、L3 开工核查后作出，覆盖 §2、§4 中对应的行；后续通道以本节为准。

| 项 | 裁定 |
| --- | --- |
| 协议对（§7 Q1） | owner 答复记入 design §3“2026-11-20：直接协议对转换”：新工程不保留直接协议对。实际决定单位是完成基线自身从旧执行臂（`Executors::execute`，`dispatch.rs:1436-1475@546ca49d`）到契约臂（经内部格式的 codec）的迁移（基线注释 `inference/dispatch/attempt.rs:224-225,276-277`）。协议对审计（`/var/tmp/pairs-audit/report.md`）列出旧臂触发条件、各 provider 随旧臂消失的代码、需在契约臂重建的仅旧臂能力及必须保留的非协议对职责（G5 原字节透传、xAI deferred chat、token_count 渲染与上游计数等）；审计结果见 `pairs-audit.md`，owner 答复见 design §3“2026-11-20：去掉旧执行臂”。各通道不迁移旧执行臂及只服务它的执行器代码（审计 §5.2，约 13.5k 行）；不可达与被 codec 覆盖的协议对不迁移（审计 §2、§3）；Antigravity 的协议对随 L7 进 ck-provider 的 Antigravity 适配器（字节 goldens 保留）；审计 §5.3 的契约臂重建项归通道：force-mapping 响应 model 改写与 Meta 非 Responses 客户端 apply_patch 规范化 → L4；Claude thinking replay、Kimi 的 Claude 格式与 count → L5（Kimi 若在 L8 则随 L8）；Interactions 上游 codec、gemini-interactions 与 AI Studio 契约臂、Vertex Imagen → L7；Devin 契约臂、xAI deferred chat 独立入口 → L8。§5.4 的非协议对职责按该表的新位置保留（`tokens::first_party` 须在契约臂找到调用位置，否则报父代理）。兼容标准：移到 codec 的路径按语义等价判定；Devin、AI Studio、gemini-interactions 新增服务 Responses 客户端，各带测试 |
| L3 的集成测试（V18） | 依赖 provider 执行器或管理 API 的集成测试随带来该执行器的通道迁入：L5 带 `routes`、`scheduler_attempts`、`soonest_reset`、`quota_trust`、`quota_observation`、`cooldown_races`、`alloc_budget`、`body_limit_go`、`stream_pipeline`；L7 加 Gemini 用例；L4 带 `usage_dimensions`；`execution_flow` 随协议对裁定或在最终验收处理。L3 完成条件为其单元测试、`upstream_harness`、`stream_usage`、`stream_redaction`（随 V3 就绪）及 `slice_chat`/`slice_route`/`quota_cli` |
| `runtime/state.rs`（V1）拆分 | 请求控制部分（acquire/lease_credential、Lease/Outcome/Completing/Reservation、begin/finish_shutdown 及其测试）归 L3；CredentialStore（约 `1743-4136`）与配置发布扇出（约 `168-1293`）归 L2；凭据 prepare/refresh、Codex refresh 文件锁与 OAuth 回调归 L5。测试随代码拆分 |
| `Runtime` | `ck-server/src/runtime/state.rs` 的 `pub struct Runtime`（基线名与模块）取代 `flow::Server`，作为唯一 axum 状态；L3 拥有结构定义，L2、L5 只加自己的字段与构造行，不留占位字段。按 design §4/§14，Runtime 是组装层状态（模块句柄、任务、关闭顺序），领域规则留在各自类型与 crate，`impl Runtime` 只放基线中驱动流程的胶合代码 |
| 合并次序 | L2 的领域部分（ck-config、ck-utils、凭据类型）先合并；L3 随后完成读取配置的部分并合并；L2 再在合并后的 L3 之上完成 Runtime 胶合（config_publication、credential_store）、ck-server::store 编排与 CompatEntry 调用方替换 |
| 配置存储放置 | 依 owner 原话（“至于如何 config to sql 是一个叫做 ck-utils 的东西负责”）与 design §4：配置 ↔ SQLite 持久化（db schema、Config 编码/解码、Disk、commit/history 持久化）及通用效果（私有目录/文件、所有权锁、原子替换与目录同步、SQLite 打开/配置）进 ck-utils；ck-server::store 保留持有管理/运行时类型的 ConfigStore 编排及以 Runtime 驱动的测试。新增允许边 `ck-utils → ck-config`（单向；ck-config 不依赖 ck-utils；ck-utils 不依赖 ck-quota、ck-provider、ck-data-control，冷却 SQLite 写入使用 ck-utils 自己的纯记录类型，由 ck-server 映射）；`tools/check-crate-deps.sh` 同步 |
| V14 | `management/watching.rs` 需要 `Management` 与运行时状态，移到 L10 |
| 配置加载 | 与 546ca49d 相同：加载时忽略未知键（`schema::validate(.., false)`，`config.rs:576@546ca49d`），只有原生 api-key 组与管理写入严格拒绝；切片期“拒绝全部未知键”的规则删除 |
| L1 开工核查 | `thinking/`（W2，依赖 `registry::lookup_model`）连同测试整体移到 L6；`payload`（W3，`payload.rs:820` 调用 `thinking::parse_suffix`）随 thinking 移到 L6；C9 `binary_strings_go`（测基线 `Config::parse`）移到 L2；`idle.rs` 只被 `cooker/src/main.rs` 与 `ck-server/src/realtime/websocket.rs` 使用，随服务端（L9/L10 接线实时会话与 main 时）迁移，不进 ck-provider |
| L3 续接核查 | L3 拆为 L3a 与 L3b。L3a：现在能编译的请求控制部分、C6 观测类型（整项搬入 `ck-provider/src/exec.rs`：Operation、Caller、UsageObserver、UpstreamStage、UsageSink、Claude 缓存遥测、UpstreamRequest、Capture*、ResolvedModel/ResolvedSource；旧臂的 ExecRequest/ExecStream/ResponseBody/ExecResponse 不迁移；此后该文件归 L5）、`percent_decode` 移到 ck-server 的 http 模块（L10 从那里调用）、`net/access.rs` 的 client_caller、访问日志、body limit。L3b：`usage_record`、`request_logging`、`error_events` 与 X17（删除 `log.rs`，字段并入基线请求日志、usage 记录与 RESP），在 L6 与 L2 的 M4b 合并后进行；`log.rs` 保留到 L3b 替换它。`respond::{sse, write_upstream_headers, write_error_headers}` 与 `inference::errors::{compact_json, openai_stream_body}` 暂从 ck-server 删除，由 L4/L5 连同调用方按基线原样带回 |
| L6 开工核查 | 各 provider 的静态模型定义与能力（基线 `registry.rs`、`registry/devin.rs`、`registry/dynamic.rs` 与两个 JSON）整体进 ck-provider::registry，作为 design §4 优先级中的“ck-provider 接口信息”层，不经注入；ck-model-catalog 负责组合与展示：Codex 客户端目录（W4b）、目录刷新逻辑（调用 ck-provider）、`/v1/models` 投影、用户 model-catalog 覆盖与兜底层。兜底层移植 AI-gateway 的来源链解析（链、glob 规则、@id 候选、合并补丁）与构建时打包的 models.dev/modelparams.dev 快照，只填补已注册模型的缺失字段；成员只来自注册表；用户覆盖最高；缺省配置下不改变 546ca49d 已返回的字段；打包前核对数据许可并记入 THIRD-PARTY-NOTICES |
| 依赖图与重新切分 | `lane-schedule.md`（由脚本对基线 51,142 处引用解析得出，脚本在 `/var/tmp/depgraph/`）取代 §4.2 的批次：新增 P0（执行器契约与传输及通用条目）、L2c（`config/credentials.rs` 其余部分）、L3c（流核心与 L3a 中依赖后续单元的条目）；L6 拆为 L6a/L6b1/L6b2，L5 拆为 L5a/L5b/L5c/L5r/L5t。单元图无环；三个写入者的排期见该文 §6.3，共享文件所有者见 §6.4。Antigravity 契约臂仍用的 `ExecRequest`、`ExecResponse`、`ResponseBody`、`ExecStream`（51 处）作为 Antigravity 适配器的内部类型随 L7 迁入，不作为通用执行器类型 |
| ck-provider 整体迁入（取代 P0、L5a/b/c/r/t、L7、L8 的逐单元次序） | 试验（`provider-bulk-move-experiment.md`）：174 个基线文件（约 98,800 行）经脚本路径改写拷入后，ck-provider 只剩 1 个类型错误，整个工作区只剩 16 个接缝冲突（两个 `ExecError`、拷入的基线 `types.rs`/`pipeline.rs` 撤销了 slice-2 的 DataRef 接缝、registry 签名、Config 形状、slice-1 的两个辅助函数）。按事先写下的判定阈值（接缝冲突加设计缺口少于约 150 且集中）改为：阶段一由一个写入者（High）在 master 上落下脚本拷贝与接缝修复，`cargo build --workspace --all-targets` 与现有测试通过即合入 master（旧执行臂与协议对暂在，不入成品）；`Counted::Local` 分支与 tokenizer 在阶段一直接删除，不引入 tiktoken-rs。阶段二最多三个写入者按 provider 目录分工（核心 + OpenAI-compatible + Claude + Codex；Gemini + Vertex + AI Studio + Antigravity；xAI + Kimi + Meta + Devin），各自删除旧执行臂片段与协议对、完成契约臂重建、带入 `exec_*` 基线测试，High 风险独立审查覆盖整个 crate。`registry/dynamic.rs` 仍由进行中的 L6b1 负责。Antigravity 保留的协议对转换调用其他协议对文件 18 处（`gemini_gemini`、`gemini_responses`、`gemini_chat_request`/`_response`、`claude_responses`、`openai_claude`）：被调用的函数作为 Antigravity 适配器内部实现一并移入适配器（属于 owner“Keep, as provider internals”的同一例外，字节 goldens 照旧），不保留这些协议对文件本身 |
| ck-server/cooker 整体迁入（2026-11-21，取代 L6b2、L3c、L3b、L9、L10 的逐单元次序） | 试验（`server-bulk-move-experiment.md`，阈值在试验前写于 `/var/tmp/exp2-work/decision-threshold.md`）：约 66,600 行基线代码经脚本拷入后，`cargo check` 剩 281 个错误，其中计入阈值的接缝冲突 131 个、设计缺口 0 个，前 20 个文件占 95%；其余为 L2f 待落（137）、旧执行臂与 tokenizer。阈值（少于约 200 且 70% 在 20 个文件内）成立，故改为：阶段一由一个写入者（High）在 L2f 合入后落下拷贝与接缝修复，中心决定是 `flow.rs` 成为唯一的推理引擎，接收基线协议无关的 codec 输入（基线 10 个入口调用 `exchange::serve`/`serve_exchange`/`serve`/`exchange::run` 改走它），补上基线循环中 `flow.rs` 尚缺的能力（路由模型、Antigravity credits、401 后刷新、usage 跟踪、force-mapped 别名），realtime、management、pprof 的 10 处直接租用改走 Selector/Admission，统一 streams 类型；覆盖部分副本时保留 L3a 已记录的函数体改动；Cargo.lock 按基线版本钉回。阶段一合入前做一次 High 风险独立审查。阶段二最多三个写入者按目录：推理处理器、streams、Responses/续接（按 continuation-design.md）与 realtime；management、net、可观测性与运维；cooker CLI/TUI、ui/ 与 harness |
| Anthropic 格式上游的 usage 合并与流完成（2026-11-21，P2A 审查之后） | 基线对同一种上游有两条规则：旧执行臂经 `observe_merged`（546ca49d `ck-server/src/observability/usage_record.rs:1137`，Go `ObserveMergedStreamUsage`）保留先前报告的正数，契约臂的 codec（`ck-translate/src/anthropic/usage.rs`）让后来显式的 0 覆盖；旧臂接受以 `message_stop` 结束而没有 `message_delta` 的流，契约臂以 502 拒绝。旧臂去掉后只剩一条规则，在汇合点 `ck-provider/src/codec/anthropic` 统一：各计数字段上后来显式的 0 不抹掉先前报告的正数（Anthropic 的流内计数是累计值，不会合法地降为 0；quota 规则“只扣上游报告的用量”也据此计入先前报告的数），有 `message_stop` 即完整、缺 `message_delta` 时不补造用量，没有 `message_stop` 的仍算截断。适用于所有 Anthropic 格式上游（Claude、兼容 key、Kimi、Antigravity 的 Claude 侧），quota 与请求日志对同一请求记同一数值。由“P2A 修复”单元实现，并以第一方 Claude fixture 确认不会多扣 |
| `metadata` 的 glob 语义（2026-11-21） | `metadata` 块照搬 AI-gateway/pi 扩展是为了让其配置可以原样使用，因此 `metadata.models[].match` 采用扩展的 minimatch 语义（`metadata-glob.ts`：`*`/`?` 不跨 `/`，`**` 跨段，字符类与花括号，`dot`、不取反、不注释、区分大小写），用成熟的 `globset`（`literal_separator(true)`）实现，并以扩展的 glob 测试向量对照；`model-catalog` 键保持基线 glob，不改变 546ca49d 的匹配。由接入 `/v1/models` 的单元（L6b2 或服务端整合）完成；与 minimatch 的剩余差异（如嵌套花括号、`{1..3}` 范围）用 `ponytail:` 注释写明 |
| ck-provider 阶段二的次序（2026-11-21，阶段一合入 master 2b1acd3、接缝审查后） | 旧执行臂片段散在各 provider 文件里，由 `Executors::execute` 统一分派；在它还在时删除某个 provider 的片段会让树编译失败，删除分派又会让其他 provider 的片段变成死代码。故阶段二分两步。2a（最多三个写入者并行）：在契约臂上重建 pairs-audit §5.3 的能力，把选臂条件改为不再退回旧臂，带入对应的 `exec_*` 基线测试；按能力亲和分工，不再按目录：A＝核心 + OpenAI-compatible + Claude + Codex（Claude thinking replay、别名在契约臂上的同格式规范化）；B＝Interactions 家族（Interactions 上游 codec、`gemini-interactions` 契约臂、Devin 契约臂与 `devin_*` 搬移）；C＝Kimi 的 Claude 格式与 count、Meta 非 Responses 客户端 `apply_patch`（ck-translate，原 L4 M5）、xAI deferred chat、AI Studio 契约臂、Vertex Imagen、Antigravity 所用协议对函数移入其适配器。2b（一个写入者，2a 全部合入后）：删除 `Executors::execute`、所有旧臂片段与其余协议对文件、ck-config `compat.rs` 与临时访问器块，按编译器与 clippy 引导；随后对整个 crate 做一次 High 风险独立审查 |
