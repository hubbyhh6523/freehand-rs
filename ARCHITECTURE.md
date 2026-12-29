# 分层与依赖边界

本文记录 `main` 上已实施的分层边界、当前基线快照及其演进；各次解耦以保持 CLI、HTTP/SSE、配置、会话文件和浏览器存储格式为约束。
项目仍是一个 Rust binary 和普通浏览器脚本，**尚未完成全项目的物理分层**；下述职责是维护边界，
不是宣称现有模块已经没有反向依赖。

## 1. 职责与现状

| 层 | 主要位置 | 负责 | 不应负责 |
| --- | --- | --- | --- |
| 入口/展示适配 | `main.rs`、`cli.rs`、`server.rs`、`ui.rs`、`tui.rs`、`src/web/app.js`、Electron 壳 | 命令/请求/输入采集、协议错误映射、DOM/终端展示 | 在展示模块中实现共享业务服务 |
| 用例/状态编排 | `control.rs`、`agent.rs`、`workbench.rs`、`model_catalog.rs`、`workbench_host.rs` | 会话操作、执行生命周期、模型目录缓存及刷新、工作台宿主端口 | 让业务服务依赖具体页面或入口 |
| 共享基础能力 | `repo_ops.rs`、`osutil.rs` | 仓库/命令执行、路径与 worktree 授权、系统平台能力 | 依赖入口、工作台、控制器或 gitflow |
| 规则/值转换 | `present.rs`、`config_rules.rs`、`workbench_state_rules.rs`、`src/web/draft-rules.js`、`src/web/session-lifecycle.js` 等 | 模型标识/展示值转换、端点与高级配置校验、草稿规则、网页加载代次与流所有权 | 规则读写 DOM、存储或网络，或反向依赖入口/工作台/连接管理 |
| 外部能力/持久化 | `providers.rs`、`connections.rs`、`session.rs`、`auth.rs`、`osutil.rs` 等 | 服务发现、模型调用、配置/会话持久化、系统能力 | 通过 UI 模块暴露业务能力 |

这是按主要职责归类，不是严格的依赖 DAG。例如 `session.rs` 还包含会话业务规则，
`src/web/state.js` 是存储同步适配器，不是页面状态容器。

### 已发现、尚未处理的耦合

- `agent ↔ session`：状态所有权、会话加载与持久化仍交织；deferred 物化字段已归还 Agent，
  但扫描/持久化事实继续由 session 提供；该双向依赖尚未消除。
- `app.js` 的全局 `view` 仍同时保存页面数据、请求状态与 DOM 引用；
  加载代次、流句柄和首事件等待已交给 `session-lifecycle.js`，但未拆出全局 store。

当前静态基线为 **60 个模块、242 条模块依赖边、7 对双向依赖**。P3-1 通过入口注入服务工厂移除 `daemon → server`，并将服务目录与计划识别实现迁入 `present`、保留 `session` 同签名门面，移除 `present → session`；反向边保留，独立的 daemon/server 两模块强连通分量消失。在 `30e3841` 抽出 `config_rules` 后，
`0cbb16e` 将 provider 标识常量和 `compaction`/`judge`/`memory` 的纯 JSON 校验实现下沉到规则层，保留三个旧模块的
同签名兼容门面。依赖边从 `config_rules → compaction/judge/memory/providers` 改为
`compaction/judge/memory/providers → config_rules`，并保留 `config_rules → repo_ops`；总边数仍为 244，
这是边方向替换而非债务增长。`config_rules` 已退出原 15 模块强连通分量；公开面为 `1726+558`
（4 个 provider 常量保持公开，`providers::*` 重导出路径不变）。
`8a8ee5b` 合入模型目录及工作台基础能力拆分：模型目录新增 4 条边，`repo_ops` 承接原 `workbench` 的仓库/命令/路径能力，
新增 `control/gitflow/workbench/server → repo_ops`、`repo_ops → osutil` 以及
`workbench/server → workbench_host → control`，同时删除 `control → workbench`、
`gitflow → workbench`、`workbench → server` 三条边，双向依赖从 13 对降到 10 对。
不能仅以总边数变化衡量分层效果。

## 2. 配置校验规则：解除 `connections ↔ workbench` 双向依赖

```text
workbench ──→ connections ──┐
    │                       ├→ config_rules → repo_ops（WorkbenchError / require / require_status）
    └───────────────────────┘
compaction / judge / memory / providers ──→ config_rules（兼容门面/常量重导出）
```

`connections.rs` 原本仅为了复用 `WorkbenchError`/`require`/`require_status` 与 `endpoint`/`validate_advanced`
而反向依赖整个 `workbench.rs`。现在：

- `src/config_rules.rs` 是纯规则层，提供 `endpoint`、`validate_advanced`、`validate_compaction`、
  `validate_judge`、`validate_memory` 和四个 provider 标识常量。它只依赖 `repo_ops`，不做 I/O、不读写全局状态；
  三个子校验保留原输入容错、错误文案、校验顺序和 `Map<String, Value>` 返回形状。
- `compaction.rs`、`judge.rs`、`memory.rs` 保留原来的 `pub fn validate(...)` 签名，内部仅转调 `config_rules`；
  `judge` 的 `validate_backend` 也保留兼容门面，运行时 `Mode`、`BackendKind` 等业务类型仍归 `judge` 所有。
- `providers.rs` 通过 `pub use crate::config_rules::{ANTHROPIC, CHAT, COPILOT, RESPONSES}` 保持原有常量路径和字符串值不变，
  常量单一真源位于 `config_rules`。
- `connections.rs` 和 `workbench.rs` 继续从 `config_rules` 调用端点/高级配置规则；
  `scripts/check_boundaries.py` 将 `config_rules` 依赖硬收紧为仅 `repo_ops`，并继续禁止 `connections → workbench`、`repo_ops → connections`。

## 3. 工作台状态：规则与存储适配分离（`e52ebfe`）

```text
server / workbench → workbench_state（SQLite 事务与读写）
                              ↓
                   workbench_state_rules（纯校验与合并）
```

`workbench_state::patch(changes, client, seq)` 和 `read()` 的签名及 HTTP 接口不变。
规则层接收借用的 JSON 值，负责请求和键校验、修订号比较、单条草稿合并及
Python 兼容 JSON 序列化；不访问 SQLite、环境变量或其他项目模块。
存储适配层负责 `BEGIN IMMEDIATE`、逐项读取修订号与旧值、写入及失败回滚。
故同一请求内 revision 键碰撞、错误先后顺序与并发事务语义保持原样，
不需要在内存中预先复制整份 patch 或生成批量写入计划。
`scripts/check_boundaries.py` 强制规则层不得反向依赖任何项目模块。

## 4. 既有边界

### 模型目录：入口依赖服务，不再依赖另一个入口

```text
之前：server → ui → connections / present / session
之后：server ─┐
              ├→ model_catalog → connections / present / session
      ui ─────┘
```

`src/model_catalog.rs` 是模型发现和进程缓存的唯一实现位置。
`ui.rs` 重导出原公开符号，仅作为旧调用兼容层；不会创建第二份缓存。
后续新增调用方直接使用 `model_catalog`。

输入都是现有 `&serde_json::Map<String, Value>` 配置，错误仍是 `DiscoveryError`：

| 接口 | 输出/约定 |
| --- | --- |
| `list_models(cfg)` | `Result<Vec<String>, DiscoveryError>`；立即发现并写入缓存 |
| `models_seen(cfg)` | `bool`；是否已有缓存 |
| `models_now(cfg)` | 同步返回缓存；无缓存时同步发现；陈旧缓存后台刷新 |
| `offered_models(cfg)` | 优先返回连接保存的列表，否则使用缓存/发现 |
| `warm_models(cfg)` | 后台刷新；保持 600 秒 TTL 和原有按键去重规则 |
| `models_reply(cfg)` | `Result<Map<String, Value>, DiscoveryError>`；字段仍为 `models/current/models_scope/efforts` |

缓存键仍使用 `present::models_key`，`MODELS_SEEN`、`MODELS_WARMING` 和刷新开关 `WARM`
各只有一份。服务端自行把发现失败映射成原有 HTTP 502 和 `discovery_*` 错误码；
模型服务不知道 HTTP 状态、Hub 或终端渲染。
不新增冷缓存请求合并，不改变现有刷新并发行为。

### 草稿：规则与副作用分开

```text
app.js：采集输入/调用规则/写存储/更新页面
    ↓
draft-rules.js：纯输入 → 返回值，无 DOM、存储、网络或计时器

state.js：原有存储同步协议，保持不变
```

`src/web/draft-rules.js` 通过浏览器全局 `FreehandDraftRules` 暴露固定接口，
Node 使用 `module.exports`，不引入构建器或运行时依赖。
加载顺序为 `state.js → draft-rules.js → app.js`。

| 接口 | 输入 → 输出 |
| --- | --- |
| `draftKey(session, cwd)` | 会话/目录 → 原有会话 ID 或 `new:${cwd || ""}` |
| `mergeTextDrafts(stored, drafts, touched)` | 已存草稿、本地草稿、触碰键集合 → 新字典；只覆盖/删除触碰键 |
| `trimTextDrafts(drafts)` | 草稿字典 → 按原对象键顺序保留至多 40 项，**不是 LRU** |
| `copyAttachments(all)` | 会话到附件列表的字典 → 列表和附件记录的浅拷贝快照 |
| `attachmentPatch(before, now)` | 两份快照 → 变化键到列表或 `null` 的补丁；`null` 表示删除 |
| `applyAttachmentPatch(stored, patch)` | 存储值、补丁 → 新字典；保留其他标签页未触碰的键 |

规则不修改输入；附件快照只复制到记录这一层，保留原有浅比较语义，**不承诺深拷贝**。
`app.js` 继续负责重读最新存储、清除 touched、定时器、写入顺序、失败处理、
会话切换及 DOM 恢复。存储键 `freehand.drafts/freehand.draftImages/freehand.draftFiles`
和 `state.js` 的 `{changes, client, seq}` 同步协议均不变。

## 5. 防止重新耦合

```bash
python3 scripts/check_boundaries.py
python3 scripts/test_layers.py
node --test tests/web_draft_rules.js tests/web_session_lifecycle.js tests/web_trace.js
cargo test --bin freehand model_catalog
cargo test --bin freehand ui::tests
cargo test --bin freehand connections::tests
cargo test --bin freehand
cargo test --test pty
```

- 现有依赖基线继续约束模块、公开面、静态状态、路由和 SSE。
  `8a8ee5b` 迁移了 `repo_ops`/`workbench_host` 两个模块、8 条新增边、3 条删除边，
  以及 `repo_ops.rs`/`workbench_host.rs`/`workbench.rs` 的公开面计数；P1-2 只替换规则模块边方向，未更新路由或 SSE 快照。
  `repo_ops` 的 24 个公开项、3 个公开字段和 `workbench_host` 的 0/0 来自搬家与端口暴露，
  `workbench.rs` 公开面从 46 项/4 字段降到 22 项/1 字段；总公开项与字段数不变。
- 新增硬约束：`server → ui` 禁止；`model_catalog` 只允许依赖
  `connections/present/session`；禁止重新引入 `control → workbench`、
  `gitflow → workbench`、`workbench → server`；`repo_ops` 不得依赖
  `server/workbench/control/gitflow`；`workbench_host` 不得依赖 `server/workbench`；禁止重新引入 `connections → workbench`、`repo_ops → connections`，`config_rules` 只允许依赖 `repo_ops`；`compaction/judge/memory/providers` 只能通过兼容门面或重导出反向指向 `config_rules`。
  此外禁止重新引入 `daemon → server` 和 `present → session`。这些规则不因修改基线而豁免。
- 草稿测试检查固定导出面、无 I/O 依赖、脚本顺序、输入不变性、合并/删除/裁剪、
  附件原地变化、多标签合并及适配层存储失败行为。
- CI 的 Boundaries 工作流运行 Python 分层测试、边界检查、格式检查和上述三份 Node 契约测试。
  `tests/web_trace_browser.js` 通过子进程运行外部 Chromium（可用 `CHROME` 指定），不纳入此轻量工作流；
  它不依赖 Playwright，也不以 Node/VM 测试替代真实浏览器检查。

### 验证记录与限制

P2-2 本地验收：`node --test tests/web_draft_rules.js tests/web_session_lifecycle.js tests/web_trace.js`
**50/50** 通过；`python3 scripts/test_layers.py` **9/9** 通过，`python3 scripts/check_boundaries.py` 和
`cargo fmt --check` 通过。实际 GitHub Actions 远端执行结果：【待确认】（未推送）。

P1-2 将三个纯 JSON 校验实现和 provider 标识常量下沉到 `config_rules`，旧模块保留兼容门面。
`0cbb16e` 的验证记录：`cargo test -j 2` 为 **836 passed / 0 failed**；`cargo test -j 2 --test pty` 为
**2 passed / 0 failed**；`cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、
`python3 scripts/test_layers.py`（**9/9**）和 `python3 scripts/check_boundaries.py` 均通过。
独立 Tarjan 分析确认 `config_rules` 仅可达 `repo_ops → osutil`，不属于任何大于 1 的强连通分量。

Node/VM 测试不替代真实浏览器端到端测试；会话快速切换、SSE 首事件前离开、发送失败后导航、
双标签页交互仍为人工未验证项。已部署本地或 cloud 服务的真实运行态回归：【待确认】（该次验收未重启服务）。

## 6. 其他已固定的边界

### 6.1 `repo_ops`：仓库、命令与路径基础能力

`workbench.rs` 曾同时承担工作台业务与底层 Git/进程执行，导致 `control`、`gitflow`
为了一个路径或执行函数而依赖整个工作台。现在这些能力搬到顶层模块 `repo_ops.rs`：

```text
control / gitflow / workbench / server → repo_ops → osutil
```

- 搬家而非复制：`WorkbenchError`、`Result`、`EditorCommand`、`require*`、`GIT`、
  `run/run_editor`、`git/git_timeout/read_git`、`git_root`、`resolve`、
  `git_entry`、`in_related_worktree`、`status_rows`、`push_target`、`git_status`
  的算法与超时不变。
- `workbench.rs`、`gitflow.rs` 保留旧公开入口的 `pub use` 重导出，新调用方直接使用 `repo_ops`。
- `run` 仍清理 `GIT_*`、禁止交互和 hooks/filter/fsmonitor；stdout 取前 1,000,000 字符，
  失败取 stderr 优先的尾 4,000 字符。
- `in_related_worktree` 仍要求完整 `--porcelain -z` 输出、真实子路径以及
  top-level/common-dir 身份校验；失效登记、bare/prunable、替换目录和符号链接均拒绝。

### 6.2 Agent 拥有 deferred 物化

`session::defer_transcript` / `session::ensure_items` 不再接受 `&mut Agent` 写入其字段。
`Agent` 内部提供 `defer_transcript(raw: Option<&[u8]>)` 与
`ensure_legacy_deferred_items()`，原有 `ensure_items/start/start_lazy` 门面签名不变。

- `session` 只保留 `transcript_scan` / `transcript_scan_bytes` 读取事实。
- 未变化、其他进程保存、人工编辑三分支以及坏主文件/坏 last_good 拒绝覆盖的语义不变。
- `count=None` 不当作空会话；legacy `(len, mtime)` 快路径和 handoff 重读镜像规则不变。
- 不合并 `agent::transcript_items(raw)`（严格）与 `session::transcript_items(dir)`（宽松）。

### 6.3 工作台宿主端口 `workbench_host`

工作台不再依赖具体 `server::Hub`，只依赖窄接口 `WorkbenchHost`：

```text
server → workbench → workbench_host → control
server 内 impl WorkbenchHost for Hub
```

- `Workbench.host: Mutex<Option<Weak<dyn WorkbenchHost>>>`，`Hub::new` 将 `Arc<Hub>`
  临时转为 `Arc<dyn WorkbenchHost>` 后 downgrade 再 attach，不新增强引用环。
- `host()` 只在槽锁内 upgrade，返回拥有所有权的 `Arc<dyn WorkbenchHost>`；调用宿主时不持槽锁。
- `controller()` 仍懒创建，`controller_opt()` 只查内存，`controllers()` 返回 Arc 快照。
- `sidebar_projects()` 严格委托 `projects(Some(&self.cwd), 1_000_000, &[], None)`；
  其他委托使用 `Hub::...` 显式固有方法，避免 trait 递归。
- 未 attach 或宿主失效仍保持原契约（panic），不静默返回默认值。

### 6.4 网页加载生命周期 `session-lifecycle.js`

`app.js` 原来把 `sessionLoad/sessionReady/view.stream` 混在全局页面状态中。现在
`src/web/session-lifecycle.js` 只管理：

```text
revision: number
activeLease: null | { revision, stream, resolveReady, settled }
```

接口固定为 `create() → { revision, stream, invalidate, isCurrent, disconnect, attach, owns }`，
`lease` 提供只读 `ready` 与幂等 `settle()`。模块不创建 EventSource、不 fetch、不计时、
不读写 DOM/Storage，也不保存会话 ID 或服务端 state。

`app.js` 继续负责 HTTP、草稿、URL、焦点、历史和 SSE 协议：`stopListening()` 先
`invalidate()` 再清理旧字段并 `disconnect()`；`openSession()` 只把加载代次与流等待
交给生命周期对象；所有异步回调继续同时检查 `view.session === id` 与 `owns/isCurrent`。
脚本顺序为 `state.js → draft-rules.js → session-lifecycle.js → app.js`。

## 7. 后续拆分顺序

1. 继续减少 `agent ↔ session` 依赖，明确哪些是读取事实、哪些是状态修改。
2. 拆 `app.js` 的页面状态与 DOM 控制器，沿用草稿规则和生命周期对象作为无副作用层。
3. 对尚未覆盖的模块做递归依赖解析后再考虑子目录拆分。

每步只改一个边界，先锁输入/输出和错误语义，再改内部实现；不要为了目录整齐做全仓移动。
