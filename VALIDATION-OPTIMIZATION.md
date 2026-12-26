# 优化验证记录：分层解耦与行为保持

- 日期：2026-12-26
- 工作区：`/freehand-rs`，基点 `45e41e5` 加工作区已有的上一轮 `model_catalog`/`draft-rules` 未提交改动；本轮未执行 `git commit` 或 `git push`。
- 环境：Linux 7.0.0-56-generic x86_64，4 vCPU Intel Xeon Skylake，7.7 GiB RAM，
  `rustc 1.100.1`，`cargo 1.100.1`，`node v22.22.1`，`git 2.53.0`。
- 未执行真实凭据/生产 HOME；测试使用隔离临时目录与本地假服务。

## 1. T0 基线（当前环境）

本轮继续实施时工作区已包含 T1–T4 的主体改动，未找到上一轮保存的基线二进制/完整快照。
补测时用 `/tmp/freehand-task-spec-before.json`（本轮开始前的文件哈希快照）精确重建了改动前源码：
`workbench.rs/control.rs/gitflow.rs/agent.rs/session.rs` 取 `git HEAD`（上一轮未改），
`main.rs`/`server.rs` 去掉本轮改动后 SHA-256 与快照**完全一致**，
`model_catalog.rs/ui.rs` 仅存在 rustfmt 格式差异；重建过程见 `validation/baseline-reconstruction.txt`。
据此重新构建了 before release 二进制并完成第 4 节 A/B 测量。

以下为当前工作区在补测前实际执行的完整单测基线，失败项与任务记录的 4 项历史基线**同名同因**：

```bash
cargo test --bin freehand
# 退出码 101
# test result: FAILED. 745 passed; 4 failed; 0 ignored
```

| 失败测试 | 原因 |
| --- | --- |
| `inputs::tests::run_shell_returns_code_and_merged_output` | 环境 `/root/.profile` 输出到 stderr 被合并进 shell 输出（`/.cargo/env: No such file or directory`） |
| `acp::tests::cancel_running_command_and_continue` | `tool output did not arrive`（既有超时/时序问题） |
| `server::tests::auth_host_origin_and_content_type` | 既有失败，`assertion left != right failed` |
| `server::tests::workbench_files_git_and_state` | 环境缺少 Git `user.name/user.email`，提交返回 409 |

性能 A/B 测量见第 4 节；因 before 由源码精确重建（main/server 哈希校验通过），
记录为“重建基线对照”，不把它冒充改动前现场保存的二进制。

## 2. 每个任务的实际改动与边界

### T1a/T1b：`repo_ops`

- 新增顶层模块 `src/repo_ops.rs`（650+ 行），搬家而非复制：
  `WorkbenchError/Result/EditorCommand`、`require/require_status`、`DEVNULL`、`GIT`、
  `run/run_editor/editor_command_process`、`git/git_timeout/read_git`、`git_root`、
  `resolve/resolve_partial`、`git_entry`、`in_related_worktree`、`status_rows`、
  `push_target`、`git_status`、`read_only_args/filters/no_filters`。
- `control.rs` 图片路径改用 `repo_ops::in_related_worktree`；
  `gitflow.rs` 重导出并直接使用 `repo_ops`；
  `workbench.rs` 保留旧公开入口 `pub use` 并继续提供 `Failure/WResult`。
- 不允许依赖：`server/workbench/control/gitflow`；实际仅新增 `repo_ops → osutil`。
- 新增刻画测试 6 项（`repo_ops::repo_ops_tests`）：环境清理、输出/错误裁剪、
  启动失败/超时、缺失尾部路径解析、worktree 授权（正常/无关仓库/失效登记/替换目录/
  符号链接/空格与 Unicode）、只读 Git 参数与 filter 关闭参数；原
  `git_entry_tests` 随实现搬到 `repo_ops`。

### T2：deferred 物化归 Agent 所有

- `src/agent.rs` 新增私有 `defer_transcript(raw: Option<&[u8]>)` 与
  `ensure_legacy_deferred_items()`；原 `session::defer_transcript` /
  `session::ensure_items` 中写 Agent 字段的实现迁入。
- `session.rs` 删除这两个跨所有权辅助函数，保留
  `transcript_scan`/`transcript_scan_bytes` 与宽松 `transcript_items`。
- 公共门面 `Agent::ensure_items/start/start_lazy` 签名不变；`ensure_items` 保留 handoff
  分支，只有 legacy 分支委托新内部方法；未合并严格/宽松两个 `transcript_items`。
- 既有 `agent::tests`（`lazy_open_recovers_history_and_turn_without_counters`、
  `last_good_copy_is_validated_when_counters_are_missing`、
  `handoff_deferred_external_and_bad_edits` 等）继续覆盖三分支/坏主文件/坏 last_good。

### T3：`workbench_host`

- 新增 `src/workbench_host.rs`，固定 11 个方法的 `WorkbenchHost: Send + Sync` 端口。
- `Workbench.host: Mutex<Option<Weak<dyn WorkbenchHost>>>`，`attach` 为 `pub(crate)`；
  `host()` 只在槽锁内 upgrade 并返回拥有所有权的 `Arc<dyn WorkbenchHost>`。
- `server.rs` 内 `impl WorkbenchHost for Hub`，所有委托用 `Hub::...` 显式固有方法；
  `Hub::new` 内 `Arc<Hub> → Arc<dyn WorkbenchHost> → downgrade → attach`，无强引用环。
- `sidebar_projects()` 严格委托 `projects(Some(&self.cwd), 1_000_000, &[], None)`；
  `controller` 懒创建与 `controller_opt` 只查内存保持区别。
- 新增 `host_port_tests` 2 项：弱引用释放后 `host()` 按原契约 panic、未 attach 的
  `context()` 保持 panic；既有 server 集成测试覆盖正常委托。

### T4：`session-lifecycle.js`

- 新增 `src/web/session-lifecycle.js`（72 行），普通脚本 + CommonJS 双入口，只有
  `create()`；内部状态为 `revision` 与 `activeLease`，不创建 EventSource、不 fetch、
  不计时、不读写 DOM/Storage、不保存会话 ID/ticket。
- `app.js`：`stopListening()` 先 `invalidate()` 再按原顺序清字段后 `disconnect()`；
  `openSession()` 通过 `attach` 获取 lease，`ready` 由首事件 message 或 error 释放；
  `view.stream` 改为只读 getter `lifecycle.stream`，`sessionLoad/sessionReady` 已移除；
  异步回调保留 `view.session === id` 并检查 `owns/isCurrent`。
- `index.html` 脚本顺序改为
  `state.js → draft-rules.js → session-lifecycle.js → app.js`。
- 新增 `tests/web_session_lifecycle.js` 10 项：导出面/无 I/O 依赖、代次自增、
  attach/owns、过期 attach、同流保护、disconnect 幂等与 ready 单次释放、
  settle 幂等与旧 lease 不清理后继、HTML 脚本顺序、app.js 单控制器检查、
  100 次开关代次无遗留流/未释放 ready。

### T5：基线、工具与文档

- 审核并更新 `scripts/boundaries-baseline.json`：
  - 模块：+`repo_ops`、+`workbench_host`（56→58）。
  - 新增边 8 条：`control→repo_ops`、`gitflow→repo_ops`、`repo_ops→osutil`、
    `server→repo_ops`、`server→workbench_host`、`workbench→repo_ops`、
    `workbench→workbench_host`、`workbench_host→control`。
  - 删除边 3 条：`control→workbench`、`gitflow→workbench`、`workbench→server`。
  - 总边 235→240；双向依赖对 13→10（剩 `acp_mcp↔mcp`、`agent↔handoff`、
    `agent↔providers`、`agent↔session`、`connections↔session`、`connections↔workbench`、
    `daemon↔server`、`export↔session`、`present↔session`、`session↔snapshots`）。
  - 公开面：总 item/field 不变（1725/558）；`repo_ops.rs` 24/3、`workbench_host.rs` 0/0、
    `workbench.rs` 46/4→22/1。静态状态、路由、SSE 快照不变。
- `scripts/check_boundaries.py` 新增不可豁免的层规则：禁止 `control→workbench`、
  `gitflow→workbench`、`workbench→server`；`repo_ops` 禁止依赖
  `server/workbench/control/gitflow`；`workbench_host` 禁止依赖 `server/workbench`。
- `scripts/test_layers.py` 从 3 项增至 5 项，覆盖上述新边与被禁止方向。
- `.github/workflows/boundaries.yml` 增加 `test_layers.py` 与 `web_draft_rules.js` 步骤。
- 更新 `ARCHITECTURE.md` 与 `README.md`；新增本验证记录。
- 未新增可选的 `tests/web_state_sync.js`（本轮未改 `state.js` 协议与实现）。

## 3. 命令与结果（当前工作区）

| 命令 | 退出码 | 结果 |
| --- | --- | --- |
| `cargo check --all-targets` | 0 | 通过 |
| `python3 scripts/check_boundaries.py` | 0 | `boundaries OK: 240 edges (10 bidirectional), pub 1725+558, statics 39, routes GET 29/POST 10 patterns, JS refs 78, SSE 35 types/54 fields` |
| `python3 scripts/test_layers.py` | 0 | 5 tests OK |
| `node --test tests/web_draft_rules.js tests/web_session_lifecycle.js` | 0 | 36 pass（草稿 26 + 生命周期 10） |
| `node --check src/web/app.js` / `node --check src/web/session-lifecycle.js` | 0 | 通过 |
| `node tests/desktop_no_project.js` | 0 | ok |
| `node tests/desktop_attachments.js linux` | 0 | ok |
| `node tests/desktop_service.js` | 0 | ok |
| `cargo test --bin freehand` | 101 | 753 passed, 4 failed（名称/原因同 T0 基线） |
| `cargo test --test pty` | 0 | 2 passed |
| `cargo fmt --check` | 0 | 通过（已执行 `cargo fmt` 后复检） |
| `cargo clippy --all-targets -- -D warnings` | 0 | 通过 |
| `cargo build --release` | 0 | 通过（optimized，5m 02s，`target/release/freehand`） |

完整单测中新增 8 项测试均通过；4 项失败为：
`acp::tests::cancel_running_command_and_continue`、
`inputs::tests::run_shell_returns_code_and_merged_output`、
`server::tests::auth_host_origin_and_content_type`、
`server::tests::workbench_files_git_and_state`。

## 4. 黄金输出与性能 A/B 测量（重建 before 基线）

### 4.1 黄金输出

- 同路径对照：`/tmp/freehand-opt-SAME` 每次重新生成同一 25,000 轮 fixture 后分别运行
  `bench/golden.py`；before 与 after 的 `session`（104,431,732 字节）、
  `export_md`（84,301,248 字节）、`export_html`（94,521,876 字节）、
  `context`（20,389,125 字节）的 **status/bytes/sha256 全部一致**
  （`validation/golden-same-path-before.json` / `golden-same-path-after.json`）。
- 不同路径隔离对照（opt-A/opt-B）哈希不同仅因响应内嵌绝对 cwd；
  将路径归一化后三种响应字节完全一致（session/export_md/context 均 equal）。
  原始结果在 `validation/golden-before.json`、`golden-after.json`。

### 4.2 大 fixture（25,000 轮 / 100,000 items）

- fixture：`bench/gen_session.py --turns 25000 --sid bench100k`；
  transcript 97,592,262 字节、journal 65,462,482 字节、outputs 115,722,284 字节；
  GET `/api/sessions/bench100k` 响应 104,431,723 字节、`history_entries=125000`。
- 方法：同一机器、相同构建参数（release）、相同 fixture 内容、隔离 home
  `/tmp/freehand-opt-A`（before）/`/tmp/freehand-opt-B`（after），
  20 轮冷/暖交错顺序（每轮轮换 before/after 先后），每次采样记录完整顺序与原始值。
  原始记录：`validation/ab-100k-raw.log`，汇总：`validation/ab-100k-summary.json`。

| 指标（n=20） | before | after | 变化 | 阈值 | 结论 |
| --- | --- | --- | --- | --- | --- |
| 冷启动总时延 p50 | 2497.0 ms | 2554.9 ms | +2.32% | ≤ +10% | 通过 |
| 冷启动总时延 max | 2882.6 ms | 2877.2 ms | -0.19% | 仅记录 | — |
| 暖 GET p50 | 1597.2 ms | 1610.8 ms | +0.85% | ≤ +10% | 通过 |
| 暖 GET max | 1797.1 ms | 1778.0 ms | -1.06% | 仅记录 | — |
| 冷启动峰值 RSS（VmHWM max） | 395,832 kB | 395,976 kB | +0.04% | ≤ +5% | 通过 |
| 暖请求峰值 RSS | 462,008 kB | 461,860 kB | -0.03% | ≤ +5% | 通过 |
| 响应字节 | 104,431,723 | 104,431,723 | 0 | 必须一致 | 通过 |

峰值 VmHWM 462 MiB 低于 512 MiB 参考预算，但本机未用 cgroup 强制 512 MiB 限制复跑，仍标注为未在该约束下验证。
未触发“超限重复一次”条件（均远低于 10%/5%）。

### 4.3 小 fixture（20 轮）与网页开关流

- 小 fixture `/tmp/freehand-small-A/B`，交替顺序每次只跑一个服务实例，20 轮：
  冷启动 p50 89.0→89.1 ms（+0.11%），暖 GET p50 14.6→14.4 ms（-1.37%），
  峰值 RSS 29,956→30,176 kB（+0.73%）。
  原始记录：`validation/ab-small-single-server-raw.log` / `-summary.json`。
- 另做了 2 次双服务并行交错测量（`ab-small-raw.log`、`ab-small-repeat-raw.log`）：
  因 12.5ms/25ms 计时量化出现双峰分布，p50 噪声超过 10%；
  改用单服务交替后结果稳定，并用 `bench_restore.py` 顺序各 20 次复核暖 p50 25.1 vs 25.2ms。
  该噪声原因与复核结果均保留记录，不以此宣称小会话提速。
- 网页开关流：`tests/web_session_lifecycle.js` 新增 100 次 open/close 代次测试，
  断言每个假流恰好 close 一次、每个 lease.ready 恰好 resolve 一次、最终无 active stream。

## 5. 未验证/未完成事项（如实记录）

- 真实浏览器验收（5.5 全部场景）：**未验证**。
- 512 MiB cgroup 强制内存约束下的复跑：**未验证**（观测 VmHWM 462 MiB 低于预算）。
- Windows 原生测试与 GNU cross-build：**未执行**，依赖现有 `.github/workflows/windows.yml`。
- 第 4 条已知基线 `server::tests::workbench_files_git_and_state` 仍因环境缺少 Git 身份失败；
  未修改全局 Git 身份或放宽测试。
- `agent ↔ session` 的其余依赖、`connections ↔ workbench` 和图中的 10 对双向依赖仍保留，
  未宣称全仓解耦完成。

## 6. 回退方法

按任务单回退：T1 先还原 `control.rs`/`gitflow.rs`/`workbench.rs`/`server.rs` 调用后删除
`repo_ops.rs` 并恢复基线；T2 将 `agent.rs` 内两个方法移回 `session.rs`；T3 恢复
`workbench.rs` 对 `Hub` 的直接引用并删除 `workbench_host.rs`；T4 恢复 `app.js` 的
`sessionLoad/sessionReady/view.stream` 并移除 `session-lifecycle.js` 与脚本标签；
T5 恢复边界基线、工具规则、文档和验证记录。回退时不删除用户已有的未提交改动。
