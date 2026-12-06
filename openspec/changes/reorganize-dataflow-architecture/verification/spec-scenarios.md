# 规格场景与验证证据

任务 11.1 的场景索引。候选产品源码与合流验证提交 `21206b0` 一致；后续单独追加的测试见证据列。兼容来源为 `546ca49d`。[兼容清单](../acceptance.md) 负责基线对照，[集成义务](../integration-obligations.md) 负责关闭缺口。此处记录证据范围，不更改任务状态。[合流记录](product-composite.md) 给出逐次命令与结果。

- **合流**：在上述同源合流树的日志中找到相应用例通过。若一行仍列缺口，该结果只证明已列范围。
- **定向**：候选源码中存在对应测试，或只在独立候选上有运行证据。单元、适配器和独立候选的证据不替代最终服务验证。
- **缺**：没有能证明该场景的候选用例，或属于交付门禁。以证据列中的未完成行为为准，不以路由返回非 404 为准。

测试路径相对 `crates/`。表中 `HTTP` 指 `cooker/tests/slice_route.rs`；`HTTP/<模块>` 指 `cooker/tests/slice_route/<模块>.rs`；`Chat` 指 `cooker/tests/slice_chat.rs`；`Flow` 指 `ck-server/src/flow_tests.rs`。合流日志为 `/var/tmp/product-integ-work/stream-resume-combined-{http,lib}.log`。明确定向用例的补充日志为 `/var/tmp/product-integ-work/spec-scenarios-route.log`。独立候选和剩余消融范围见各自验证记录；建立索引不产生测试通过或消融记录。

## 基线测试清点

对固定 `546ca49d` 和产品候选 `a606ed3` 运行 `/var/tmp/cnx-verification/test-name-inventory.py`；机器可读结果为同目录的 `test-name-a606ed3.json`。在 Git 跟踪的 Rust 源码中找到基线 2,780 个测试声明、2,729 个不同名称。候选中，2,102 个名称各有一个匹配（其中 1,107 个路径不同）；32 个名称重复，须按模块和实际测试内容消歧；2 个名称匹配数量不足，均缺 cooker TUI 中的同名测试；593 个名称没有匹配。无匹配不能直接认定为功能缺失：需要逐项记下改名、替代测试、批准移除或待迁原因。此清点不覆盖宏生成测试，不证明测试已运行，也不关闭 11.1 或 11.2。

## existing-feature-compatibility

| [场景](../specs/existing-feature-compatibility/spec.md) | 证据与剩余条件 |
| --- | --- |
| [A provider still uses the old execution path](../specs/existing-feature-compatibility/spec.md#L11) | 定向：`ck-translate/tests/exec_aistudio.rs`、`ck-translate/tests/exec_devin.rs`。`RHTTP-3` 仍需实际服务的 Responses 成功和失败用例。 |
| [An unsupported combination is requested](../specs/existing-feature-compatibility/spec.md#L16) | 合流：`HTTP/gemini::gemini_actions_keep_the_baseline_route_and_error_surface`，`HTTP::image_and_speech_only_models_are_refused_on_the_chat_route`。其余组合由 11.2 的矩阵核对。 |
| [Existing clients replay a protocol fixture](../specs/existing-feature-compatibility/spec.md#L25) | 定向：`HTTP/gemini::gemini_http_uses_the_path_model_and_preserves_client_framing` 等协议用例；合流记录中的基线监听器对照只证明两条生成路径和路由可达性。完整状态、头、事件顺序与载荷对照未运行。 |
| [Claude passthrough depends on original bytes](../specs/existing-feature-compatibility/spec.md#L30) | 定向：`ck-translate/tests/exec_anthropic/cloak.rs::shaped_requests_reach_the_upstream_byte_for_byte_as_on_the_old_route`；需将原始字节与签名输入见证贯通到已挂载的 HTTP 入口。 |
| [A deferred job is polled repeatedly](../specs/existing-feature-compatibility/spec.md#L39) | 合流：`HTTP/deferred_chat::deferred_chat_http_pins_job_and_charges_concurrent_completions_once`。视频与图像轮询仍需挂载验证，延迟 Chat 独立复核仍未完成。 |
| [A retained response is cancelled or deleted](../specs/existing-feature-compatibility/spec.md#L44) | 合流：`HTTP/responses::background_turns_publish_cancel_or_delete_once`、`responses_history_is_published_and_deleted_under_its_owner`。不证明原生绑定或 WS 上的取消。 |
| [An upstream credential refreshes](../specs/existing-feature-compatibility/spec.md#L53) | 缺：基线 `harness/fixtures.py` 的到期 token 与 provider 强制刷新回归须经成品配置、出站请求、真实私有数据库及撤销边界重跑。refresh 状态单元测试不能替代该证据。 |
| [An existing management client changes configuration](../specs/existing-feature-compatibility/spec.md#L62) | 合流：`HTTP/management_http::management_restore_changes_admitted_keys_but_not_quota_or_the_restart_authority`、`management_sign_in_requires_a_same_origin_request_and_sets_a_private_cookie`。仍缺 CLI/TUI、真实浏览器和陈旧写入的最终调用方对照。 |
| [Existing configuration has no new quota policy](../specs/existing-feature-compatibility/spec.md#L67) | 合流：`Chat::legacy_key_keeps_original_admission`、`invalid_key_and_uninitialized_record_are_refused`，`cooker/tests/quota_cli.rs::a_corrupt_or_unknown_file_is_refused_and_left_alone`；开放入口及损坏状态继续按 11.4 的重启演练验证。 |
| [Shared text inference works but media or management is absent](../specs/existing-feature-compatibility/spec.md#L77) | 缺：这是交付约束。见兼容清单及未勾选任务；不因上述用例通过而关闭。 |

## flow-lifecycle

| [场景](../specs/flow-lifecycle/spec.md) | 证据与剩余条件 |
| --- | --- |
| [The identifier range wraps while a response is retained](../specs/flow-lifecycle/spec.md#L11) | 定向：`ck-data-control/src/request_id.rs::wraparound_skips_values_still_held`、`the_last_holder_releases`；`cooker/src/tests.rs::a_client_disconnect_releases_its_request_id_and_pool_expiry_reclaims_the_streams`。仍需跨回绕同时验活请求 ID 与已保留响应自身 ID 的关联。 |
| [A request retries another target](../specs/flow-lifecycle/spec.md#L16) | 合流：`HTTP/anthropic::reported_failed_attempt_and_fallback_each_publish_once` 验同一请求、两个目标和两个用量结果。 |
| [A compatible destination follows an incompatible candidate](../specs/flow-lifecycle/spec.md#L25) | 定向：`ck-translate/tests/pipeline/` 的客户端/目标边界用例；需在实际路由证明跳过不兼容帐号且零发送，再由允许的目标成功完成。 |
| [A credential is revoked after request admission](../specs/flow-lifecycle/spec.md#L30) | 合流：`Flow::a_failover_never_sends_to_a_credential_changed_during_the_attempt`、`a_pick_reselects_when_the_credential_rotates_before_dispatch`。原子发布改动的证据单列，需合流复跑。 |
| [The upstream fails after the first deliverable event](../specs/flow-lifecycle/spec.md#L39) | 合流：`HTTP::no_failover_after_commitment`、`Chat::a_truncated_committed_stream_ends_only_after_the_in_memory_debit`。其他协议失败终态需按 11.2 核对。 |
| [A document reader disconnects](../specs/flow-lifecycle/spec.md#L48) | 合流：`Flow::a_client_disconnect_keeps_the_upstream_attempt_until_its_body_ends`、`HTTP/stream_resume::live_resume_follows_the_producer_after_disconnect_without_another_debit`。 |
| [A failed response is no longer needed for accounting](../specs/flow-lifecycle/spec.md#L53) | 合流：`HTTP::storage_fault_after_admission_lets_the_fallback_finish`、`Chat::a_failure_with_usage_answers_only_after_the_in_memory_debit`。组合行为已行使，负载释放与保存屏障同时发生时的容量须补精确断言。 |
| [An encoded field crosses input chunks](../specs/flow-lifecycle/spec.md#L62) | 定向：`ck-translate/tests/boundary_codec.rs::json_unknown_values_round_trip_across_every_fragment_boundary`、`ck-translate/tests/semantic/response_media.rs::native_audio_fragments_reassemble_across_every_base64_boundary`；尚未用同一服务级分片矩阵验目标与额度不变。 |
| [Shutdown begins during a quota save](../specs/flow-lifecycle/spec.md#L71) | 合流：`Chat::shutdown_waits_for_the_running_save`、`shutdown_waits_for_in_flight_settlement`。保留 TLS/RESP 关停候选的独立证据，未合流。 |

## flow-observation

| [场景](../specs/flow-observation/spec.md) | 证据与剩余条件 |
| --- | --- |
| [A request fails once and succeeds on retry](../specs/flow-observation/spec.md#L11) | 合流：`HTTP/anthropic::reported_failed_attempt_and_fallback_each_publish_once` 证实两个尝试。`OBS-1` 仍需同一个最终请求结果、共享日志和错误出口。 |
| [A response finishes before saving](../specs/flow-observation/spec.md#L20) | 合流：`Chat::response_does_not_wait_for_a_blocked_save` 比较已保存和内存修订，并验证解除屏障后保存。 |
| [A usage subscriber is absent or disconnected](../specs/flow-observation/spec.md#L25) | 合流：`HTTP/anthropic::anthropic_http_settles_the_reported_stream_once`、`Chat::client_disconnect_still_settles_once`。断开外部 RESP 订阅的监听器证据仅在 `6252e21`，不能用客户端断开代替。 |
| [A request contains credentials and sensitive continuation data](../specs/flow-observation/spec.md#L34) | 合流：`Chat::secrets_stay_out_of_logs`、`HTTP::secrets_and_sessions_stay_out_of_logs`；未覆盖原生引用、统一 capture、RESP 与错误出口。受保护的旧导出须另核 `OBS-3`。 |
| [An operator reconnects to an existing live usage subscription](../specs/flow-observation/spec.md#L43) | 定向：`ck-server/src/observability/usage.rs::subscribers_take_records_and_are_dropped_when_full_or_disabled`；监听器候选 `6252e21` 有订阅断开、队列回退和不重复扣减的隔离证据；合流及真实错误事件仍缺。 |

## layered-key-admission

| [场景](../specs/layered-key-admission/spec.md) | 证据与剩余条件 |
| --- | --- |
| [Local credit remains but the upstream is unavailable](../specs/layered-key-admission/spec.md#L11) | 合流：`HTTP::cooling_target_is_skipped_until_it_recovers`、`exhausted_candidates_answer_like_the_old_service`；帐号并发和两个公开别名一起验证见路由场景。 |
| [Concurrent requests consume more than the remaining balance](../specs/layered-key-admission/spec.md#L20) | 合流：`Chat::overspend_reaches_zero_then_refuses`；`HTTP/anthropic::reported_failed_attempt_and_fallback_each_publish_once` 单独验证报告量。仍需把并发饱和与每次报告量汇总放在同一用例。 |
| [A failed attempt reports usage](../specs/layered-key-admission/spec.md#L25) | 合流：`HTTP/anthropic::reported_failed_attempt_and_fallback_each_publish_once`，`Chat::a_failure_with_usage_answers_only_after_the_in_memory_debit`。 |
| [No usage is returned](../specs/layered-key-admission/spec.md#L34) | 合流：`Chat::missing_usage_charges_zero_and_is_marked`，`HTTP/anthropic::anthropic_http_buffers_a_message_and_refuses_a_truncated_stream` 区分未报告和显式零。 |
| [Cumulative usage is observed and the response is replayed](../specs/layered-key-admission/spec.md#L39) | 合流：`HTTP/stream_resume::live_resume_follows_the_producer_after_disconnect_without_another_debit`。定向：`ck-quota/tests/quota.rs::cumulative_snapshots_charge_only_the_last`。还需同一个公开流提供多次累计报告后重放。 |
| [Disk synchronization is delayed](../specs/layered-key-admission/spec.md#L48) | 合流：`Chat::response_does_not_wait_for_a_blocked_save`，`the_client_finishes_only_after_the_in_memory_debit`。 |
| [Another debit happens while an older image is saving](../specs/layered-key-admission/spec.md#L53) | 定向：`ck-quota/tests/quota.rs::an_older_save_finishing_never_restores_memory`、`debits_during_a_save_coalesce_into_one_follow_up_save`；最终树复跑。 |
| [Persistence fails while another request is already running](../specs/layered-key-admission/spec.md#L62) | 合流：`HTTP::storage_fault_after_admission_lets_the_fallback_finish` 和 `Chat::save_failure_pauses_admission_until_recovered`；验已获准尝试仍结束及新准入在失败期间拒绝。 |
| [A normal restart follows completed saving](../specs/layered-key-admission/spec.md#L71) | 合流：`Chat::restart_restores_saved_balance`，`HTTP/anthropic::anthropic_http_settles_the_reported_stream_once`。 |
| [The process crashes before a debit reaches disk](../specs/layered-key-admission/spec.md#L76) | 合流：`Chat::crash_before_persistence_restores_the_last_saved_balance`。与 11.4 的损坏/关停演练分开。 |
| [A key is rotated or restored](../specs/layered-key-admission/spec.md#L85) | 合流：`HTTP/management_http::management_restore_changes_admitted_keys_but_not_quota_or_the_restart_authority`。仍需按 4.6 覆盖完整轮换和其他入口。 |
| [A provider has no count endpoint](../specs/layered-key-admission/spec.md#L94) | 合流：`HTTP/gemini::anthropic_count_refuses_a_destination_without_an_upstream_counter`、`http_count_uses_the_upstream_and_never_debits_the_control_key`；Responses `input_tokens` 路由和无本地 fallback 的最终依赖核查未完成。 |

## model-catalog-resolution

| [场景](../specs/model-catalog-resolution/spec.md) | 证据与剩余条件 |
| --- | --- |
| [All sources define a context limit](../specs/model-catalog-resolution/spec.md#L11) | 定向：`ck-model-catalog/src/metadata/fallback_tests.rs::user_config_ranks_highest`。`8a733ae` 的公开目录证据在 `verification/catalog-http.md`，需合流并核对来源语义。 |
| [Provider information is partially missing](../specs/model-catalog-resolution/spec.md#L16) | 定向：同文件 `present_values_stay_known_even_when_zero_false_or_empty`、`the_default_chain_only_adds_fields_the_registry_lacks`；需最终树公开目录、Codex 和 glob 向量。 |
| [The catalog knows a model but no target serves it](../specs/model-catalog-resolution/spec.md#L25) | 定向：`HTTP::unknown_model_is_refused_without_an_upstream_call` 证明没有目标时的行为；需在合流后使用确实存在于目录兜底的 ID 重跑。 |
| [A selected target rejects a requested reasoning level](../specs/model-catalog-resolution/spec.md#L34) | 定向：`ck-provider/src/thinking/tests.rs::replays_go_thinking_matrix`。需在同一合流请求中启用含该等级的目录并断言执行仍使用目标能力。 |
| [Catalog metadata changes during streaming](../specs/model-catalog-resolution/spec.md#L43) | 合流：`Flow::a_publication_changing_the_prefix_mapping_leaves_the_running_request_on_its_registry`。`610a631` 另有挂起配置发布的目录视图和凭据隔离证据。Astra 完成同家族纠错复核；高风险复核和最终合流仍待完成。另需在请求准入后更新独立的 provider 目录或能力代数，验证旧请求与后续请求各自使用一致视图。 |

## native-continuation-bindings

| [场景](../specs/native-continuation-bindings/spec.md) | 证据与剩余条件 |
| --- | --- |
| [One history has references on two targets](../specs/native-continuation-bindings/spec.md#L11) | 缺：需按 `RHTTP-1` 在两个帐号下验证同一历史的绑定及出站引用。线路发现 `b31a8ff` 没有绑定。 |
| [Another control key requests a retained response](../specs/native-continuation-bindings/spec.md#L20) | 合流：`HTTP/responses::responses_history_is_published_and_deleted_under_its_owner`、`HTTP/stream_resume::every_unusable_identity_gets_the_same_410`。还没有带上游原生引用的作用域用例。 |
| [A native reference expires before client commitment](../specs/native-continuation-bindings/spec.md#L29) | 缺：`continuation-design.md` §6.1、§6.4 的失效识别、一次重建和计费证明未实现。 |
| [An upstream connection times out](../specs/native-continuation-bindings/spec.md#L38) | 缺：普通重试不证明发送原生引用后的超时决策；需要 `timeout_is_not_a_reference_failure`。 |
| [A target has no native continuation support](../specs/native-continuation-bindings/spec.md#L47) | 合流：`HTTP/responses::responses_history_is_published_and_deleted_under_its_owner` 证明禁用时展开完整历史；未证明目标自动检测、回退记忆和 xAI。 |
| [History was deleted before reconstruction](../specs/native-continuation-bindings/spec.md#L52) | 合流：同一用例删除后收到 `previous_response_not_found`、没有下一次上游发送。仍需有原生绑定的删除/淘汰与修复竞态。 |

## route-target-selection

| [场景](../specs/route-target-selection/spec.md) | 证据与剩余条件 |
| --- | --- |
| [A public alias targets a differently named upstream model](../specs/route-target-selection/spec.md#L11) | 合流：`HTTP::public_alias_sends_the_targets_own_model_name`、`HTTP/anthropic::anthropic_http_settles_the_reported_stream_once` 分别验实际上游模型及观测的 route/target。 |
| [An account prefix limits the target set](../specs/route-target-selection/spec.md#L16) | 合流：`HTTP::account_prefix_limits_the_target_set`，`bound_account_out_of_prefix_scope_is_not_inherited`。 |
| [Two requests belong to the same session](../specs/route-target-selection/spec.md#L25) | 合流：`HTTP::session_stays_on_its_account`、`unset_strategy_and_affinity_are_random_and_sticky`。 |
| [The bound account is no longer eligible](../specs/route-target-selection/spec.md#L30) | 合流：`HTTP::failed_bound_account_rebinds_the_session`、`bound_account_out_of_prefix_scope_is_not_inherited`，`Flow::a_failover_never_sends_to_a_credential_changed_during_the_attempt`。 |
| [Ordered targets fall back to an alias](../specs/route-target-selection/spec.md#L39) | 合流：`HTTP::load_balancer_falls_through_to_each_tiers_model`、`ordered_targets_fail_over_and_send_the_fallback_model`。 |
| [A preferred target recovers](../specs/route-target-selection/spec.md#L44) | 合流：`HTTP::recovered_priority_does_not_take_back_a_bound_session`、`load_balancer_recovery_does_not_take_back_a_session`。 |
| [Two aliases point at one account](../specs/route-target-selection/spec.md#L53) | 缺：选择器的单帐号约束需经实际服务的两个公开别名和一个被占用的帐号证明，不以模型级冷却测试替代。 |
| [Client and upstream use different supported protocols](../specs/route-target-selection/spec.md#L58) | 合流：`HTTP/anthropic::anthropic_http_uses_chat_upstream_and_keeps_the_messages_contract`（`spec-scenarios-route.log`）经实际 cooker 验证 Anthropic 入口、Chat 出站模型和载荷、Anthropic 响应形状及一次扣减。完整基线矩阵仍按 11.2 核对。 |
