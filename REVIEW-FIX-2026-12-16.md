# freehand-rs 代码审查修复报告

- 日期：2026-12-16
- 审查文档：`~/workspace/your_files/freehand-rs-code-review-2026-12-16.md`（@ a524184 静态审查）
- 核实结论：9 项逐项读代码核实，全部成立，无误报
- 验证：全量 `cargo test --bin freehand` 488/488 通过（新增回归测试 11 个）；`cargo clippy --all-targets -- -D warnings` 干净；`cargo fmt --check` 干净。prompt/tool 文案未改。
- 状态：本地 commit，未 push、未部署、未发版，等 crui 发话

## 高风险

### 1. 未认证连接资源耗尽（server.rs）— 成立，已修
- 修复：连接并发上限 256（AtomicUsize + RAII slot，超限直接 drop 不起线程）；`handle_connection` 设 30s 读超时（per-read；SSE events 只写不读，不受影响）；请求头字节上限——请求行 16KB、每行 header 16KB、header 总量 64KB（原 200 个上限保留），超限断开，最多读 cap+1 字节即拒绝不缓冲整行。
- 测试：`request_head_is_byte_capped`、`connection_slots_cap_and_release`、`oversized_request_line_over_a_socket_is_dropped`。
- 残留：写侧无超时，慢读客户端可占线程，但已被 256 上限封顶。

### 2. transcript 写入失败静默忽略（agent.rs）— 成立，已修
- 修复：`save_transcript` 返回 bool；失败时 log 明确报错（UI 可见，注明未落盘）、journal 记 `transcript_save_failed`、meta 置标志（成功清除）；saved_bytes/sha/saved_len 不更新。未改 24 处调用方签名——多数在 turn 流程中无可恢复动作，bool 无 must_use 警告，关键调用方后续可判。last_good copy 失败也改为 log。
- 测试：`save_transcript_failure_is_reported_and_keeps_saved_state`。

### 3. compaction 归档失败仍替换（agent.rs）— 成立，已修
- 修复：归档 write_json 失败 → log + `compaction_failed` 事件 + 返回 Ok(false)，items/request_ends/context_est 未动，原历史完整保留。
- 测试：`compaction_archive_failure_keeps_original_items`。

### 4. 快照恢复符号链接祖先写出工作目录（snapshots.rs）— 成立，已修
- 修复：`check_restore` 逐级检查 workdir 之下祖先组件，任一为符号链接即拒绝（不查 workdir 自身与目标文件本身）；Bytes/Version(git checkout)/Absent 三种及 preview 均覆盖。
- 测试：`restore_refuses_a_symlinked_ancestor`（外部文件未被写、checkpoint 保留）。
- 残留：检查与写入之间仍有 TOCTOU 窗口（本地单用户场景，审查建议的「不能被中间替换绕过」需 openat2 类 API，未做）。

## 中风险

### 5. 快照索引非原子写（snapshots.rs）— 成立，已修
- 修复：同目录临时文件 write+sync_all → rename 原子替换；失败删临时文件并 eprintln 报错。
- 测试：`saving_the_index_replaces_it_without_leaving_a_temporary_file`。

### 6. Bash 输出截短 panic（agent.rs）— 成立，已修
- 修复：抽 `cap_bash_output`，不再 stat size，读入后按 all.len() 计算头尾各 2M 与省略数；并发截短时短读直接通过。正常情形输出逐字节不变。
- 测试：`cap_bash_output_uses_actual_length_not_stale_size`（空/截短/恰 4M/4M+123）。

### 7. 跨文件系统 trash 复制符号链接失败删源（session.rs）— 成立，已修
- 修复：copy_tree 中 symlink 失败改为 `?` 传播，move_path 本就是 copy 成功才删源。
- 测试：`copy_tree_fails_when_a_symlink_cannot_be_recreated`。

### 8. daemon 无单实例锁（daemon.rs）— 成立，已修
- 修复：ensure_with 全程持跨进程 flock（`~/.freehand/web.lock`，模式同 auth.rs；Windows no-op；fd CLOEXEC 不被 spawn 子进程继承）；第二个 starter 等锁后重读 state 复用。
- 测试：`concurrent_ensures_spawn_only_one_server`（spawn 只发生 1 次）。

### 9. PTY 并发写入交错（terminals.rs）— 成立，已修
- 修复：Terminal 加 write Mutex，write 全过程持锁串行化；2s deadline 拿锁后起算。
- 测试：`concurrent_writes_do_not_interleave`（真实 PTY 两线程各写 60KB，断言整块不交错）。

## 未修 / 残留
- #1 写侧超时、#4 检查-写入 TOCTOU：见各条残留说明，均需更大改动，待 crui 定。
- Windows 上 daemon flock 为 no-op（与 auth.rs 既有模式一致），#8 在 Windows 未覆盖。
