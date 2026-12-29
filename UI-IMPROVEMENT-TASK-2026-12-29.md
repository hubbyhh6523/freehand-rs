# FreeHand Web 前端 UI 改进任务说明（2026-12-29）

> 基线提交：`48177bc`（已完成 Minis 式轨迹分组、可靠执行轨迹、轮次用量行与标题胶囊耗时三阶段落地：`9a8b227`、`37ff3ba`、`9c0a17d`）。<br>
> 任务性质：纯前端 UI 视觉、交互、国际化与结构可维护性改进方案。**不改动后端 SSE 协议、不改动 Rust 业务语义、不改动持久化格式。**

---

## 1. 背景与现状诊断

当前 `src/web/` 共 19,375 行，核心页面由 `index.html`（161 行）、`app.js`（7,360 行）、`app.css`（1,907 行）、`i18n.js`（594 行）、`timeline.js`（242 行）、`workbench.js`（2,754 行）、`panels.js`（728 行）组成。三阶段轨迹与用量功能在数据可靠性上已具备较完整测试（`tests/web_trace.js` 14 项、`tests/web_trace_browser.js` 35 项全通过），但在视觉一致性、交互诚实度、国际化、状态层次与代码维护性上存在明显欠债：

1. **浅色主题断裂与 CSS 规则前后打架（高优先）**
   - `src/web/app.css:545-550` 中 `.trace-card` 硬编码深色局部变量（`--bg: #18181c`、`--ink: #ededef`、`--hair: #3a3a43`、`--codebg: #111114`、`--violet: #b7a4ff`）及白色半透明 hover，完全绕开 `:root` / `:root[data-theme="light"]` 主题系统，导致浅色模式下对话流中出现突兀黑块。
   - `src/web/app.css:569-578` 与文末 `1897-1907` 存在多处重复定义与互相覆盖（如 `.trace-card .step` 的 `padding-left: 18px` 被覆盖为 `0`；`.step::before` / `::after` 先设定位后被 `display: none` 隐藏；`.trace-view` 先允许换行后被改为 `nowrap`）。
2. **工具行交互与展开行为割裂（高优先）**
   - `src/web/app.js:1047` 在 `<summary>` 尾部渲染静态 `<span class="trace-view">View ›</span>`，但点击它实际只是折叠/展开内联 `<details>`，既不会打开右侧详情抽屉，也不会随展开状态切换文案或旋转箭头。
   - `src/web/app.css:1906` 对 `.trace-card .step[open] .cmd` 强制 `white-space: nowrap`，导致卡片内工具行即便展开，长命令/长描述依然被截断；而卡片外单工具在 `app.css:532` 展开时可完整折行显示。
3. **新 UI 文案全面脱离国际化体系（高优先）**
   - `src/web/app.js:398-433, 940, 989-992, 1046-1047, 1088` 中的 `Thinking`、`Tools`、`observed`、`failed`、`stopped`、`elapsed`、`View ›`、`running`、`Cache`、`Reasoning`、`partial` 及相关 `title` / `aria-label` 均为英文硬编码。
   - `src/web/i18n.js:548-552` 的 `roots` 未纳入 `.trace-card > summary`、`.trace-thought`、`.turn-usage`、`#session-elapsed`，且 `#log .step` 整体在 `excluded` 列表内，中文界面下轨迹卡片与用量行全部显示英文。
4. **轨迹汇总条与思考行信息层次平、运行态反馈弱（中优先）**
   - `src/web/app.js:989-990` 用纯字符串 `card.firstChild.textContent = ...` 渲染汇总条，无法对失败数（`failed`）、停止数（`stopped`）或运行中状态单独着色/加图标。
   - 卡片运行中（`.work.live`）缺乏进行中指示器，与底部 `.turn.live` 状态条形成视觉双轨；思考行 `.trace-thought` 仅显示静态 `"Thinking"`，已写入 DOM 的 `started_at_ms` / `ended_at_ms` 与 `traceDone` 状态未体现为“进行中/已完成”或单段耗时（注意：思考正文必须继续严格隐藏）。
   - 工具行状态（`app.js:1088`）直接拼接原始枚举文本（如 `success · exit 0`），缺少清晰的状态徽章与视觉降噪。
5. **用量行 `.turn-usage` 排版松散且分页去重边界不一致（中优先）**
   - `src/web/app.js:411-423` 将 `.turn-usage` 直接插入 `#log` 顶层，与 `.say > .foot`（复制/分支/时间戳）分离；数值未设 `font-variant-numeric: tabular-nums`，`partial` 未作弱化徽章处理。
   - `src/web/app.js:2375-2386` 的 `olderFragment()` 合并了 `userMessages` 但未同步 `usageIds`，在极端分页边界存在潜在重复风险。
6. **标题胶囊 `.title-capsule` 在空白态与重命名态存在视觉瑕疵（中优先）**
   - `src/web/app.css:283-298` 中 `.title-capsule` 在新建会话空白态无耗时时仍保留圆角外框；点击 `#title` 进入 `contenteditable="true"` 重命名时，`#title` 自带 `outline` 与胶囊 `border` 形成双层套框。
   - `#session-elapsed` 缺少等宽数字与清晰分隔，且 `partial` 直接拼在数字后，窄屏下容易挤压标题宽度。
7. **轨迹状态散落在全局 `view` 与 DOM 自定义属性上（中低优先，长期演进基础）**
   - `src/web/app.js:923-993` 将 `started_at_ms`、`ended_at_ms`、`traceDone` 直接挂在 DOM 元素上，每次 `traceUpdate()` 靠 `querySelectorAll` 扫 DOM 重算，不利于结构化渲染、局部更新与复用。

---

## 2. 改进方案（按价值排序）

### P0（必做，立即消除明显体验缺陷）

1. **统一 `.trace-card` 浅色/深色主题变量并清理 `app.css` 重复补丁**
   - 删除 `.trace-card` 内硬编码的深色色值，改为引入专用语义变量（如 `--trace-bg`、`--trace-border`、`--trace-hover`、`--trace-codebg`），在 `:root`（浅色）与 `:root[data-theme="dark"]` / `@media (prefers-color-scheme: dark)` 中分别定义。
   - 将 `app.css:545-587` 与 `1897-1907` 合并为单一连续区块，消除互相覆盖的死规则。
2. **修复工具行 `View ›` 交互诚实度与展开截断**
   - **交互定位（二选一，推荐方案 A）**：
     - **方案 A（轻量内联展开，推荐）**：将 `.trace-view` 改为状态感知的展开指示器（收起态显示 `Details` + 右箭头，展开态显示 `Hide` + 旋转下箭头；或保留精简 `View` 文案并在 `[open]` 时切换为旋转 chevron），移除 `.trace-card .step[open] .cmd { white-space: nowrap }`，允许展开后完整换行阅读长命令/描述。
     - **方案 B（右侧抽屉详情，可选增强）**：保留内联摘要，点击 `View` 按钮（改为独立 `<button>` 并 `stopPropagation`）调用既有 `openDrawer("tool", ...)` 展示完整命令、参数与输出，同时保留点击行其余区域展开内联 `<details>`。若采纳方案 B，需确保窄屏抽屉可关闭且不破坏键盘焦点返回。
   - 无论哪种方案，必须保证原有 `<details class="step">` 键盘 `Enter`/`Space` 展开与 `showMatch()` 页内搜索自动展开不被破坏。
3. **补齐轨迹卡片、用量行与标题胶囊的 `i18n.js` 国际化支持**
   - 在 `src/web/i18n.js` 中：
     - 将 `#log .trace-card > summary`、`#log .trace-thought`、`#log .turn-usage`、`#session-elapsed` 纳入翻译范围；
     - 对 `#log .step` 放行只读 UI chrome（`.trace-view`、`.status` 中的状态前缀）同时继续严格排除 `.cmd`、`pre`、`.raw-command`、`.tool-output`（绝不翻译命令、路径和终端输出）；
     - 补充中英文映射与正则模板（如 `Thinking N · Tools M`、`N failed`、`N stopped`、`elapsed`、`Cache N%`、`Reasoning N`、`partial`、`running`、`success`、`failed`、`cancelled`、`timed_out`、`unknown` 及对应 tooltip / `aria-label`）。

### P1（高价值体验提升）

4. **结构化渲染 `.trace-card` 汇总条与思考行状态**
   - 将 `.trace-card > summary` 从单一 `textContent` 升级为结构化子元素（计数段 + 语义徽章段 + 耗时段 + 尾部 chevron）：
     - `failed` 计数用 `--red` 语义色高亮，`stopped` 计数用 `--amber` 高亮；
     - 卡片处于 `.work.live` 运行态时，在汇总条左侧展示轻量运行态呼吸点（遵循 `prefers-reduced-motion`），避免只有底部 `.turn.live` 动而卡片静止的割裂感。
   - 升级 `.trace-thought` 行：增加思考图标、进行中/已完成状态样式；若 `started_at_ms` 与 `ended_at_ms` 均有效且合法，在行尾展示该次思考耗时（标注墙钟来源 tooltip）。**严禁渲染或写入任何思考正文内容。**
   - 优化工具行状态显示：用柔和语义色点/文字区分 `running` / `success` / `failed` / `cancelled` / `timed_out` / `unknown`，弱化冗余前缀（如 `success` 且退出码为 0 时仅保留简洁状态与耗时，失败/非零退出码保留完整 `exit N` 细节）。
5. **打磨 `.turn-usage` 用量行与 `.title-capsule` 标题胶囊**
   - `.turn-usage`：加入 `font-variant-numeric: tabular-nums`、弱化 `partial` 为轻量标签（保留文本内容供测试与无障碍读取）、微调与 `.say > .foot` 的垂直间距使其视觉归属更清晰；同步修复 `olderFragment()` 中 `usageIds` 合并逻辑。
   - `.title-capsule`：无 `#session-elapsed` 或空白新建态时收起胶囊外框（或仅在有有效会话耗时时强化胶囊边框），重命名进入 `contenteditable="true"` 时用 `:focus-within` 统一单层聚焦环，消除双边框；为 `#session-elapsed` 添加 `tabular-nums` 与窄屏截断保护（确保 320px 下标题仍有可读宽度）。

### P2（结构整洁度与长期演进，可分步做）

6. **抽出纯视图模型与渲染辅助模块 `src/web/trace-view.js`**
   - 从 7,360 行的 `app.js` 中剥离轨迹卡片汇总计算、耗时格式化、用量格式化和 DOM 片段构建逻辑。
   - **严格遵守边界脚本约束**：`scripts/check_boundaries.py` 约定 `src/web/app.js` 是唯一读取原始 SSE `ev.*` 的文件，因此 `trace-view.js` 只能接收由 `app.js` 归一化后的纯数据结构，不得直接访问 `ev.*`。

---

## 3. 涉及改动的文件清单

| 阶段 | 文件 | 改动内容 |
| --- | --- | --- |
| P0 | `src/web/app.css` | 新增浅/深色 `--trace-*` token；合并 `545-587` 与 `1897-1907` 重复规则；修复 `[open] .cmd` 截断；优化 `.title-capsule` 重命名态与 `.turn-usage` 对齐 |
| P0 | `src/web/app.js` | 结构化 `.trace-card > summary`、`.trace-thought` 与 `.step` 状态/展开指示；同步 `olderFragment()` 的 `usageIds`；保持 DOM 契约与既有测试兼容 |
| P0 | `src/web/i18n.js` | 扩展翻译根选择器与白名单，新增轨迹/用量/耗时中英文词条与正则 |
| P1 | `src/web/index.html` | 仅按需调整 `.title-capsule` 辅助属性（如无必要可零改动；若引入 `trace-view.js` 需在 `app.js` 前增加 `<script>` 标签） |
| P2（可选） | `src/web/trace-view.js` | 新增纯函数/视图模型辅助模块（不直接读 `ev.*`，仅做格式化与结构化渲染） |
| 验收 | `tests/web_trace.js` | 补充纯逻辑单测：结构化汇总文本/失败高亮、思考行耗时与不泄露正文、工具状态格式化、`usageIds` 分页去重 |
| 验收 | `tests/web_trace_browser.js` | 补充真实浏览器测试：浅色/深色主题对比度与背景色断言、320px 窄屏标题胶囊与展开长命令换行、中文 i18n 渲染、键盘展开与搜索自动展开 |

---

## 4. 建议的数据结构设计（纯前端视图模型）

不改动任何后端 API 或 SSE 字段，仅在前端内部用显式视图模型替代分散在 DOM 属性上的 `node.started_at_ms` / `row.traceDone`：

```js
/**
 * 单个连续工作段（对应一个 .work 容器，条目数 >= 2 时包进 .trace-card）
 * @typedef {Object} TraceGroupModel
 * @property {string} id                  // 前端局部唯一 ID
 * @property {boolean} live               // 是否仍处于当前进行中的工作段
 * @property {TraceItemModel[]} items     // 按出现顺序排列的思考与工具项
 * @property {boolean} userToggledCard    // 用户是否手动展开/收起过外层卡片
 */

/**
 * @typedef {Object} TraceItemModel
 * @property {"thought"|"tool"} kind
 * @property {string|null} id             // thought_id 或 call_id；缺失时为 null
 * @property {boolean} identified         // 是否带有后端 ID（决定是否显示 observed）
 * @property {number|null} startedAtMs    // 仅记录有效非负有限数，缺失为 null（不可用 0 代替）
 * @property {number|null} endedAtMs
 * @property {number|null} durationMs     // 工具优先用 server duration_ms，其次用 wall-clock 差值
 * @property {"server"|"wall"|null} durationSource
 * @property {"running"|"success"|"failed"|"cancelled"|"timed_out"|"unknown"|"done"} state
 * @property {string} statusDetail        // 如 "exit 2"，不存原始未知占位
 * @property {boolean} finished           // 终态锁，防重复/过期事件覆盖
 */

/**
 * 由 TraceGroupModel 推导的纯只读汇总（供 DOM 渲染与单测断言共用）
 * @typedef {Object} TraceSummaryModel
 * @property {boolean} shouldWrapCard     // items.length >= 2
 * @property {boolean} live               // 组是否运行中或含 running 项
 * @property {number} thoughtCount
 * @property {boolean} hasObservedThought // 存在无 thought_id 的思考项
 * @property {number} toolCount
 * @property {number} failedCount
 * @property {number} stoppedCount
 * @property {number|null} elapsedMs      // 仅非 live 且全部项均有合法 start/end 时为 max(end)-min(start)
 */
```

**关键约束**：
- `null` 与 `0` 严格区分：未知耗时必须为 `null`（隐藏），已知 0ms/亚秒正值可按现有 `duration()` 显示 `0s`。
- 思考项模型中**严禁包含 `text` / `delta` / `content` 字段**，从数据结构层面杜绝思考正文泄漏到 DOM 或调试状态。
- `TraceSummaryModel` 为纯函数输出，与 DOM 解耦；`rollbackCall()` 移除节点时同步移除对应模型项并重算汇总。

---

## P3：长会话轨迹密度控制（本轮实施）

### 目标与范围

P0–P2 已解决轨迹主题、状态/用量呈现和视图模型拆分；长会话中仍需逐张点击 `.trace-card` 才能恢复概览。P3 增加会话内、内存态的轨迹密度控制：当页面至少有两张外层轨迹卡时显示“展开轨迹”和“收起已完成轨迹”两个按钮。批量操作只作用于外层 `.trace-card`，不改变内部工具 `.step` 的展开状态。

### 文件、数据结构和生命周期

- `src/web/trace-disclosure.js`：新增纯 DOM 控制模块，导出 `resolveDisclosure()` 和 `create()`；状态为 `mode`（`auto`/`collapsed-completed`/`expanded`）及以卡片 DOM 节点为键的 `WeakMap` 手动覆盖。`MutationObserver` 只用于新卡片、完成状态和历史分页后的同步。
- `src/web/index.html`：在 `#findbar` 与 `#log` 之间增加 `#trace-density` 控件容器，并加载模块。
- `src/web/app.js`：在既有 `traceUpdate()` 和 `drawHistory()` 生命周期调用 `sync()`/`reset()`；不读取原始事件以外的新字段，不改变渲染数据口径。
- `src/web/app.css`：增加紧凑按钮、focus-visible 和窄屏换行样式。
- `src/web/i18n.js`：仅增加两个 UI chrome 翻译，不翻译正文、命令、路径或工具输出。
- `tests/web_trace.js`：覆盖纯决策函数、live 卡片、手动覆盖优先级和模式枚举。
- `tests/web_trace_browser.js`：覆盖真实 Chromium 中的两卡显示、完成卡收起、live 保留、内部工具展开状态、手动覆盖和批量展开。

会话切换由 `drawHistory()` 清空模式和手动覆盖；历史分页追加的卡片由观察器按当前模式同步。`auto` 保持原有 `<details>` 默认状态；批量按钮清除旧的手动覆盖后重新应用模式；用户直接点击外层 summary 后，后续普通更新不会覆盖该选择。

### P3 不改变的老逻辑

不改 SSE/HTTP 契约、`trace-view.js` 的数据边界、`timeline.js`、`session-lifecycle.js`、`replay()`、`olderFragment()`、滚动跟随、搜索自动展开、状态机、持久化格式和 Rust 代码。思考正文继续不进入 `trace-disclosure.js`，缺失数据不伪造。

### 本轮验证记录

- 已通过：`node tests/web_trace.js`（24/24）、`node tests/web_trace_browser.js`（110/110，包含 P3 Chromium 回归）、`node tests/web_session_lifecycle.js`（10/10）、`node tests/web_draft_rules.js`（26/26）、`python3 scripts/check_boundaries.py`（242 edges）和 `python3 -m unittest discover -s scripts -p 'test_*.py'`（10/10）。
- 【待确认】：`cargo build --release -j 2`、`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --release -j 2` 均因当前环境 `rustup` 没有安装任何 toolchain 而未启动编译/测试；不是代码诊断结果。

### P3 验收

自动验收新增：`resolveDisclosure()` 对 `manualOpen` 优先、展开模式、仅收起已完成卡片和 `auto` 默认值的断言；模块源码通过语法检查，现有四组 Web 测试与边界检查继续通过。人工验收需在真实浏览器确认：两张卡才显示控件；批量展开/收起不改变内部 `.step`；运行中的卡片不被“收起已完成轨迹”关闭；用户手动重新打开的卡片在普通更新后保持；搜索命中展开、历史分页、会话切换、320px/375px 布局和中英文切换均正常。本轮已用 Chromium 320px fixture 自动验证上述轨迹密度关键交互；真实产品页面的长会话、历史分页、搜索后组合操作和 375px/桌面人工走查仍标记【待确认】。

## 5. 不可触碰的老逻辑与工程红线

以下既有逻辑与契约在本次 UI 改进中**严禁破坏**：

1. **SSE 与接口契约红线**
   - 不修改 `scripts/sse-contract.snapshot.json`、`scripts/endpoints.snapshot.json` 和 `scripts/boundaries-baseline.json`。
   - 保持 `src/web/app.js` 作为唯一读取原始 `ev.*` 的前端文件（符合 `scripts/check_boundaries.py` 静态扫描规则）。
   - 保留 `seq` 去重、`boot` 重启检测、`hello` 快照替换、`tool_output` 序号去重、`Last-Event-ID` / `after` 游标续传。
2. **状态机与事件顺序红线**
   - 绝不把卡片/步骤的折叠展开状态当作 `busy` 状态机；保留 `idle`、stop、steer、排队（outbox）、`elsewhere`、retry/rollback、`transport_fallback`、`healStuckBusy` 及未完成工具续接。
   - 保留空白文本缓冲（`view.traceWhitespace`）：空白 delta 不得提前切断当前工作段，且非空白正文到来时必须原样保留前导空白。
   - 保留个人 `!` shell 命令（`.work.mine`）独立于模型轨迹之外，不并入 `.trace-card`。
   - 保留单工具不成卡（`thoughts + tools < 2` 时直接裸露 `.step`）与双项成卡规则。
3. **隐私与数据真实性红线**
   - 绝不向 DOM 输出思考/推理正文（`reasoning.delta`、`thought.text`、`thought_traces` 正文）；空白 `thought_done` 不可伪造思考行。
   - 绝不篡改用量口径：不把上下文估值或计费默认值充当 `turn_summary`；缓存率、新输入、缺失字段省略与 `partial` 规则保持 `UI-TRACE-TASK-2026-12-28.md` 阶段 3 口径不变。
   - 绝不修改模型看到的工具定义、命令原文或输出结果（`description` 仅用于标题，展开后必须能看到原始 `.raw-command` 与 `.tool-output`）。
4. **既有页面能力与交互红线**
   - 保留 `#log` 流式 Markdown 连续性（`paced`）、选区保护、滚动跟随与锚点恢复（`settle` / `foldTurn` / `nearBottom` / `latest` 按钮）。
   - 保留右侧时间轴（`timeline.js` 依赖 `:scope > .you:not(.queued)` 与 `.earlier`）、页内查找自动展开 `<details>`（`showMatch`）、历史分页 offscreen 回放（`olderFragment`）和标题原地重命名（Enter / F2 / click）。
   - `i18n.js` 绝不翻译用户消息、模型正文、代码块、命令原文、路径、终端输出和诊断日志。

---

## 6. 验收标准（怎么算改完）

### 6.1 自动化验证（必须全部退出码为 0）

1. **边界与脚本检查**
   - `python3 scripts/check_boundaries.py`
   - `python3 -m unittest discover -s scripts -p 'test_*.py'`
2. **现有 + 新增前端单测与无头浏览器测试**
   - `node tests/web_draft_rules.js`
   - `node tests/web_session_lifecycle.js`
   - `node tests/web_trace.js`（新增结构化汇总、思考行耗时/零泄露、`usageIds` 分页去重用例）
   - `node tests/web_trace_browser.js`（新增：浅色主题下 `.trace-card` 背景与正文对比度检查、展开态长命令不再被 `nowrap` 截断、320px 窄屏标题胶囊与重命名聚焦无横向溢出、中文模式下汇总条/用量行/耗时正确翻译且命令输出未被翻译、键盘 `Enter`/`Space` 展开与页内搜索 `showMatch` 自动展开）

### 6.2 视觉与真实交互复核【待确认】

以下条目无法仅靠静态分析或无头断言完全替代，实施完成后需在隔离测试服务中打开真实浏览器人工目视核对，标记为【待确认】：

- 【待确认】浅色主题（`data-theme="light"`）与深色主题（`data-theme="dark"`）下，轨迹卡片、失败红字、停止黄字、用量行与标题胶囊的视觉层次与可读性。
- 【待确认】桌面端（≥ 1280px）、平板端（760px）与手机窄屏（320px / 375px）下，标题重命名态、长命令展开态、多工具并行运行态的观感与动画流畅度（含 `prefers-reduced-motion`）。
- 【待确认】真实长会话在流式输出 + 连续多轮工具调用 + 切换语言（中/英实时切换）时的闪烁、跳动与滚动跟随体验。
- 【待确认】工具详情交互最终采用方案 A（内联展开 + 状态感知指示器）还是方案 B（额外支持 `#drawer` 详情抽屉），需在动手改代码前由需求方拍板。

---

## 7. 本次研究范围与基线验证记录

- **已读核心文件**：`src/web/index.html`、`src/web/app.js`、`src/web/app.css`、`src/web/i18n.js`、`src/web/timeline.js`、`src/web/workbench.js`（DOM 耦合点）、`src/web/panels.js`（DOM 耦合点）、`UI-TRACE-TASK-2026-12-28.md`、`scripts/sse-contract.snapshot.json`、`scripts/check_boundaries.py`、`tests/web_trace.js`、`tests/web_trace_browser.js`。
- **基线只读检查结果（HEAD `48177bc`）**：
  - `node tests/web_draft_rules.js`：26/26 通过（exit 0）
  - `node tests/web_session_lifecycle.js`：10/10 通过（exit 0）
  - `node tests/web_trace.js`：14/14 通过（exit 0）
  - `node tests/web_trace_browser.js`：35/35 通过，Chromium 320px（exit 0）
  - `python3 scripts/check_boundaries.py`：通过，SSE 35 types / 63 fields，JS refs 78（exit 0）
- **未执行项**：未修改任何源码文件，未提交 git，未启动或重启任何服务，未进行真机/桌面端目视截图比对【待确认】。
