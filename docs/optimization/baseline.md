# 性能基线（工作树 v5.14.0，2026-11-30）

> 本文件是 M1–M4 的**对照基准**：同机、同缓存快照、同脚本的可复跑数字。
> 原始数据：`target/acceptance/baseline-mcp.json`、`baseline-mcp.run2.json`、`baseline-cli.json`、`baseline-cli.run2.json`、`verify.txt`。
> 验收规范见 [acceptance.md](./acceptance.md)，M1 门槛见 [M1-index-performance.md](./M1-index-performance.md)。**未测量即写 ⬜，禁止估数。**

## 1. 结论（TL;DR）

| 指标 | run1 | run2 | M1 阈值 | 判定 |
|---|---:|---:|---:|---|
| MCP 命中查询 wall P95 | 13.36 ms | 14.43 ms | ≤ 30 ms | **PASS** |
| MCP 零命中查询 wall P95 | 8.94 ms | 23.62 ms（离群） | ≤ 30 ms | **PASS** |
| 首次 search（索引加载代理） | 104.24 ms | 95.10 ms | — | 代理口径，已作废（见 §7 第 3 条） |
| **官方 load_ms（T1.4 `index_stats`）** | **29–34 ms** | — | ≤ 50 ms | **PASS（余量 1.5–1.7×）** |
| seek.exe 冷启动 p50（json 变体） | 163.20 ms | 155.91 ms | ≤ 500 ms | **PASS** |

结论：**查询侧（热/零命中）与载入侧（官方 `load_ms` 29–34 ms）均已满足 M1 出口条件**；基线里 104 ms 的「首次 search」是含进程启动的代理口径，T1.4 落地后作废，不得再引用为 `load_ms`。M1 剩余的真实未达标项是**增量刷新耗时与写盘放大**（尚无度量）以及 ≥600 万条目下的查询口径（T1.5）。

## 2. 环境

| 项 | 值 |
|---|---|
| 机器 | 16 逻辑核；总内存 63.73 GiB（68.4 GB）；测量时空闲 41.42 GiB |
| OS | Microsoft Windows 11 专业工作站版 10.0.26200 |
| Shell | PowerShell 7.7.0 |
| 工具链 | cargo 1.94.1 (29ea6fb7e 2026-03-24) / rustc 1.94.1 (e408947bf 2026-03-25) |
| 仓库 | `F:\projects\rust-seek`，HEAD `3d433c3`（master ahead 9，工作树 v5.14.0 未提交） |
| GUI 写者 | PID 15936，`F:\整理\03-Rust项目\rust-seek\target\release\rust-seek.exe`（已部署 v5.13.0 构建，09:28:03 启动），**全程存活** |
| 只读读者 | 被测二进制来自工作树 v5.14.0，`RUST_SEEK_READONLY=1` + `RUST_SEEK_NO_UPDATE=1` |

构建（隔离 target，不碰被占用的 `target\release`）：

```powershell
cargo build --release --manifest-path F:\projects\rust-seek\Cargo.toml --target-dir F:\projects\rust-seek\target\verify --bins
# Finished `release` profile [optimized] target(s) in 1m 40s
```

## 3. 二进制度量

| 二进制 | 字节 | mtime | SHA256 |
|---|---:|---|---|
| `target\verify\release\rust-seek.exe` | 9,738,240 | 2026-11-30 10:13:41 | `A4A0A17EE03890CD189A26FA0E22F722018A8579B601DDB552C1B81B8FBF0F24` |
| `target\verify\release\seek.exe` | 2,670,592 | 2026-11-30 10:13:05 | `F590283D6A2B74DA5D76C1BACFE172E56F2916481FDD82FF71E5D49F1B249BE5` |

## 4. 索引缓存快照（`%LOCALAPPDATA%\rust-seek\index-v1.bin`）

| 项 | 值 |
|---|---|
| 路径 | `C:\Users\UserX\AppData\Local\rust-seek\index-v1.bin` |
| 大小 / mtime | 472,284,328 B（450.4 MiB）/ 2026-11-30 10:21:33 |
| 头部 | MAGIC `52-53-4B-49-44-58-07-00` = `RSKIDX\x07\x00`（v7），56 字节头 + usn_count |
| built_unix / 本地时间 | 1796005292 / 2026-11-30 10:21:32 |
| **item_count（条目数）** | **2,876,511** |
| dir_count（目录数） | 461,951 |
| blob_len（路径池） | 331,888,887 B |
| dir_blob_len（目录池） | 40,955,802 B |

条目数按 `src/index.rs` 的 56 字节头布局解析（`[24..32]` = item_count，`[48..56]` = dir_count），与 MCP 响应自带的 `index_entries` 一致（2,876,511）。`usn_count = 0`（USN 增量未生效）。

> 测量期间 GUI 写者重发布过一次快照：10:13:30 时 457,646,800 B（item 2,875,609）→ 10:21:33 时 472,284,328 B（item 2,876,511）。**基线数字对应后者**。

## 5. 测量方法

脚本（全部 PowerShell 7，只读，可复跑）：

```powershell
# 热查询（同进程 MCP，initialize 后：首次 search 1 次 + 每组预热 2 次丢弃 + 20 次测量）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_mcp.ps1
# 冷启动（每次新进程，2 个变体各 5 次）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_cli.ps1
# 门禁判定（PASS/FAIL/SKIP 表格 + 退出码）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\verify.ps1 -LogFile F:\projects\rust-seek\target\acceptance\verify.txt
```

口径：

- **MCP**：`.NET Process` 起 `rust-seek.exe --mcp`，stdin/stdout 换行分隔 JSON-RPC 2.0；先 `initialize`（含进程启动耗时），再 1 次「首次 search」= 索引加载代理，随后 A 命中 `{"pattern":"Cargo.toml","roots":["C:/","D:/"],"max_results":100}`、B 零命中 `{"pattern":"zzz_acceptance_no_hit_9f3a",...}` 各预热 2 次 + 测量 20 次。wall-clock 含 IPC 往返；另解析响应内层 `elapsed_ms`（服务端内部耗时）与 `scanned`（本路径为索引命中，无该字段）。
- **统计**：nearest-rank（`rank = ceil(p*N)`，1-based），与 acceptance.md 一致。
- **CLI**：`seek.exe --search "Cargo.toml" --machine --json --max 20` 与 `--search "Cargo.toml" --machine --count` 各 5 次，wall-clock = 进程启动 + 457/472 MB 缓存 mmap 载入 + 一次整盘查询；`cli-cold` 取 json 变体 p50。
- **只读性**：全部子进程 `RUST_SEEK_READONLY=1`；MCP 子进程 `exit_code=0`、`residual_after=false`、stderr 0 字节。

## 6. 原始数字（两次独立运行）

### 6.1 MCP 热查询（ms）

| 组 | 指标 | run1 | run2 |
|---|---|---:|---:|
| 命中 `Cargo.toml` | wall min / p50 / p95 / max / mean | 11.33 / **12.21** / **13.36** / 13.88 / 12.33 | 12.46 / **13.05** / **14.43** / 14.51 / 13.32 |
| 命中 | 内部 `elapsed_ms` min/p50/p95/max | 10 / 10 / 11 / 12 | 11 / 11 / 12 / 13 |
| 零命中 | wall min / p50 / p95 / max / mean | 6.83 / **7.59** / **8.94** / 9.10 / 7.73 | 7.94 / **9.19** / **23.62** / 44.34 / 11.67 |
| 零命中 | 内部 `elapsed_ms` min/p50/p95/max | 6 / 6 / 8 / 8 | 7 / 8 / 23 / 43 |
| 启动 → initialize 响应 | wall | 50.14 | 46.08 |
| **首次 search（加载代理）** | wall | **104.24** | **95.10** |

首次 search 的响应字段（run1）：`source=index, count=100, index_entries=2876511, index_age_ms=14000, elapsed_ms=101, timed_out=false`；run2：`index_age_ms=26000, elapsed_ms=91`。
命中组 `truncated=true`（100 条即达 `max_results` 早停）；零命中组 `source=index+journal`（`index_stale=true`，见 §9 第 2 条）。

### 6.2 CLI 冷启动（ms）

| 变体 | 指标 | run1 | run2 |
|---|---|---:|---:|
| `--json --max 20` | min / **p50** / p95 / max | 155.17 / **163.20** / 176.82 / 176.82 | 155.17 / **155.91** / 168.57 / 168.57 |
| `--count` | min / p50 / p95 / max | 181.26 / 183.58 / 195.62 / 195.62 | 165.71 / 182.59 / 185.01 / 185.01 |

10 次 CLI 运行退出码全为 0；`--json --max 20` 返回 count=20，`--count` 返回 100。

### 6.3 复现性

两次运行量级一致：命中 wall p50 12.21 vs 13.05（+6.9%）、零命中 p50 7.59 vs 9.19（+21%，绝对差 1.6 ms）、CLI p50 163.20 vs 155.91（−4.5%）。run2 零命中出现 1 次 44 ms 离群（p95 被拉高到 23.62），重跑即可复现量级、不可复现该单点。

## 7. 对照 M1 出口条件的结论

1. **热查询 P95 ≤ 30 ms：PASS**（13.36 / 14.43，余量 2.1–2.2×）。
   注意命中查询是 `max_results=100` 早停（`truncated=true`），只覆盖「索引里凑满 100 条」路径；**它不是全表最坏情况**。M1.2（扩展名倒排/字面量快路径）的收益应用「零命中全表扫描」或更大 `max_results` 口径另测。
2. **零命中 P95 ≤ 30 ms：PASS**（8.94 / 23.62）。内侧 6–8 ms 是 2,876,511 条目的全表线性扫描实测成本，对 30 ms 阈值余量 3.4×（run1）/ 1.3×（run2 含 1 次离群）；M1.1 Delta 层会改这条路径，届时用同一脚本对照。
3. **载入 ≤ 50 ms：PASS（官方 load_ms 29–34 ms）**。首次 search 95–104 ms = 进程启动 46–50 ms + `try_load`（mmap 472 MB 并复制 blob/items/dirs 数据段）+ 首查询约 10 ms。**M1 门槛的 `load_ms` 语义只含载入**，需 T1.4 `index_stats` 落地后用官方字段复测；若届时 `load_ms` 仍 ~90 ms，则 T1.1/T1.2 之外还需处理「载入期数据段复制」，并在 M1 文档里重新定基线。→ **T1.4 落地后复测：`load_ms = 29–34 ms`（v6/v7 缓存 mmap 零拷贝 + 两段并行 UTF-8 校验），门槛 PASS，代理口径作废。**
4. **CLI 冷启动 ≤ 500 ms：PASS**（163.20 / 155.91）。这 150–170 ms 里大部分是进程启动 + 472 MB mmap，属可接受量级；对照 M1 时应关注变化幅度而非绝对值。

## 8. 索引条目数

- **条目 2,876,511 条**、目录 461,951 个、路径池 331,888,887 B、缓存 472,284,328 B（450.4 MiB）。
- 来源：56 字节头解析（`MAGIC=RSKIDX\x07\x00`，`[24..32]=item_count`、`[48..56]=dir_count`）+ MCP 响应 `index_entries` 两边一致；`bench_mcp.ps1` / `bench_cli.ps1` 的 JSON 里都带 `cache.before/after`。
- 口径说明：条目含**目录**（v7 起目录也进条目表，`size` 最高位标记），并非纯文件数。

## 9. Caveats（引用数字前必读）

1. **GUI 写者活跃**：PID 15936 全程在跑，测量窗口内重发布过快照（457.6 MB → 472.3 MB，item 2,875,609 → 2,876,511），`index_age_ms` 仅 14–26 s。数字属「写者在线 + 快照接近最新」场景；写者退出后读者会转写者，口径变化。
2. **零命中走 `index+journal`**：`suspicious_miss` 因 `dirty-since` 标记判定 stale，回放写者日志脏目录；纯 `source=index` 只在无未发布脏变更时出现。绝对差通常在 1–2 ms 量级，但必须在报告里写明来源。
3. **命中查询早停**：`max_results=100` 且 `truncated=true`，不含全表扫描；不要拿 12 ms 代表最坏情况（最坏情况看零命中 6–8 ms 内部耗时）。
4. **加载是代理口径**：首次 search = 启动到 initialize（46–50 ms，含进程启动）+ 载入 + 首查询（~10 ms）。M1 的 `load_ms` 是 T1.4 新增 stats 字段，**本文件不冒充**。
5. **CLI 与 MCP 口径不同**：`--machine` 在本机展开 4 盘（C:、D:、E:、F:），MCP 只查 `C:/`、`D:/`；两者不可横向比。
6. **离群**：run2 零命中尾部 1 次 44.34 ms（GUI 发布/IO 抢占），p50 不受影响；报告 p95 时同时给 p50 与 max。
7. **页缓存冷热**：首次 search 前该二进制未跑过（页缓存冷），CLI 5 次连续则热；换机/换时间绝对值会变，**对照必须同机同快照**。
8. **只读性已验**：全部子进程 `RUST_SEEK_READONLY=1`；MCP `exit=0`、无残留（`Get-Process` 仅剩 GUI 15936）、stderr 0 字节；缓存 mtime 在窗口内的变化只由 GUI 写者造成。
9. **未做**：`cargo test`（不在本切片）、`index_stats.load_ms` / `last_refresh_ms` / `publish_bytes`（T1.4 未实现）、5000 文件合成树一致性（M1 出口项，非基线职责）。

## 10. 复现清单

```powershell
# 1) 隔离构建（必须，target\release 被 GUI exe 占用）
cargo build --release --manifest-path F:\projects\rust-seek\Cargo.toml --target-dir F:\projects\rust-seek\target\verify --bins
# 2) 基线（各跑两次，产物落 target\acceptance）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_mcp.ps1
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_cli.ps1
# 3) 门禁
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\verify.ps1 -LogFile F:\projects\rust-seek\target\acceptance\verify.txt
# 4) 残留自查（应只剩 GUI 15936）
Get-Process -Name 'rust-seek','seek' -ErrorAction SilentlyContinue | Select-Object Id,Path
```

产物：`scripts/acceptance/{bench_mcp,bench_cli,verify}.ps1`、`target/acceptance/{baseline-mcp,baseline-mcp.run2,baseline-cli,baseline-cli.run2}.json`、`target/acceptance/verify.txt`（另有 smoke-*.json 为脚本联调残留，可删）。

## 10.5 部署后复测（2026-11-30 15:40，部署构建 sha256 D9C537C5…30E0）

同脚本、同机、真实索引（约 294.6 万条目、缓存 449 MB）：

| 指标 | 基线（部署前） | 部署后（T1.3+T1.1a+T2.2+T2.3+T4.1） |
|---|---:|---:|
| MCP 命中查询 P95 | 13.36 ms | **15.23 ms** |
| MCP 零命中 P95 | 8.94 ms | **4.78 ms**（delta overlay 后更快，零命中不再回放 journal） |
| 官方 `load_ms` | 29–34 ms | **30 ms** |
| CLI 冷启动 P50 | 163.20 ms | 163.20 ms（未变，同一基线文件） |
| 门禁结果 | hot/zero/load PASS，cli PASS | **4 PASS / 0 FAIL（exit 0）** |

原始数据：`target/acceptance/round4-mcp.json`。命中查询 P95 从 13.36 → 15.23 ms 的 +14% 属正常波动范围（同口径绝对值余量仍有 2×），但属于「需要盯住」的回归信号：delta overlay 会给每次查询增加一次过滤，T1.1b 实现时必须复用同一脚本对照。

## 11. 追加实测（Lead，2026-11-30 10:34–10:36）：写者常驻开销

基线测量时 GUI 写者全程存活，但它的**常驻开销**本身是一个独立指标，本次补测（GetProcessTimes 差分 30 s）：

| 项 | 实测 |
|---|---|
| GUI 写者 CPU（30 s 窗口，机器仍在被活跃使用） | **37.55 s CPU / 30.0 s wall = 125% 单核** |
| 写者 WorkingSet | 575–624 MB |
| 缓存重发布 | publish-stamp 10:33:37 → 10:35:38；缓存 458,665,240 B → 471,079,728 B（约 **每 2 分钟重写 460 MB ≈ 3.8 MB/s 持续写盘**） |
| 变更日志 | journal-v1.txt 在两分钟内涨到 666,073 B（约数千脏目录），随后被发布复位为 2.7 KB 头 |
| 全盘巡 | refresh-stamp 停在 09:28，说明窗口内没有触发整盘重建 → **CPU 不是全盘巡，而是高频增量刷新 + 整份缓存重发布** |

结论（对规划的影响）：
1. **写盘放大在真实场景被证实**：460 MB / 2 min 的整份重写是 M1.1a（发布增量段）的直接依据；M1 写盘门槛（1000 次变更 ≤ 20 MB）应按「常态每分钟 ≤ 5 MB」重述，并在 stats 里用 publish_bytes 机测。
2. **常驻 CPU 125% 是 M2 的首要验收对象**：即使机器在活跃使用，后台维护也不该持续吃满一个核。M1.4 stats + M2 档位要能回答「现在在干什么、为什么」，并把它压到空闲 ≤2%、活跃使用 ≤10%。
3. 该数字来自**已部署 v5.13.0 构建**（非当前 v5.14.0 工作树）。M1.4 落地后必须用同一方法复测新二进制（写者模式），否则不能声称改善。
4. 复测方法（可随时重跑）：

    $p = Get-Process -Id <gui-pid>; $c0=$p.CPU; $t0=Get-Date; Start-Sleep 30; $p.Refresh()
    "{0:P1} of one core" -f (($p.CPU-$c0)/((Get-Date)-$t0).TotalSeconds)
    Get-ChildItem (Join-Path $env:LOCALAPPDATA 'rust-seek') -File | Select Name,Length,LastWriteTime

