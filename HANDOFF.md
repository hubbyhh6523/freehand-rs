# 模型无损交接（handoff）验收记录

- 日期：2026-12-25
- 任务说明：同一会话切换模型时无损交接上下文（P0–P3 分阶段，crui 逐阶段确认）
- 基线：`f490325`；交付提交 P0 `1c80cba`、P1 `b4d3c87`、P2 `cac917e`、P3 本提交
- 状态：本地提交，未推送、未打 tag、cloud-ubuntu 未更新，等 crui 决定

## 机制一句话

带来源的权威活动历史（`.state/handoff/`，immutable spans + active_order +
overlays + policy_bindings）+ 按目标路由生成的投影。切换不重写源历史；
不可表达的实质内容 blocking 拒绝并保留旧模型；私有 reasoning /
continuation / cache ID 属 protocol_only，源端保留、仅已证明兼容的同一
路由重放，否则省略并给不含内容的限制提示。切换不调摘要模型、不主动
压缩、不删历史、不发探测请求。

## 变更文件清单

| 阶段 | 提交 | 文件 |
|---|---|---|
| P0 纯层 | `1c80cba` | `src/handoff.rs`（新，+2992）、`src/main.rs`（注册模块） |
| P1 持久化 | `b4d3c87` | `src/handoff.rs`、`src/agent.rs`、`src/osutil.rs`（耐久原子写）、`src/session.rs`、`src/control.rs` |
| P2 两端接入 | `cac917e` | `src/agent.rs`、`src/control.rs`（Web lifecycle）、`src/ui.rs`（TUI 共用切换服务）、`src/session.rs`、`src/server.rs`、`src/web/app.js`、`src/handoff.rs` |
| P3 验收 | 本提交 | `src/agent.rs`（forget/CCR ID 翻译修复 + 验收 fixture）、`HANDOFF.md`（本文） |

## 验收结论（说明第 6 节 DoD + 第 10 节反例）

结论口径：**过** = 有离线 fixture 断言；**部分** = 核心机制有断言、
组合条件未全覆盖；**未验** = 离线不可验，明示不写成已通过。

### 第 6 节

| 验收 | 结论 | 证据（测试名） |
|---|---|---|
| A→B→A＋重启 | 过（离线） | `four_format_directed_projection`（4×4 有向，含同格式异模型、Chat↔Copilot 成功路径）、`a_b_a_source_spans_unchanged_and_b_content_survives`、`switch_a_b_a_lossless_and_restart`、`switch_a_b_a_b_appends_tool_exchange_and_turn_count`（B 追加 user/assistant/tool、重启切回、turn 计数不变、恰好一次）、`proven_route_replays_verbatim_others_do_not`、`tool_id_remap_is_stable_paired_and_collision_free`。每对的已知不兼容情形由 `blocking_classification_fails_closed` 分类覆盖，非逐对矩阵 |
| 真实目标请求 | 过（mock wire） | `switch_then_mock_wire_capture_first_and_next_bodies`：切换后经真实发送路径捕获首轮+后续 body，断言 model/system 在首/tools schema/历史顺序/工具结果，并断言 secret-blob、rs_1、previous_response_id、continuation_id、cache_control、prompt_cache_key 缺席。真实供应商接受性未验（见未验清单） |
| 拒绝与降级 | 过（离线） | `switch_refusals_leave_everything_unchanged`（未迁移：未知/小窗口、request_extra 覆盖，config/transcript 字节不变、不 import）、`switch_refusals_on_migrated_session_leave_tree_unchanged`（已迁移：全树字节不变、revision 不变）、`blocking_classification_fails_closed`（未知块/字段/item、orphan/unpaired、图片能力未确认、未冻结附件、arguments 非 JSON） |
| 事务与竞态 | 部分 | 故障注入强覆盖：`store_fault_injection_recovers_to_a_or_b`（5 failpoint 逐点恢复完整 A/B、幂等）、`store_first_import_crash_before_head_cleans_residue`、`store_second_commit_and_revision_conflict_writes_nothing`、`store_external_edit_transcript_not_overwritten`、`busy_pending_model_overwrite_applies_latest`、`apply_failure_keeps_effort_off_old_model`、`lifecycle_transitions_and_recovery_fence`、`switch_same_route_noop_and_dual_process_sync`。未验：忙时真并发屏障（stop/重试与切换的真机时序）、TUI Alt-P 实际按键 |
| 兼容回归 | 部分 | 老会话无侧车 `store_unmigrated_recover_load_create_nothing`、`handoff_switch_api_rejected_and_unmigrated_untouched`；wrapped/bare `handoff_import_append_save_restart`、`switch_bare_transcript_first_migration`；坏转录/last-good `handoff_external_edit_delete_modify_and_bad_edit`、`handoff_last_good_rollback_restores_accepted`；延迟加载 server.rs `lazy_*` 四测 + `handoff_deferred_external_and_bad_edits`；大会话 `switch_large_session_import_switch_append_restart`（3000 item）；fork/rewind `fork_history_keeps_boundary_sources_and_refuses_split_cut`、`handoff_fork_seeds_child_authoritative_history`、`handoff_rewind_truncate_save_does_not_resurrect`、`anchor_cut_refuses_unresolvable_and_legacy_snippet_still_works`；压缩 `handoff_compaction_replace_and_anthropic_kept_suppression`、`handoff_compaction_rollback_keeps_queue`；forget/CCR `context_forget_projects_outgoing_bodies_for_all_providers`、`switch_forget_ccr_selection_survives_id_remap_and_restart`。未验：Web/TUI 两端同 fixture 结果等值的端到端断言（共用 `session::switch_session_model` 为代码事实，TUI 无切换测试）、CLI `--model`/ACP 对已迁移会话的恢复（存量解析/恢复测试在，已迁移语境未测）、code-only rewind 已迁移语境、fork 缺 CCR archive fallback |

### 第 10 节反例

1. note 原地追加/中间 repair：`handoff_anthropic_note_amend_keeps_length_and_source`、`handoff_repair_insert_records_middle_source` 过（纯层+保存层；重启切回组合未单独测）。
2. turn 中编辑：`handoff_external_edit_delete_modify_and_bad_edit`、`handoff_external_edit_keeps_append_only_tail`、`handoff_deferred_external_and_bad_edits` 过。
3. last-good 在 B 下回退：`handoff_last_good_rollback_restores_accepted` 部分（未做 B 下回退再切 A 的完整组合）。
4. 压缩拒绝+队列/purpose 隔离：`handoff_compaction_rollback_keeps_queue`、`handoff_purpose_rejects_auxiliary_saves` 过（one-shot/judge mock body 只含专用输入未单独捕获）。
5. strip suppression 跨 route：`handoff_strip_suppression_survives_restart` 部分（同 route 重启过；异 route 重检靠投影分类，未做端到端）。
6. 双 rewind/fork 拆合/零投影/旧 anchor：`split_merge_source_map_and_boundary_ownership`、`fork_history_keeps_boundary_sources_and_refuses_split_cut`、`anchor_cut_refuses_unresolvable_and_legacy_snippet_still_works` 部分（双入口真实端到端、code-only、缺 CCR archive 未测）。
7. tool ID 重映射+forget/CCR+B 新结果+重启切 A：`switch_forget_ccr_selection_survives_id_remap_and_restart` 过（P3 发现并修复：meta 旧 decision_id 在重映射后匹配不上，CCR 占位会复活；现按 policy_bindings+source_map 翻译到当前投影 ID）。
8. Web gate/deferred/B→C/外部消息：`busy_pending_model_overwrite_applies_latest`、`lifecycle_transitions_and_recovery_fence` 部分（顺序状态机，非真并发屏障）。
9. 双进程同 hash：`switch_same_route_noop_and_dual_process_sync`、`handoff_sync_revision_and_route_change` 过。
10. request_extra/同名异 endpoint/同模型异网关：`switch_refusals_*` 两测覆盖 request_extra 覆盖拒绝；窗口来源 `configured|catalog-unverified|unknown` 进 outcome/journal；同名异 endpoint 的测量隔离靠 route 绑定状态失效，未做专项 fixture。

### 未验清单（不写成已通过）

- 真实供应商是否接受重放的私有 reasoning/cache 关联（只能离线验 proven-route 白名单逻辑）。
- 真实 provider 网络调用下的切换后首轮（按约束只用 mock wire 捕获）。
- 断电耐久性：failpoint 模拟进程崩溃点，非真实掉电；Windows rename/锁语义靠 Windows CI。
- 忙时 stop/重试与切换的真机并发时序；Web drawModel 手机端视觉；TUI Alt-P 实际按键体验。
- 目标窗口服务端真实容纳：预检是本地保守估算（最终 body 字节/4 + reserve），非服务端保证。

## 已知不支持 / 拒绝清单

- 未知窗口且有历史：拒绝（无可靠窗口不承诺切换成功）；窗口来源为目录元数据时标 `catalog-unverified`，不宣称当前路由保证。
- 小窗口放不下：拒绝，提示先走现有压缩或选大窗口模型；切换不主动压缩。
- 非视觉目标 / 视觉能力未确认且历史含图片：blocking 拒绝，不降级成文字。
- 冻结附件文件缺失、未冻结附件引用（file_id/本地路径）、畸形 data URL、Chat tool_result 内图片：blocking 拒绝。
- 未知块/未知字段/未知 item 类型/未知 role、orphan tool_result、unpaired tool_call、tool arguments 非 JSON 对象：blocking fail closed。
- 私有 reasoning/thinking/signature/encrypted_content/cache_control/continuation：protocol_only 省略（源保留），仅 origin route 与目标 route 完全一致且列入 proven replay 时重放；同格式异模型不重放。
- image detail（分辨率提示）无法表达时 protocol_only 省略，图片本身保留。
- Copilot 无 bridge 时预检拒绝；Copilot 形状与 Chat 相同不等于路由能力相同。
- request_extra 覆盖 model/messages/input/system/tools 等权威字段：拒绝本次切换（不全局禁用 request_extra）。
- 空历史：走原有自定义模型语义，不 import。
- CLI/ACP 不新增热切换；ACP 无已发布会话热切换入口。

## 迁移说明

- 未迁移会话零变化：不全库扫描，列表/分页/只读打开不迁移；首次实际切换且预检全过后才 import。
- import 保留旧文件原始字节为一次性恢复输入（`.state/handoff/import-original.json`），旧历史来源标 unknown，不拿当前模型设置推断过去的原生 reasoning 兼容性。
- `transcript.json` 保持旧 `{"items": [...]}` 公开形状与手工编辑入口，是当前 Provider 的兼容视图；已迁移会话的权威历史在 `.state/handoff/`。
- 旧程序可读兼容视图；不承诺与不识别 manifest 的旧程序并发双写。检测到外部写入走显式编辑处理，不静默覆盖。
- 纯同格式切换且兼容视图完全相同时不重写 transcript 文件。

## Recovery 说明

- 提交协议：会话写保护内校验 base_revision 与外部指纹 → staging + manifest → 单个原子 HEAD 替换为逻辑提交点 → 刷新 config/transcript/meta 镜像。
- 提交点前中断：仍是 A（orphan staging 由恢复清理）；提交点后中断：恢复幂等补齐 B 后才允许 turn。
- 提交后镜像未完成：报 `recovery-required:` 并阻止下一轮，不谎报已切回 A；Web 标记「切换待恢复」，RecoveryRequired 时 send/effort 拒绝、model 可尝试恢复切换。
- 外部编辑：镜像与已记录旧/新指纹都不匹配时分类为 ExternalEdit，恢复不触碰任何文件；合法手工编辑作为显式历史变更导入，映射歧义时停止不猜。
- last-good 只随已接受转录推进，坏编辑不污染、不铸 revision；回退按源 revision 在当前 route 重新投影。
- 未知 schema / 篡改 manifest：保留磁盘内容并报错，不覆盖。
- 外部 config 非 route 改动的 manifest digest 定案（P3 审计发现并修复）：manifest 不可变、HEAD 存其 sha256，不能原地刷新 digest；为纯 config 改动铸 history revision 会污染 base_revision/anchor 语义，也不做。审计发现原行为两个真风险：① digest 陈旧（日常非 model 键写入即造成）会让 recover 整体以 ExternalEdit 失败，连带 transcript 镜像修复/meta patch/orphan 清理被跳过；② 非切换 commit 预读 config 字节传 Some，外部编辑落在预读与锁内读之间会被旧 snapshot 覆盖，且完整 config 字节被逐 revision 复制留存。P3 修复：recover 解耦 config（第三值只置 `config_external` 标志、跳过 config 修复，transcript/meta 照常修复，外部 config 不覆盖）；非切换 commit（保存检查点/import/fork）改传 `config: None`，digest 由 store 在锁内按文件现状登记，不再预读、不复制 payload；切换 commit 保留 `Some(merged)` 以便崩溃后恢复。digest 仍在下一次历史提交时自然刷新，陈旧窗口内仅 recover 报告 config_external，不阻断恢复、不丢数据。回归：`store_config_none_external_edit_and_config_some_refresh` 含陈旧 digest 下 transcript 镜像仍修复的断言。

## 偏差清单

- RawJson 用 serde_json::Value（preserve_order 保字段顺序与未知字段），未开 arbitrary_precision，超大数值精确性未保证。
- usage_estimate 为投影 items 保守估算；预算预检在 P2 以最终 body dry-run 组装为准，仍是本地估算。
- Anthropic system 沿用现有 convert 的 `{"role":"system"}` 形状、Chat system 沿用 Chat::note 的 user 形状，与现有管线一致。
- 块内未知字段的 Omission.block_index 为 None（field_kind/reason 完整）。

## 验证命令与结果

```
cargo fmt --check
cargo clippy --release --all-targets --locked -j 1 -- -D warnings
cargo test --release --all-targets --locked -j 1
```

结果（2026-12-25 P3 实测，-j 1）：fmt --check 过；clippy -D warnings 过；全量 **737+2 passed**（基线 P2 731+2，P3 新增 6 fixture）。

关键端到端用例（单独列）：`switch_then_mock_wire_capture_first_and_next_bodies`、
`switch_a_b_a_b_appends_tool_exchange_and_turn_count`、
`switch_forget_ccr_selection_survives_id_remap_and_restart`、
`store_fault_injection_recovers_to_a_or_b`。

## 推送 / cloud 更新前剩余事项

- crui 决定推送（ahead 4：P0+P1+P2+P3）与 cloud-ubuntu 更新；推送后看 Windows CI。
- 真实会话首次切换由 crui 本人操作验证（迁移只在那时发生）。
