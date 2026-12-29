# freehand-rs 全面检查与后续修复/解耦任务说明

- **审计基线**：`main` @ `30e3841`（`Extract config validation rules to decouple connections from workbench`）
- **审计范围**：正确性、耦合残留（含强连通分量）、边界守卫盲点、测试缺口与环境隔离、`ARCHITECTURE.md` / `boundaries` 基线与 CI 一致性
- **约束**：本说明仅作检查与实施蓝图，不改变对外 CLI / HTTP / SSE 协议、不改 prompt/tool 文案、不破坏已有会话快照与配置存储语义。

---

## 一、问题总览（按严重程度排序）

| 编号 | 级别 | 类别 | 问题摘要 |
| --- | --- | --- | --- |
| **P1-1** | **已完成** | 测试正确性 / 环境污染 | `server::tests` 未隔离 `FREEHAND_WEB_TOKEN` / `FREEHAND_PUBLIC_ORIGIN`，导致容器环境全量 `cargo test` 稳定失败，且测试 panic 时会残留环境变量污染后续用例 |
| **P1-2** | **已完成** | 耦合残留 / 隐性环 | 已将纯校验实现和 provider 标识常量下沉到 `config_rules`；其仅依赖 `repo_ops`，已退出 15 模块强连通分量。 |
| **P2-1** | **已完成** | 边界守卫盲点 | `scripts/check_boundaries.py` 的 `super::` 与 `crate::*` 检测仅对 `workbench_state_rules` 和 `config_rules` 生效，`model_catalog`/`repo_ops`/`workbench_host` 等受保护模块可借 `use super::...` 静默绕过硬禁令 |
| **P2-2** | **中 (P2)** | CI / 文档基线不一致 | `.github/workflows/boundaries.yml` 漏跑 `tests/web_session_lifecycle.js` 与 `tests/web_trace.js`；`ARCHITECTURE.md` 存在多处过期测试数字、混用“本轮”与错乱的子章节编号（`## 6` 下仍为 `### 4.1~4.4`） |
| **P2-3** | **已完成** | 测试缺口 | `config_rules` 已补齐 endpoint、gateway、子规则委托、字符串/数值边界和 model_options 覆盖，共 7 项主题测试。 |
| **P3-1** | **低 (P3)** | 耦合残留（下阶段） | `daemon ↔ server` 独立 2 模块双向环（仅 1 处 `make_server` 工厂调用）与 `present ↔ session` 低成本双向依赖残留 |

---

## 二、逐项详细任务说明

### P1-1：修复 `server::tests` 环境变量隔离缺陷（`FREEHAND_WEB_TOKEN` / `FREEHAND_PUBLIC_ORIGIN`）

#### 1. 问题与证据
- `src/server.rs:4681` `server::tests::auth_host_origin_and_content_type` 在第 4737 行断言 `assert_ne!(other.hub().token(), fx.token())`。当运行环境预设了 `FREEHAND_WEB_TOKEN`（例如本地/云端容器部署环境）时，`make_server` 总是读取该固定 token，导致全量 `cargo test -j 2` 必败（实测 `835 passed; 1 failed`，`env -u FREEHAND_WEB_TOKEN` 单独复跑通过）。
- `src/server.rs:4507` `fixture()` 仅使用 `session::test_env_guard(&home)`（`src/session.rs:4403-4421`），后者只保存/恢复 `FREEHAND_HOME`，未清理或恢复 `FREEHAND_WEB_TOKEN` 与 `FREEHAND_PUBLIC_ORIGIN`。
- `src/server.rs:4742` `fixed_token_and_public_origin_for_container_deployment` 手动 `set_var` 并在第 4781-4782 行末尾手动 `remove_var`。若中途断言 panic，环境变量不会回滚，会污染同进程后续测试；且直接 `remove_var` 破坏了宿主原有环境变量。

#### 2. 要改哪些文件
- `src/server.rs`（仅 `#[cfg(test)] mod tests` 内部）

#### 3. 数据结构 / 接口约定
在 `src/server.rs` 的 `#[cfg(test)] mod tests` 中新增 RAII 守卫结构体（不扩大生产代码公开面）：
```rust
struct SavedEnvVar {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl SavedEnvVar {
    /// 保存当前值并清空，Drop 时恢复原值。
    fn cleared(key: &'static str) -> Self { ... }
    /// 保存当前值并设置为新值，Drop 时恢复原值。
    fn set(key: &'static str, value: &str) -> Self { ... }
}

impl Drop for SavedEnvVar { ... }
```
- `Fixture` 结构体新增字段 `_env_guards: Vec<SavedEnvVar>`（或固定保存 `FREEHAND_WEB_TOKEN`、`FREEHAND_PUBLIC_ORIGIN` 的守卫），且**必须在 `let guard = session::test_env_guard(&home);` 拿到全局环境锁之后、`make_server(&project, 0)` 之前**构造，确保在锁保护期内清空这两个变量，并在 `Fixture` 析构时按 Drop 顺序先恢复变量再释放 `_guard`（注意 Rust 字段按声明顺序 Drop：`_env_guards` 必须声明在 `_guard` 之前）。
- `fixed_token_and_public_origin_for_container_deployment` 复用该 RAII 守卫或在 `Fixture` 锁内显式恢复，避免 panic 泄漏。

#### 4. 哪些老逻辑不能碰
- **生产逻辑不动**：`src/server.rs:267` 读取 `FREEHAND_WEB_TOKEN` 与 `src/server.rs:3927` 读取 `FREEHAND_PUBLIC_ORIGIN` 的运行时行为完全不变。
- **不改动 `session::test_env_guard` 的跨模块签名**，避免影响其他模块的测试调用。
- **不得减弱断言**：`auth_host_origin_and_content_type` 和 `fixed_token_and_public_origin_for_container_deployment` 的所有断言逻辑必须保留。

#### 5. 怎么算改完（验收标准）
- 在显式注入污染变量的环境下运行：`FREEHAND_WEB_TOKEN=polluted-token FREEHAND_PUBLIC_ORIGIN=https://polluted.test cargo test -j 2 --bin freehand server::tests` 全部通过（exit 0）。
- 运行全量 `cargo test -j 2`（含 `--test pty`）在当前容器默认环境下全绿（exit 0），不再需要 `env -u FREEHAND_WEB_TOKEN`。
- `cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`python3 scripts/check_boundaries.py` 全绿。

#### 6. 实施结果（2026-12-29）

- **已完成**：`src/server.rs` 测试模块新增 `SavedEnvVar` RAII 守卫，普通 `Fixture` 在 `FREEHAND_HOME` 锁内清空并在 Drop 时恢复 `FREEHAND_WEB_TOKEN` / `FREEHAND_PUBLIC_ORIGIN`；容器部署测试使用同一守卫设置固定值，并在创建随机 token server 前显式恢复。
- **未改变**：生产环境变量读取、HTTP/Host/Origin/token 行为、测试断言、`session::test_env_guard` 接口均未改变。
- **实测**：`FREEHAND_WEB_TOKEN=polluted-token FREEHAND_PUBLIC_ORIGIN=https://polluted.test cargo test -j 2` 为 **836 passed, 0 failed**；`cargo test -j 2 --test pty` 为 **2 passed, 0 failed**；`cargo test -j 2 --bin freehand server::tests` 为 **33 passed, 0 failed**；`cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`python3 scripts/test_layers.py`、`python3 scripts/check_boundaries.py` 均通过。
- **本地提交**：修复代码与本任务说明一并提交；commit hash 以最终提交记录为准。

---

### P1-2：将 `config_rules` 移出 15 模块强连通分量，真正沉淀为无环纯规则层

#### 1. 问题与证据
- 对 `scripts/boundaries-baseline.json` 做 Tarjan 强连通分量分析，全仓 60 个模块中存在 2 个 SCC：
  - `size=15`: `['acp_mcp', 'agent', 'compaction', 'config_rules', 'connections', 'export', 'fold', 'handoff', 'judge', 'judgebackend', 'mcp', 'present', 'providers', 'session', 'snapshots']`
  - `size=2`: `['daemon', 'server']`
- `config_rules` 虽然打断了 `connections ↔ workbench` 的直接双向边，但传递可达 30 个模块，最短环路为：`config_rules -> providers -> agent -> session -> connections -> config_rules`。
- 根本原因只有两个：
  1. `src/config_rules.rs` 仅引用了 `providers` 的 4 个静态字符串常量（`RESPONSES` / `CHAT` / `ANTHROPIC` / `COPILOT`），却为此引入整个 `providers` 模块（该模块连向 `agent`）。
  2. `src/config_rules.rs` 委托调用了 `compaction::validate`、`judge::validate`、`memory::validate`，而 `compaction` 依赖 `providers`、`judge` 依赖 `fold`/`forget`/`testlog`/`turngate`；同时 `control.rs`、`session.rs`、`agent.rs` 也分别直接调用这三个 `validate` 函数。

#### 2. 要改哪些文件
- `src/config_rules.rs`（承接 4 个 provider 标识常量定义，或新增/归并纯配置校验函数 `validate_compaction` / `validate_judge` / `validate_memory`）
- `src/providers.rs`（改为 `pub use crate::config_rules::{ANTHROPIC, CHAT, COPILOT, RESPONSES};` 保持对外符号与值不变）
- `src/compaction.rs`、`src/judge.rs`、`src/memory.rs`（如一并下沉子配置纯校验规则：其 `pub fn validate(...)` 改为薄委托调用 `config_rules::validate_*`，对外签名不变；若分两步做，第一步先切 provider 常量，第二步再下沉三个 `validate`）
- `scripts/check_boundaries.py`、`scripts/test_layers.py`、`scripts/boundaries-baseline.json`、`ARCHITECTURE.md`

#### 3. 数据结构 / 接口约定
- **Provider 常量单一真源**（放 `config_rules`）：
  ```rust
  pub const COPILOT: &str = "copilot";
  pub const RESPONSES: &str = "openai-responses";
  pub const ANTHROPIC: &str = "anthropic";
  pub const CHAT: &str = "openai-chat";
  ```
  `providers.rs` 通过 `pub use crate::config_rules::{ANTHROPIC, CHAT, COPILOT, RESPONSES};` 保持完全兼容。
- **纯配置校验接口（无 I/O、无全局状态）**：
  - `pub(crate) fn endpoint(value: &Value) -> repo_ops::Result<String>`（不变）
  - `pub(crate) fn validate_advanced(values: &Map<String, Value>) -> repo_ops::Result<()>`（不变）
  - 若下沉三个子配置校验（需先核查 `compaction::validate` / `judge::validate` / `memory::validate` 是否仅做纯 JSON 校验、无外部状态依赖）：
    - `pub(crate) fn validate_compaction(value: Option<&Value>) -> std::result::Result<Map<String, Value>, String>`
    - `pub(crate) fn validate_judge(value: Option<&Value>) -> std::result::Result<Map<String, Value>, String>`
    - `pub(crate) fn validate_memory(value: Option<&Value>) -> std::result::Result<Map<String, Value>, String>`
  - 目标依赖方向：`config_rules` 仅允许依赖 `repo_ops`（甚至通过独立错误类型实现零项目依赖），彻底退出 15 模块 SCC。

#### 4. 哪些老逻辑不能碰
- `providers::{COPILOT, RESPONSES, ANTHROPIC, CHAT}` 的字符串字面量与公开路径不能变。
- `compaction::validate` / `judge::validate` / `memory::validate` 的输入容错（`None` / `Some(Value::Null)` 返回空 `Map`）、错误文案、校验顺序与归一化字段不能变。
- `control.rs`、`session.rs`、`agent.rs` 调用上述校验函数的错误处理逻辑不动。

#### 5. 怎么算改完（验收标准）
- `scripts/check_boundaries.py` 中 `config_rules_dependencies` 收紧为 `{"repo_ops"}`（删除 `compaction`/`judge`/`memory`/`providers`），且 `scripts/test_layers.py` 同步校验 `config_rules -> providers` 等全部被拒。
- Tarjan SCC 检查中 `config_rules` 不再属于任何 `size > 1` 的强连通分量，传递依赖仅含 `repo_ops -> osutil`（共 2 个模块，而非 30 个）。
- `cargo test -j 2`、`cargo clippy -j 2 --all-targets -- -D warnings`、`cargo fmt --check`、`python3 scripts/check_boundaries.py`、`python3 scripts/test_layers.py` 全绿。

#### 6. 实施结果（2026-12-29）

- **已完成**：`config_rules.rs` 现在单独承载四个 provider 标识常量、`compaction`/`judge`/`memory` 的纯 JSON 校验实现，以及原有 `endpoint`/`validate_advanced` 规则；它只依赖 `repo_ops`。
- **已完成**：`compaction.rs`、`judge.rs`、`memory.rs` 保留原 `pub fn validate(...)` 和 judge backend 校验门面，`providers.rs` 保留 `providers::*` 常量路径；`control.rs`、`session.rs`、`agent.rs` 未修改。
- **已完成**：边界规则将 `config_rules_dependencies` 收紧为 `{"repo_ops"}`，分层测试拒绝 `config_rules -> compaction/judge/memory/providers`。
- **依赖结果**：`config_rules` 已退出原 15 模块 SCC；其传递依赖只到 `repo_ops -> osutil`，共 2 个模块。全仓仍为 244 条边、9 对双向依赖；边方向替换没有隐藏边数增长。
- **公开面结果**：公开面为 **1726+558**；四个 provider 常量仍可通过 `providers::{...}` 访问，字符串值不变。
- **验收完成**：`cargo test -j 2` 为 836 passed / 0 failed；`cargo test -j 2 --test pty` 为 2 passed / 0 failed；`cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`python3 scripts/test_layers.py`（9/9）和 `python3 scripts/check_boundaries.py` 均通过。本地提交已完成；commit hash 在交付报告中给出。当前未推送、未重启服务。

---

### P2-1：补齐 `scripts/check_boundaries.py` 对 `super::` 与 `crate::*` 的全模块静态检测盲点

#### 1. 问题与证据
- `scripts/check_boundaries.py:269-299` 中仅当 `name in {"workbench_state_rules", "config_rules"}` 时才检测 `super::X`、`use super::{...}` 及 `crate::*` / `super::*`。
- 实测验证：对 `model_catalog`、`repo_ops`、`workbench_host` 传入 `use super::server; use super::workbench;`，`module_edges(...)` 返回 `[]`，可以完全绕过 `compare_layers` 的硬性边界禁令。
- 在当前单层 `src/*.rs` 结构下（顶层模块均在 `src/main.rs` 声明），生产代码中的 `super::foo` 等价于 `crate::foo`（唯一例外是模块内嵌套子 `mod` 内部的 `super::`，目前全仓生产代码经扫描仅 `limits.rs`、`osutil.rs`、`safepath.rs`、`terminals.rs` 存在子 `mod` 内 `super::`）。

#### 2. 要改哪些文件
- `scripts/check_boundaries.py`
- `scripts/test_layers.py`
- （若全仓启用且触发合法子 `mod` 误报则需在脚本内精确处理作用域，**不得**修改基线来掩盖问题）

#### 3. 数据结构 / 接口约定
- 明确划分“受边界硬约束的模块集合”：
  ```python
  GUARDED_MODULES = {
      "model_catalog",
      "repo_ops",
      "workbench_host",
      "workbench_state_rules",
      "config_rules",
      "server",
      "connections",
      "control",
      "gitflow",
      "workbench",
  }
  ```
  或在 `module_edges(name, text, modules)` 中对所有模块（排除嵌套 `mod xxx { ... }` 块内部的 `super::` 后）统一识别顶层 `super::<mod>`、`use super::{...}` 以及 `crate::*` / `super::*`。
- `compare_layers(rust)` 对任意受保护模块的 `wildcard_root_import` 直接报错，防止通配导入绕过静态依赖分析。

#### 4. 哪些老逻辑不能碰
- 不改变 `boundaries-baseline.json` 的 JSON schema（`schema_version: 1`）与现有 CLI 参数（`--dump` / `--json` / `--update`）。
- 保留 `#[cfg(test)] mod ...` 剥离逻辑，不把测试代码里的 `use super::*;` 误判为生产依赖。
- 不改变 `limits.rs`、`osutil.rs`、`safepath.rs`、`terminals.rs` 的现有子模块结构与合法内部 `super::` 用法。

#### 5. 怎么算改完（验收标准）
- `scripts/test_layers.py` 新增回归测试，验证对 `model_catalog`、`repo_ops`、`workbench_host`、`server`、`connections`、`workbench` 注入 `use super::<forbidden>;` 或 `use super::*;` 均被 `module_edges` 捕获并被 `compare_layers` 拒绝。
- `python3 scripts/test_layers.py` 与 `python3 scripts/check_boundaries.py` 全绿，且不引入误报导致现有基线发生无意义变动。

#### 6. 实施结果（2026-12-29）

- **已完成**：`scripts/check_boundaries.py` 新增 `GUARDED_MODULES`，对 `model_catalog`、`repo_ops`、`workbench_host`、`workbench_state_rules`、`config_rules`、`server`、`connections`、`control`、`gitflow`、`workbench` 统一解析 `super::X`、`use super::{...}`、`crate::*` / `super::*`，并对受保护模块的根通配导入报错。
- **已完成**：`scripts/test_layers.py` 新增受保护模块回归测试，覆盖 `model_catalog`、`repo_ops`、`workbench_host`、`server`、`connections`、`workbench` 的 `super::` 违规依赖与根通配导入；原有规则层测试同步适配新增通配导入硬禁令。
- **未改变**：`boundaries-baseline.json` schema、CLI 参数、现有模块边/公开面/路由/SSE 基线，以及测试模块剥离逻辑均未改变；合法嵌套模块的 Rust 生产代码未修改。
- **实测**：`python3 -m py_compile scripts/check_boundaries.py scripts/test_layers.py` 通过；`python3 scripts/test_layers.py` **9/9 通过**；`python3 scripts/check_boundaries.py` 通过，指标仍为 **60 modules / 244 edges / 9 bidirectional / pub 1726+558**；`python3 scripts/check_boundaries.py --dump` 输出与基线一致；`git diff --check` 通过。
- **未自动验证**：GitHub Actions 远端 runner 的实际执行结果：【待确认】（本次未推送）。

---

### P2-2：同步 CI 前端契约测试并清理 `ARCHITECTURE.md` 过时描述与章节编号

#### 1. 问题与证据
- `.github/workflows/boundaries.yml` 目前仅执行 `node --test tests/web_draft_rules.js`，漏跑了已合入 `main` 的 `tests/web_session_lifecycle.js`（10 项）与 `tests/web_trace.js`（14 项）。
- `ARCHITECTURE.md` 存在多处文档与现状脱节：
  - 第 33 行与第 151 行仍将早期 `repo_ops`/`workbench_host` 改动称为“本轮”，与第 27 行“本轮新增 `config_rules`”冲突；
  - 第 164-175 行“本轮验证与限制”仍记录旧数据（“分层守卫测试 5 项”、“753 通过、4 失败”），与当前 8 项分层测试、836 项 Rust 单测严重不符；
  - 第 182 行 `## 6. 其他已固定的边界` 下方的子标题仍为 `### 4.1`、`### 4.2`、`### 4.3`、`### 4.4`，章节编号错乱。

#### 2. 要改哪些文件
- `.github/workflows/boundaries.yml`
- `ARCHITECTURE.md`

#### 3. 数据结构 / 接口约定
- `.github/workflows/boundaries.yml` 将前端规则测试命令扩展为：
  ```yaml
  - name: Web rule and trace contracts
    run: node --test tests/web_draft_rules.js tests/web_session_lifecycle.js tests/web_trace.js
  ```
  （注：`tests/web_trace_browser.js` 是否依赖浏览器/Playwright 需在实施时核查，若依赖外部浏览器则不强行塞入轻量 `boundaries` job，标明原因。）
- `ARCHITECTURE.md` 统一按“当前基线快照 + 演进记录”组织，把旧“本轮”改写为具体提交号/里程碑（如 `8a8ee5b`、`e52ebfe`、`30e3841`），修正 `## 6` 子标题为 `### 6.1 ~ 6.4`，并更新验证数字与基线说明。

#### 4. 哪些老逻辑不能碰
- 不删减 `ARCHITECTURE.md` 中已锁定的接口契约表（`model_catalog`、`draft-rules.js`、`workbench_state_rules`、`config_rules`、`repo_ops`、`workbench_host`、`session-lifecycle.js`）。
- 不放宽 `.github/workflows/boundaries.yml` 中已有的 `test_layers.py`、`check_boundaries.py`、`cargo fmt --check` 步骤。

#### 5. 怎么算改完（验收标准）
- 本地执行 `node --test tests/web_draft_rules.js tests/web_session_lifecycle.js tests/web_trace.js` 50/50 通过（exit 0）。
- `ARCHITECTURE.md` 中所有模块数（60）、边数（244）、双向依赖数（9）、公开面（1725+558）、分层测试数（8）与 `scripts/check_boundaries.py --dump` 和 `scripts/test_layers.py` 输出逐项一致，无章节号错乱。
- GitHub Actions 实际 CI 运行结果：【待确认】（需推送后由远端 runner 验证）。

---

### P2-3：补齐 `src/config_rules.rs` 单元测试覆盖缺口

#### 1. 问题与证据
- `src/config_rules.rs` 当前只有 2 个测试函数，以下分支缺乏直接单测保护：
  - `endpoint`：前导 C0 控制字符/空格与嵌入 `\t`/`\n`/`\r` 清洗、大写协议 `HTTP://LOCALHOST`、userinfo 凭据（仅用户名或用户名+密码）、空 host（`https:///path`）、fragment、返回值 `WorkbenchError.status == 400` 且 `code == "workbench"`。
  - `validate_advanced`：`compaction`/`judge`/`memory` 子校验成功与错误透传、`gateway`（未知字段、缺 `api_base`、非法 `anthropic_api_base`、`accounts` 超 100 项或非字符串、`api_key_env` 非字符串或非法变量名）、`auth` 非法值、`user_agent`（空串、>512 字符、控制字符/0x7F）、`service_tier`（空串、含空白、>100 字符）、`image_max_bytes`（1024 / 4_000_000 边界与浮点拒收）、`bash_timeout_s`/`retry_budget_s`（1.0 / 86400.0 边界与超界）、`request_max_retries`/`stream_max_retries`（0 / 100 边界与浮点拒收）、`stream_idle_timeout_ms`（1 / 86_400_000 边界）、`unbounded_connection_retries`（非 bool）、`request_extra`/`shell_environment_policy`（非 object）、`model_options`（超 200 项、空/超长模型名）、未知键字符串长度 >1000。

#### 2. 要改哪些文件
- `src/config_rules.rs`（仅 `#[cfg(test)] mod tests` 内部）

#### 3. 数据结构 / 接口约定
- 不改变任何生产函数签名；按主题拆分为 4~5 个可读的单元测试函数（例如 `endpoint_sanitization_and_error_shape`、`validate_advanced_gateway_rules`、`validate_advanced_delegates_subsystem_validators`、`validate_advanced_numeric_and_string_bounds`、`validate_advanced_model_options_limits`），逐项断言精确错误文案与 `err.status == 400`。

#### 4. 哪些老逻辑不能碰
- 不修改 `endpoint` 与 `validate_advanced` 的任何校验规则与错误文案（除非发现明确与 Python 原行为背离的 bug，须单独立项说明）。

#### 5. 怎么算改完（验收标准）
- `cargo test -j 2 --bin freehand config_rules` 全部通过（exit 0），覆盖上述全部校验分支。
- `cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`python3 scripts/check_boundaries.py` 全绿（基线无任何变动）。

#### 6. 实施结果（2026-12-29）

- **已完成**：仅修改 `src/config_rules.rs` 的 `#[cfg(test)] mod tests`，新增 5 个主题测试并保留原 2 个测试，共 **7 项**；生产函数签名、校验规则、错误文案和边界基线未修改。
- **覆盖内容**：endpoint 清洗/协议/凭据/查询串/片段/空 host/坏括号/非字符串及 `WorkbenchError` 状态码与 code；gateway 字段、端点、accounts 和环境变量名；`compaction`/`judge`/`memory` 委托成功与错误透传；认证、User-Agent、service tier、对象类型、整数/浮点和全部数值上下界；递归 `model_options` 的空名、非法字段、数量上限和超长模型名。
- **实测**：`cargo test -j 2 --bin freehand config_rules` **7 passed / 0 failed**；`cargo test -j 2` **841 passed / 0 failed**；`cargo test -j 2 --test pty` **2 passed / 0 failed**；`cargo fmt --check`、`cargo clippy -j 2 --all-targets -- -D warnings`、`python3 scripts/test_layers.py`（9/9）和 `python3 scripts/check_boundaries.py` 均通过。
- **基线**：`scripts/boundaries-baseline.json` 未变化；边界指标仍为 60 modules / 244 edges / 9 bidirectional / pub 1726+558。
- **本地提交**：测试与本任务说明一并提交；commit hash 在交付报告中给出。当前未推送、未重启服务。

---

### P3-1：后续低成本双向依赖清理（`daemon ↔ server` 与 `present ↔ session`）

#### 1. 问题与证据
- **`daemon ↔ server`（独立 2 模块 SCC）**：`src/server.rs:3696` 为 `Server` 实现 `crate::daemon::BackgroundServer`，而 `src/daemon.rs:512` 仅在启动后台服务时直接调用了 `crate::server::make_server(cwd, 0)`，形成唯一一个 2 模块环。
- **`present ↔ session`**：`src/present.rs` 仅调用 `session::services()`（L233）与 `session::plan_signs(cfg)`（L249、L312）；`src/session.rs` 仅调用 `present::viewed_note`（L3841）与 `present::edit_note`（L3862）。

#### 2. 要改哪些文件
- 子任务 A（消除 `daemon ↔ server`）：`src/daemon.rs`、`src/server.rs`、`src/cli.rs`（调用入口传入 server 工厂闭包）、`scripts/check_boundaries.py`、`scripts/test_layers.py`、`scripts/boundaries-baseline.json`、`ARCHITECTURE.md`。
- 子任务 B（消除 `present ↔ session`）：`src/present.rs`、`src/session.rs`（或把 `services` / `plan_signs` 纯查询规则下沉到共享规则模块），同步更新边界守卫与基线。

#### 3. 数据结构 / 接口约定
- **子任务 A**：将 `daemon` 中调用 `crate::server::make_server` 的入口改为接收泛型/函数指针工厂参数：
  ```rust
  F: FnOnce(&Path, u16) -> Result<Arc<dyn BackgroundServer>, String>
  ```
  由 `cli.rs`（入口层）将 `server::make_server` 注入 `daemon`，使 `daemon` 不再依赖 `server`（依赖方向收束为 `cli -> daemon`、`cli -> server -> daemon`）。
- **子任务 B**：保持 `present::viewed_note` / `present::edit_note` 及 `session::services` / `session::plan_signs` 原签名和返回值完全不变。

#### 4. 哪些老逻辑不能碰
- `daemon` 的进程锁获取失败退出语义（参考 `df55f1d`）、PID/端口文件格式、信号处理（`SIGTERM`）和后台启动参数不能变。
- `present` 的所有展示文案（中英文格式、字段顺序、上下文提示语）与 `session` 的服务列表/计划识别逻辑不能变。

#### 5. 怎么算改完（验收标准）
- 子任务 A 完成后：`daemon -> server` 边消除，2 模块 SCC 清零，全仓双向依赖降为 8 对，且 `scripts/check_boundaries.py` 硬禁止 `daemon -> server`。
- 子任务 B 完成后：`present ↔ session` 双向依赖消除，全仓双向依赖降为 7 对。
- 全量 `cargo test -j 2`、`cargo test -j 2 --test pty`、`cargo clippy -j 2 --all-targets -- -D warnings`、`cargo fmt --check`、`python3 scripts/check_boundaries.py`、`python3 scripts/test_layers.py` 全绿。

---

## 三、建议修复顺序

1. **先修 P1-1（`server::tests` 环境隔离）**：改动仅限 `src/server.rs` 测试代码，10 分钟内即可让当前容器与云端环境下的全量 `cargo test -j 2` 恢复 100% 全绿，为后续所有解耦改动提供无噪声的回归底座。
2. **接着修 P2-3（补齐 `config_rules` 规则测试）**：P1-2 已完成，继续为纯规则边界补充分支级回归保护。
3. **收尾 P3-1（`daemon ↔ server` 等下一批解耦）**。

---

## 四、当前无法自动验证项【待确认】

- 已部署的本地与云端服务在 `30e3841` 上的真实 HTTP/SSE 运行态回归与 Web 端到端交互：【待确认】（本次仅做静态审计与文档编写，未触碰运行中服务）。
- GitHub Actions `Boundaries` 工作流远端执行结果：【待确认】（本次未提交、未推送）。
