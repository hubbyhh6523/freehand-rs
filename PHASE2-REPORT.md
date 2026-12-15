# PHASE2-REPORT — 大 session 恢复优化第 2 阶段报告

日期：2026-12-16。基线 commit `7b990b1`，HEAD `85e41f7`（P6）。
基线与方案见 `BASELINE.md`、`PHASE1-PLAN.md`；crui 选定口径为现语义优化
（完整历史一次返回、不分页、不改 HTTP/CLI/MCP/ACP 接口与 `FREEHAND_HOME`
格式），目标冷 p50 约 5 倍、内存峰值压回 blitz 512 MB 上限内。

## 1. 结论

同条件交错 A/B 实测（§2 口径，冷/warm 各 20 次）：

| 指标 | 基线 `7b990b1` | HEAD `85e41f7` | 变化 |
|---|---|---|---|
| **冷启动→历史完整返回 p50** | **8,385.4 ms** | **3,092.9 ms** | **2.71 倍，−63.1%** |
| 冷 p99（n=20，p99 公式取最大值） | 14,012.2 ms | 4,101.7 ms | 离群各一次，见 §2 |
| 其中进程启动→/api/ping p50 | 34.0 ms | 28.7 ms | — |
| 其中首次 GET p50 | 8,337.2 ms | 3,060.5 ms | 2.72 倍 |
| warm 重复 GET p50 | 6,604.0 ms | 2,759.7 ms | 2.39 倍，−58.2% |
| warm p99（=最大值） | 10,633.8 ms | 2,940.1 ms | 基线一次 10.6 s 离群 |
| VmHWM 冷峰值（20 次最大值） | 716,628 kB | 353,352 kB | −50.7% |
| VmHWM warm 峰值 | 716,988 kB | 353,648 kB | −50.7% |
| musl 二进制体积 | 16,594,160 B | 16,631,040 B | +36,880 B（+0.22%） |
| GET session 响应 | 104,431,342 B | 104,431,342 B | 字节数与归一化 sha256 相同（§5） |

- **速度：2.71 倍，未达 5 倍目标**（差距拆解 §4）。结果落在第 1 阶段
  预测区间 1.8–3.8 倍内。
- **内存：717 → 345 MB 量级，压回 512 MB 上限内且留约 1/3 余量**
  （单位口径见 §3 注）。这是本阶段最确定的收益：此规模 session 在
  blitz 上打开不再预期 OOM。
- 输出逐字节不变（黄金四哈希 §5）；全量测试 476+1 通过，clippy/fmt
  干净（§6）。连续 20 次零失败是第 3 阶段验收，本轮未跑。

## 2. 测量口径与机器漂移

- Fixture：`bench/data/home`，25,000 轮 / 100,000 transcript items，
  journal 175,000 行 / 66 MB，outputs 25,000 个文件，响应
  104,431,342 B / history 125,000 条（BASELINE §3）。文件为 page cache
  热数据；冷磁盘未测。浏览器端 JSON.parse + DOM 渲染不在指标内。
- 机器速度漂移大：BASELINE 时基线冷 p50 7,968 ms / warm 6,626 ms；
  P1/P2 测量时机器约慢 1.64 倍（基线复测冷 13,102 ms）；P4 时又快回
  约 1.6 倍。因此**跨批次绝对值不可直接比**，每项收益以当时同条件
  对照为准（P1/P2 为慢机上前后复测，P4 起为新旧二进制交错 A/B），
  组合倍数以本报告最终交错 A/B 为准。
- 最终 A/B 方法：`git worktree` 检出 `7b990b1`，用主仓
  `toolchain/bin/musl-gcc` 构建 musl release 基线二进制，体积
  16,594,160 B 与 BASELINE 记录逐字节一致；HEAD 二进制
  `target/x86_64-unknown-linux-musl/release/freehand` 体积
  16,631,040 B 与 P6 commit 记录一致，确认为 HEAD 构建。
  冷：两二进制交替各启动 20 次，每对轮换先后；warm：两进程同时驻留
  （不同端口），各预热一次后交替 GET 各 20 次，每对轮换先后。
  交错 + 轮换先后抵消漂移与顺序效应。p50 为中位数；p99 沿用
  `bench_restore.py` 公式（n=20 时下标 19，即最大值），故 p99 只
  反映离群：基线冷一次 14.0 s、warm 一次 10.6 s，HEAD 冷一次
  4.1 s，与共享 CPU 配额抖动一致（BASELINE 亦有同类离群）。
- 本轮基线冷 p50 8,385 ms 比 BASELINE 原始 7,968 ms 慢约 5%，warm
  6,604 ms 与原始 6,626 ms 基本相同——机器大体回到基线速度。若拿
  HEAD 冷 3,093 ms 直接除原始基线 7,968 ms 得 2.58 倍，但正确口径
  是同条件 A/B 的 **2.71 倍**。

## 3. 逐项结果与采纳/回退

顺序为实际实施顺序 P1→P2→P3→P4→P7→P5→P6。p50 为各 commit 记录的
当时对照值（口径见 §2，绝对值跨批次不可比）；VmHWM 为各 commit 记录值。

| 项 | 内容 | 冷 p50 前→后 | warm p50 前→后 | VmHWM 前→后 | 二进制 | 结论 |
|---|---|---|---|---|---|---|
| P1 `51004a3` | journal 单遍解析 + 零拷贝行 | 13,102→10,383（−20.7%，慢机复测） | 10,903→8,100（−25.7%） | 717→717 | 不变 | 采纳 |
| P2 `233637b` | known_calls 懒触发（现代 journal 不解析 transcript 建索引） | 10,383→8,096（−22.0%） | 8,100→5,383（−33.5%） | 717→680 | 不变 | 采纳 |
| P3（回退，测试 `130d76e`） | 变换链所有权移动消克隆 | 8,096→7,957（−1.7%） | 5,383→5,097（−5.3%；交错 A/B −6.0%） | 680→684 | 不变 | **回退** |
| P4 `3a6a0f9` | 响应流式序列化（不建根 Value + 104 MB String） | 4,977→4,524（−9%，A/B×10） | 3,384→2,966（−12%，A/B×10） | 680→545 | +4,096 B | 采纳 |
| P7 `8b8971f` | bash_output 有界读 + clip 零拷贝 | 4,625→4,441（−4%，A/B×10） | 3,097→2,857（−8%，A/B×10） | 545→545 | +8,192 B | 采纳（并行预读回退） |
| P5 `3dca212` | pair_calls 零克隆快路径 + load_state typed 解析 | 4,480→3,644（−19%，A/B×10） | 2,877→2,742（−4.7%，A/B×10） | 545→557 | +8,192 B | 采纳 |
| P6 `85e41f7` | transcript 懒加载（web 打开不物化 items） | 3,740→3,165（−15%，A/B×20） | 2,634→2,727（+3.5%，漂移，warm 路径未改） | 544→345 | +16,400 B | 采纳 |

采纳/回退原因：

- **P1**：删掉一整遍 journal 解析（原第 1 遍只为图片配对）与
  py_splitlines 逐字拷贝；含 Python splitlines 特殊分隔符的行回退旧
  路径保语义。known_calls 仍在 journal 解析前加载，避免瞬态叠加
  （否则峰值曾升到 986 MB）。
- **P2**：现代 session 整步删除 known_calls 的 transcript 全解析；
  懒触发条件与消费点同源（assistant 恰 4000 字、args 解析失败）。
  warm 收益（−33.5%）大于复刻估算，疑为 25k 条索引常驻对后续变换
  的 allocator 税一并消失。
- **P3 回退**：收益 <10% 闸门且增复杂度；P1/P2 后计划估算的
  800–1,500 ms 克隆成本大半不存在，峰值由响应树+history+items
  决定、RSS 也不降。非正确性回退（黄金哈希不变、测试全过）；其
  字段默认值测试保留为 `130d76e`。
- **P4**：p50 收益约一成，但 VmHWM 680→545 是压回 512 的关键一
  步；同键序同序列化器，响应字节不变。
- **P7**：p50 收益在 10% 闸门下，保留理由是最坏情况内存从无界
  （整 output 文件 + Vec\<char\>）降为有界头尾，fixture 峰值不回
  归。并行预读实测更慢（warm 2,926 vs 2,810 ms 交错）且抬峰值
  545→567，已回退，只留有界顺序读。
- **P5**：冷 −19%；VmHWM 545→557（+2%，allocator 布局；瞬态克隆
  消失但保留峰值不变）。transcript sha 保持同步，外部编辑检测
  不盲。
- **P6**：冷 −15%、VmHWM 544→345，内存目标靠它落定；时序差异
  清单见 §7。仅 web 路径懒加载，ACP/CLI/TUI/MCP 保持急切打开。

注（内存单位）：历史记录混用 MB 口径——BASELINE 的 717 MB 为
716,716 kB 按 kB/1000，P6 的 345 MB 为 353,352 kB 按 MiB。本报告
最终 A/B 给精确 kB：716,628 → 353,352 kB，即 700 → 345 MiB，
−50.7%，距 512 MiB 上限余 167 MiB（约 33% 余量）。逐项表 VmHWM
沿用各 commit 记录值，只看趋势。

硬约束核对：二进制 +0.22%（≤10%）；内存峰值 −50.7%（目标下降）；
改动模块行数 vs 基线 agent +10.0%、export +9.7%、control +8.4%、
server +7.3%、session +4.7%、providers +1.3%（均 ≤10%，agent 贴
上限）；依赖零新增（`Cargo.toml`/`Cargo.lock` 与基线无 diff）；
接口与文件格式不变（§5 黄金哈希 + 全量测试）。

## 4. 与 5 倍目标的差距与剩余构成

- 5 倍目标按 A/B 基线计为冷 p50 ≤1,677 ms（8,385/5）；HEAD
  3,093 ms 是目标的 1.84 倍，还需再降 45.8%（约 −1,416 ms）。
  第 1 阶段已预测组合 1.8–3.8 倍、达不到 5 倍，实测 2.71 倍与
  预测一致；差额 54% 未拆实是当时主要不确定性，P3 回退证明其中
  克隆占比远低于估算。
- 现语义理论下限（BASELINE §7，估算）：读必要字节约 200 ms +
  journal 一遍解析约 300 ms（更快解析器）+ 序列化 104 MB 约
  516 ms + 传输/客户端解析 ≥200 ms，合计约 1.2–1.6 s，即上限
  约 5–7 倍。HEAD 冷 3.09 s 距下限仍有约 1.5–1.9 s。
- 剩余构成（估算，未逐项 profile 拆实；warm p50 2,760 ms 为
  history+序列化+传输主体，冷−warm 差约 333 ms 为启动 29 ms +
  懒加载的 transcript 计数/哈希扫描 + controller/state）：
  - history/timeline 逐条 Value 构建：125k 条 entry Map 的逐字段
    构建、args 二次解析、自定义写出，是最大残余（估算约
    0.9–1.3 s）。结构性解法是紧凑表示（P11，本轮不做）或分页
    改语义（已排除）。
  - journal 一遍解析：66 MB / 175k 行 serde_json Value 全量物化，
    零拷贝行后复刻实测 374 ms（基线机速）；换解析器/RawValue
    延迟大文本（P10）估算可压到 150–250 ms。
  - 序列化 104 MB：流式写出仍须逐字节写 104 MB，估算
    350–500 ms。
  - 读 outputs：25k 次 open/read 的 syscall 成本仍在（复刻实测
    339 ms；有界读省的是物化不是 syscall），估算 250–350 ms。
  - socket 传输 + 客户端读取 104 MB：估算 200–400 ms；浏览器
    JSON.parse + DOM 渲染在指标外，真实可交互还要再加。
  - 其余：journal 文本读取、images 目录扫描、state/info、
    musl malloc 分配压力、共享 CPU 配额争抢。
- 后续杠杆（均未做，待 crui 定）：P8 history 结果缓存（仅 warm，
  估算 warm→300–600 ms，但常驻 +104 MB 与降内存冲突、失效条件
  风险最高）；P10 换 JSON 解析/分配器（新依赖，须先实测）；
  P11 紧凑表示或分页语义（大改/改语义）。

## 5. 黄金输出一致性

`bench/golden.py` 对 HEAD 复核，并同跑基线二进制对照；
`bench/data/golden-before.json` 为优化前记录：

| 端点 | 字节 | sha256（归一化后） | 与 golden-before |
|---|---|---|---|
| session | 104,431,342 | `929d158f43ace0ed06326eacff885f3bf30ce9f2c1c45d04318e5ad285ffb3d5` | 一致 |
| export_md | 84,301,275 | `9076ece2eb4ff17c8938857dc8b8b4e6e89169aa8100c72ed3139c75b9ee9dc1` | 一致 |
| export_html | 94,521,903 | `43fbbeeedc55cedfdd43dc9e6f730346b09d0b2e2229a71954416d4241793eb4` | 归一化后一致（见注） |
| context | 20,389,152 | `ddd0edbda0e488ef79161e5a3acb0c5dd402ccfccb2f6f57e7a5f50aee7fbfbe` | 一致 |

注：归一化指剔除易变 `asset_ticket`，且 export_html 页脚含分钟级
导出时间戳、由 `bench/golden.py` 归一化（P1 时加入）。
`golden-before.json` 的 export_html 哈希 `161d48ba…` 是归一化加入
前的原始值，故与归一化值不同；HEAD 与基线二进制同跑 golden.py
四哈希逐一相同、字节数相同，证明输出未变。最终 A/B 中两二进制
session 响应归一化哈希同为 `929d158f…`，与上表一致。

## 6. 测试与静态检查

- `cargo test --offline` 全量一遍：**476 单测 + 1 PTY 集成全过**，
  0 失败（基线 461+1 量级，逐项新增测试见各 commit）。
- `cargo clippy --all-targets --offline -- -D warnings` 干净；
  `cargo fmt --check` 干净。
- **连续 20 次全量零失败未跑**——按计划属第 3 阶段验收，本轮只
  跑一遍确认。

## 7. P6 时序差异清单（内容不变，时点后移）

web 打开时只读 meta/config/prompt 并计数+哈希 transcript（items 以
IgnoredAny 跳过），items 在首次真正使用时物化（首条消息、compact、
rewind/branch/context、shell share、switch_api、save、interrupt）。
与急切打开相比：

- tool_result_repair 的 journal 记录、repair note 与修复后
  transcript 落到首次使用时而非打开时；在此之前 state items 与
  history 显示未修复计数。
- 首次使用前排队的 notes（undo/rewind）排在 repair note 之前。
- 首次使用前手工编辑 transcript：失去打开时对被替换 items 的
  repair 与 transcript_edit 的 token 估算（旧 items 从未加载，
  context_est 改为清空）；会物化的读路径（context/rewind/branch）
  看到编辑后内容，急切打开则保留旧副本。
- 首次使用前 transcript 被手工删除/损坏：回退 last_good。
- 另一 Freehand 进程改动时走 sync 路径，sync 本身保持延迟
  （只更新 meta 与计数）。
- count、fresh 判定、state items 与急切打开逐一相同（同 typed
  解析）；ACP/CLI/TUI/MCP 路径不受影响。

## 8. 遗留项

- **`session::info` 的 `first_user_text` 全解析**：title 为空时，
  `info()` 经 `transcript_items()` 把整个 transcript.json 全量
  解析成 Value 并克隆 items 数组，只为取第一条 user 文本。fixture
  有 title，bench 路径未触发；真实无标题大 session 在列表/state/
  打开时仍可能付一次 transcript 全解析 + 瞬态内存，部分抵消 P6。
  修法方向是流式/typed 早停扫描（只读到首条 user），本轮未做。
- **P8（history 缓存）未做**：仅 warm 受益，常驻 +104 MB、失效
  条件风险最高，待 crui 定是否追加。
- **P10（换 JSON 解析/分配器）未做**：新依赖与体积增长，须先
  实测收益再决定，不预设采纳。
- P9 冷路径并行已被 P6 取代（二选一，选 P6）；P11 紧凑表示
  本轮不做。
- 连续 20 次全量测试零失败待第 3 阶段；blitz 实机（512 MB 上限、
  真实网络/浏览器渲染）未验，本报告内存结论为本机 VmHWM 对照
  上限的推断。

## 9. Commit 列表

| commit | 内容 |
|---|---|
| `51f80be` | docs: baseline and phase-1 plan（BASELINE.md + PHASE1-PLAN.md） |
| `51004a3` | P1 journal 单遍零拷贝解析 |
| `233637b` | P2 known_calls 懒触发 |
| `130d76e` | P3 回退后保留的字段默认值测试 |
| `3a6a0f9` | P4 响应流式序列化 |
| `8b8971f` | P7 bash_output 有界读 + clip 零拷贝 |
| `3dca212` | P5 pair_calls 零克隆 + load_state typed 解析 |
| `85e41f7` | P6 transcript 懒加载 |

## 10. 复现

```
# 基线二进制（worktree + 主仓 toolchain）
git worktree add --detach /tmp/freehand-baseline-wt 7b990b1
cd /tmp/freehand-baseline-wt
PATH=$HOME/.cargo/bin:$PATH \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=$HOME/workspace/freehand-rs/toolchain/bin/musl-gcc \
CC_x86_64_unknown_linux_musl=$HOME/workspace/freehand-rs/toolchain/bin/musl-gcc \
cargo build --release --offline --target x86_64-unknown-linux-musl

# 单二进制基准 / 黄金哈希（交错 A/B 为临时脚本，口径见 §2）
python3 bench/bench_restore.py \
  --binary target/x86_64-unknown-linux-musl/release/freehand \
  --home bench/data/home --runs 20
python3 bench/golden.py \
  target/x86_64-unknown-linux-musl/release/freehand bench/data/home
```
