# 新工程验收清单

本清单由任务 1.2 建立，是任务 11.2 的对照表。行中的“新工程状态”列在迁移时填写；只有对应测试在新工程实际通过后才可写“通过”。路径相对旧工程仓库根目录，除特别标明外均指来源基线 `546ca49d`。

## 1. 来源基线

| 项 | 固定值 | 核对方式 |
| --- | --- | --- |
| Rust 来源基线 | prep-cook/cooker master `546ca49dec5697ec84f8fb75015c2fafbc4574fc`（提交时间 2026-11-18T15:23:01+08:00） | 只读 detached worktree `/var/tmp/cooker-baseline-546ca49d`，`git rev-parse HEAD` 为该值 |
| 为何是它 | 依次含 `51de2d14`（design §1 的引用快照）、`03459f7d`（PR #174 squash 合入）与 `546ca49d`（#215，决定 82 记录）；`git merge-base --is-ancestor 03459f7d HEAD` 成立 | `51de2d14..546ca49d` 共 84 个文件变化，均来自这两个提交，没有删除任何功能入口 |
| AI-gateway 目录来源 | `xz-dev/AI-gateway` `8fa23434d350515c764e8ccaaa0072f9031d59e3`；`#core` 与 `#core-worker` 指向子模块 `services/routing/model-catalog/vendor/openai-api-pi-extension` 的 `12791ec1decc8b69d36076d2477a31ce8f79448b`（`src/metadata-core.ts`、`src/metadata-worker.ts`） | 本地克隆 `/home/xz/Code/ai/AI-gateway`：该提交存在，`services/routing/model-catalog/src/build.ts` 与 `package.json` 存在，`tests/` 下 23 个文件（含 `fixtures/membership-golden.json`、`parity.test.ts`、`catalog.test.ts`），子模块提交含上述两个文件。本地 HEAD `0c12c112` 与 `origin/main` `66e36e31` 均以该提交为祖先，`git diff 8fa23434 HEAD -- services/routing/model-catalog` 与对 `origin/main` 的 diff 均为空 |

## 2. design 引用重核

design §1 声明其源码位置按 `51de2d14`；以下覆盖 design.md 中全部 file:line 引用（§1、§2、§14 与 References），逐项在 `546ca49d` 定位相同代码，而非只比对行号。

| design 行 | `51de2d14` 位置 | `546ca49d` 位置 | 状态 |
| --- | --- | --- | --- |
| 22 | `crates/ck-stream/src/lib.rs:21`，`FRAME_BYTES = 50_000` | `crates/ck-stream/src/lib.rs:24`，`FRAME_BYTES = 16_384` | 已变：值改为 16,384（决定 81），前加 4 行注释 |
| 38 | `crates/ck-exec/src/types.rs:23-38` | 同 | 未变（文件无差异） |
| 39 | `crates/ck-translate/src/codec/mod.rs:342-391`，`RequestIngress` 等接口 | `crates/ck-translate/src/codec/mod.rs:346-395` | 移位：279-281 行插入 `DATA_CHUNK_BYTES`，接口内容不变 |
| 40 | `crates/ck-server/src/net/access.rs:20-84` | 同 | 未变 |
| 40 | `crates/ck-server/src/runtime/state.rs:579-619` | 同 | 未变 |
| 41 | `crates/ck-server/src/inference/responses_state.rs:605-687` | 同 | 未变 |
| 50 | `crates/ck-server/src/scheduling/scheduler.rs:1013-1038`、`2372-2407` | 同 | 未变 |
| 478 | `crates/ck-exec/src/lib.rs:184-222,328-349,402-416` | 同 | 未变 |
| 479 | `crates/ck-server/src/lib.rs:56-131`、`crates/ck-core/src/format.rs:4-19` | 同 | 未变 |
| 485 | `crates/ck-server/src/management/api.rs:725-925` | 同 | 未变 |
| 486 | `ui/src/app/routes.ts:44-95` | 同 | 未变 |
| References | `crates/ck-core/src/registry/dynamic.rs#L982`（`apply_prefix`）、`crates/ck-core/src/registry.rs#L43`（`ThinkingSupport`） | 同 | 未变 |
| References | `crates/ck-server/src/scheduling/scheduler.rs#L1013`、`#L2372` | 同 | 未变 |
| References | `crates/ck-server/src/inference/streams.rs#L85` | 同 | 未变；文件仅测试 461 行的 pool 大小由 64 改为 192 帧 |
| References | `crates/ck-server/src/inference/streams/resume.rs#L178` | 同 | 引用行未变；同一 `Replay::open` 的 196 行把客户端 reader 改为 `store.egress_reader`（#174） |
| References | `docs/STATE-AND-CONCURRENCY.md`、`docs/EXECUTION-CONTRACT.md`、`openspec/changes/centralize-configuration-service/proposal.md` | 同 | 未变 |
| References | `docs/INTERNAL-STREAM.md` | 同 | 已变：+29/−26 行，16 KiB 帧、决定 80 合并门槛、warm 预算措辞 |

design 的固定链接仍指向 `51de2d14` 快照；迁移时以本表 `546ca49d` 一列为准。

## 3. 验收清单

“回归”列只列在 `546ca49d` 实际存在的测试目标、文件或函数；`tests/X` 指对应 crate 的 `tests/X.rs` 集成测试。无可识别回归的行在“回归”列写“缺口 Gn”，见 §4。

### 3.1 provider 全集（入口 `crates/ck-exec/src/lib.rs:184-222` 执行器字段、`328-349` 旧 `execute` 分派、`402-416` `supports`）

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| P1 | Claude | `ck-exec/src/claude.rs`、`claude/execute.rs` | ck-exec `tests/exec_anthropic`（含 `tests/exec_anthropic/`）、`src/claude/tests.rs`、`src/claude_login_tests.rs` | [ ] |
| P2 | Codex | `ck-exec/src/codex.rs`、`codex_exec.rs` | ck-exec `tests/exec_codex`、`src/codex_tests.rs`、`src/codex_oauth_tests.rs`、`src/codex_ws_tests.rs`；ck-server `tests/codex_models`、`tests/codex_alpha`、`tests/codex_routed_images` | [ ] |
| P3 | OpenAI-compatible 自定义实例（含 GLM 等动态名称） | `ck-exec/src/openai_compat.rs`，`lib.rs:342` `openai_compat::handles` | ck-exec `tests/exec_openai_compat`、`tests/exec_openai_compat_echo`、`tests/exec_glm`、`tests/exec_glm_effort`、`src/openai_compat_cases.rs`；ck-server `tests/openai_compat_routes` | [ ] |
| P4 | Gemini 与 Gemini Interactions | `ck-exec/src/gemini*.rs`，`GoogleExecutors::gemini` | ck-exec `tests/exec_gemini`（含 interactions 用例，406 行）、`src/gemini_tests.rs`；ck-server `tests/gemini_routes` | [ ] |
| P5 | Vertex（服务帐号与 API key） | `ck-exec/src/vertex*.rs` | ck-exec `tests/exec_vertex`、`src/vertex_tests.rs`；ck-server `tests/management` 的 `vertex_service_account_import` | [ ] |
| P6 | AIStudio（旧执行路径与 `/v1/ws` relay） | `ck-exec/src/aistudio*.rs`；`ck-server/src/realtime/aistudio_relay.rs:56` | ck-exec `src/aistudio_tests.rs`；ck-server `tests/aistudio_relay` | [ ] |
| P7 | Antigravity | `ck-exec/src/antigravity*.rs` | ck-exec `tests/exec_antigravity`、`src/antigravity_tests.rs`、`src/antigravity_models_tests.rs`；ck-server `tests/antigravity_capabilities`、`tests/antigravity_credits` | [ ] |
| P8 | xAI | `ck-exec/src/xai*.rs` | ck-exec `tests/exec_xai`、`src/xai_tests.rs`、`src/xai_ws_tests.rs`；ck-server `tests/xai_usage_cancel` | [ ] |
| P9 | Kimi Platform/Coding 及别名 | `ck-exec/src/kimi/`，`lib.rs:339` `kimi::PROVIDERS` | ck-exec `tests/exec_kimi`、`src/kimi/tests/`、`tests/device_fixtures/kimi`；ck-server `tests/kimi_proof_headers` | [ ] |
| P10 | Meta | `ck-exec/src/meta*.rs` | ck-exec `tests/exec_meta`、`src/meta_exec_tests.rs`、`tests/device_fixtures/meta` | [ ] |
| P11 | Devin | `ck-exec/src/devin*.rs` | ck-exec `src/devin_tests.rs`、`tests/device_fixtures/devin`；ck-core `tests/devin_catalog_sigma` | [ ] |
| P12 | 执行契约与旧路径并存 | `lib.rs:328-349` 旧 `execute`、执行契约选择器 | ck-exec `tests/execution_contract`、`tests/exec_harness`、`tests/pipeline`；ck-server `tests/execution_flow` | [ ] |

### 3.2 文本与模型入口（`crates/ck-server/src/lib.rs:56-131`、`crates/ck-core/src/format.rs:4-19`）

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| T1 | Chat Completions、Completions | `lib.rs:63`、`lib.rs:68` | ck-server `tests/routes`、`tests/openai_compat_routes`；ck-translate `tests/chat_codec` | [ ] |
| T2 | Responses 与 Codex 路径（`/v1/responses`、`/backend-api/codex/responses`、compact） | `lib.rs:92-93,104-105`；`inference/openai.rs:398` `compact` | ck-server `tests/routes`、`tests/codex_alpha`；ck-translate `tests/responses_codec` | [ ] |
| T3 | Messages 与 count_tokens（上游计数） | `lib.rs:82-89`；`inference/claude.rs:71` | ck-server `tests/claude_passthrough`、`tests/routes` | [ ] |
| T4 | Responses `input_tokens`（只接受上游计数） | `lib.rs:94`；`inference/openai.rs:471` | ck-server `tests/gemini_routes` 的 `responses_input_tokens_counts_upstream_over_stored_history`、`tests/openai_compat_routes` 的 `responses_input_tokens_refuses_a_local_estimate` | [ ] |
| T5 | Gemini generateContent/action、Interactions | `lib.rs:106-108` | ck-server `tests/gemini_routes`；ck-translate `tests/gemini_codec` | [ ] |
| T6 | 模型列表/详情（OpenAI 与 Gemini 形状） | `lib.rs:59-62,106,108` | ck-server `tests/routes`、`tests/codex_models`、`tests/gemini_routes` | [ ] |

### 3.3 原生协议细节

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| N1 | streaming 与 non-stream codec | `crates/ck-translate/src/codec/` | ck-translate `tests/golden`、`tests/chat_codec`、`tests/responses_codec`、`tests/anthropic_codec`、`tests/gemini_codec`、`tests/boundary_codec`、`tests/canonical_reader` | [ ] |
| N2 | tools、reasoning、signatures、provenance | `crates/ck-translate/src/codec/provenance*`、`thinking.rs` | ck-translate `tests/request_fidelity`、`tests/golden`、`src/history_tests.rs`；ck-wire `src/thinking/tests.rs` | [ ] |
| N3 | 原生 compact | `inference/openai.rs:398` | ck-exec `src/codex_events_tests.rs`、`src/claude/tests.rs` 的 compact 用例 | [ ] |
| N4 | Claude cloak 原始字节透传（REQUIREMENTS G5 例外） | `ck-exec/src/claude*.rs` cloak | ck-server `tests/claude_passthrough` | [ ] |
| N5 | 扩展字段与错误形状 | `ck-server/src/http/errors.rs`、codec overreach | ck-translate `tests/request_overreach`、`tests/request_field_binding`、`tests/sdk_translator`；ck-server `tests/routes` | [ ] |

### 3.4 媒体与延迟任务

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| M1 | 图像生成、编辑、查询 | `lib.rs:69-71`；`inference/images.rs:333` | ck-exec `tests/exec_media`；ck-server `tests/media_go`、`tests/stream_media`；ck-translate `tests/images_codec` | [ ] |
| M2 | 语音与 `/v1/tts` | `lib.rs:72-73`；`inference/speech.rs:55` | ck-exec `tests/exec_media`；ck-server `tests/stream_media`；ck-translate `tests/audio_codec` | [ ] |
| M3 | 原生视频（生成/编辑/扩展/查询） | `lib.rs:74-78`；`inference/videos.rs:628` | ck-exec `tests/exec_media`；ck-server `tests/stream_media`、`src/inference/videos_tests.rs`；ck-translate `tests/video_codec` | [ ] |
| M4 | OpenAI 视频接口与内容获取 | `lib.rs:79-81` | ck-server `tests/stream_media`（含内容下载用例 471 行）；ck-translate `tests/video_codec` | [ ] |
| M5 | xAI deferred chat 与 job 绑定（固定原目标、不重复计量） | `lib.rs:64-67`；`inference/xai_deferred.rs:50` | ck-exec `tests/exec_xai`、`tests/exec_media`（1216 行）、`src/xai_tests.rs`；ck-server `tests/stream_media`（752 行 `deferred_chat_jobs_belong_to_their_caller_and_charge_once`） | [ ] |

### 3.5 会话与保留流

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| S1 | Responses 查询、删除、取消、background | `lib.rs:95-103`；`inference/responses_state.rs:878` | ck-server `tests/responses_state` | [ ] |
| S2 | 流续传（`/v1/streams`） | `lib.rs:91`；`inference/streams/resume.rs:26` | ck-server `tests/stream_resume`、`tests/stream_usage` | [ ] |
| S3 | Responses WS 与 Codex/xAI 上游 WS turn | `realtime/websocket.rs:44`；ck-exec `codex_ws.rs`、`xai_ws.rs`、`wsrelay.rs` | ck-server `tests/stream_duplex`、`tests/ws_fixtures/`；ck-exec `src/codex_ws_tests.rs`、`src/codex_ws_deflate_tests.rs`、`src/xai_ws_tests.rs`、`src/wsrelay_tests.rs` | [ ] |
| S4 | Realtime 与 Gemini Live | `realtime/api.rs:132` | ck-server `tests/realtime`；ck-translate `tests/realtime_codec` | [ ] |
| S5 | AIStudio relay | `realtime/aistudio_relay.rs:56` | ck-server `tests/aistudio_relay` | [ ] |
| S6 | 会话投影与终态计数 | `inference/sessions.rs` | ck-server `tests/realtime`、`tests/stream_usage` | [ ] |

### 3.6 登录与帐号生命周期 [High]

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| L1 | CLI 登录 flags（OAuth/device/browser、SIWC） | `crates/cooker/src/main.rs:57` 起的登录字段、`859` `login_save` | cooker `src/main.rs` 单元测试（20 个，含 2199-2208 行登录 flag 组合）、`tests/removed_flags` | [ ] |
| L2 | management OAuth、device、callback | `management/api/oauth.rs`（`management/api.rs:36` 声明）；`lib.rs:116-120` callback 路由 | ck-server `tests/management`、`tests/manage_go`；ck-exec `src/oauth_tests.rs`、`src/codex_oauth_tests.rs`、`src/claude_login_tests.rs`、`tests/device_fixtures/` | [ ] |
| L3 | 导入 | `main.rs:1163` `import_vertex`；admin import | ck-server `tests/admin_contract` 的 `import_validates_the_complete_versioned_envelope_and_media_type`、`tests/management` 的 `vertex_service_account_import`；cooker `src/main.rs` 的 `optional_first_import_only_tolerates_a_missing_file` | [ ] |
| L4 | 自动与强制刷新 | Executors prepare/refresh | ck-exec `src/oauth_tests.rs`（490 行）、`src/codex_oauth_tests.rs` | [ ] |
| L5 | 撤销与恢复不复活撤销凭据 | `management/api/session.rs`、`runtime/state.rs` | ck-server `tests/admin_contract` 的 `successful_config_restore_reports_restart_without_restoring_revoked_credentials`；ck-exec `src/oauth_tests.rs` | [ ] |
| L6 | 代理与自定义头 | `ck-exec/src/proxy.rs` | ck-exec `tests/api_key_user_agent`、`src/vertex_tests.rs`（523、543 行）、`src/codex_tls_tests.rs`；ck-core `tests/binary_strings_go` | [ ] |
| L7 | 配额探测 | `management/api/quota_probe.rs` | ck-server `tests/quota_probe_go`、`tests/quota_observation`、`tests/quota_trust` | [ ] |

### 3.7 路由与能力

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| R1 | 帐号前缀与 apply_prefix | `ck-core/src/registry/dynamic.rs:325` `credential_prefix`、`982` `apply_prefix` | ck-core `src/registry/dynamic.rs` 的 `exclusions_aliases_forks_and_prefixes_follow_go`（1910 行） | [ ] |
| R2 | 别名、exclusions | `dynamic.rs:547-560`；`ck-core/src/config/credentials.rs:102` | 同上；ck-server `tests/management` 的 `credential_excluded_models_take_priority_over_the_global_list`、`excluded_models_writes_are_validated`；`src/runtime/state.rs` 的 `select_round_robins_enabled_credentials_and_honours_exclusions` | [ ] |
| R3 | execution_models | `dynamic.rs:1633` | ck-core `src/registry/dynamic.rs` 单元测试；ck-server `tests/catalog_sources` | [ ] |
| R4 | session 粘性、恢复高优先级不抢回 | `scheduling/scheduler.rs:1013` `pick_session`；`scheduling/session.rs`、`affinity.rs:11` | ck-server `src/scheduling/scheduler.rs` 2372-2407 行测试、`src/scheduling/affinity.rs`（3 个）、`src/scheduling/session.rs`（1 个） | [ ] |
| R5 | LCP | `scheduling/lcp.rs:63` | ck-server `src/scheduling/lcp_tests.rs`（7 个） | [ ] |
| R6 | 已有显式选择策略、冷却、并发 | `runtime/state.rs:177` `with_cooldown_backend`、`scheduling/provider_policy.rs`、`store/cooldown_store.rs` | ck-server `tests/scheduler_attempts`、`tests/soonest_reset`、`tests/cooldown_races`、`src/scheduling/scheduler.rs` 的 `smooth_weights_keep_signed_credits_across_temporary_exclusions` | [ ] |
| R7 | judge/model-router | `inference/model_router.rs:555` `judge`、`865` `route` | ck-server `src/inference/model_router.rs`（17 个，含 `routes_by_difficulty_keeps_the_conversation_and_asks_the_judge`） | [ ] |
| R8 | 模型更新 | `inference/model_updater.rs:386` | ck-server `tests/model_updater`、`src/inference/model_updater.rs`（8 个） | [ ] |
| R9 | web-search、payload、thinking 整形 | ck-translate `search/`、`thinking.rs`；ck-exec payload 模块 | ck-translate `tests/web_search_overlay`、`tests/search_codec`、`tests/registry_overlay`；ck-exec `tests/exec_glm_effort`、`src/meta_exec_tests.rs`、`src/antigravity_tests.rs` | [ ] |

### 3.8 配置与管理 API [High]

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| C1 | admin/v1 资源编辑、导入导出、历史恢复 | `management/api.rs:725-925`（`router`，`/admin/v1`） | ck-server `tests/admin_contract`（含 `resource_and_history_queries_keep_committed_identity_without_storage`） | [ ] |
| C2 | v8 管理路由 | `management/api.rs:727` 起 | ck-server `tests/manage_go`、`tests/management` | [ ] |
| C3 | v0 别名 | `management/api.rs:711,728` | ck-server `tests/legacy_go` | [ ] |
| C4 | 凭据批量、下载、刷新 | `management/api.rs` | ck-server `tests/admin_contract`（176、181、195 行）、`src/store/config_store/tests.rs`（449 行） | [ ] |
| C5 | 管理 session | `management/api/session.rs` | ck-server `tests/management`、`tests/manage_go` | [ ] |
| C6 | API-call、日志、usage 管理操作 | `management/api.rs`；`observability/api.rs` | ck-server `tests/management`（2437 行 api-call）、`tests/usage_routes`、`tests/usage_dimensions` | [ ] |
| C7 | 配置持久化（store/config_store） | `store/config_store.rs:44` | ck-server `src/store/config_store/tests.rs`、`src/store/config_store/tests/encoding.rs`、`src/store/config_store/resources/tests.rs` | [ ] |
| C8 | config CLI | `crates/cooker/src/config_cli.rs:61` | cooker `tests/config_cli`、`src/config_cli.rs`（3 个） | [ ] |

### 3.9 dashboard、TUI、CLI

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| U1 | dashboard 页面与路由 | `ui/src/app/routes.ts:44-95`、`ui/src/features/` | `ui` 的 `npm run check`（Dockerfile `dashboard` 阶段：typecheck、lint、check:api、check:i18n、check:ui、knip、35 个 `*.test.ts`、build、check:astryx、check:size） | [ ] |
| U2 | 管理写操作与 API 映射 | `ui/src/features/`、`ui/tools/api-allowlist.json` | `npm run check:api`、`npm test` | [ ] |
| U3 | 语言、主题 | `ui/src/i18n/`、`ui/src/themes/` | `npm run check:i18n`、`ui/src/themes/site/palettes.test.ts` | [ ] |
| U4 | 可访问性与对比度 | `ui/DESIGN.md`、`ui/REQUIREMENTS.md` | 缺口 G3 | [ ] |
| U5 | 浏览器端到端 | `ui/scripts/browser-check-rust.mjs`、`first-run-check.mjs`、`oauth-check.mjs`、`quota-check.mjs` | 缺口 G4 | [ ] |
| U6 | 本地/远程 TUI | `crates/cooker/src/tui/mod.rs:197` | cooker `src/tui/golden.rs`、`src/tui/e2e.rs`（各 1 个）、`tests/fixtures/tui_go.json` | [ ] |
| U7 | 登录/config 命令与运行参数 | `crates/cooker/src/main.rs:410` | cooker `src/main.rs`（20 个）、`tests/config_cli`、`tests/removed_flags`、`tests/working_dir`、`tests/shutdown_signal` | [ ] |

### 3.10 运维与观测

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| O1 | 监听器与 TLS | `net/listener.rs:150` `serve` | ck-server `src/net/listener.rs`（6 个） | [ ] |
| O2 | health 与 safe mode | `lib.rs:114,183` `healthz`；`net/safe_mode.rs:44` | ck-server `tests/routes`、`tests/body_limit_go`、`src/net/safe_mode.rs`（2 个） | [ ] |
| O3 | 日志 | `observability/logging.rs`、`request_logging.rs` | ck-server `src/observability/logging.rs`（10 个）、`src/observability/logging_url_tests.rs`、`src/observability/request_logging_url_tests.rs` | [ ] |
| O4 | metrics | 未找到独立入口 | 缺口 G2 | [ ] |
| O5 | pprof（`pprof` feature） | `observability/pprof.rs`（独立 debug 监听器） | ck-server `src/observability/pprof.rs`（3 个），CI 以 `--features media-relay,pprof` 运行 lib 测试 | [ ] |
| O6 | usage/errors RESP | `net/resp.rs:15`；`observability/usage.rs:20`、`error_events.rs` | ck-server `tests/resp_protocol`、`tests/usage_routes` | [ ] |
| O7 | 脱敏 | `observability/request_logging.rs` 等 | ck-server `tests/stream_redaction`；ck-exec `src/oauth_tests.rs`（334 行） | [ ] |
| O8 | 发现与关闭生命周期 | `crates/cooker/src/discovery/mod.rs:13` | cooker `src/discovery/tests.rs`（12 个）、`tests/fixtures/discovery_*_go.json`、`tests/shutdown_signal` | [ ] |
| O9 | Linux Docker 交付 | `Dockerfile`（`runtime` 阶段） | CI `size and idle gates, image` job（运行时镜像冒烟与测量）；`bench/container-start.sh` 为手动步骤，见缺口 G5 | [ ] |
| O10 | size、idle、alloc 门禁 | `bench/gate.sh`、`bench/budgets.txt` | Dockerfile `perf` 阶段 `bench/gate.sh size`；CI idle 门禁；ck-server `tests/alloc_budget` | [ ] |

### 3.11 PR #174 合入的存储与跨 crate 修复

| # | 能力 | `546ca49d` 入口 | 回归 | 新工程状态 |
| --- | --- | --- | --- | --- |
| K1 | 16,384 字节帧及派生上限 | `ck-stream/src/lib.rs:24`、`limits.rs` | ck-stream `src/limits.rs` 的 `stream_limits_are_exact_frame_multiples`、`src/pool/tests.rs` 的 `growth_reuse_and_exact_cap` | [ ] |
| K2 | 非对齐跨帧记录、短记录共享帧 | `ck-stream/src/publication/writer.rs` | ck-stream `tests/storage` 的 `records_span_frames`、`short_data_records_share_frames`；`tests/index_runs`、`tests/scratch_packing` | [ ] |
| K3 | 冷帧范围与批量 populate | `ck-stream/src/pool/cold.rs:7`、`pool.rs:360` `warm_cold_run` | ck-stream `src/pool/tests.rs` 的 `a_reservation_populates_its_cold_frames_in_one_call` | [ ] |
| K4 | doubling prefault 与被拒降级 | `ck-stream/src/pool.rs` | `src/pool/tests.rs` 的 `prefault_doubles_the_populated_prefix`、`isolated_tmpfs_prefault_ahead_falls_back_to_the_needed_page` | [ ] |
| K5 | 帧状态 `MADV_NOHUGEPAGE` 及被拒仍可打开 | `ck-stream/src/pool/states.rs` | `src/pool/tests.rs` 的 `frame_states_stay_in_base_pages`、`decay_drops_the_states_of_punched_frames`；`src/pool/states.rs:138` 的 `states_open_where_huge_page_advice_is_refused` | [ ] |
| K6 | pool 级 warm 预算与 decay | `ck-stream/src/pool.rs` `decay` | `src/pool/tests.rs` 的 `the_warm_budget_is_pool_wide` | [ ] |
| K7 | 未用 final room 归还 pool | `ck-stream/src/publication/final_room.rs` | ck-stream `tests/exchange_quota` 的 `unused_final_room_returns_to_the_pool` | [ ] |
| K8 | egress reader 按需求发布 | `ck-stream/src/cache.rs:491` `egress_reader`、`publication/reader.rs:21` | ck-stream `tests/storage` 的 `only_a_waiting_client_egress_reader_demands_publication` | [ ] |
| K9 | ck-exec 按需求 flush | `ck-exec/src/pipeline.rs:256-257` | ck-exec `tests/pipeline/main.rs` 的 `a_waiting_client_egress_reader_is_served_before_the_flush_deadline` | [ ] |
| K10 | ck-server 客户端交付使用 egress reader | `ck-server/src/http/egress.rs:101`、`inference/streams/resume.rs:196` | ck-server `tests/stream_pipeline/producer.rs` 的 `client_deliveries_demand_publication_while_they_wait`、`a_committed_response_never_holds_back_the_producer` | [ ] |
| K11 | ck-translate Anthropic/Gemini 请求内联媒体跨帧 flush | `ck-translate/src/anthropic/request_stream.rs:281`、`gemini/request_stream.rs:241` | 缺口 G1 | [ ] |
| K12 | 存储基准门禁 | `bench/stream/gate.py`、`bench/stream/` | `python3 -I bench/stream/gate.py --self-test`、`cargo test --manifest-path bench/stream/Cargo.toml`（Dockerfile 最后测试 shard 运行 self-test）；决定 80 与 82 的同机对照见任务 10.4 | [ ] |
| K13 | 容器检查脚本 | `bench/container-start.py` | `python3 -I bench/container-test.py <外部目录>`（最后测试 shard） | [ ] |

### 3.12 统计

| 族 | 行数 | 有命名回归 | 缺口 |
| --- | --- | --- | --- |
| provider 全集 | 12 | 12 | 0 |
| 文本与模型入口 | 6 | 6 | 0 |
| 原生协议细节 | 5 | 5 | 0 |
| 媒体与延迟任务 | 5 | 5 | 0 |
| 会话与保留流 | 6 | 6 | 0 |
| 登录与帐号生命周期 | 7 | 7 | 0 |
| 路由与能力 | 9 | 9 | 0 |
| 配置与管理 API | 8 | 8 | 0 |
| dashboard、TUI、CLI | 7 | 5 | 2（G3、G4） |
| 运维与观测 | 10 | 9 | 1（G2）；O9 另含手动部分 G5 |
| PR #174 | 13 | 12 | 1（G1） |
| 合计 | 88 | 84 | 4 行（另 G5 为部分缺口，G6 为移除项待决） |

§14 点名的测试与 fixture 均在 `546ca49d` 存在：`exec_*`、`claude_passthrough`、`execution_contract`、codec goldens（ck-translate `tests/golden`）、`exec_media`、`media_go`、`stream_media`、`exec_xai`、`responses_state`、`stream_resume`、`stream_duplex`、`realtime`、`aistudio_relay`、`management`、`quota_probe_go`、provider auth fixtures（ck-exec `tests/device_fixtures`）、`scheduler_attempts`、`soonest_reset`、`catalog_sources`、`admin_contract`、`manage_go`、`legacy_go`、`resp_protocol`、`usage_routes`、`stream_redaction`、`routes`、`gemini_routes`、`codex_models`、`openai_compat_routes`、UI checks、TUI golden/e2e。

## 4. 缺口

每个缺口由所列任务负责。该任务迁移对应能力前，先针对 `546ca49d` 的行为补一个特征化测试，确认它在旧工程通过、在尚未迁移的新工程失败（任务 11.1 的先失败规则），再迁移并使其通过。[High] 标记额度/计费、登录/凭据或安全相关项。

| 缺口 | 内容 | 负责任务 | 义务 |
| --- | --- | --- | --- |
| G1 | K11：Anthropic 与 Gemini 请求 ingress 把持有的媒体 scratch 按帧逐块 flush（#174 修复了只发出第一帧的问题）。`tests/anthropic/incremental.rs` 等有媒体增量用例，但未识别出在去掉该修复时会失败的测试；Gemini 侧未找到对应用例 | 2.2（随 6.2、6.4 复核） | 补一个持有数据跨两帧以上的内联媒体请求用例，Anthropic 与 Gemini 各一，断言上游收到的解码字节完整 |
| G2 | O4：§14 写“日志/metrics/pprof”，`546ca49d` 未找到独立 metrics 路由或 Prometheus 输出；可观测数据来自 usage/stats、request logging、RESP 与 pprof | 9.6 | 先确认 §14 的 metrics 所指（若指 usage/stats，则以 C6、O6 的现有回归覆盖并修正 §14 措辞）；不得据此新增或删除功能 |
| G3 | U4：对比度与键盘可访问性无自动检查，旧工程 `REQUIREMENTS.md` 列为未强制、按评审核对 | 9.5 | 迁移页面前记录 `546ca49d` 的对比度与键盘路径基线（截图或测量值），新工程按同一清单核对；是否自动化由 owner 决定 |
| G4 | U5：浏览器端到端脚本存在于 `ui/scripts/`，依赖 agent-browser，不在 CI 中运行 | 9.5 | 对 `546ca49d` 运行一次 `browser-check-rust.mjs` 并保存结果作为特征化基线，新工程同样运行；不能以 `npm run check` 代替 |
| G5 | O9 部分：`bench/container-start.sh` 的真实镜像场景（默认配置、缺失 XDG、不安全目录、显式目录、小 pool、非法 max_frames）只是手动步骤，CI 只跑其脚本自测 | 9.6 | 新工程镜像就绪后对 `546ca49d` 镜像与新镜像各运行一次并比较结果 |
| G6 [High] | 移除项边界未决：见 §5 的 E1。Claude 客户端经非 Claude 上游时，`message_start` 的 `input_tokens` 由本地 tokenizer 估算补写；已追踪路径未发现它进入 `546ca49d` 的额度或最终 usage 记录（上游未报告 usage 时的流解析回退未验证），且它是本地 tokenizer 的使用者，保留或移除影响客户端可见的响应形状 | 4.7 | 2026-11-18 已决定移除（design §3）：先写特征化测试固定 `546ca49d` 的 `message_start` 与 usage 记录来源，再改为取上游首块输入 token、否则为 0，并验证 usage 与额度只取上游回报 |

## 5. 唯一移除项：本地 tokenizer 与计数回退

### 5.1 足迹（`546ca49d`）

| 部件 | 位置 | 说明 |
| --- | --- | --- |
| 依赖 | `crates/ck-exec/Cargo.toml:36` `tiktoken-rs = "0.7"` | 全仓只有 `ck-exec/src/tokenizer.rs:27` 直接使用；其传递依赖（`fancy-regex`、`bstr` 等）是否另有使用者需在新工程依赖闭包中核对 |
| 共享编码器 | `ck-exec/src/tokenizer.rs`（92 行），`lib.rs:111` `mod tokenizer` | o200k_base 与 cl100k_base 的进程级缓存 |
| Codex 计数 | `ck-exec/src/codex_tokens.rs`（94 行），`lib.rs:59`；测试 `src/codex_tokens_tests.rs` | 调用方：`codex.rs:533-534`（旧路径 `count_tokens`）、`codex_exec.rs:131-132`、`meta.rs:30,260`、`meta_exec.rs:163` |
| 自定义 origin 的 Claude 计数 | `ck-exec/src/tokens.rs:24` `count`（文件 232 行，`lib.rs:112`） | 调用方：`claude.rs:542`、`claude/execute.rs:375` |
| OpenAI-compatible 计数 | `ck-exec/src/openai_compat_payload.rs:568` `count_chat_tokens` | 调用方：`openai_compat.rs:388`、`openai_compat_exec.rs:330`、`openai_compat_cases.rs:77`；Vertex OpenAPI 能力经 `vertex_exec.rs:157-159` 复用 |
| xAI 计数 | `ck-exec/src/xai.rs:894` `count_input_tokens` | 调用方：`xai.rs:580`、`xai_exec.rs:134` |
| 本地计数分支 | `ck-exec/src/types.rs:185` `Counted::Local`；`pipeline.rs:110-111,120` `Answer::Local` 与 `local_count` | 产生者：`meta_exec.rs:170`、`xai_exec.rs:141`、`codex_exec.rs:139`、`claude/execute.rs:318`、`openai_compat_exec.rs:190`、`vertex_exec.rs:159`；测试替身 `tests/execution_contract.rs:44`、`tests/pipeline/support.rs:236`、`tests/pipeline/main.rs:162` |

### 5.2 必须保留

| 部件 | 原因 |
| --- | --- |
| `Counted::Upstream` 及各 provider 的上游 count（`gemini_exec.rs:106`、`claude/execute.rs:348`、`antigravity_exec.rs:213`、`vertex_exec.rs:152-155`） | 上游计数是保留能力 |
| `pipeline.rs:110` `upstream_count_only` 与 `local_count_refused`（`pipeline.rs:233`），及 `tests/openai_compat_routes` 的 `responses_input_tokens_refuses_a_local_estimate` | 不支持时明确拒绝、不给估算，正是移除后的目标行为 |
| `ck-exec/src/tokens.rs` 的 `first_party`（调用方 `claude.rs:588,1099,1330`） | 与计数同文件，但决定 Claude 首方/自定义 origin 的 cloak 与工具策略，不是 tokenizer；移除 `tokens.rs` 时必须先迁出 |
| `ck-server/src/inference/model_router.rs:490` 的字节启发式 | 注释提到 tokenizer，但不使用 tokenizer |
| ck-translate 的 `token_count` 渲染钩子：`openai_claude.rs:22-24` `claude_input_tokens(count)`，及复用它的 `gemini_claude.rs:20`、`codex_claude.rs:22`、`antigravity_claude.rs:31` | 只把已给定的计数格式化为 `{"input_tokens":N}`，不估算；上游计数经它翻译，例如 `ck-exec/src/gemini.rs:638-640` 读取上游 `totalTokens` 后调用 `translate_token_count`。移除会让 Claude 客户端经 Gemini countTokens 得到错误响应形状 |

### 5.3 待决

| 项 | 位置 | 问题 |
| --- | --- | --- |
| E1 [High] | `ck-exec/src/gemini_stream.rs:305` `claude_input_tokens`（o200k_base 估算请求文本）及其唯一调用方 `gemini_stream.rs:278-291`（把估算写入 `message_start` 的 `message.usage.input_tokens`）；单元测试 `src/gemini_tests.rs:776` | 这是生成路径上的本地估算，不是 count 接口回退。移除会改变 Claude 客户端经非 Claude 上游时 `message_start` 的 `input_tokens`。独立审查的静态追踪：旧 `Tracker::event` 能解析该事件，但上游已报告时以上游观测为准（`reported.seen`，`ck-server/src/observability/usage_record.rs:2692-2695`），contract 路径的规范 usage 覆盖旧观测（`:2648-2652`）；上游未报告时回退到 `self.stream.detail()` 的流解析结果（`:2695`），这一回退是否会读到该估算未端到端验证。独立审查在已追踪路径中未发现它进入额度扣减或最终 usage 记录。归属见缺口 G6。2026-11-18 用户决定移除：`message_start` 的 `input_tokens` 取上游首块已报告的输入 token，否则为 0（design §3） |

## 6. 固定二进制验收记录

矩阵中的复选框只在该行全部行为与复核完成后更新。下表先记录实际收到调用、发送的协议和还缺的证据。各记录指向固定源码；后继版本须以新构建重跑，不能从早期测试通过推断。

固定 Rust 基线为 `546ca49d`。诊断输入 `4616fd1` 尚未采纳；源码、二进制与运行日志由 `/var/tmp/cnx-video-http-evidence/{combined-source.sha256,combined-verified.sha256}` 标识。在同一诊断版本运行以下脚本：`/var/tmp/netless timeout 60 taskset -c 0-3 python3 -I SCRIPT BASELINE CANDIDATE`。Rust 实时监听器用例在相同普通用户隔离下复跑。脚本在 `/var/tmp`，作为当前实验的留存输入，不是最终仓库门禁。

| 矩阵 | 输入与观察 | 当前执行与判据 |
| --- | --- | --- |
| M3、M4 | `/var/tmp/cnx-video-http-evidence/video-differential.py`：两个二进制都通过十步创建、查询、下载与原始字节恢复；七次 mock 调用；19 字节原体、15 字节后缀。`combined-routes-quota.log` 的 `videos::` 监听器用例证明并发轮询、原凭据、报告量只扣一次且不重复报量；只有成本字段不扣。 | `routes.rs` 视频入口进入 `flow::video_create` 或 `flow::video_poll`，现有 xAI job codec 及命名用量接同一额度完成。表满、下载代理、发布失败与覆盖范围见 `verification/video-job-http.md@4616fd1`。 |
| M2 | 同一 `combined-routes-quota.log` 的 `speech::` 用例通过首字节前回退、两个入口、音频字节恢复。 | `flow::speech`；仍须最终基线完整媒体对照，不将候选回归用例算成所有 provider 的并列证明。 |
| T2、RHTTP-3 | `/var/tmp/cnx-verification/codex-post-red.jsonl`：固定基线 `/backend-api/codex/responses` 真正出站至 Chat 并返回生成内容，`4616fd1` 裸 404 无出站。部分挂载会把报告记为普通 Responses。`0aff7ae` 三个接缝通过：两个实际请求路径、真实出站和各扣五个 token 一次，报告 endpoint 正确。 | 使用共享 Responses Flow，不得仅因 URL 别名而改变客户端来源。`173c7dd` 的 Astra 固定范围复核通过，修正了此前超限单元增长。未采纳的合流 `843a90a` 同时通过双路径、浏览器 relay、348 项 server、15 项 cooker、123 项路由和 7 项额度 CLI；整树尺寸仍未通过。临时 key 和 Interactions 来源仍须单独验收。 |
| S5、P6 | `/var/tmp/cnx-verification/aistudio-relay-witness.py`：基线和未采纳诊断 `4fd6bb3` 均完成独立鉴权、浏览器往返、公开 Gemini 回包、断开后拒绝；`4616fd1` 裸 404。独立继承的普通 Gemini codec 用例和浏览器缺省/显式零边界均通过，见 `verification/aistudio-relay-http.md@4fd6bb3`。 | relay 使用现有短期凭据、Gemini Flow 和统一结算。合流后仍须证明持有中的握手遇到配置发布、实际持久化边界、剩余消融和独立高风险复核。 |
| O3、O7 | `/var/tmp/cnx-verification/claude-capture-witness.py`：两版各有实际 Claude POST 且 generation 200。关闭捕获均为 0 文件，开启时基线 1 份脱敏记录、`4616fd1` 与后继 `843a90a` 都为 0。 | Claude 已经过共享保留与结算路径，但捕获 callback 未接入。恢复受控捕获及唯一日志后复跑相同条件；另证鉴权、脱敏、失败、截断、容量、发布时序与对账。 |
| O9、O10 | 使用未修改的固定基线 `tools/check-rust-size.py --root <诊断目录> --ratchet <固定基线>/tools/rust-size-ratchet.txt` 审计 `4616fd1` 和 Codex 候选 `0aff7ae`。两次退出 1，各输出 1,076 行；`flow.rs` 2,393→2,410 行，`handle_input` 315→328 行，`responses.rs` 测试 680→730 行。`4fd6bb3` 同样未通过：147 个未列入 ratchet 的超限文件、331 个超限函数、25 条现有 ratchet 增长、21 条应下调或移除、552 条已移动或删除。原始输出 `/var/tmp/cnx-codex-http-evidence/size-{4616fd1,0aff7ae}.log`、`/var/tmp/cnx-verification/size-4fd6bb3.log`。 | 按固定基线 `REQUIREMENTS.md:56–57,190` 区分原样迁移、改写和删除。只对确认等价的已列项目迁移原路径上限，不能新增或提高额度；改写的超限单元必须拆分并重跑实际门禁。未将旧路径或搬迁项算作独立新增缺陷。此记录不是镜像或性能门禁。 |

本诊断版本的整仓超时、分 crate 结果、基线也失败的 8 MiB 池用例和最新固定二进制对照记录在 [843a90a 工作区验证](verification/workspace-843a90a.md)。它们不替代 11.1–11.5。

其他行仍以 §3 的固定基线用例和 `integration-obligations.md` 为依据，尚无此诊断版本的完整执行记录。进入 11.2 前，应在同一最终输入展开未验证行，记录是否经过 `Executors::start`/`start_turn`、未迁移入口或旧执行代码。图索引的调用结果不代替真实调用，也不授权移除旧代码。

## 7. 盘点限制

- §3 的“回归”列是基线路径盘点；除 §6 和各验证记录明确保存的运行外，测试存在不证明已经执行或覆盖完整。
- 按函数名和关键词定位测试，单元测试可能还覆盖了表中未列的能力；缺口 G1 至 G5 是“未识别”，不是“确认不存在”。
- 未核对 `tiktoken-rs` 传递依赖在其他 crate 中的实际使用。
- 未核对 `specs/existing-feature-compatibility/spec.md:9` 仍以 `51de2d14` 为基线的措辞；`546ca49d` 是其超集，未删除任何入口。
- AI-gateway 只在本地克隆中核对，未联网比对 GitHub 上的当前状态。
