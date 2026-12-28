# 会话工作轨迹 UI 任务说明（2026-12-28）

## 结论与范围

**能做。** 现有 Web 是原生 DOM 实现，已有工作折叠、工具步骤和详情；不必重写前端。OpenMinis 源码核对证实截图式分组以连续过程段为单位，而非每轮一条；截图中要求的布局可以接近实现，但**真实、跨刷新一致的逐工具耗时、全部失败状态、准确思考次数和逐轮用量并非现有 Web 数据完整可得**，需要单独补数据链路。此文是实施任务，不是已经完成的功能；截图以需求文字转述为准，视觉细节还需拿实际截图确认。

用户此次只授权研究和写文档，不授权改代码、提交或重启。以下修改和验收均为后续实施建议；任何 SSE 契约变更及快照变更需另行评审授权。

## 现状与证据

### Web 与会话链路

- `src/web/index.html`、`app.js`、`app.css`：会话在 `#log` 中用原生 DOM 渲染。`show()` / `showEvent()`（`app.js` 约 1715–2035）同时消费实时和历史事件；`fillSay()`、`sayNode()` 负责 Markdown 回答。`md.js` 的转义、链接及本地路径信任边界不能绕过。
- `app.js:865–950` 的 `group()`、`step()`、`addTool()`、`endTool()` 已将工具放在可展开 `<details>` 中；Bash 和子代理的 `description` 优先作为标题，真实命令/任务及输出仍可在步骤内查看。工具输出实时预览限制为末尾 6000 字符，最终输出使用服务端裁剪结果。
- `app.js:956–1164` 的 `foldRun()`、`foldLive()`、`foldTurn()` 等已把工作收拢到 Working/轮次折叠，答案、用户消息和普通提示保留可见；可改造而不是另造一套渲染。`openDrawer()`（约 5410）和 `index.html` 的 `#drawer` 是独立通用抽屉；当前单工具详情实际上主要在步骤内的 `<details>`，不能误说已有现成“工具详情抽屉”。首版优先复用步骤详情；如用抽屉须显式接入并保持等价内容。
- 实时 `reasoning` 和历史 `thought` 当前在 `app.js:1880–1883` 故意不显示正文。可统计收到的片段，但不能将模型隐藏推理假定为可取，也不应擅自展示思考内容。
- `openSession()`、`drawOpening()`、`replay()`（约 3941、3929、2103）先读 recent history 和 seq，再以 `after=seq` 建 SSE。`hello` 可提供替代快照；旧流所有权和加载代次由 `session-lifecycle.js` 管理。`olderFragment()` / `earlierButton()` 离屏加载旧页并保留当前流式 DOM、展开状态和滚动锚点；`external` 可触发整体重绘。时间线 `timeline.js` 在 transcript 之外，支持跨页跳转。
- `setState()`、`drawSendButton()`、`healStuckBusy()`（约 2777、2745、3065）及 handoff 逻辑（约 4956 起）管理 busy、elsewhere、排队、停止、重连和模型切换，不能被视觉分组接管。特别是 `atWork = busy || elsewhere`，但“可停止”不是同一个条件。

### SSE：实际有与没有

- `src/server.rs:4127–4274`：SSE `data` 是 JSON，正常事件使用 `id: seq`；先订阅再回放，`hello` 有 `state`、`resumed`、`seq`，必要时带 `snapshot`。`src/control.rs:959–1038` 对普通事件加 `session`、`boot`、`seq`，尽可能继承 `turn`；`hello` 不是同一封包，部分事件没有可靠 turn，不能仅凭 turn 去重或切段。
- `control.rs:1194–1261`：有 `model_call`、`text.delta`、`reasoning.delta`、通用 `block_end`、`tool_start {name,args}`、`tool_output.delta`、`tool_end {name,output,ok,status}`。**没有独立、统一的思考开始/结束，也没有工具调用 ID、统一事件时间戳或结构化工具耗时**。`block_end` 有多种来源，不能当成一定是思考结束。
- Bash 完成状态由 `bash_parts` 从结果文本解析；**非 Bash 的 `tool_end.ok` 当前直接为 true**，所以不能可靠判断所有失败。取消可能出现 start 无 end。前端目前 `view.tool` 只有一个活动工具，未来并行不能仅靠工具名配对。
- 正常 `turn_end` 有 `elapsed_s`（`control.rs:4308` 附近），错误/中断路径不保证有；不是会话总耗时。状态中的 `since` 是忙碌起点，`context_tokens` 是上下文指标，不是累计计费用量。标题有 `state.title` 和异步 `title` 事件，但总耗时没有现成字段。
- `src/providers.rs` 已归一化部分输入、输出、缓存读写、reasoning token；`src/agent.rs:6847–6952` 的 `account_inner()` 累计并把单次 `model_call` 用量写 journal，keepalive 单独计入。Web SSE 和 `state_map()` **没有提供这些原始数字的完整逐轮用量**。不同 provider 报告能力不同，当前某些归一化默认值为 0，不足以证明 provider 真报告了零。

### 持久化与历史

- `transcript.json` 是模型上下文/消息快照，不是完整事件审计记录；不能从它恢复所有工具状态、计时、轮次和用量。Web 历史主要来自 `log/journal.jsonl → src/export.rs → src/control.rs::history_each_records() → history/replay`。
- 原始 journal 由 `Agent::journal()`（`agent.rs:2210`）写 `ts`、`turn`、`session`、`boot`、`eseq` 和事件字段；实际工具是 `tool_call` / `tool_result`，Bash/子代理结果可能有 `duration_s` 等。`export.rs:417–454` **先按顺序和工具名配对折叠**原始调用与结果，再交 `control.rs` 投影；不是原始 `tool_call` 一律被忽略。该配对假定串行，未匹配/取消及非内置工具需特别处理。
- `control.rs:224–398` 的历史投影有 `user`、`assistant`、`thought`、`turn_end` 和部分工具 `tool`。工具仅识别 `bash`、`apply_patch`、`view_image`、`spawn_subagent`；Bash/子代理的部分耗时被格式化进 `status`，并非结构化字段，其他状态也可能不完整；输出可能裁剪。`at` 只在部分条目存在，工具开始时间/原始 turn 不完整。`model_call` 用量不进入 Web 历史条目；`export.rs` 的折叠层还会丢弃部分原始元数据。
- 因此旧记录能尽力展示已有标题、工具/思考片段和部分状态，但不能保证恢复所有工具、精确耗时、原样思考块数、缓存和用量。历史源缺字段时应显示 `—` / 省略 / “未知”，绝不默认为 0 或拼出看似精确的值。

## 逐项对照

| 截图元素 | 现状与实施判断 |
|---|---|
| 标题胶囊 | **纯前端**：利用已有标题和样式。标题可能异步变化，状态与事件都要处理。 |
| 标题后会话总耗时 | **未能在所读 OpenMinis 顶栏实现证实**：`ChatTopBarTitle` 只直接显示标题/名称，未发现总耗时的计算或参数；截图中的 496s 不可据此解释。FreeHand 若要此需求，**需后端**并先让产品确认口径，不能将轮次活动耗时之和写成 OpenMinis 事实；旧数据不全则显示未知，首版不显示。 |
| 折叠汇总、箭头、深色卡片 | **纯前端**：在现有工作折叠上调整视觉与结构，并兼容手机和键盘。OpenMinis 对连续段至少 2 个思考/工具块才形成卡片，单块仍单独呈现；非空白正文切段。 |
| 思考 N | **前端可做有限近似**：统计收到的可见 reasoning 片段/历史 thought 记录，不展示思考文本；命名“思考片段”并标明不同 provider/历史精度。要可跨刷新精确一致的“思考块 N”，**需后端**定义可持久化的块边界与 ID；不可从 delta 条数或通用 `block_end` 冒充准确次数。 |
| 工具 N、逐行标题和图标 | **纯前端有限可做**：按现有事件/历史条目计数，复用 description、工具名及静态图标；未知类型用通用扳手，不为美观臆造动作。历史被投影丢弃的工具无法靠前端恢复。 |
| 失败红色 | **纯前端有限可做**：仅对可信 `ok === false` 标红，停止/未知另有文字和样式。**需后端**为非 Bash、无效参数、异常、取消建立可靠的结构化状态，历史也需保留。 |
| 单工具耗时 | **前端可近似**：完整接收 start/end 的当前窗口可用 `performance.now()` 算观察时长，标“约”；断线/重载不可恢复。Bash 历史 `status` 有格式化耗时，但不应反解析成准确数。**需后端**统一测量和持久化所有工具的结构化耗时。 |
| 汇总条耗时 | **前端可近似**：运行中可标“约”显示本地观察时长，缺起点时未知；首版也可省略。OpenMinis 运行中显示首个有效块起点至今，完成后显示思考块与工具块 `durationMs` **之和**，两者口径不同，完成值不一定等于墙钟经过时间。**需后端**才能完整可靠地跨历史再现块耗时；不能将两种口径互称。 |
| “查看 >”详情 | **纯前端**：复用原工具 `<details>` 中已有的命令/任务与服务端提供的输出；也可后续适配通用抽屉。OpenMinis 展开列表还含思考行，点击可展开其已返回正文；FreeHand 首版保持隐藏思考正文的现有行为，只做非正文行/计数且不泄漏。不能保证展示超出服务端裁剪范围的完整输出。 |
| 正文下输入/输出、缓存率、思考 tokens | **需后端**：逐请求归一化、聚合、投影并持久化。OpenMinis 的 `↑` 是新输入，不含缓存读/写；缓存率是 `读 / (新输入 + 读 + 写)`。FreeHand 的统一输入包含缓存，不能直接照抄显示口径。历史部分 `model_call` 值可尝试恢复，但缺失或 0 来源不明时不得填造。 |
| 截图中具体动作标题、所有私有思考正文 | **不能保证/不值得强求**：当前没有对应 description 的工具只能回退到真实工具名和安全摘要；provider 未返回的内部推理或 token 数据无法推导。不得改 prompt/tool 文案或调用额外模型来生成标题。 |

## OpenMinis 源码核对（2026-12-28）

范围：仅静态文本阅读用户提供的 `~/workspace/OpenMinis-Linux` 快照（用户提供的 HEAD `cd31dac`、v2.0.98；按约束未在该目录执行 git 验证，也未运行、构建、安装、测试或导入任何其代码）。下文路径相对于 OpenMinis 的 `src/android/app/src/main/java/com/openminis/app/`，另有 `src/android/core/model`；该快照是 Android Compose 产品，截图本身及其是否与该提交完全一致未核验。区分**源码事实**和 **FreeHand 方案**：视觉相似不意味着数据语义完全一致。

### 1. 分组、计数与耗时：哪些假设得到证实或需修正

- `ui/chat/ChatFlatItems.kt:449–650` 的 `splitRounds()` 遇 user 开新轮，在轮内遍历各 assistant 消息的 `effectiveBlocks`。以连续 `thinking` / 非常驻 `tool_use` 组成过程段；`text.content.isNotBlank()` 才 `flushSegment(closedByReplyText=true)`，纯空白不切；段可以跨多条 assistant 消息。**证实原方案“轮内按连续段而非整轮一条”**，但原先“正文一旦开始”过宽，现改为非空白正文。
- `SEGMENT_MIN_STEPS = 2`（同文件约 413、507、825–858），只有两步及以上才生成汇总；未入卡的单个思考或工具仍是独立行，受对应显示设置影响。`ChatFlatItemPredicates.kt:29` 把 `ask_user_question`、present、download 排除在折叠之外；按实际代码判断，**只有非空白 text 分支显式 flush**，不能把注释中的“例外工具结束段”误写成代码事实。`effectiveBlocks()` 也会针对群聊已完成发言及活跃子代理过滤，显示计数不是原始调用审计总数。`foldAiProcess` 默认开启但可设置关闭（`ui/settings/AppearanceScreen.kt:107–108`）。
- 思考 N 是段内 `AssistantBlock.kind == "thinking"` 的**块数**（`ChatFlatItems.kt:621–625`），不是 delta 条数、token 数或真实内部推理次数。`ChatViewModelAgentLoopExt.kt:399–456` 中通常按内部 agent-loop 的 `thinking_$turn` 合并 ThinkingDelta，首条创建块、后续累积，首个文本/工具时结算；此 `$turn` 是内部模型循环标识，不宜等同用户轮次。历史从单个 `reasoning_content` 恢复一个 `thinking_restored_<messageId>`（`ChatViewModelChatMappingExt.kt:147–154`），原本更细块顺序/耗时不一定恢复。FreeHand 现有 delta 没有等价块 ID，因此阶段 1 至多有标注的观察片段数，跨刷新统一计数需后端补边界。
- `ChatFlatItems.kt:609–630` 将段内每个块 `durationMs` 累加。`ChatProcessCards.kt:170–177` 运行中若有首个有效 `startTimeMs` 则显示 `now - start`，否则用累计值；**完成后用块耗时之和**。它们不保证相等：等待、并行、缺字段、系统时钟变化或切换阶段都可能改变数值。`ProcessCardFormat.kt:20` 对非正值省略；正的亚秒值按整数秒格式化可显示 `0s`。工具执行与思考结算使用 `System.currentTimeMillis()`（`ChatViewModelToolTurnExec.kt:359`、`ChatModels.kt:229–236`），不是单调时钟。不能把截图汇总耗时推断成首尾经过时间或各工具之和（还包括思考），FreeHand 使用更可靠的可选值与单调计时是有意改进而非照搬。

### 2. 展开行、标题、状态与数据

- `ui/chat/ChatProcessCards.kt:253–280,284–445`：展开后按顺序显示思考和工具行。工具图标来自 `toolIconFor(toolName)`，正常颜色来自 `toolAccentColor`；只有 `ToolBlockStatus.FAILED` 的**图标和标题**标错误色，取消/超时不是同一个 FAILED。汇总头有失败时换 Error 图标，但仍是正常蓝色。工具行显示标题、正耗时和“查看 >”，点击以块 ID 经 `ChatMessageListSection.kt:326–338` 的 `openToolDetail` 打开 `ChatScreen.kt:3609–3624` 的共享 `ToolDetailSheet`。思考行可展开已返回内容并显示字符数；这不同于 FreeHand 现有不展示 reasoning 正文的产品策略。
- 标题由 `ui/chat/ChatToolTitleResolver.kt:47–95` 统一解析：优先参数中的模型语义 `tool_title`，其次可信的既有 `toolTitle`，最后工具友好名称；它会过滤路径/命令及历史派生标题。参数详情单独解析，不能把截图里的标题假设为工具自行提供的 `description`。FreeHand 的 `description` 及工具名回退是其架构下可借鉴的同类策略，不改 prompt/工具契约去硬造语义标题。
- 内存 `AssistantBlock`（`ui/chat/ChatModels.kt:172–228`）有 `id/kind/content/toolStatus/toolTitle/toolName/toolArgs/durationMs/startTimeMs`，及 URL、图片路径等；状态有 STREAMING、PENDING、RUNNING、SUCCESS、FAILED、CANCELLED、TIMEOUT。工具执行器根据成功、超时、停止和参数截断产生状态（`ChatViewModelToolTurnExec.kt:405–454`）。这里有起始和耗时，**没有独立的结束时间字段**。
- 落库不是直接保存这个内存对象：`ChatViewModelTurnPersistExt.kt:132–154,180–203,257–310` 在 assistant `parts_json` 中存 `toolUseId/name/input/description/durationMs/startTimeMs` 等，tool result 另存 `toolUseId/name/output/success`；思考不在 parts 中，写 `MessageEntity.reasoning_content`，usage 写 `token_usage`（`data/db/MessageEntity.kt:37–45`；`persistAssistantTurn()` 在 `parts` 为空时直接返回，所以不能假定所有纯思考都会落库）。恢复由 ID 匹配结果，输出仅保留末尾 80 行；恢复逻辑**缺结果默认 SUCCESS**，通过失败输出前缀识别取消（`ChatViewModelChatMappingExt.kt:230–263`）。这是参考实现的局限，不应照搬；FreeHand 缺结果必须为未知/中止而非成功。

### 3. 用量、标题和实时更新

- `core/model/.../LLMUsage.kt` 表示 fresh input、output、缓存读写、latest context、可选 reasoning token；OpenAI 的 `OpenAIProviderUsage.kt` 从包含缓存的 provider 输入扣除命中量得到 fresh。`TurnTokenUsageJson.kt:25–42` 将用量持久化到消息 JSON，缓存缺失写 0，reasoning 缺失可省略；`ChatViewModelUsageExt.kt:25–105,157–207` 合并同一 UI 助手消息的 DB 行，跳过还在流式的消息，挂到该消息**最后一个平铺行**，不保证每用户轮次恰好一个。`ChatMessageListSection.kt:510–550` 显示 `↑ fresh ↓ output`、非零缓存才显示的 `read/(fresh+read+write)` 整数百分比、可选 tok/s；reasoning token > 0 且该回复没有可读 thinking block 时才显示“未返回正文”。代码中的 0 默认和跳过缺失行可能隐瞒未知，FreeHand 方案保留 unknown 更稳妥。
- OpenMinis 的 `ui/chat/ChatTopBarSection.kt:88,128–160` 的 `ChatTopBarTitle` 直接选择 session title、Soul 名称或应用名，并无时长参数/计算；`ChatScreen.kt:1839–1854` 也未传入耗时。查阅相关时长格式化调用后，**无法从所读版本证实截图标题旁 496s 的来源或会话总耗时算法**。它可能属于其他版本/显示位置或标题文本，不能断言；等待实际截图和对应版本证据。此前“各用户轮次活动耗时之和”仅为 FreeHand 的产品方案备选，非 OpenMinis 事实。
- `core/model/.../LLMStreamChunk.kt` 有 ThinkingDelta、Text、Usage、ToolUseStart/输入增量/完成；`ChatViewModelAgentLoopExt.kt:399–433,719–735,862–867` 收集 provider Flow、更新块并通过 `UiUpdateBatcher` 合并推送（约 200ms，思考更新另有约 100ms 门控），配合 Compose `StateFlow`。完成后落 Room 并按 `ChatScreen.kt:1622–1639` 重查用量；过程卡运行中由 `ChatProcessCards.kt:63–126` 的共享 1Hz 时钟刷新。FreeHand 是后端 SSE + journal + 前端 DOM：可借鉴稳定 ID、分组、批更新和共享时钟，不能复制 Room/Compose 状态流或改变现有 SSE 恢复协议。

### 4. 对原任务的具体修订

**成立**：轮内连续工作段、非隐藏原始工具细节、失败按结构化状态、实时与历史要分别处理、不能从 provider 未返回的数据推理出完整内容。**修正**：非空白正文边界、至少两步成卡、思考块计数、活动/完成两套不同耗时口径、OpenMinis 箭头是 fresh 输入、失败仅 FAILED 才标红、截图标题总耗时无法证实。**不照搬**：把无结果当成功、用 0 代替未知、墙钟计时或无提示切换耗时口径、展示 FreeHand 明确隐藏的思考正文。阶段 1 的“纯前端、不改 SSE”范围不变，只细化分组/单块回退和安全约束；阶段 2/3 补足真实的块边界、精确数据和用量。

## 建议的数据模型与分组规则

### 1. 显示单位：用户轮次内的连续工作段，而非整轮强行一个组

- 以 UI 可见顺序为准，在一条用户消息和后续终态之间，连续的已返回思考片段、模型工作和工具组成一个 `TraceSegment`。**可读的非空白助手正文开始时，该段在正文前结束；空白文本不切段，正文之后再次出现思考/工具则新建下一段**，所以可形成“汇总条 → 正文 → 汇总条”。用户 steer/排队消息、显式停止/失败、重试回滚、轮次结束也要按现有语义切分/结算，不能把用户消息或普通通知吞进折叠。处理 block_end 时保留现有连续 Markdown、代码块行为。
- 一个用户轮次可有 0、1、多个工作段；只含回答不强制造空条。借鉴 OpenMinis，至少 2 个思考/工具块才生成汇总条；单个工具保持单独可见，不得丢失或重复；单个思考块不展示正文，可按产品决定显示不含正文的提示或继续隐藏，不能因为隐藏而改变工具结果。常驻用户交互工具/提示不计入过程卡且须始终可见；其边界策略按 FreeHand 语义保守处理，不声称与 OpenMinis 完全一致。保留现有执行顺序 `seq`；`turn` 仅是辅助，不能拿易缺失/继承的 SSE turn 代替 UI 用户消息边界。增量更新当前段，而非每个 delta 都重建整个 DOM；保持用户已打开/关闭状态和滚动位置。
- 对实时初版，将连续的非空 `reasoning.delta` 视为一个**观察到的片段**，由明确的非 reasoning 工作/正文/轮次边界打断；不要把每个 delta 算一次，也不要假称是 provider 的真实思考块。历史 `thought` 只能算记录数，两者不保证等价；想在两条链路数值一致，必须先补统一块 ID/边界及持久化，否则隐藏计数或显示“片段”而非虚假精确。
- 分页基于现有整轮索引、历史事件顺序；载入更早页、外部刷新、快照替换和重连后不重复、不跨用户边界合并。遇到残缺的段不能把不同轮次拼接；用未知值或保守降级。

### 2. 内部视图模型（示意，不是现有 SSE 协议）

```text
TraceSegment {
  key,                         // 本次视图稳定键；不可用数组下标跨分页冒充持久 ID
  turn_key?,                   // 明确来源；旧数据可缺
  rows: [TraceRow],            // 按事件顺序
  observed_thought_fragments?, // 仅可见片段，不含未返回的内部推理
  tool_count,                  // 可见、去重后的工具调用数
  active_elapsed_ms?,          // 可选：运行中/已完成的段经过时间；未知为 null
  block_duration_sum_ms?,      // 可选：完成的思考块+工具块耗时之和；未知为 null
  elapsed_source: measured | observed_approx | unknown,
  sum_source: measured | observed_approx | unknown,
  state: running | completed | failed | stopped | unknown,
  open                         // 视图状态；重绘尽量保留
}
TraceRow {
  key?, kind: thought | tool,  // thought 仅无正文占位；不泄露已隐藏内容
  tool_name?, title, icon_kind,
  state: running | success | failed | stopped | unknown,
  duration_ms?, duration_source,
  args?, output?, output_truncated? // 仅工具行；保留服务端裁剪和详情安全边界
}
```

- 工具行标题优先现有 Bash/子代理 `description`，否则保留工具名与已有安全参数显示策略；图标是 UI 映射，不改变真实工具名。未知耗时显示 `—`，运行中可显示计时但有来源标识；失败不能仅靠红色，辅以文字和可访问名称。
- 段耗时明确分两种值：`active_elapsed_ms` 是活动段首个有效起点到现在/结束的经过时间；`block_duration_sum_ms` 是段内思考及工具块耗时之和。**OpenMinis 运行中用前者，完成后用后者**，两者可能因为等待或并行而不同，切换时可能跳变；这只是参考产品的事实，不代表更精确。FreeHand 推荐先与产品确认是否复刻这种切换：默认同一位置优先采用始终一致的工作段经过时间、块耗时之和另行命名展示，避免静默换口径；若决定复刻须在 UX/验收中明确。若起止/每块数据不全，未知而非部分和冒充完整值；首版不显示稳定耗时，临时值如保留须标“约”。
- 单工具耗时以执行边界的单调时钟差为准，非负，单位毫秒；最终统一按 UI 规则格式化。墙钟时间戳只用于定位/恢复，不能代替精确耗时。结束、失败、取消和无效参数都要明确终态；未知绝不标成功。
- 用量参考 OpenMinis 的**非流式完成助手消息**落库后汇总到该消息最后一个可见平铺行；一个 UI 消息可合并多个 DB 行。这不等于严格“每用户轮次一次”。FreeHand 提议另行选择以用户轮次为单位、最终正文后显示一次，须明确多正文/无正文/steer 的归属，不能当作已证实的 OpenMinis 行为。OpenMinis 箭头 `↑` 是新输入，`↓` 是输出；缓存率 `sum(read) / sum(fresh + read + write)`，只在有非零读或写时显示，百分比截断为整数。FreeHand 当前归一化 `input_tokens` 包含读/写，若要对齐需算 `fresh = total - read - write` 并验证非负及 provider 口径；分母不能再次叠加读写。各项缺失保持 unknown，仅所需数据完整且分母 > 0 显示可信比例；累计和单次、重试/compaction/keepalive 的归属必须明确并测试。reasoning token 只表示 provider 报告的用量，不代表拿到正文；FreeHand 不展示思考正文，标签不能把“UI 未展示”误写成“provider 未返回”。

## 后续需修改的文件

### 阶段 1：仅展示已有信息，保持 SSE 不变

1. `src/web/app.js`：在 `showEvent()` 对工具与思考事件做轻量归约；改造 `group()`、`step()`、`foldRun()`、`foldTurn()` 等已有逻辑，按上述连续段呈现汇总/行。`endTool()` 仅按已有可信状态标红；标题/图标/“查看”复用既有 `addTool()`、步骤详情和输出，不更改执行源。处理 `replay()`、`olderFragment()`、`external` 和 `hello.snapshot` 恢复；确保重试回滚与 busy 中未完成工具续接仍成立。若增加纯逻辑模块，将它设计成可独立测试的 reducer，并在 `index.html` 以正确顺序加载。
2. `src/web/app.css`（必要时 `panels.css`）：标题胶囊、深色卡片、行、失败/停止/未知状态、窄屏换行、触控区域、focus-visible 和 reduced-motion；保留现有 ≤760px 抽屉/遮罩布局和安全区。移动端优先省略次要文字而不是让耗时/查看被遮挡。
3. 新增/调整 `tests/web_*.js` 中可运行的纯分组/状态测试；若需要浏览器 DOM 交互测试，使用项目现有测试环境或明确新增最小测试方案。保持 `tests/web_session_lifecycle.js`、`tests/web_draft_rules.js` 等既有检查不退化。
4. 首版不扩展后端或 SSE 契约：沿用“两步及以上成卡、非空正文切段”的界面规则，显示标题、顺序、可见工具计数、真实标题/详情和可信失败；单工具不能消失，单思考仅在不泄露正文前提下以产品选定方式处理。思考片段数仅在能明确标为观察值时显示，否则省略；稳定段耗时和用量不在首版保证。旧历史对投影之外工具和缺失字段不作完整性承诺。

### 阶段 2：可靠执行轨迹（需要后端）

1. `src/agent.rs`：在工具执行、参数校验和取消边界产生稳定 `call_id`（不要假定 provider 的 ID 总是有或唯一）、明确终态及单调时钟 `duration_ms`；把新字段以可选、向后兼容方式写入 journal，并定义 start 之后取消/异常无 end 的收敛规则。为实际返回的 reasoning 摘要定义稳定片段 ID/边界并持久化（不可将 SSE 的 delta 次数冒充 OpenMinis 块数）；不要记录额外的 provider-private 推理。保持工具返回给模型的内容与执行行为不变。
2. `src/export.rs`：保留 start/result 的 ID、时间、状态、耗时、顺序及必要 turn；兼容旧的按顺序匹配的 journal，不能因新增 ID 破坏旧会话、截断日志或分页。扩展能真实支持的工具类型，不能假定每个 `tool_call` 必有 `tool_result`。
3. `src/control.rs`：`Inner::observe()` 负责将结构化数据投影到实时事件；`history_each_records()` 和 `HistoryIndex`/`history_page()` 投影相同语义到历史及分页；`state_map()` / snapshot 覆盖重连和活动工具。为跨事件/重连的唯一键、终态和缺失字段写明确契约。检查 `src/server.rs` 的 hello、回放窗口、快照一致性及过滤，避免漏/重发。
4. `src/web/app.js`：改用持久化的 `call_id` 和结构化耗时/状态，优先准确数据，仍接受老事件。若未来允许并行，活动工具改成 ID → 行的映射，不能用现有单个 `view.tool` 或按工具名配对。重连及快照合并要以 seq 和 ID 幂等，不能对文本去重。
5. **契约门禁**：不得静默改变旧类型/字段含义或删除字段。若决定在 SSE 加可选字段/事件，须单独评审并获授权，同时修改生产端、消费者、`scripts/sse-contract.snapshot.json` 和契约测试；`scripts/check_boundaries.py` 的静态快照只检查类型/字段集合，不证明运行时语义。不能为了让检查通过盲目执行 `--update`。若不获 SSE 变更授权，须另设计已评审的兼容读取通道（也需检查 endpoint 快照与数据一致性），不能声称已有可靠实时新字段。

### 阶段 3：用量与会话总耗时（需要后端）

1. `src/providers.rs`、`src/agent.rs::account_inner()`：记录每次请求是否**实际报告**各项用量及其值；为请求、用户轮次和相关段设置可连接的稳定 ID，明确定义重试、compaction 和 keepalive。保留现有计费语义，不把占位 0 当作已报告。避免把异步 account 与 reasoning journal 的不同写入时序误当事件时序。
2. `src/export.rs`、`src/control.rs`：把可获得的逐请求用量及终态耗时聚合成可恢复的逐轮摘要，提供历史分页与打开/重连快照；对旧日志逐项尽力恢复并标记不完整，不可因为只找到部分请求而报告完整总数。正常、错误、取消和服务重启要有明确定义及持久化边界。
3. `src/web/app.js` / `app.css`：在对应正文后显示已知输入/输出、缓存率、reasoning token；仅在产品确认总耗时口径与数据可用之后，标题胶囊才显示相应统计；不完整时标记未知/部分而非精确值。新的传输字段同样受上述 SSE/endpoint 契约门禁约束。

## 不可破坏的既有逻辑

- 不修改 prompt、工具定义、模型可见的工具文案或返回内容；UI 展示层不改变模型实际执行的命令、任务和输出。
- 不绕过或擅自更新 `scripts/sse-contract.snapshot.json`、`scripts/endpoints.snapshot.json` 及边界基线；任何经批准的增量变更需明确兼容方案和测试。原有 `seq`、`Last-Event-ID` / `after`、hello、重连回放、快照去重语义保留。
- 不破坏无新字段的历史、旧格式/不完整 journal、历史分页和活动会话加载；不要把 `transcript.json` 当日志替代品。保留工具输出裁剪、资源票据、路径和 Markdown 安全边界。
- 不把界面折叠状态当 busy 状态机：保留 `idle`、stop、steer、排队、`elsewhere`、retry/rollback、transport fallback、busy 修复及未完成工具续接。
- 保留模型 handoff 的 applied/pending/target、recovery-required 及信息隔离；不把目标模型展示成已生效模型，不泄漏 provider-private 内容。
- 保留流式 Markdown 连续性、选中文本保护、滚动跟随/锚点、时间线及键盘访问；清晰区分工具详情与应用其他抽屉功能。

## 验收与验证

按阶段标记范围；不能把阶段 1 的近似展示当成阶段 2/3 的准确数据。

1. **实时多段**：模拟一轮 `reasoning → tool A → text → reasoning → tool B → text`，得到两个按顺序的汇总，正文始终可见，每个工具只出现一次；多 delta 不是多次思考，重试回滚后无幽灵行。补测单工具不成卡仍可见、单思考不泄露、两个块成卡、空白文本不断段、非空白正文断段，以及需常驻的交互提示不被吞入。空回答、只有回答、没有思考、steer、排队、取消、外部修改都能正确收敛。
2. **展开与详情**：鼠标/键盘/触屏可展开、收起和“查看”；description 是标题时仍能看到实际命令/任务及允许的输出；长标题、无输出和被裁剪输出有正确表现。截图中的视觉样式在实际截图确认后对照检查。
3. **历史与恢复**：旧 journal（缺 ID/时间/用量、未知工具、无结果、被截断行）、长历史分页、busy 时打开、加载旧页、hello 替代快照、断线重连、会话快速切换都不崩、不重复、不跨轮并组，当前 DOM/滚动/选区和展开状态按现有语义保留。
4. **失败与耗时**：阶段 1 对已有可信失败红色并有文字，未知不能假标成功；阶段 2 覆盖 Bash 非零、非 Bash 失败、无效参数、异常、取消、未结束。使用可控时钟验证 0 秒、跨分秒、长耗时、顺序、重连、重启、缺字段；单项、工作段经过时间与块耗时之和分别符合上文定义，未知不能显示 `0s`；已知的亚秒正值按约定取整可显示 `0s`。若明确复刻 OpenMinis 的运行/完成两种口径，要单测等待、并行及切换变化；不要把改变口径产生的差异当误差。已完成的同口径值刷新后不应漂移。
5. **用量**（阶段 3）：以假 provider 固定输入，覆盖单/多请求、缓存读/写、缺失字段、分母为零、reasoning 未报告、失败/重试/keepalive；明确上箭头是新输入或总输入，测试缓存读写不会双计，实时、历史和快照逐项一致，不能把 `context_tokens` 充当累计输入。思考 token 存在但正文被 UI 隐藏、provider 确实未返回正文是两个独立案例。
6. **设备/无障碍**：桌面与手机窄屏（如 320、375、760 px）无横向溢出，标题/耗时/查看可见，抽屉不遮住无法关闭的控件；键盘 Enter/Space、焦点、屏幕阅读器名称、失败文字、reduced motion 可用。
7. **检查命令及端到端**：`python3 scripts/check_boundaries.py` 和 `python3 -m unittest discover -s scripts -p 'test_*.py'`；现有 JS 测试及新增针对性测试（例如 `node tests/web_session_lifecycle.js`、`node tests/web_draft_rules.js`）；涉及 Rust 时先跑相关 targeted tests，再 `cargo build --release -j 2`、`cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`cargo test --release -j 2`。测试覆盖 `control.rs` 的历史投影/分页和事件封包、`server.rs` HTTP/SSE 帧及重连快照、provider 用量归一化。记录实际结果，不用静态快照代替行为断言。
8. **真实浏览器复核**：在获授权的隔离测试服务中走一次新会话、历史会话和手机布局，并检查持久化记录与页面一致；是否启动/重启任何现有服务必须另行获批。本次研究不运行或重启服务。

## 本次研究的验证与限制

- 静态追踪了 FreeHand Web、SSE、provider 用量、journal → export → history 链路及相关测试位置；另按用户安全约束只读 OpenMinis 源码文本，未运行其代码或在其目录使用 git。没有启动服务、构建或运行 Rust 测试，也没有实施 UI。
- 当前工作区运行 `python3 scripts/check_boundaries.py` 通过（SSE 35 types / 54 fields）；`python3 -m unittest discover -s scripts -p 'test_*.py'` 通过（7 tests）。这是当前基线，不代表未来修改后的验收通过。

## 阶段 3 实施口径（2026-12-28）

- 一行对应一次 `submit` 用户轮次，落在该轮最终可见内容之后；多个普通对话请求的**实际报告**相加，steer 延续仍归该轮。UI 不使用上下文窗口估值或计费用的缺省零。失败、取消或未知用量的重试使该轮标记 `partial`；各字段只有全部已获报告的请求都提供该字段时才汇总，无法确定的字段省略。压缩、评审、单次辅助请求和 Bash 缓存 keepalive 不归入该行；它们的既有计费行为不变。
- `↑` 是新输入：Anthropic 的原始 `input_tokens`；包含缓存的接口在总输入、缓存读、缓存写均实际报告且减法非负时，按总输入减去读写计算。`↓` 为报告的输出（包含可能报告的 reasoning），`Reasoning` 为 provider 单独报告的计数，正文仍隐藏。缓存率为 `读 / (新输入 + 读 + 写)`，三项均已知、分母大于零且读写至少一项非零时显示，整数向下取整。未报告不假设为零，故某些 provider 的 `↑` 或缓存率可能缺省。
- 标题胶囊耗时采用 **可恢复的已完成用户轮次单调耗时之和**：从该轮用户消息写入起到 submit 的成功、失败或取消收尾完成；包含模型等待、工具、轮内压缩和重试，排除轮次之间的空闲时间，不是墙钟会话年龄，也不是 OpenMinis 截图中 `496s` 的已证实来源。历史旧轮、服务重启中断的未收尾轮或损坏记录无法计时，已有部分累计标为 `partial`；全无记录则省略。会话回滚后按保留的轮次重算。
- `turn_summary` 和 `session_elapsed` 是加到既有 SSE `turn_end` 的可选字段；历史页面在既有条目上附加同一 `turn_summary`，打开及过期重连快照可选携带 `session_elapsed`。不新增事件类型、不删除旧字段。手工扩展 `scripts/sse-contract.snapshot.json` 两个字段；运行时行为另由 HTTP/SSE、分页及浏览器测试覆盖。
