# PHASE1-PLAN — 大 session 恢复优化方案表（第 1 阶段，只出方案）

日期：2026-12-16。基线见 `BASELINE.md`（commit `7b990b1`）。
crui 已选 (a)：**现语义优化约 5 倍 + 降内存**。不改 HTTP 语义、不分页、
完整历史照样一次返回；接口 CLI/HTTP/MCP/ACP 与 `FREEHAND_HOME` 格式（含与
Python 原版互通）保持。

基线：10 万条消息冷启动 p50 **7,968 ms**，warm 重复打开 p50 6,626 ms，
内存峰值 **717 MB**（blitz 上限 512 MB）。理论下限 1.2–1.6 s（估算）。
目标：冷 p50 进入约 1.6 s 量级（约 5 倍），内存峰值压回 512 MB 内留余量。

硬约束：内存峰值/二进制体积增长 ≤10%（本计划以**下降**为目标）；改动模块
行数/依赖增长 ≤10%；全量测试连续 20 次零失败；每项新旧输出比对一致；
收益 <10% 且增复杂度则回退。

数字口径：标「实测」的来自 BASELINE 复刻分段（segments.tsv）或端点隔离；
标「估算」的为推导值，实施时以基准脚本复测为准。注意复刻只覆盖 warm 路径
约 46%，其余约 54%（约 3.6 s）为真实代码额外克隆、自定义写出、socket
写出、allocator/内存压力的估算归因——方案排序优先吃已确认的重复工作，
克隆类收益按区间估算并在实施第 1 项后用真实 profile 复核（见 §5）。

## 1. 数据流逐步五问

恢复路径（BASELINE §5）：进程启动 29 ms → controller 创建
（load_state 解析 transcript 97.6 MB + sha256 + pair_calls 克隆扫描）→
history()（journal 解析第 1 遍配图片 → known_calls 全解析 transcript →
journal 解析第 2 遍 → timeline 变换 → 逐条 history 变换 + 读 25k 个
output 文件）→ 响应 Value 树 → serde_json::to_string 104 MB → socket。

| 步骤 | 能删吗 | 能不做吗（延迟/增量/缓存） | 能少做吗（量/拷贝/序列化/算法） | 能并行/合并 IO 吗 | 架构是瓶颈吗 |
|---|---|---|---|---|---|
| 进程启动 29 ms | 否 | — | 已足够小 | — | 否 |
| load_state 全解析 transcript（346 ms 实测）+ sha256（182 ms） | 打开页面时不需要 items 本体（state/history 都不读它；仅 `items.is_empty()` 判 fresh） | **可延迟到首条消息/首次真正用 items 时**（懒加载）；sha 可随之延迟或后台算 | typed 解析免 root Value + items 克隆 | 与 history 并行（但内存叠加，见 P9） | 否，是时序问题 |
| pair_calls 全克隆扫描（复刻 521 ms 含解析） | 无未配对时整步是空转 | 随懒加载延迟 | **先借用扫描、确认有未配对才重建**，正常路径零克隆 | — | 否 |
| journal 解析第 1 遍（757 ms，只配图片） | **能删**：与第 2 遍合并，一次解析两处用 | 无图片 session 连配对扫描都可跳（stored_images 为空时） | — | 合并即是 | 否 |
| py_splitlines 逐字拷贝 66 MB×2（383 ms/遍） | 拷贝能删：普通 `\n` 行零拷贝切片借用解析 | — | 含特殊行分隔符（\r、\x0b、\x85、\u2028 等 Python splitlines 语义）才走慢路径逐字处理，保语义 | — | 否 |
| known_calls 全解析 transcript（392 ms） | 现代 session（无截断标记）**整步能删** | **懒触发**：先扫 journal，发现 assistant 文本恰 4000 字或 args 解析失败才建索引 | 建时借用解析、免 items 克隆、免 args 重序列化全量（只对命中的截断项） | — | 否 |
| journal 解析第 2 遍（757 ms） | 否，history 的数据源 | warm 重复打开可缓存结果（P8，冷不受益） | 零拷贝行 + 只解析需要的字段（RawValue 延迟大文本） | 与 load_state 并行（P9） | serde_json Value 全量物化是主成本之一，换解析器见 P10 |
| timeline/history 逐条变换克隆 | 否 | — | **所有权移动代替 clone**：ev 字段 move 进 entry、entry move 进 history、bash_output 传引用不克隆整条 e；pictures 按 ts 线性 find 改 HashMap（图片多时现为 O(n²)，fixture 无图片未测，估算） | — | 否 |
| bash_output 读 25k 文件（339 ms） | 输出文本 history 必须带（现语义） | — | 只需 clip 后 20k 字符：字节扫描计数 + 头尾有界读，免全量 lossy String + Vec\<char\> | **线程池并行读**（std 线程，无新依赖） | 否 |
| clip() collect Vec\<char\> | 拷贝能删 | — | char_indices 定位头尾，零分配（未超限时借用返回需改签名为 Cow） | — | 否 |
| 响应 Value 树 + to_string 104 MB（序列化增量 516 ms） | 中间 Value 树能删 | — | **流式写出**：history 条目边变换边 serde_json::to_writer 到预分配缓冲/socket，不建根 Value、不建 104 MB String 再拷贝 | 变换与写出流水线 | 否 |
| socket 写出 104 MB | 否（现语义） | — | 增大写缓冲、避免小块 write | — | 否 |
| items/history 全程驻留内存（峰值 717 MB） | — | items 懒加载（P6）；history 流式写出后不驻留（P4） | 消克隆降瞬态峰值（P3/P5） | 并行会抬峰值，慎用 | Value 树表示约 2–3 倍文本体积（估算），换紧凑表示是大改（P11，本轮不做） |

## 2. 候选方案表（按 收益 ÷ 改动规模 排序）

规模：S ≤ 半天、M 1–2 天、L > 2 天（估算）。收益以冷 p50 7,968 ms 为分母。

| # | 方案 | 预计收益 | 规模/文件 | 风险 | 硬约束影响 |
|---|---|---|---|---|---|
| P1 | **journal 单遍解析 + 零拷贝行切分**：history 图片配对与 timeline 共用一次 journal 解析结果；`journal()` 改为对原文本按行借用切片逐行 `serde_json::from_str`，仅当行内含 Python splitlines 特殊分隔符时回退旧逐字路径（语义不变） | 省一整遍 757 ms + 剩余一遍拷贝 383 ms ≈ **−1,140 ms（−14%）实测依据**；内存省 66 MB 文本 + 175k String 瞬态 | S–M；export.rs、control.rs | splitlines 语义边角（\r\n、\x0b\x0c\x85\u2028\u2029、尾行无换行、空行跳过方式）必须逐项对齐旧实现 | 无新依赖；行数约持平；格式不变 |
| P2 | **known_calls 懒触发**：timeline 先扫 journal 事件，出现截断标记（assistant 文本恰 4000 字符，或 tool_call args 解析失败）才调 known_calls；建索引时借用解析 transcript、免 items 克隆 | 现代 session **−392 ms（−5%）实测依据**；旧格式 session 仍付但少一次 97.6 MB 克隆（估算） | S；export.rs | 截断判定漏检会改变旧 session 的恢复文本——判定条件必须与现消费点（assistant cut、args() 回退）严格同源 | 无新依赖；格式不变 |
| P3 | **变换链所有权移动消克隆**：timeline_raw 消费 ev（字段 move 而非 clone，tool_result 不整 ev 克隆）、history 消费 timeline entry（move）、bash_output 改传 result/args 引用（现 `e.clone()` 整条克隆 25k 次）、args() 命中 known 时才克隆、pictures 改 HashMap 索引 | 差额 54% 中的克隆部分，**估算 −800~1,500 ms（−10~19%）**；内存峰值估算 −100~200 MB | M；export.rs、control.rs | 字段缺失/类型异常时的默认值语义易在 move 改造中漂移；需逐字段对照 | 无新依赖；行数可能略降 |
| P4 | **响应流式序列化**：GET session 不再建根 Value + 104 MB String；history 边变换边 `to_writer` 到预分配 `Vec<u8>`（或直接 socket，保留 Content-Length 则先写缓冲），state/ticket 等小字段照旧拼装 | 序列化增量 516 ms 中省中间树构建与整串拷贝，**估算 −200~400 ms**；内存 **−104 MB String 及根 Value 树** | M；server.rs、control.rs（history 改写出式接口或迭代器） | 响应字节必须与现输出逐字节一致（键序、转义、数字格式）；错误中途发生时的响应完整性（先缓冲后发可保） | 无新依赖；HTTP 语义不变 |
| P5 | **pair_calls 零克隆快路径 + load_state 借用解析**：4 个 provider 的 pair_calls 先借用扫描确认存在未配对 call 才重建 Vec；load_state 用 typed 结构直接解析 items、免 root Value 与 `.cloned()`；sha256 与解析同读一遍字节（已是）或延迟到首次 sync/save 校验 | 冷路径克隆扫描复刻 521 ms（含解析）中克隆部分 + 解析克隆，**估算 −300~600 ms**；内存瞬态估算 −150~250 MB（items 副本） | M；agent.rs、providers.rs | pair_calls 四种 provider 语义各异，快路径判定必须与重建逻辑同源；sha 延迟影响外部编辑检测时序 | 无新依赖；格式不变 |
| P6 | **transcript 懒加载**：controller 创建只读 meta/config，不解析 transcript；items 在首条消息、compact、sync 等真正需要时才 load_state+repair。fresh 判定改用 meta/transcript 文件存在性与大小（或 meta 计数） | 冷路径 load_state+sha+pair 约 1.3 s（冷−warm 差实测）中大部分移出主指标，**估算 −800~1,200 ms**；内存 **−200~300 MB**（items Value 树不驻留） | M–L；agent.rs、control.rs、server.rs | **本表最大风险**：repair 的 journal 副作用（tool_result_repair 记录、notes）时序后移；外部进程 sync/编辑检测、state 里的 context 估算、suggestions 等隐含 items 依赖需逐一盘点；CLI/TUI/MCP 路径不受影响但共用 Agent::start 需分流 | 无新依赖；格式不变；行数 +状态机，须控制在 +10% 内 |
| P7 | **bash_output 有界读 + 并行预读 + clip 零分配**：clip 改 char_indices 定位；bash_output 字节扫描计数字符数、只物化头尾各 10k 字符；25k 文件用 std 线程池（4–8 线程）并行读、按序拼装 | 读文件 339 ms → 估算 80–150 ms，clip 省估算 50–150 ms，合计 **估算 −250~400 ms** | S–M；export.rs、control.rs | clip 省略计数（总字符数）必须与现实现一致；非 UTF-8 输出的 lossy 语义；线程池在 1.5 CPU 配额下收益打折、文件描述符上限 | 无新依赖（std 线程）；格式不变 |
| P8 | **history 结果缓存（仅 warm）**：以 journal 长度+mtime、transcript sha、images 目录指纹为键，缓存已序列化 history 字节；失效条件全覆盖才启用 | 冷主指标 **0**；warm 6,626 ms → 估算 300–600 ms（只剩传输+客户端解析） | M；control.rs、server.rs | 一致性风险最高（rewind、外部编辑、图片增删、output 文件被改）；常驻 +104 MB 与降内存目标冲突，需设上限/大 session 禁用 | 内存约束受压；建议 P1–P7 后再议 |
| P9 | **冷路径并行**：controller 创建与 history 计算 `thread::scope` 并行（读不同文件） | 重叠约 min(冷增量 1.3 s, history) 的一部分，**估算 −500~1,000 ms**，但 1.5 CPU 配额下实际打折 | M；server.rs、control.rs | 内存峰值叠加上升，与 512 MB 目标直接冲突；P6 落地后冷增量大半消失，本项收益随之消失——**与 P6 二选一，优先 P6** | 内存约束受压 |
| P10 | **换更快 JSON 解析/分配器**：simd-json 或 RawValue 延迟解析大文本字段；或 mimalloc 换 musl malloc | journal 解析 374 ms（零拷贝后）→ 估算 150–250 ms；分配器对差额部分估算未知 | M；export.rs、Cargo.toml | 新依赖：体积增长、二进制 +、行数/依赖约束（≤+10% 依赖数需核当前依赖总数）；simd-json 需可变缓冲、语义边角（重复键、数字精度） | 依赖 +1、体积 +（估算 100–500 KB）；**先实测再决定，不预设采纳** |
| P11 | **紧凑数据表示**（items/history 改自定义 struct 或 RawValue 驻留） | 内存与克隆成本结构性下降，估算大 | L；全仓 | 与 Python 互通格式、provider 四格式、compaction/edit 全链路回归面过大 | 本轮不做，仅记录为架构选项 |

注：P1 与 P2、P3 有重叠（同在 history 路径），组合收益不可简单相加，
见 §4 的组合预测口径。P6 与 P5 部分重叠（懒加载后 pair/load 移出冷路径，
P5 收益转为首条消息时延与内存瞬态，仍值得做但排序可后移）。

## 3. 内存峰值构成与压回 512 MB 的手段

现峰值 717 MB（实测 VmHWM）。构成估算（Value 树约 2–3 倍文本体积，
各瞬态不完全同时存在，allocator 保留已释放块使峰值只升不降）：

| 驻留/瞬态 | 估算量级 | 对应方案 |
|---|---|---|
| items Value 树（97.6 MB 文本） | 200–300 MB | P6 懒加载移出；P5 消克隆副本 |
| journal Vec\<Value\>（66 MB、175k 行）× 解析瞬态 | 150–200 MB | P1 单遍+零拷贝行；P3 边变换边释放 ev |
| timeline entries（125k 条） | 100–150 MB | P3 move 进 history 后即释放；P4 流式后不驻留 |
| history entries（125k 条） | 120–180 MB | P4 流式写出不驻留 |
| 响应根 Value + 104 MB String | 150–220 MB | P4 删除 |
| raw 文本缓冲（transcript/journal/outputs） | 60–170 MB 瞬态 | P1/P2/P7 减少同时持有 |

压回路径：P4（−150~220）+ P6（−200~300）+ P1/P3（−100~200）任两项
落地，估算峰值落入 **300–450 MB** 区间；三项全落地估算 250–400 MB。
仅 P1+P3+P4（不做 P6）估算 400–550 MB，**可能仍压不进 512**——
这是 P6 虽风险最高仍列入主线的原因。实施时每项后实测 VmHWM 校准。

## 4. 组合预测（全部主线采纳：P1+P2+P3+P4+P5+P6+P7）

逐项收益去重后估算（冷 p50）：

```
基线                                    7,968 ms
P1 journal 单遍+零拷贝                  −1,140（实测依据）
P2 known_calls 懒触发                     −392（实测依据）
P3 消克隆                        −800~1,500（估算）
P4 流式序列化                      −200~400（估算）
P6 transcript 懒加载               −800~1,200（估算，与 P5 重叠已扣）
P7 outputs 并行+clip               −250~400（估算）
P5 pair/load 借用（冷路径残余）      −100~300（估算）
------------------------------------------------
预测冷 p50                        约 2,100~4,400 ms（估算）
```

即约 **1.8–3.8 倍**（估算），**达不到 5 倍（1.6 s）**——差额 54% 中若
克隆/allocator 占比高于估算、或 P10 解析器/分配器实测收益大，才可能
逼近 2 s 内。诚实口径：现语义下 104 MB 响应序列化+传输+客户端解析与
journal 一遍解析的下限约 1.2–1.6 s（BASELINE §7），本方案组合预测
中值约 3 s，距下限仍有约 2 倍，剩余项主要是：history 变换本身的
逐条 Value 构建（P11 紧凑表示才能结构性解决）、serde_json 解析速率
（P10）、socket/客户端。是否追加 P8（warm 场景）、P10，待 P1–P3 落地
复测差额构成后再定（闸门在实施阶段每 3 项汇报时）。

内存预测：峰值 717 MB → **250–450 MB（估算）**，压回 512 MB 内有
较大把握，前提是 P4+P6 至少一项、最好两项落地。

warm 预测：P1–P4+P7 后 warm 约 6,626 −（1,140+392+800~1,500+200~400
+250~400）≈ **2,800–4,100 ms（估算）**；加 P8 缓存可到 300–600 ms（估算）。

## 5. 实施顺序与验证方法

顺序（一次一项、单独提交、提交说明带前后数据；每 3 项汇报）：

1. **P1** journal 单遍+零拷贝 → 复测主指标与 VmHWM；顺带给真实路径加
   分段计时（环境变量开关的临时插桩或 bench 复刻更新），把差额 54%
   拆实，校准 P3 估算。
2. **P2** known_calls 懒触发。
3. **P3** 消克隆。→ 第一次汇报（3 项），复核组合预测。
4. **P4** 流式序列化。
5. **P7** outputs 并行+clip。
6. **P5** pair/load 借用。→ 第二次汇报。
7. **P6** transcript 懒加载（风险最高，最后做；若此前内存已实测
   <450 MB 且 crui 接受冷 p50，可降级为可选）。
8. 视复测决定 P8/P10；P9 仅当 P6 不做时考虑；P11 本轮不做。

每项验证（硬约束 3：新旧同输入比对）：

- **黄金比对**：用 bench fixture（25k 轮）+ 至少三个边角 fixture
  （旧格式截断 session、带图片+rewind 的 session、未配对 tool call 的
  session），改动前后各跑 `GET /api/sessions/<sid>`，响应字节
  sha256 必须一致（asset_ticket 等易变字段先剔除或固定）；export
  md/html、/context 同样比对（共用 journal/timeline 路径）。
- **splitlines 专项**（P1）：构造含 \r\n、\x0b、\x0c、\x85、\u2028、
  空行、尾行无换行的 journal，新旧 journal() 输出逐条相等。
- **截断专项**（P2）：assistant 恰 4000 字、args 截断 3000 字的旧
  fixture，history 与改动前逐字节一致；现代 fixture 确认 known_calls
  未被调用（计数插桩或文件访问观测）。
- **懒加载专项**（P6）：打开→发消息→compact→外部改 transcript 后
  sync→rewind 全流程与改动前行为一致；repair 副作用（journal 记录、
  notes）内容一致、时序差异单独列明经 crui 确认。
- **基准复测**：每项后 `bench_restore.py --runs 20` 报 p50/p99 与
  VmHWM；收益 <10% 且增复杂度则回退该项（任务书第 2 阶段规则，
  单项收益以相对当时 p50 计）。
- **全量测试**：每项后 cargo test 全过；收尾阶段连续 20 次零失败；
  clippy -D warnings + fmt；二进制体积与改动模块行数/依赖数对照
  基线记录（≤+10%）。

## 6. 最大风险项

1. **P6 transcript 懒加载的行为时序**：repair 副作用、外部编辑/sync
   检测、state context 估算的隐含依赖盘点不全，会造成「打开正常、
   发消息才爆」的隐性回归。缓解：排最后、专项全流程比对、时序差异
   先报 crui。
2. **组合收益达不到 5 倍**：预测 1.8–3.8 倍（估算），差额 54% 构成
   未拆实是主要不确定性。缓解：P1 后先拆差额再继续，必要时追加
   P10 或回报 crui 调整目标，不自行放宽约束。
3. **P1 splitlines 语义边角**：Python splitlines 分隔符集合与 Rust
   lines() 不同，漏一种就可能改变旧 journal 的解析结果。缓解：
   特殊字符检测走慢路径回退 + 专项 fixture 逐条比对。
