# RESULTS — 大 session 恢复优化第 3 阶段验收

日期：2026-12-16。基线 commit `7b990b1`，验收 HEAD `21f60d8`
（代码 HEAD `85e41f7` + 第 2 阶段报告）。口径同 `BASELINE.md`：
10 万条消息（25,000 轮 × 4 items）session，冷启动 → `GET
/api/sessions/<sid>` 完整历史返回最后一字节，p50 毫秒；现语义
（完整历史一次返回、不分页、不改 HTTP/CLI/MCP/ACP 接口与
`FREEHAND_HOME` 格式），不含 provider 网络延迟与浏览器渲染。
本阶段只验收：未改代码、未 push、未部署。

## 1. 验收判定

| 验收项 | 目标 | 实测 | 判定 |
|---|---|---|---|
| 主指标倍数 | 约 5 倍（冷 p50 ≤1,677 ms） | **2.71 倍**（第 2 阶段 A/B）；本阶段复测 A/B **2.67 倍** | **未达** |
| 理论上限占比 | 上限 5–7 倍的 80%（即 ≥4–5.6 倍） | 2.71 倍为上限的 39–54% | **未达** |
| 内存峰值 | 压回 blitz 512 MiB 内 | 716,628 → 353,352 kB（345 MiB），余 167 MiB | **达成** |
| 全量测试连跑 20 次 | 失败 0 | 19/20 全过；第 3 轮 1 个既有 flaky 失败（§3） | **严格口径未达**，与本次改动无关 |
| 硬约束 1/2/3/5 | 见 §4 | 全部满足 | 达成 |
| 干净环境复测 | 数据可复现 | 倍数与内存峰值复现；绝对值随机器漂移（§2） | 达成 |

一句话：**内存目标达成且余量充足；速度拿到现语义理论上限的约
一半，5 倍未达；稳定性被一个与性能改动无关的既有 flaky 测试
挡住严格零失败。** 是否接受 2.7 倍收尾、还是追加 P8/P10/P11
（§6），由 crui 定。

剩余差距原因（估算构成见 PHASE2-REPORT §4）：现语义下 104 MB
响应必须逐字节序列化+传输、175k 行 journal 必须全量解析、
125k 条 history entry 必须逐条构建、25k 个 output 文件必须
open/read。HEAD 冷 p50 约 3.1–3.2 s 距理论下限 1.2–1.6 s 仍有
约 1.5–1.9 s，其中 history 逐条 Value 构建是最大残余
（估算 0.9–1.3 s），结构性解法只有紧凑表示（P11）或分页改
语义（已排除）；journal 解析（P10 换解析器）与 warm 缓存
（P8）是次一级杠杆。

## 2. 干净环境复测（本阶段实测）

重新生成 fixture（`bench/gen_session.py --turns 25000`，seed
固定；transcript 97,592,262 B 与基线逐字节同大小，journal
66,237,482 B 比基线 +175,000 B——每行时间戳字段宽 1 字节，
响应 104,431,356 B 比基线 +14 B）后，HEAD 二进制
（16,631,040 B）20 次：

| 指标 | 第 2 阶段 A/B（HEAD） | 本阶段新 fixture | 本阶段原 fixture | 偏差说明 |
|---|---|---|---|---|
| 冷 p50 | 3,092.9 ms | 3,744.6 ms | 3,690.4 ms | +19~21%，机器漂移 |
| warm p50 | 2,759.7 ms | 3,302.6 ms | 2,688.6 ms | 新 fixture +20%，原 fixture −2.6% |
| 冷 VmHWM 峰值 | 353,352 kB | 353,644 kB | 353,192 kB | <0.1%，复现 |
| warm VmHWM | 353,648 kB | 353,932 kB | 353,724 kB | <0.1%，复现 |

绝对值漂移与 BASELINE/PHASE2 记录的共享 CPU 配额漂移一致
（历史最大约 1.64 倍），跨批次不可直接比。为验证倍数本身，
本阶段重跑同条件交错 A/B（基线二进制由 worktree 检出
`7b990b1` 重新构建，体积 16,594,160 B 与基线记录逐字节一致；
冷/warm 各 20 次、每对轮换先后、原 fixture）：

| 指标 | 基线 `7b990b1` | HEAD | 倍数 | 第 2 阶段倍数 |
|---|---|---|---|---|
| 冷 p50 | 8,609.9 ms | 3,227.7 ms | **2.67 倍** | 2.71 倍 |
| warm p50 | 6,660.3 ms | 2,761.3 ms | **2.41 倍** | 2.39 倍 |
| 冷 VmHWM 峰值 | 716,520 kB | 353,324 kB | −50.7% | −50.7% |
| warm VmHWM | 717,292 kB | 354,036 kB | −50.6% | −50.7% |

结论：**倍数与内存峰值可复现**（冷倍数偏差 1.5%）；绝对 p50
随机器负载漂移约 ±20%，引用时须带同条件对照。

## 3. 稳定性：全量测试连跑 20 次

`cargo test --offline` 连跑 20 轮（每轮前清理
`/tmp/freehand-*-test-*`，不用 TMPDIR 覆盖），每轮 69–83 s：

- 19 轮：477 passed / 0 failed（476 单测 + 1 PTY 集成），exit 0。
- 第 3 轮：475 passed / **1 failed**，exit 101。失败用例
  `acp_mcp::tests::rebinding_changes_endpoint_and_removed_name_never_falls_back`，
  panic 于 `src/acp_mcp.rs:1120`：「This session is already
  connected to another ACP client.」
- 归因：`src/acp_mcp.rs` 自首提交 `6f2c49e` 未改动，不在本次
  性能改动的 6 个文件内；该用例单独复跑 10/10 通过。判定为
  既有并行时序 flaky，非本次改动引入。本阶段按验收规则只
  报告不修复；严格「20 次失败 0」未达成，修复该 flaky 后
  需重跑 20 次才能关闭此项。
- **已修复（2026-12-16，验收后）**：根因是 broker 的 lease
  flock 只靠 close fd 释放；broker 存活期间任何 fork 出的子
  进程（并行测试的 subprocess、slot worker 本身）在 exec 前
  都持有 lease fd 的副本，副本存在时 close 不释放 flock，
  紧接着的 rebind 被误判「already connected」。修复为 lease
  Drop 时显式 `LOCK_UN`（RAII 包装），并加确定性回归测试
  `closing_broker_releases_lease_even_if_fd_was_duplicated`
  （dup lease fd 模拟 fork 窗口，修复前稳定复现同一错误）。
  验证：该用例单独连跑 30/30、`acp_mcp` 模块连跑 10/10、
  全量连跑 3/3（477 单测 + 1 PTY），clippy/fmt 干净。严格
  「20 次失败 0」仍需按原口径重跑 20 次关闭。
- 另：`cargo clippy --all-targets --offline -- -D warnings`
  干净，`cargo fmt --check` 干净（本阶段复核）。

逐轮记录（run / 秒 / exit / passed / failed）：
1/83/0/477/0，2/78/0/477/0，3/69/101/475/1，4/79/0/477/0，
5/78/0/477/0，6/78/0/477/0，7/79/0/477/0，8/77/0/477/0，
9/79/0/477/0，10/80/0/477/0，11/79/0/477/0，12/78/0/477/0，
13/79/0/477/0，14/81/0/477/0，15/81/0/477/0，16/79/0/477/0，
17/81/0/477/0，18/80/0/477/0，19/78/0/477/0，20/78/0/477/0。
原始日志在 `bench/data/phase3/`（gitignore，不提交）。

## 4. 硬约束逐条核证据

1. **资源**：无新机器/服务/常驻进程/付费依赖；`Cargo.toml`、
   `Cargo.lock` 与基线无 diff（依赖包数同为 350）；内存峰值
   −50.7%（目标下降）；musl 二进制 16,594,160 → 16,631,040 B
   （+0.22%，≤10%）。
2. **功能**：全量测试 477 个（基线 462 量级，新增 15+ 个，
   未删测试、未放宽断言、未跳过）；CLI/HTTP/MCP/ACP 接口与
   `FREEHAND_HOME` 格式不变——黄金四哈希本阶段复核与
   PHASE2-REPORT §5 逐一相同：session 104,431,342 B
   `929d158f…`、export_md 84,301,275 B `9076ece2…`、
   export_html 94,521,903 B `43fbbeee…`（归一化）、context
   20,389,152 B `ddd0edbd…`。
3. **正确性**：每项新旧同输入输出比对（黄金哈希 + 边角
   fixture + 新增单测），证据在各 commit 与 PHASE2-REPORT
   §3/§5；本阶段黄金复核一致（上条）。
4. **稳定性**：20 次连跑记录见 §3——严格零失败未达，唯一
   失败为既有 flaky，与改动无关。
5. **可维护性**：改动模块行数 vs 基线 agent +10.0%（贴上限）、
   export +9.7%、control +8.4%、server +7.3%、session +4.7%、
   providers +1.3%，均 ≤10%（本阶段复核）；依赖零新增；
   新增抽象（懒加载状态、流式写出、零拷贝行）均在 commit
   说明与 PHASE2-REPORT 中写明解决的问题。

## 5. 采纳与放弃的方案

采纳（收益为各 commit 当时同条件对照，绝对值跨批次不可比）：

| 项 | 内容 | 冷收益 | 内存贡献 |
|---|---|---|---|
| P1 `51004a3` | journal 单遍解析 + 零拷贝行 | −20.7% | —（调序避免瞬态叠加） |
| P2 `233637b` | known_calls 懒触发 | −22.0% | 717→680 |
| P4 `3a6a0f9` | 响应流式序列化 | −9%（warm −12%） | 680→545 |
| P7 `8b8971f` | bash_output 有界读 + clip 零拷贝 | −4%（warm −8%） | 最坏情况变有界 |
| P5 `3dca212` | pair_calls 零克隆 + load_state typed | −19% | 瞬态消除 |
| P6 `85e41f7` | transcript 懒加载（web） | −15% | 544→345，内存目标落定 |

放弃/回退：

- **P3 变换链消克隆：回退**。冷 −1.7%/warm −5.3%，低于 10%
  闸门且增复杂度；证明基线差额中克隆占比远低于估算。其字段
  默认值测试保留（`130d76e`）。
- **P7 并行预读子项：回退**。实测更慢且抬内存峰值。
- **P8 history 缓存：未做**。仅 warm 受益（估算 warm→
  300–600 ms），常驻 +104 MB 与降内存冲突，失效条件风险最高。
- **P9 冷路径并行：被 P6 取代**（二选一选 P6）。
- **P10 换 JSON 解析/分配器：未做**。新依赖，须先实测收益
  （journal 解析估算可 374→150–250 ms）再决定。
- **P11 紧凑表示/分页语义：未做**。架构大改或改语义，
  超出本轮选定口径；这是冲 5 倍以上唯一结构性路径。

## 6. 剩余风险与后续建议

- **既有 flaky 测试**（§3）：已修复（lease Drop 显式
  `LOCK_UN`，见 §3 修复记录）；剩重跑 20 次关闭稳定性项。
- **`session::info` 的 `first_user_text` 全解析**：无标题
  session 时 `info()` 全量解析 transcript 只为取首条 user
  文本，部分抵消 P6；建议流式/typed 早停扫描，单独一项。
- **P6 时序差异**：repair 副作用、notes 顺序、打开期间手改
  检测等 5 项时点后移（内容一致，清单见 PHASE2-REPORT §7），
  真实使用中留意「打开后未发消息就看 state」的边缘场景。
- **blitz 实机未验**：内存结论为本机 VmHWM 对照 512 MiB
  上限的推断（余量 167 MiB）；部署后建议用真实大 session
  在 blitz 打开一次确认。浏览器 JSON.parse + DOM 渲染
  12.5 万条不在指标内，真实可交互时间更长。
- **冷磁盘未测**：fixture 为 page cache 热数据；容器冷启动
  读 316 MB session 的磁盘时间未计。
- 后续杠杆排序（待 crui 定）：先修 flaky + `first_user_text`
  早停（小、确定）；要速度再评估 P10 实测；P8 仅当 warm
  重复打开是真实痛点且接受 +104 MB 常驻；冲 5 倍以上必须
  接受 P11 或分页语义。

## 7. Commit 列表（main ahead，未 push）

`51f80be` docs 基线+方案 · `51004a3` P1 · `233637b` P2 ·
`130d76e` P3 测试保留 · `3a6a0f9` P4 · `8b8971f` P7 ·
`3dca212` P5 · `85e41f7` P6 · `21f60d8` PHASE2-REPORT ·
本文件 RESULTS.md 单独提交。

## 8. 复现

```
python3 bench/gen_session.py --home bench/data/phase3-home --turns 25000
python3 bench/bench_restore.py \
  --binary target/x86_64-unknown-linux-musl/release/freehand \
  --home bench/data/phase3-home --runs 20
python3 bench/golden.py \
  target/x86_64-unknown-linux-musl/release/freehand bench/data/home
# 基线 A/B：worktree 检出 7b990b1 构建（命令见 PHASE2-REPORT §10，
# 注意 CARGO_TARGET_DIR 不要放 /tmp，512 MB tmpfs 会填满），
# 两二进制交替各冷启动 20 次 + 双进程驻留交替 warm GET 20 次
# 稳定性：cargo test --offline 连跑 20 次，每轮前 rm -rf /tmp/freehand-*-test-*
```
