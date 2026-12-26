# 整体优化任务说明：分层解耦与行为保持

- 编写日期：2026-12-26。
- 代码基点：`main` / `45e41e524dd1ec15713cfc4376714cd791745604`，**加上当前工作区上一轮未提交的模型目录/草稿解耦改动**。
- 本文件是下一轮实施说明，不代表下述重构、测试或性能验收已经完成。
- 本次编写只新增本说明，不修改业务实现。代码事实来自实际入口、类型、相关函数、调用点、测试定义及既有报告核对；未逐行审计全库，也未在本次调研中重新跑全量测试或基准。

## 0. 要解决什么，怎样算完成

目标不是“拆成更多文件”，而是使共享能力不再寄生在入口模块中，状态由拥有者修改，异步工作有明确归属。

**本轮实施目标：**

1. 把仓库/命令基础能力从 `workbench` 下沉，去掉 `control → workbench` 和 `gitflow → workbench`。
2. 让 Agent 自己管理 deferred transcript 的物化，不再由 session 模块直接写 Agent 的加载状态。
3. 用明确宿主接口替换 Workbench 对具体 `server::Hub` 的依赖，去掉 `workbench → server`。
4. 单独管理网页“加载代次、流所有权、首事件等待”，降低过期异步工作污染当前页面的可能性，保持现有行为。
5. 先补行为刻画测试，再移动实现；通过边界、协议、持久化、交互及性能不退化验收。

**完成必须同时满足：**目标依赖边消失；兼容红线不变；新增测试能在改动前刻画旧行为、改动后验证新边界；全量结果与明确基线相比无新增失败；没有把历史性能优化撤销。文件变短、编译通过、测试数量增加，单独都不算完成。

**非目标：**不换框架/状态库，不拆多 crate，不全仓重排目录，不统一所有 JSON DTO，不新增运行时依赖；不改产品功能、模型请求协议、认证/TLS、权限规则、超时、分页、会话文件格式或自动迁移策略；不承诺未经测量的提速倍数。

## 1. 当前代码如何工作

### 1.1 入口及主要调用链【代码事实】

```text
main::main → cli::main
  ├─ CLI / TUI → ui → Agent（eager start）
  ├─ web → server::Hub → control::Controller → Control → Agent（web lazy start）
  │                   └→ Workbench → Git / 文件 / PTY / 项目等能力
  └─ ACP / MCP 入口 → 已有控制/会话能力，协议保持不变

共享模型目录：server / ui → model_catalog → connections / present / session
草稿：app.js（采集/存储/DOM）→ draft-rules.js（纯规则）
持久化同步：state.js → workbench_state::patch(changes, client, seq)
```

关键定位以**符号名**为准，行号只辅助查找，避免后续代码移动使说明失效：

| 位置 | 当前职责及耦合 |
| --- | --- |
| `src/main.rs`、`cli.rs::main` | 声明所有顶层模块、分派入口；不是本轮业务重写点 |
| `agent.rs::Agent`（约 1869 行） | 同时拥有配置/provider、items/meta、保存基线、deferred 状态、handoff、取消及工具运行状态 |
| `Agent::{start,start_lazy,ensure_items,sync}` | 控制加载路径、首次物化、外部编辑判定；不能合并 eager/lazy |
| `session.rs::{defer_transcript,ensure_items}`（约 2967/3000 行） | 接受 `&mut Agent`，跨模块直接改其内部加载状态，是首个所有权切口 |
| `session::{transcript_scan,transcript_scan_bytes}` | 扫描原始字节、计数/指纹；不是创建整棵历史 JSON |
| `server.rs::Hub`（约 910 行） | 值持有 Workbench，持有 Controller 表，负责会话查询/项目/凭据等宿主能力 |
| `workbench.rs::Workbench`（约 1283 行） | 用 `Mutex<Option<Weak<Hub>>>` 回指宿主，持有终端表及 POST 串行锁 |
| `control.rs` 的图片路径逻辑 | 调用 `workbench::in_related_worktree`；并不是需要整个工作台 |
| `gitflow.rs` | 借用 workbench 的执行/Git/路径/状态函数，不能只迁一个 `git()` 就宣称去环 |
| `src/web/app.js::view`、`openSession`、`send` | 全局 view 混有业务数据、请求状态、流句柄和 DOM；异步打开/发送有多种补偿动作 |
| `src/web/state.js` | 存储同步适配器，不是页面 store；拦截 Storage、维护 pending/flight/seq、重试及离页补发 |
| `providers.rs`、`handoff.rs`、`terminals.rs` | 外部模型协议、权威历史事务、PTY；本轮原则上只回归，不改实现 |

### 1.2 必须理解的状态及所有权【代码事实】

- Hub → Workbench 为值持有；Workbench → Hub 是弱引用，不能改为强引用环。
- Controller 的 Agent、状态、监听者、worker 分别受现有锁保护；不能另造第二个 Agent 实例。
- `Agent::default()` 是惰性 inert 实例，`Agent::new()` 是真实会话实例，不可互换。
- `Agent::items` 仍是 `Vec<Value>`；配置和 meta 仍用 `Map<String, Value>`。
- deferred 打开会读原始 transcript 字节，但不构建完整 `Vec<Value>`；`items_len()` 不等于 `items.len()`。
- `transcript_sha` 是已接受/已保存基线；`deferred_sha` 记录观察到的主文件状态，last_good 回退时两者可能不同。
- `view` 还会动态增加字段，不能将初始对象当成完整 schema，不能整体复制/冻结或持久化。
- 三个序号完全独立：页面加载代次、SSE 内容 seq、存储提交 client 内 seq；禁止合并。

### 1.3 上一轮成果是本轮基线，不要重做

保留 `model_catalog.rs` 的单份进程缓存、600 秒 TTL、保存列表优先和原错误映射；保留 `ui` 重导出兼容入口。
保留 `draft-rules.js` 的六个导出、普通脚本加载方式、文本 touched 合并、按对象键顺序裁剪 40 条及附件浅快照规则。
现有 `ARCHITECTURE.md`、分层守卫及测试属于待保留成果，不能将它们视为本轮新完成内容。

## 2. 实施顺序与文件白名单

每行是一个独立变更单，按顺序合入；只有测试/文档声明可例外并行。不得把表中所有文件放进一次大提交。

| 单号 | 做什么 | 新增文件 | 允许修改的主要文件 | 明确不做 |
| --- | --- | --- | --- | --- |
| T0 | 固定当前工作区和行为基线 | 验证记录 `VALIDATION-OPTIMIZATION.md`；可选 `tests/web_state_sync.js` | 相关 `.rs` 的测试区、测试脚本、CI | 不移动生产实现，不修混入的历史问题 |
| T1a | 下沉仓库/命令/路径基础能力，切断 control 借用 | `src/repo_ops.rs` | `main.rs`、`workbench.rs`、`control.rs`、`server.rs` | 不改路径判定、执行器、Git 参数 |
| T1b | 迁移 gitflow 所需完整依赖闭包 | 无 | `repo_ops.rs`、`gitflow.rs`、`workbench.rs` | 不改 commit/push/worktree 行为 |
| T2 | deferred 物化归 Agent 所有 | 无 | `agent.rs`、`session.rs` | 不重写 turn/save/handoff，不迁移所有 Agent 字段 |
| T3 | Workbench 依赖宿主端口，不依赖具体 Hub | `src/workbench_host.rs` | `main.rs`、`workbench.rs`、`server.rs` | 不抽第二套 Controller/Terminal 接口 |
| T4 | 网页加载/流/等待归单一控制器 | `src/web/session-lifecycle.js`、`tests/web_session_lifecycle.js` | `app.js`、`index.html`、CI | 不重写 send、不移动 DOM 渲染、不改同步协议 |
| T5 | 完整验收和依赖锁定 | 基准/浏览器结果附件，必要的边界工具测试 | `scripts/check_boundaries.py`、`scripts/test_layers.py`、`scripts/boundaries-baseline.json`、CI、`ARCHITECTURE.md`、验证记录 | 不用更新快照掩盖接口变化，不顺手修业务 |

所有模块提取任务都可同步修改相应测试、架构说明和**经审核的依赖基线**。路由和 SSE 快照原则上零变化。
文件需要超出白名单时暂停该单，先写明原因和新增验收，不默认扩大范围。

**布局决定：本轮新增 Rust 文件仍是顶层模块。** 当前边界工具只枚举 `src/*.rs` 和 `main.rs` 顶层声明，只识别其支持的 `crate::...` 引用。
不要先拆出 `src/agent/lifecycle.rs`、`src/session/transcript.rs` 再假称依赖检查覆盖了子模块。递归解析和 `self/super` 路径识别是后续独立工具任务。

## 3. 先定数据结构与接口

以下是**实施约定**；代码片段为接口草图，不是本轮已实现 API。除 T3 宿主能力需先用 T0 刻画现有行为外，不要在实施时临时扩大接口。

### 3.1 仓库基础能力 `repo_ops`（T1）

选择无状态模块函数，不引入通用执行器 trait。将现有类型**搬家并重导出**，不是复制一份或新增同构错误：

```rust
pub struct WorkbenchError {
    pub message: String,
    pub status: i64,
    pub code: String,
}
pub type Result<T> = std::result::Result<T, WorkbenchError>;

pub fn run(cwd: &Path, args: &[String], timeout_s: u64) -> Result<String>;
pub fn git(cwd: &Path, args: &[&str]) -> Result<String>;
pub fn git_timeout(cwd: &Path, args: &[&str], timeout_s: u64) -> Result<String>;
pub fn read_git(cwd: &Path, args: &[&str], names: Option<&[String]>) -> Result<String>;
pub fn git_root(cwd: &Path) -> Result<PathBuf>;
pub fn resolve(path: &Path) -> PathBuf;
pub fn git_entry(root: &Path, raw: &str) -> Result<PathBuf>;
pub fn in_related_worktree(cwd: &Path, path: &Path) -> bool;
pub fn status_rows(root: &Path, names: &[String]) -> Result<Vec<Map<String, Value>>>;
pub fn push_target(root: &Path, branch: &str) -> Option<(String, String)>;
pub fn git_status(cwd: &Path) -> Result<Map<String, Value>>;
```

- T1a 搬走错误类型及其 impl、require helpers、`GIT`、执行/Git/路径函数及闭包依赖。
  注意现有 `run → run_editor → editor_command_process`；`EditorCommand` 的**原定义和构造行为**一起搬走并重导出，不重新设计。
- `read_only_args/filters/no_filters`、平台 `DEVNULL`、私有 `resolve_partial` 等属于完整闭包，不漏搬，不改算法。
- T1b 再搬 `status_rows/push_target/git_status` 等 gitflow 实际使用的能力；逐个核对其 import 后才能关闭该单。
- `workbench.rs` 对旧公开入口保留重导出；本轮新/已改调用方直接 import `repo_ops`。
- `windows_editor_command` 等平台命令构造可留原位，复用原 `EditorCommand`；PTY 不走这个执行器。
- `Failure::{Workbench,Api,Control}`、`WResult` 继续留工作台；`ApiError` 本来定义在 control，不能误以为一定要从 server 引入。
- `repo_ops` 不允许依赖 `server/workbench/control/gitflow`。不要为“零业务依赖”复制 `osutil` 的现有平台工具。

### 3.2 Agent deferred 生命周期（T2）

本轮不新增 `SessionState`、不增加第二份历史、不把 `Agent` 包进新 `Arc<Mutex<_>>`。
保留现有 `Vec<Value>`、`Map<String, Value>`、`AgentError/AgentResult` 和两个扫描入口返回值。

```rust
// 现有扫描接口保持：session 模块只提供读取事实。
pub(crate) fn transcript_scan(path: &Path) -> (Option<usize>, String);
pub(crate) fn transcript_scan_bytes(raw: &[u8]) -> (Option<usize>, String);

impl Agent {
    // 从 session 迁入，建议的内部方法名；不新增对外 API。
    fn defer_transcript(&mut self, raw: Option<&[u8]>) -> Result<(), String>;
    fn ensure_legacy_deferred_items(&mut self);

    // 原有公共门面签名保持：
    pub fn ensure_items(&mut self);
    pub fn start(&mut self) -> Result<bool, String>;
    pub fn start_lazy(&mut self) -> Result<bool, String>;
}
```

具体操作：

1. 将 `session::defer_transcript`、`session::ensure_items` 中写 Agent 字段的原实现移到 Agent 内部方法。
2. 更新 `agent.rs` 中所有调用点，清掉 session 中这两个跨所有权辅助函数；其他 session↔Agent 依赖不在本单删除。
3. `Agent::ensure_items` 仍先处理 handoff，**只有 legacy 分支**委托新内部方法；不能递归调用自己。
4. `raw: Option<&[u8]>` 保留，已有原始字节时不重复读盘。
5. `count=None` 不代表空会话，必须执行现有 last_good 校验或拒绝；不得改成 `unwrap_or(0)`。
6. 后续若确有多处需要命名扫描结果，可单独引入 `{count, sha}` 值类型；首批不为改 tuple 制造调用面扩张。

**特别禁止：**把 `agent::transcript_items(raw)` 与 `session::transcript_items(dir)` 合并。前者严格校验，后者在展示/导出等场景允许过滤非对象 item，名字相似不代表契约相同。

T2 只是归还字段修改权，**不宣称消灭 `agent ↔ session`，不宣称提速**。

### 3.3 工作台宿主端口（T3）

复用原 Controller 和 JSON 返回值，仅隔离具体 Hub。不得借此引入通用仓库接口或替换所有 DTO。

```rust
// src/workbench_host.rs，Path/Arc/Map/Value 及 control 类型按需导入。
pub(crate) trait WorkbenchHost: Send + Sync {
    fn cwd(&self) -> &Path;
    fn busy(&self) -> bool;
    fn build(&self) -> String;
    fn controller(&self, sid: &str) -> Result<Arc<Controller>, ApiError>;
    fn controller_opt(&self, sid: &str) -> Option<Arc<Controller>>;
    fn controllers(&self) -> Vec<Arc<Controller>>;
    fn sidebar_projects(&self) -> Vec<Map<String, Value>>;
    fn listed_sessions(&self) -> Vec<Map<String, Value>>;
    fn row(&self, info: &Map<String, Value>) -> Map<String, Value>;
    fn credentials(&self) -> Vec<Map<String, Value>>;
    fn list_project(&self, raw: &Value, listed: bool) -> Result<String, ApiError>;
}
```

这里的 `Result` 是 `std::result::Result`，不是工作台的单参数别名。`ApiError` 从 `control` 引入。
以上能力逐项对应当前调用；T0 证明委托等价后冻结接口，不能为未来猜测增加方法。

所有权及接线：

```text
Hub 仍值持有 Workbench
Workbench.host: Mutex<Option<Weak<dyn WorkbenchHost>>>
server.rs 内 impl WorkbenchHost for Hub
Hub::new 内 Arc<Hub> → 临时 Arc<dyn WorkbenchHost> → downgrade → attach
```

- `attach` 和宿主访问方法只供 crate 内部使用，采用 `pub(crate)`/私有可见性，避免公开方法暴露私有 trait；外部 CLI/HTTP 接口不受影响。
- 原 `Arc<Hub>` 维持同一分配的生命周期，不新增持有强 Hub 的适配对象。
- `host()` 只持槽锁完成 upgrade，返回拥有所有权的 `Arc<dyn WorkbenchHost>`；调用宿主时不持槽锁。
- `controller()` 保持懒创建；`controller_opt()` 保持仅查内存；不能互换。
- `controllers()` 返回 Arc 快照，不暴露锁守卫；其他列表返回 owned 数据。
- `sidebar_projects()` 严格委托原 `projects(Some(&self.cwd), 1_000_000, &[], None)`，不改变过滤/分页语义。
- 委托使用 `Hub::controller(self, sid)` 等显式固有方法调用，防止 trait 实现意外递归。
- `cwd()` 借用仅在升级所得宿主 Arc 活着时使用；跨线程/跨生命周期时复制 PathBuf。

### 3.4 网页加载生命周期（T4）

新增普通脚本，使用浏览器全局 `FreehandSessionLifecycle` 和 CommonJS 双入口；不引入打包步骤。
固定唯一工厂 `create()`，内部最少状态为：

```text
revision: number
activeLease: null | { revision, stream, resolveReady, settled }
```

建议固定接口：

```javascript
const lifecycle = FreehandSessionLifecycle.create();
lifecycle.revision;                  // 只读加载代次
lifecycle.stream;                    // 只读当前流句柄
lifecycle.invalidate();              // revision + 1，返回新值；不做其他清理
lifecycle.isCurrent(revision);       // bool
lifecycle.disconnect();              // close → 清句柄 → 释放旧 ready；无流时幂等
lifecycle.attach(revision, stream);  // 当前代次返回 lease；过期则 close 并返回 null
lifecycle.owns(revision, stream);     // bool
// lease.ready: Promise<void>；lease.settle(): 幂等，且不得清理后继 lease。
```

补充接口不变量：

- `attach` 前应用层已完成旧连接的 disconnect；同一有效流不能被不相关回调替换。
- 过期 attach 只关闭传入流，不改变当前 activeLease。
- `disconnect` 处理保存的旧 lease，不能在旧 settle 中清空新 lease；ready 最多 resolve 一次。
- 模块不创建 EventSource，不 fetch、不计时、不读写 DOM/Storage，也不保存会话 ID、asset ticket 或服务端 state。

`app.js` 保留应用编排：

1. `stopListening()`：先 `invalidate()`，再按原顺序清 seq/timer/ticket/notice/dialog/reconnecting，最后 `disconnect()`。
2. `openSession()`：保留 HTTP、草稿、URL、焦点、历史、SSE 协议；只替换加载代次与流等待的所有权。
3. 所有 `sessionLoad/sessionReady/view.stream` 读写点必须全量盘点；过渡期可保留只读兼容访问，但不能维护两份可写流状态。
4. `watchServer()` 等连接回调使用相同 owns/current 检查；保留 `view.session === id`，代次不能替代业务身份。
5. 脚本顺序 `state.js → draft-rules.js → session-lifecycle.js → app.js`；其它脚本相对顺序不变。
6. 第一版不重构 `send()`，只增加回归测试证明其接线没有被破坏。

## 4. 哪些旧逻辑不能碰

以下任一变化都必须拆为单独的产品/协议变更，不得藏在“内部重构”里。

### 4.1 会话、延迟物化和保存

- eager 仍 `handoff_probe → load_state → start_common → handoff_align_after_load → 必要 repair`。
- lazy 仍 probe、meta、公共初始化、defer；重复计数/打开不应强制构建完整历史。
- deferred 物化三分支保持：未变化；与磁盘 meta 一致的其他进程保存；人工编辑。
- 主文件坏先验证 last_good，两者都坏拒绝覆盖；不能把坏历史当新会话。
- meta 缺失/非对象不等于无历史；turn 从 outputs/journal 恢复，历史有内容但无成本时 `cost_known=false`。
- legacy 保留 `(len, mtime)` 快路径；handoff checkpoint 仍重读镜像，不能套用同一快路径。
- legacy 保存必须写成功后才推进基线/计数；失败继续有原标记、日志/journal。
- last_good 仅在 `good && !edited_pending` 时推进；复制失败与 transcript 保存失败不混为一类。
- 修复工具配对及 repair note 继续延后到首次使用，已有 notes 与 repair note 顺序不变。

### 4.2 handoff 和取消

- 不改 `handoff.rs` 的提交算法、存储格式及故障恢复；继续复用现成 Handoff 类型。
- 锁内校验、staging/manifest、原子 HEAD 逻辑提交点、镜像刷新顺序不变。
- `committed:` 失败不能当未提交重试；commit 成功后才更新内存 identity/accepted revision、清 pending ops。
- 非切换 checkpoint 的 `MirrorSet.config=None` 不变；`save_meta()` 对 identity 的保护不删。
- 不因打开/列表/模块提取自动迁移 legacy；辅助请求不得推进权威历史。
- 模型切换不重写源历史、不触发摘要或探测；不支持的实质内容仍拒绝并保留原模型。
- 取消回调仍在 session lock 内；部分 assistant journal、`interrupted()`、部分回复追加/保存的既有顺序不得调整。
- `interrupted()` 保留物化、补工具结果、note、interrupt journal、idle、reset cancel、transcript、meta 的顺序。
- 不顺便改变当前模型切换保留 reasoning_effort 的规则（当前 HEAD 已修复）。

### 4.3 仓库、路径和进程

- 关联 worktree 不是路径前缀授权：完整 `--porcelain -z` 输出、候选严格子路径、真实 top-level/common-dir 身份校验缺一不可；失败返回 false。
- 保留失效登记、bare/prunable、替换目录、符号链接不匹配等拒绝条件；不以 `/tmp` 路径测试掩盖真实授权路径。
- `git_entry` 可操作链接自身、不可穿过链接祖先/越界；`resolve` 与 `resolve_partial` 的失败语义不同，不合并。
- Git 默认 20 秒、filter 探测 5 秒、worktree 授权**每条命令**2 秒、现有长操作 120 秒不变。
- 保留清理 `GIT_*`、literal pathspec、禁交互及只读 Git 的 hooks/filter/fsmonitor 等限制。
- stdout/stderr 仍并发排空；成功取 stdout 前 1,000,000 **字符**，失败 stderr 优先取尾 4,000 字符，UTF-8 lossy 规则不变。
- 当前字符裁剪不是内存读取上限；若要做有界收集，另开性能任务，不夹带修改缓冲/终止进程树。
- Windows 命令引用、shell 选择、ConPTY、锁和目录链接语义不能按 Linux 简化。

### 4.4 Hub、工作台锁和 HTTP 错误

- 未 attach/宿主已失效仍按原契约失败；本轮不把 panic 改为静默默认结果。
- POST 锁豁免精确为 `state/endpoint-key/advanced/connection/connection-models/limits-install`，其他操作保留串行范围。
- `idle_folder` 的终端、Controller、会话文件锁校验顺序不变；不得扩大 Hub 表锁覆盖外部调用。
- 关闭终端先复制快照并放锁；owner 校验、12 个终端上限和写锁不变。
- 活终端阻止删除；trash 成功后才移除已退出终端，不提前丢记录。
- Workbench 错误保留自身 status（100..599 clamp）及 `{error,code}`；ApiError 保留完整 payload/status；Control 错误保留 409/refused/detail。
- 保留 400/413 连接关闭差异和 rewind 的 folder_busy 映射，不把错误统一 stringify。

### 4.5 网页异步、同步与展示

- A→B、A→A 均靠加载代次隔离；close EventSource 本身不会释放首事件等待。
- 首次 message **或 error** 都释放 ready；旧回调不能 settle 新流，过期请求不能显示旧错误。
- hello snapshot、resumed、旧服务端重开、CLOSED 后恢复、ticket 续期/替换处理保留。
- SSE 可能早于 POST 回执完成整轮；HTTP 晚到不能重新标 busy 或复活已消费队列。
- 发送失败回填原草稿；新会话 carry 成功后目标键按 `onOpen(id)` 更新，即使后来导航中断。
- 保留 GONE/STALE 区别、guard 作用域、`turn_end` 的可选 state、微任务广播 `freehand-state`。
- touched 文本、多标签附件补丁及更新/删除原有差异不统一；存储事件不回声入队。
- `pagehide` 先保存草稿再 flush；不等待在途请求，而是用更高 seq 合并补发；晚到旧失败不得复活变更/警告。
- keepalive 阈值按 UTF-8 字节 `<50000`，不是字符串长度；15 秒超时、5 秒重试、online/隐藏 flush、桌面 save/ack 不变。
- 存储键范围、字典 null 删除、`{changes,client,seq}` 和 SSE/REST 字段全部不改。
- 不改焦点、near-bottom/阅读位置、选区、逐帧节奏、代码工具栏/图片 DOM 复用、横向滚动和面板 tab 行为。

## 5. 测试与验收矩阵

### 5.1 T0 必须先交付的行为刻画

新增测试名可以调整，但覆盖意图不得丢失。下列是**待补测试**，不是已通过记录。

| 类别 | 必须覆盖 | 验收层级 |
| --- | --- | --- |
| 仓库路径 | 正常 worktree、无关仓库、失效/替换登记、common-dir 不符、符号链接、截断 NUL 输出、空格/Unicode | repo_ops 单测 + 图片/linked-file 两入口集成；避免 `/tmp` 允许规则短路 |
| 执行器 | 环境清理、双管道大量输出、Unicode 裁剪、stderr 优先、启动失败、短超时、只读操作不执行仓库自定义命令 | 无副作用受控命令/Git 替身 + 真实临时仓库 |
| deferred | 未变/外进程保存/手工编辑三分支；坏主文件、坏 last_good；重复 ensure 幂等 | Agent 状态、notes/journal/observer/基线对照 |
| 惰性 | lazy 打开、重复 items_len、sync 后仍 deferred；首次使用才修复 | 不只断言计数，要断言未物化与副作用次数 |
| 严格扫描 | wrapped/bare、重复 items 键、非对象 item、截断 JSON | scanner 与严格 decoder 的接受性/有效计数差分，不与宽松导出解码器混比 |
| 宿主 | controller 懒加载与 opt 区别、弱引用释放、未 attach、项目委托参数、同目录多会话 busy、锁豁免 | 假 WorkbenchHost + Hub 集成；证明无强引用环 |
| 错误 | Workbench/Api/Control 完整 status/payload/detail/关闭行为 | 路由级响应对照，不只断言报错字符串 |
| 取消 | 锁范围及 partial assistant/interrupt/工具结果/保存顺序 | 现有路径的确定性事件记录，不靠 sleep 猜顺序 |
| 网页加载 | A→B/A→A 乱序、首事件前切换、重复 settle、旧流回调、过期 attach | lifecycle 单测 + app 接线 VM 测试 |
| 网页发送 | ensureSession 时导航、carry 后失败回填、SSE 早于 HTTP、queue 不复活 | 控制 Promise 完成顺序的测试；不修改 send 实现 |
| 存储同步 | 不同字典子键、删除、在途失败/重试、pagehide 高 seq 补发、旧失败、49999/50000 字节、桌面 save/ack | 完整 state.js VM + 服务端 workbench_state 测试 |

JS 测试沿用 Node 内建 `node:test/assert/vm`，不新增框架。生命周期模块用结构化假 stream；state.js 用假 Storage、可控时钟/fetch 和桌面 stub。
适配层测试不得只执行复制出来的旧函数；优先完整脚本，受限时至少定位并执行真实实现并断言接线，记录源码截取的局限。

### 5.2 必须回归的现有测试（代表清单，不代替全量）

- `agent::tests`：`lazy_open_recovers_history_and_turn_without_counters`、`start_repairs_unpaired_calls_and_load_state_shapes`、`save_transcript_failure_is_reported_and_keeps_saved_state`、`last_good_copy_is_validated_when_counters_are_missing`、`edited_transcript_is_adopted_and_invalid_json_keeps_the_previous`、`handoff_deferred_external_and_bad_edits`、`handoff_sync_revision_and_route_change`、`handoff_reconcile_ambiguity_fails_closed`。
- `session::tests`：`transcript_items_len_counts_wrapped_bare_and_broken`、`first_user_text_stops_before_a_corrupt_or_huge_tail`、`bare_list_and_malformed_transcripts_do_not_crash_listing_or_fork`。
- `handoff::tests`：`store_fault_injection_recovers_to_a_or_b`、`store_config_none_external_edit_and_config_some_refresh`、`store_meta_identity_patch_preserves_counters_on_recover`。
- `workbench::git_entry_tests`：`git_entry_keeps_the_link_itself_and_refuses_linked_ancestors`、`windows_editor_command_quotes_cmd_paths`；搬测试时保留覆盖。
- `server::tests`：`workbench_files_git_and_state`、`workbench_terminal_round_trip`、`linked_files_preview_download_and_bounds`、`undo_rewind_branch_after_a_turn`、`state_overview_projects_and_search`、`a_turn_over_http_and_sse`、`opening_a_session_returns_said_and_seq_and_expired_sse_snapshots`。
- `gitflow::tests`：`summary_commit_push_and_pr_page_without_gh`、`a_new_worktree_merges_back`、`push_rejects_a_leading_dash_branch_name`、`branch_names_are_checked`。
- `terminals::tests`：`terminal_runs_a_shell_and_closes`、`concurrent_writes_do_not_interleave`、`windows_shell_choice_order`。
- 上一轮 `model_catalog`、`tests/web_draft_rules.js`、`scripts/test_layers.py` 和桌面兼容测试必须持续通过。

### 5.3 必须执行并记录的命令

```bash
python3 scripts/check_boundaries.py
python3 scripts/test_layers.py
node --test tests/web_draft_rules.js
# T0/T4 对应文件新增后：
node --test tests/web_state_sync.js tests/web_session_lifecycle.js
node --check src/web/app.js
node --check src/web/session-lifecycle.js
node tests/desktop_no_project.js
node tests/desktop_attachments.js linux
node tests/desktop_service.js
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --bin freehand
cargo test --test pty
cargo build --release
```

- T1/T2/T3 每单先执行相应模块定向测试，再合入；T5 执行完整命令。
- Windows 原生 `cargo test -j 2` 和 GNU cross-build 交给现有 `.github/workflows/windows.yml`，必须有结果才可声明跨平台通过。
- 不使用真实凭据/生产 HOME，测试用隔离目录、测试环境变量及本地假服务。
- 不改全局 Git 身份来“修测试”；测试进程注入 author/committer 环境或 fixture 局部配置并记录。

### 5.4 已知基线失败如何处理

上一轮全量单元测试为 **745 通过、4 失败**，四项在未修改版本可复现：

1. `inputs::tests::run_shell_returns_code_and_merged_output`
2. `acp::tests::cancel_running_command_and_continue`
3. `server::tests::auth_host_origin_and_content_type`
4. `server::tests::workbench_files_git_and_state`（当时环境缺少 Git 作者身份）

这是历史记录，不是永久豁免。T0 必须在当前环境重跑并记录实际列表、原因、命令、退出码；不能以“也是 4 个失败”判定无回归。
任一新增失败、已知失败出现不同原因、目标路径测试无法执行，都阻止对应任务关闭。
若需修基线测试，单独提交，不放宽生产超时、不删断言。
上一轮 rustfmt 未执行成功，不能继承成“格式已通过”。

### 5.5 真实浏览器验收

至少记录浏览器/系统版本、操作步骤、预期/实际、结果或录像：

- A/B 会话快速切换、同一会话重复打开，旧请求/旧流不覆盖当前页面。
- SSE 首事件前离开、断网/重连、服务重启、ticket 续期后图片/历史继续可用。
- 新会话带文本/图片/文件，创建期间导航；发送失败后内容回到正确草稿。
- 双标签页编辑不同草稿、附件 preview 原地补齐、关闭标签页前保存，彼此未触碰内容不丢失。
- 流式生成时向上阅读/选择文字、输入焦点移到菜单，切换/更新不抢焦点或强制滚到底。
- 队列 SSE 已消费但 POST 晚返回，不复活队列；面板/终端、代码工具栏和图片节点行为无变化。

VM 测试通过不能替代这些结论；未执行则写“未验证”，不能写完成。

## 6. 性能和兼容性怎样量

本轮以**结构改善且性能不退化**为主，不把历史报告中的机器成绩当本机承诺。

### 6.1 现有证据与测量口径

`PHASE2-REPORT.md` 的大会话结果来自旧 commit 的同机对照：25,000 轮/100,000 items、完整响应约 104 MB，冷 p50 约 8.39s→3.09s、VmHWM 约 717→345 MB；不是当前工作区实测。
已做的直接 JSON 写入、按需物化、计数扫描和输出缓存应保留。`OPTIMIZATION-REVIEW.md` 已做的热点优化不要因搬家退回旧实现。
本轮不改上下文指纹、摘要/计费计算、provider 请求构造，不研究新的算法。

T0 保存当前基线二进制和工作区 diff/新增文件副本（仅 `git diff` 不包含未跟踪文件），记录编译器、构建 profile、CPU/内存、配置及 fixture。
T5 在同一机器、相同 fixture 副本、相同 cwd/环境、相同构建参数下交错 A/B。每种至少 20 次，记录 p50、最大值、错误率、响应字节及峰值内存；小样本最大值不得包装成可靠 p99。
这里的“冷”要明确是进程冷启动还是系统页缓存冷，不能混用。

可复用脚本，参数和数据隔离示例：

```bash
# 示例路径必须指向新建临时目录，不能指向真实 FREEHAND_HOME。
python3 bench/gen_session.py --home /tmp/freehand-opt-fixture --turns 25000 --sid bench100k
python3 bench/bench_restore.py --binary /tmp/freehand-before --home /tmp/freehand-opt-before --sid bench100k --runs 20
python3 bench/bench_restore.py --binary /tmp/freehand-after  --home /tmp/freehand-opt-after  --sid bench100k --runs 20
python3 bench/golden.py /tmp/freehand-before /tmp/freehand-opt-before bench100k
python3 bench/golden.py /tmp/freehand-after  /tmp/freehand-opt-after  bench100k
```

运行前将同一生成 fixture 复制成 before/after 两份，保留目录结构并按脚本约定处理项目 cwd；不得让一次运行产生的状态污染另一组。
这些命令不是自动交错 A/B 实现；实施者要保存每次运行顺序和原始记录，必要时写单独 runner。

### 6.2 验收阈值【本任务预设，不是已测结论】

- 相同 fixture 的规范化黄金输出一致；只沿用既有脚本对 volatile 字段的处理，不新增忽略字段掩盖差异。
- 当前基线到候选的冷/暖 p50 各不回退超过 10%；峰值内存不回退超过 5%；超限重复交错测量一次，仍超限则不能关闭任务。
- 在可复现的 512 MiB 参考环境中，100k items fixture 不得 OOM；若 T0 基线已超预算，单独登记问题，不伪称本轮达标。
- 小会话也测，防止为大 fixture 增加常态开销；网页开关流 100 次无遗留旧流/未释放 ready，Node 用所有权/关闭计数判断，真实浏览器补测可见卡顿。
- 不要求“必须提速 X 倍”；若宣传性能收益，必须附原始数据和完整口径。纯搬文件不得作为提速依据。

## 7. 依赖边界和完成证据

### 7.1 目标依赖方向

```text
server → workbench → workbench_host → control
  └────── 在 server 内实现 WorkbenchHost
control / gitflow / workbench → repo_ops → 现有系统适配能力
agent → session 的扫描/持久化事实；Agent 内部管理 deferred 字段
app.js → session-lifecycle.js（仅代次/流/ready）
```

必须直接检查下列边：

- 删除 `control → workbench`、`gitflow → workbench`、`workbench → server`。
- 禁止 `repo_ops → {server,workbench,control,gitflow}`；禁止 `workbench_host → {server,workbench}`。
- 保留上一轮 `server ↛ ui`、`model_catalog` 依赖白名单。
- 网页生命周期模块不依赖 app/view/DOM/Storage/fetch，也不自行创建 EventSource。

当前静态基线为 235 条边、13 对双向依赖，是调研起点。新增中立模块可能增加总边数；验收看上述具体边和全图是否引入新环，不以“总代码行减少”或“总边数下降”代替。
`agent ↔ session` 的剩余依赖及未拆的全局 view 必须如实记录，不宣称全仓解耦完成。

每单基线迁移必须附“删除边/新增边/静态状态搬迁/公开兼容入口”清单，先审核再落盘。
禁止只跑 `--update` 或手改期望输出把失败抹掉；工具现有解析盲区也要写在验收记录。

### 7.2 每单提交物模板

```text
任务号 / 基点（含工作区） / 实际改动文件：
旧输入输出和副作用顺序：
新内部边界和所有权：
兼容重导出及计划保留期限：
新增/删除依赖、是否有新环：
测试命令、环境、退出码、结果日志路径：
与 T0 对比的失败列表及原因：
黄金输出 / 性能 / 浏览器 / Windows 验证状态：
未解决事项：
回退方法：
```

回退以单个任务的变更为单位，先回滚调用方与接线，再撤新模块/基线；不删除用户已有未提交改动。
并行开发只能在已冻结接口和不重叠文件的前提下进行；`main.rs/server.rs/workbench.rs/app.js` 等共享触点必须串行集成。

## 8. 本轮明确延期的事项

- 将整个 Agent 拆成状态机、统一 eager/lazy、重写 run_turn/取消流程。
- 将全部 session 业务从 I/O 中抽离，或一次消灭所有 13 对双向依赖。
- 递归模块解析、整个项目按 domain/application/infrastructure 目录迁移。
- 重构所有 REST/SSE 类型、分页历史、改变现有完整历史接口。
- 引入全局 store/reducer、重写 send 或替换 `state.js` 同步协议。
- 通用命令执行 trait、PTY 重写、输出有界缓冲等会改变执行行为的优化。
- 大范围 provider/auth/handoff/快照算法调整，以及与本边界无关的历史缺陷修复。

这些项目需各自补测量/行为刻画和独立设计，再开后续任务。先完成可验证的小边界，再讨论下一轮整体演进。
