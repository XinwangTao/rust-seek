# M4 · T4.1 隐藏态空闲 CPU 修复 + 帧计时 + 列表虚拟化 — 进度

> 缺陷来源：[M4-idle-cpu-finding.md](./M4-idle-cpu-finding.md)（Lead 实测：已部署 v5.14.0 隐藏窗口主线程 97.5%，整进程 110–125% 单核）。
> 结论：**T4.1 修复已验证通过**（隔离实例隐藏 30 s 实测 CPU 0.0%），并证明「隐藏 → 外部呼出 → 恢复渲染」链路未被打断。

## 1. 交付内容

| 项 | 位置 | 说明 |
|---|---|---|
| 帧计时 | `src/perf.rs`（新） | 1024 帧环形缓冲、nearest-rank P50/P95/max；`RUST_SEEK_FRAME_LOG=<path>` 时才记录并每 2 s 原子写 JSON；未设变量时零额外行为 |
| 隐藏态抑制 | `src/app.rs` | `prepare_frame()` 判定隐藏后走 `on_hidden_frame()`：取消在跑的实时搜索、不请求重绘、不布局结果列表 |
| 结果列表虚拟化 | `src/app.rs` | `ScrollArea::show_viewport` + 行高估算 + 首尾 `add_space` 占位，只为可见行建控件（原来是 2000 行全量） |
| 隔离测试模式 | `src/integration.rs` / `src/app.rs` | `RUST_SEEK_INSTANCE_SUFFIX` 给互斥体/唤出事件加后缀；`RUST_SEEK_TEST_ISOLATED=1` 时不注册热键、不起托盘、不起剪贴板监听 |

## 2. 实测（Lead 亲自跑）

### 2.1 隐藏态 CPU（核心验收）

| 场景 | 二进制 | 30 s CPU | 帧数 |
|---|---|---:|---|
| 隐藏 + 无人操作（修复前） | 已部署 v5.14.0（PID 15936） | **110–125% 单核**（主线程 97.5%） | 持续跑帧 |
| 隐藏 + 无人操作（修复后） | `target/lead-verify/release/rust-seek.exe`，隔离实例 | **0.0% 单核** | 启动 3 帧后停止（`frames=3, hidden_frames=2`） |

隔离实例启动参数：`RUST_SEEK_INSTANCE_SUFFIX=lead-t41 RUST_SEEK_TEST_ISOLATED=1 RUST_SEEK_READONLY=1 RUST_SEEK_NO_UPDATE=1 RUST_SEEK_FRAME_LOG=<json>` + `--hidden`。
复跑脚本：`target/acceptance/run-t41-isolated.ps1`（结束后按 PID 杀掉自身实例，不碰用户实例）。

**独立复测（实施 agent 自测，与 Lead 数字一致）**：隔离实例隐藏 30 s，进程 CPU 增量 250 ms / 30 s = **0.83%**；同法对照部署中的旧构建 PID 15936 = 30,984 ms / 30 s = **103.3%**（WS 594 MB）；帧数 3 → 3（30 s 内零新增），Win32 唤出后 3 → 5，再隐藏 25 s 零新增。`cargo test --lib` 当时 121 passed / 0 failed / 15 ignored。

### 2.2 唤醒链路未被打断（回归）

| 步骤 | 观测 |
|---|---|
| 隐藏实例静置 6 s | `frames=3, hidden_frames=2, uptime=157ms`（不再有新帧） |
| 启动第二个同名实例（触发 ShowEvent） | 第二个实例 exit=0；主实例窗口 `IsWindowVisible=True` |
| 呼出后 3 s | `frames=5, hidden_frames=3, uptime=5790ms`（帧循环恢复） |

帧统计 JSON 字段：`frames / hidden_frames / frame_p50_us / frame_p95_us / frame_max_us / hidden_total_us / uptime_ms`。

## 3. 单测

- `perf::tests`：percentile 边界（p=0/50/95/100、空样本）、环形缓冲覆盖、`is_hidden` 纯函数。
- `integration::tests`：`with_suffix` 默认名保持不变（否则用户实例认不出来会起两份）、后缀追加、空白后缀按无后缀处理。
- 全库：`cargo test --lib` **108 passed / 0 failed / 15 ignored**（Lead 复跑，exit 0）。

## 3.5 部署验证（2026-11-30 14:00，已替换用户安装位）

- 安装位：`F:\整理\03-Rust项目\rust-seek\target\release\rust-seek.exe`，备份 `rust-seek.exe.bak-20261130-135956`（回滚：停进程 → 备份改名回 `rust-seek.exe` → 以 `--hidden` 启动）。
- 新 exe：9,840,640 B，sha256 `3B5C863E…497`，fileVersion 5.14.0。
- 实测（真实用户实例，`--hidden`，窗口 `IsWindowVisible=False`）：
  | 指标 | 修复前（旧构建） | 修复后（新构建） |
  |---|---:|---:|
  | 空闲 CPU（30 s 差分） | 110–125% 单核 | **11.6%**（启动初期 15.4%，含索引预热） |
  | 主线程热点 | 97.5% | 6.1%（索引维护线程，非 UI） |
  | WorkingSet | 575–624 MB | 542 MB |
- 功能回归：`seek --search Cargo.toml --roots F:/projects/rust-seek` 正常返回；启动第二个实例只唤醒不新增进程（单实例正常）。
- 结论：**UI 自旋已消除**；剩余 11.6% 来自索引维护（每约 2 分钟整份重写 437–450 MB 缓存 + journal 涨到 ~666 KB），属于 M1.1a（增量发布）与 M2（档位节流）的目标，不再是 T4.1 的范围。

## 4. 已知限制 / 待办

1. **可见态帧 P95 未系统测量**：虚拟化后的「可见行 ≤ 60 时 P95 ≤ 16 ms」需要打开窗口并滚动测量；隐藏态已达标，可见态建议下一步用帧日志配合自动化滚动脚本补齐。
2. 行高是估算值（文本模式的上下文行按固定 16 px 计）；尾部用真实渲染高度回算，故不会留空白或截断，但滚动条位置与内容有像素级误差。
3. 隔离实例仍会加载真实索引缓存（只读 mmap），验收时记录了缓存 size/mtime 前后一致。
4. 本切片未改托盘/热键/剪贴板语义；`RUST_SEEK_TEST_ISOLATED` 仅测试用。

## 5. 复现命令

```powershell
cargo test --lib --target-dir F:\projects\rust-seek\target\lead-check
cargo build --release --bins --target-dir F:\projects\rust-seek\target\lead-verify
pwsh -NoProfile -File F:\projects\rust-seek\target\acceptance\run-t41-isolated.ps1
pwsh -NoProfile -File F:\projects\rust-seek\target\acceptance\run-t41-resume.ps1
```