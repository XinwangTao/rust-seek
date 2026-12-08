# M4 补充：隐藏窗口空闲 CPU 缺陷（P0）

> 独立成文，避免改动 M4 主文档的结构；结论同时回写到 M4-ux.md 的 T4.1 与 M2 验收。


## 6. Lead 实测补充（2026-11-30）：隐藏窗口主线程 97% CPU（P0 缺陷）

- 现象：已部署 v5.14.0 GUI（PID 15936，`--hidden` 启动，主窗口 `IsWindowVisible=False`）在「无人操作」状态下持续占用 **110–125% 单核**；逐线程差分为 **主线程（winit/egui 事件循环）97.5%**，其余线程 <6%。WorkingSet 575–624 MB。
- 复测方法（可重复）：
  1. `Get-Process -Id <pid>` 的 `.CPU` 差分 20–30 s；
  2. `$p.Threads | % { $_.Id, $_.TotalProcessorTime }` 两次差分定位热线程；
  3. `EnumWindows` + `IsWindowVisible` 确认主窗口隐藏。
- 最可能链路（待 T4.1 帧计时证实）：隐藏后实时搜索线程仍在产出结果 → 每帧 `ctx.request_repaint()`（app.rs:1594，100 ms 节流）+ 大结果列表全量布局（`ScrollArea::show`，app.rs:2126）→ 单帧 ~100 ms、持续重绘 → 主线程吃满一个核。
- 影响：这是「不影响电脑性能」最大的单点。即使索引维护完全静止，只要这个自旋存在，软件常驻就白烧一个核。
- 归属与验收：
  - **T4.1（P0）**：加帧计时（`FrameStats`：帧数/耗时 P50/P95/最大）+ 隐藏窗口抑制（`win_is_visible()==false` 时不请求重绘、暂停/取消实时搜索、停止动画与光标闪烁）；结果列表改 `show_rows` 虚拟化（参考剪贴板 app.rs:921）。
  - **M2 验收新增**：GUI 隐藏且无输入 60 s，主线程 CPU ≤ 2%（用同一差分法机测；当前 97.5%）。
  - **回归红线**：任何迭代不得让「隐藏态主线程 CPU」回升 >2%。
- 注：该缺陷在 v5.13.0 部署构建与 v5.14.0 工作树同源代码上均存在；与 M1.4 stats 的 `publish_bytes` 无关（同期 IO 写仅 ~4 KB/s，CPU 不是 I/O 造成）。

## 7. 验收边界修正（2026-12-09）：从「主线程」扩到「整个进程」

§6 的红线是「隐藏态**主线程** CPU ≤ 2%」。这条边界在 2026-12-08 的写放大事故里**兜不住**：

- 实测证据（当日 20:04 复查，`docs/audit/2026-12-08-adversarial-review.md` 记录）：rust-seek 常驻吃 **10.3% 整机 CPU（单核 165%）+ 374 MB/s 缓存 I/O**，但**主线程 CPU 只有 0.1%**——烧 CPU 和写盘的是后台 index / usn 线程（journal 写放大）。
- 也就是说：只看主线程，这类故障 100% 漏检；而 §6 当初量到的 97.5% 恰好是相反的一类（主线程自旋）。**两类都要管，但门不能只架在主线程上。**

修正后的口径（隐藏态、无用户输入时，判的是**整个进程**，不是某个线程）：

1. 整机 CPU 百分比 ≤ **2.0%**（`TotalProcessorTime` 差分 ÷ 墙钟 ÷ 逻辑核数）；
2. 绝对核数 ≤ **0.10 核**（同一差分 ÷ 墙钟）——16 核机器上「一个核死转」只有 6% 整机，单看百分比会漏判；
3. 进程写 I/O ≤ **0.5 MB/s**（按 PID 取，不能用 `\Process(rust-seek)` 通配，多开会串号）；
4. **前进性（liveness）**：静默 ≠ 活着。卡死/停滞态的 CPU 和写 I/O 同样很低，只判前三条会把「维护停摆」骗成 PASS。窗口内必须至少出现一项推进证据（journal / delta / index-v1.bin / publish-stamp 的 size 或 mtime 变化，或 `stats.json` 的 `refresh_rounds` / `drain_rounds` / `publish_count` 上升、`pending_dirty` 下降），否则 FAIL；`journal` 在窗口内净增长超 256 KB 且从不回落也 FAIL（写放大不收敛）。
   - 注意：`stats.json` 已改成**落盘节流 ≤1 次/60 s**（`main.rs::publish_state_snapshot`），所以计数器可能滞后；判前进性优先用 journal / delta / publish-stamp 这类实时文件的 size/mtime。

这四条已经机械化，落在 `scripts/run-gate.ps1`：

- 命令：`pwsh -NoProfile -File scripts/run-gate.ps1`（CI 用 `-SkipBuild`）；
- 输出：`CPU_PCT_MACHINE=` / `CPU_CORES=` / `WRITE_MB_S=` / `GATE PASSED|GATE FAILED`；
- 退出码：0 = 通过，1 = 不通过（静默超标 / 不前进 / 写放大不收敛），2 = 测不了（缺 exe、进程早退、计数器全无、索引不收敛、隔离失败）——「测不了」必须与「不通过」分开。

定位热线程仍用 §6 的 `$p.Threads` 差分法（97.5% 就是这么量到的），但它只是**诊断手段**，不再是验收判据。

配套观测项：`stats.json` 新增的 `journal_bytes` / `journal_cap` / `journal_base` / `need_full_scan` / `dirty_dropped_total` / `dirty_overflowed_total` 是这类故障的速查表，见 [M5-observability.md](./M5-observability.md)。
