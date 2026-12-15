# BASELINE — 大 session 恢复速度（第 0 阶段，只测量）

日期：2026-12-15。仓库：`~/workspace/freehand-rs`，commit `7b990b1`（未改 src，未 commit）。
二进制：`target/x86_64-unknown-linux-musl/release/freehand`，16,594,160 B（与 blitz 部署同款 musl 静态）。

## 1. 目标与口径

- 能力：大 session 恢复速度。
- 主指标：10 万条消息的 session 从启动到可交互耗时，p50，毫秒。
  「消息」= `transcript.json` 的一条 item；每轮 4 条（user / function_call /
  function_call_output / assistant），25,000 轮 = 100,000 条。
  「可交互」= web 进程启动 → `GET /api/sessions/<sid>` 返回完整
  state+history 最后一字节（浏览器拿到数据、能渲染并可发消息的前提）。
  主指标取冷启动全程（a）；进程已运行的重复打开（b）作参考。
  注：浏览器端 JSON.parse + DOM 渲染 12.5 万条不在本指标内（见 §6）。
- 不在范围：provider 网络延迟。
- 硬约束（后续阶段）：内存峰值/二进制体积增长 ≤10%；改动模块行数/依赖增长 ≤10%；
  全量测试连续 20 次零失败（第 2 阶段记录，本阶段未跑）；CLI/HTTP/MCP/ACP 接口与
  `FREEHAND_HOME` 文件格式（含与 Python 原版互通）保持。

## 2. 机器配置

- 本机 VM：AMD EPYC 9D25，4 vCPU（共享配额约 1.5 CPU），8 GB RAM，
  Linux 7.0.0-56-generic x86_64，workspace 在 /dev/mapper/rv（150G）。
- blitz 容器（部署目标）为 512 MB 内存上限 / set-aside 128 MB；本机测量不代表
  blitz 绝对值，但内存峰值结论可直接对照（见 §4）。
- 文件均为 page cache 热数据（生成后连续跑）；冷磁盘未测（无 drop_caches 权限）。
- perf 未安装；strace attach/launch 均被 ptrace 策略拒绝（Operation not permitted）。
  分段耗时用等价复刻程序 `bench/segments`（同 serde_json preserve_order、
  同 fixture、同数据量）实测，标注为复刻实测；与真实路径的差额单列。

## 3. Fixture（真实形态，确定性生成）

生成脚本 `bench/gen_session.py`（seed 20261215），布局与格式按
`src/session.rs::create`、`src/agent.rs`（journal/save_transcript/out_path）复刻：
session.json / config.json / prompt.md / transcript.json（indent=1）/
messages.json / log/journal.jsonl / log/outputs/tNNN_c1.txt /
.state/meta.json（含 transcript_sha）/ .state/transcript.last_good.json。

每轮 journal 7 行：user、reasoning、tool_call、tool_result、assistant、
model_call、turn_end。文本长度分布：user 60–420 字、reasoning 120–600、
assistant 200–1600、bash 输出 4–22 行；中英混排。

| 文件 | 大小 |
|---|---|
| transcript.json（100,000 items） | 97,592,262 B |
| log/journal.jsonl（175,000 行） | 66,062,482 B |
| log/outputs/（25,000 个文件） | 约 50 MB（log/ 合计 116 MB） |
| session 总计 | 约 316 MB |
| GET /api/sessions/bench100k 响应 | 104,431,342 B，history 125,000 条 |

## 4. 基线结果（20 次，`bench/bench_restore.py`，原始数据 bench/data/bench20.json）

| 指标 | p50 | p99 | min | max |
|---|---|---|---|---|
| **主指标：冷启动→历史完整返回** | **7,968 ms** | 13,691 ms | 7,775 ms | 13,691 ms |
| 其中进程启动→/api/ping 200 | 29 ms | 65 ms | 9 ms | 65 ms |
| 其中首次 GET（建 controller+history+序列化+传输） | 7,939 ms | 13,627 ms | 7,717 ms | 13,627 ms |
| 参考：warm 重复 GET（controller 已建） | 6,626 ms | 12,437 ms | 6,352 ms | 12,437 ms |

- 内存峰值（VmHWM）：冷 716,716 kB，warm 717,460 kB。**超过 blitz 512 MB
  上限**——此规模 session 在 blitz 上打开大概率 OOM（估算：峰值随 history
  规模线性，本机实测 700 MB 级）。
- p99 有离群（13.7 s / 12.4 s 各一次），与共享 CPU 配额抖动一致；p50 稳定
  在 7.8–8.0 s。
- 对照小 session（250 轮 / 1,000 items，响应 1.0 MB，5 次）：冷 p50 165 ms，
  warm 74 ms，RSS 峰值 28.6 MB。数据量 ×100 → 冷耗时约 ×48，近线性、
  固定开销约 90 ms（估算）。

复现命令：

```
python3 bench/gen_session.py --home bench/data/home --turns 25000
python3 bench/bench_restore.py \
  --binary target/x86_64-unknown-linux-musl/release/freehand \
  --home bench/data/home --runs 20
python3 bench/isolate.py target/x86_64-unknown-linux-musl/release/freehand bench/data/home
cd bench/segments && PATH=$HOME/.cargo/bin:$PATH \
  CARGO_TARGET_DIR=$PWD/../data/segments-target cargo build --release --offline
../data/segments-target/release/segments ../data/home/sessions/bench100k
```

（fixture 数据约 351 MB，测量后已删除，脚本可再生；bench/data/ 只留结果文件。）

## 5. 恢复路径与数据流

```
进程启动 (29ms)
 └─ GET /api/sessions/<sid>            server.rs hub.get
     ├─ controller(sid) 首次创建        server.rs:1065
     │   └─ Controller::new             control.rs:1006
     │       └─ Agent::start            agent.rs:3932
     │           ├─ load_state: 读 transcript.json 97.6MB → serde_json 全量解析
     │           │              → sha256(97.6MB) → items 入内存
     │           └─ repair_tool_pairs: 全 items 克隆扫描 (pair_calls)
     ├─ controller.state()              小（meta/config/info）
     └─ history(dir)                    control.rs:151   ← 每次 GET 全量重算，无缓存
         ├─ stored_images: readdir images/
         ├─ journal() 第 1 遍           export.rs:24（只为配图片）
         │    read_to_string 66MB → py_splitlines 逐字拷贝成 175k String
         │    → 每行 serde_json 解析成 Value
         ├─ timeline()                  export.rs:157
         │    ├─ known_calls: 读+全量解析 transcript.json 97.6MB（第 2 次）
         │    │    扫 100k items，为旧格式截断参数建索引（本 fixture 无截断，仍全付）
         │    ├─ journal() 第 2 遍（同上再来一次）
         │    └─ timeline_raw 变换（克隆事件、args 二次解析）
         └─ 逐条变换 history entries
              └─ bash 条目: bash_output 读 log/outputs/tNNN_c1.txt（25,000 次 open/read）
                   → clip（chars Vec 全量收集）
     └─ serde_json::to_string 序列化响应 104MB → socket 写出
```

端点隔离实测（warm，`bench/isolate.py`）：ping 24 ms；/api/state 237 ms；
/api/settings 69 ms；GET session 6,790 ms（104 MB）；
/context 3,134 ms（20 MB）；export?format=md 2,881 ms（84 MB）；
客户端 Python json.loads 104 MB 响应 780–943 ms（浏览器 JSON.parse 更快，估算）。

## 6. 分段耗时（复刻实测，中位 5 次，bench/data/segments.tsv）

| # | 步骤 | ms | 数据量 | 类型 |
|---|---|---|---|---|
| 1 | history 全流程复刻（journal×2+known_calls+变换+读 outputs） | 2,502 | — | CPU+IO |
| 2 | 响应序列化增量（3,018−2,502） | 516 | 104 MB | CPU |
| 3 | parse journal 一遍（含 py_splitlines 逐字拷贝） | 757 | 66 MB / 175k 行 | CPU |
| 4 | known_calls（读+解析 transcript+扫 items+args 重序列化建索引） | 392 | 97.6 MB | CPU |
| 5 | read 全部 outputs 文件 | 339 | 25k 文件 / 50 MB | IO（syscall） |
| 6 | parse transcript 一遍（load_state） | 346 | 97.6 MB | CPU |
| 7 | pair_calls 克隆扫描（复刻含解析） | 521 | 100k items | CPU |
| 8 | sha256 transcript | 182 | 97.6 MB | CPU |
| 9 | raw read 全部 session 字节 | 364 | 214 MB | IO（page cache） |
| 10 | read journal 文件 / read transcript 文件 | 47 / 70 | 66 / 97.6 MB | IO |

占比（以 warm GET p50 6,626 ms 为分母，复刻值）：history 复刻 38%、
序列化 8%；**其余约 54%（约 3.6 s）复刻未覆盖**——真实代码的额外克隆
（timeline_raw 的 ev.clone、history 的 e.clone、args() 已知索引查找与
json_dumps_py 自定义写出、entry 逐字段克隆）、104 MB socket 写出与客户端
读取、700 MB 级分配的 allocator/内存压力、共享 CPU 配额下与客户端争抢。
此差额为估算归因，第 1 阶段方案表应先以可消除的重复工作排序，不依赖差额细分。

已确认的重复/可消除工作（代码阅读+实测）：
1. journal 全量解析两遍（第 1 遍仅为图片配对；无图片也全付）：约 757 ms/遍。
2. known_calls 每次全量解析 transcript（97.6 MB）只为旧格式截断恢复：约 392 ms。
3. py_splitlines 逐字拷贝 66 MB×2：parse journal 由 374 ms（零拷贝 lines）
   涨到 757 ms，差约 383 ms/遍。
4. history 每次 GET 全量重算、无任何缓存：warm 与冷只差 controller 创建约 1.3 s。
5. bash_output 每次打开读 25,000 个 output 文件：约 339 ms。
6. load_state 全量解析 transcript + sha256 + pair_calls 全克隆：冷路径约 1.3 s
   （冷−warm 差实测），发消息前并非全部必需（估算）。

## 7. 理论下限与 100 倍可行性

100 倍目标 = 主指标 7,968 ms → 80 ms。进程启动本身 p50 已 29 ms。

若「可交互」仍要求**完整历史返回前端**（现语义）：
不可省略工作下限（实测速率）：读必要字节（journal+outputs 约 116 MB，
raw read 实测 214 MB/364 ms → 约 200 ms，估算）+ 解析 journal 一遍 757 ms
（现解析器；换更快解析/零拷贝估算可压到约 300 ms）+ 序列化 104 MB 516 ms
+ 传输/客户端解析（估算 ≥200 ms）。合计下限约 1.2–1.6 s（估算）。
**最大倍数约 5–7 倍，100 倍不可能。** 卡点是语义本身：104 MB 响应 +
175k 行 journal 全量解析，单是 raw read 全部字节（364 ms）已是目标的 4.5 倍。

若允许改语义（第 1 阶段需 crui 拍板）：首屏只返回最近 N 条 + 向上滚动分页
加载、transcript 懒加载（发消息时才全量）、history 结果缓存/增量索引，
则「启动到可交互」下限约 boot 29 ms + 尾部读取/解析（估算 10–30 ms），
**100 倍（≤80 ms）才进入可能区间**，但这改变了 HTTP 接口语义与前端行为，
与硬约束「接口保持」冲突，需先定性。

附带硬伤：内存峰值 717 MB > blitz 512 MB 上限；即便不追 100 倍，
分页/懒加载也是让大 session 能在 blitz 打开的前提（估算）。

## 8. 闸门结论

理论上限（现语义）约 5–7 倍，低于 100 倍。按任务书停在此处：
请 crui 决定 (a) 调整目标为现语义下约 5 倍并顺带解决内存峰值，或
(b) 扩大范围允许分页/懒加载语义变更，再冲 100 倍。第 1 阶段方案表等确认后出。
