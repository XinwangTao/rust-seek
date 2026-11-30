# 大规模合成索引热查询基线（T1.5：600 万条目口径）

> 目的：补上 288 万真实索引不足的 M1 出口口径——**M1 门槛要求「≥600 万条目合成索引」上热查询与零命中 P95 ≤ 30 ms**
> （见 [acceptance.md](./acceptance.md) 第 3 节、[M1-index-performance.md](./M1-index-performance.md) 第 4 节）。
> 本文件全部数字来自同一台机、同一二进制、同一份合成缓存快照的实测原始 JSON，
> 产物在 `target/acceptance/scale-mcp-6000000*.json`，**未测量一律留空，禁止估数**。
>
> 脚本：`scripts/acceptance/make_synthetic_index.ps1`（造缓存）、`scripts/acceptance/bench_scale.ps1`（测量）。
> 对照基线：[baseline.md](./baseline.md)（288 万真实索引，hit P95 13.36 ms / zero P95 8.94 ms）。

## 1. 结论（TL;DR）

| 指标（600 万条目，合成索引） | run1 | run2 | run3（重建 fixture） | M1 阈值 | 判定 |
|---|---:|---:|---:|---:|---|
| 命中查询 wall P95 | **7.69 ms** | **8.81 ms** | **8.41 ms** | ≤ 30 ms | **PASS**（余量 3.4–3.9×） |
| 零命中查询 wall P95 | **8.17 ms** | **9.04 ms** | **11.99 ms** | ≤ 30 ms | **PASS**（余量 2.5–3.7×） |
| 请求内 `elapsed_ms` P95（命中 / 零命中） | 6 / 7 | 8 / 8 | 7 / 10 | — | 服务端内部耗时远低于 wall（wall 含 IPC 往返） |
| 密集命中（早停口径）wall P95 | 1.78 ms | 1.91 ms | 2.48 ms | — | 补充口径，非门槛 |
| 进程启动 → initialize | 53.7 ms | 60.5 ms | 70.7 ms | — | 含进程启动 |
| 首次 search（加载代理） | 46.5 ms | 49.2 ms | 47.9 ms | ≤ 50 ms（`load_ms`，口径不符） | **不作判定**，见第 7 节 |
| 进程峰值 WS | 358.9 MiB | 358.9 MiB | 359.9 MiB | — | ≈ 360 MB 缓存 mmap 常驻 |

**结论：当前代码（v5.14.0，sha256 A4A0A17E…F24）在 600 万条目合成索引上，热查询与零命中 P95 均 ≤ 30 ms，
门槛余量 2.5–3.9×，M1 的查询侧出口条件在目标规模上成立。**

三点必须写清楚的差异（否则会误读成「比 288 万更快」）：

1. **本口径的命中查询是全表扫描**（`0001234` 只命中 12 条，未达 `max_results=100`，无早停），
   而 [baseline.md](./baseline.md) 的命中查询 `Cargo.toml` 命中 100 条即早停。本口径更接近最坏情况。
2. 合成路径短（15–28 B）且扩展名单一（`.dat`），比真实索引（平均约 115 B/条、扩展名数百种）**对缓存与匹配更友好**，
   绝对值不可跨口径横向比较，只能各自对照自己的阈值。
3. 首次 search 的加载测量是在**页缓存热**条件下取的（fixture 刚由本脚本写出），属乐观值。

## 2. 方法

### 2.1 隔离机制（为什么不碰真实索引）

- 缓存路径 = `%LOCALAPPDATA%\rust-seek\index-v1.bin`（`src/index.rs:3929-3936`）。
  因此给子进程设 `LOCALAPPDATA=<OutDir>` 即可让 `rust-seek.exe --mcp` 读合成缓存，
  真实缓存目录完全不参与（脚本另有护栏：`OutDir` 解析结果等于真实缓存路径时直接拒绝执行）。
- 只读读者：子进程另设 `RUST_SEEK_READONLY=1`（`src/index.rs:1104` 判定 reader 模式）+
  `RUST_SEEK_NO_UPDATE=1`（`src/updater.rs:90`）。读者只 mmap 快照，不建库、不刷新、不落盘
  （`ensure_mapped`，`src/index.rs:1132-1153`）。实测运行前后隔离目录**逐字节未变**（`isolated_dir_unchanged=true`）。
- 真实缓存 `C:\Users\UserX\AppData\Local\rust-seek\index-v1.bin` 由运行中的 GUI（PID 15936）持有；
  每次运行前后都记录其 size/mtime 做对照。窗口内若变化只可能来自 GUI 写者重发布（见第 8 节第 1 条）。

### 2.2 协议与统计口径

`bench_scale.ps1` 用 `.NET Process` 起 `rust-seek.exe --mcp`，stdin/stdout 换行分隔 JSON-RPC 2.0：

1. `initialize`（记录进程启动 → initialize 响应耗时）；
2. 首次 `search_files`（= 索引 mmap 载入 + 校验 + 首查询的代理口径）；
3. 三组查询，各预热 2 次（丢弃）+ 测量 20 次：

| 组 | pattern | roots | max_results | 说明 |
|---|---|---|---:|---|
| `hit` | `0001234` | `["C:/","D:/"]` | 100 | 命中 12 条 → **全表扫描**（无早停） |
| `zero` | `zzz_no_hit_scale` | `["C:/","D:/"]` | 100 | 零命中 → **全表扫描**，M1 门槛组 |
| `dense` | `0001` | `["C:/","D:/"]` | 100 | 命中 100 条即早停，`truncated=true`（补充口径） |

统计：nearest-rank（`rank = ceil(p*N)`，1-based），与 `acceptance.md` / `baseline.md` 一致；
wall 含 IPC 往返；另解析响应内层 `elapsed_ms`（服务端内部耗时）。索引命中路径的响应**没有 `scanned` 字段**
（只有 walk 路径才有），JSON 里显式记为 `null`。

### 2.3 第一要务：证明合成缓存真的被加载（禁止把 walk/建库当成绩）

每次响应（含预热）都做四项断言，任一不满足立即 FAIL 并打印完整原始响应后退出码 1：

| 断言 | 期望值 | 依据 |
|---|---|---|
| `source == "index"` | 纯索引路径（非 `walk` / `index+journal`） | `src/mcp.rs:253-271` |
| `index_entries == 缓存头 item_count` | 6,000,000 | `src/mcp.rs:258` ← `index.items().len()` |
| `index_built_at == built_unix 的本地分钟串` | 与缓存头一致（如 `2026-11-30 10:43`） | `src/mcp.rs:264`（`fmt_time` 只到分钟） |
| `index_state == "ready"` | 索引已在内存 | `src/index.rs:1019-1028` |

另按组校验 `count`：`hit ≥ 1`、`zero == 0`、`dense == 100 且 truncated == true`。
实测三组 `sources` 均为 `["index"]`，零命中组**没有**退化成 `index+journal`（原因见第 8 节第 4 条）。

### 2.4 fixture 新鲜度（否则测不到纯索引路径）

只读读者用 `built_unix` 判「写者是否名存实亡」（`suspicious_miss`，`src/index.rs:970-1004`，
`READER_STALE_MS = 180 s`，`src/index.rs:978`）。合成缓存没有写者，**快照超龄就会被判 stale**，
零命中查询将退回 journal 回放 / 整盘遍历兜底（`source` 不再是 `index`），测到的就不是索引路径。

因此 `bench_scale.ps1` 在测量前检查缓存年龄：`> -MaxCacheAgeSec`（默认 120 s）时先用
`make_synthetic_index.ps1` **重建 fixture**（明确的准备步骤，不是测量步骤，JSON 里记
`fixture.fixture_rebuilt_before_run`）。run3 就是这条路径的实证（`built_unix` 距今 3 s、`rebuilt=true`，
三组仍全部 `source=index`）。`-NoRegenerate` 可关闭该行为，超龄时直接报错而不是静默测错口径。

## 3. 缓存格式依据与合成参数

### 3.1 格式依据（全部对照 `src/index.rs`）

| 项 | 值 | 依据 |
|---|---|---|
| MAGIC | `52 53 4B 49 44 58 07 00`（`RSKIDX\x07\x00`，v7） | `src/index.rs:49` |
| 头长 | `HDR_V5 = 64`（56 字节头 + `usn_count`） | `src/index.rs:56-58` |
| 头字段 | `built_unix[8..16]` / `blob_len[16..24]` / `count[24..32]` / `flags[32..40]`（bit0=complete）/ `dir_blob_len[40..48]` / `dir_count[48..56]` / `usn_count[56..64]` | `src/index.rs:4281-4296`（写入）、`4126-4138`（读取） |
| 段布局 | `blob → pad8 → items(32B×count) → dir_blob → pad8 → dirs(16B×dir_count) → [usn]`，**文件总长必须恰等于 dirs 末尾** | `src/index.rs:4141-4155`（`dirs_end + usn_count*24 == buf.len()` 否则整份作废） |
| Item | `path_off u32, path_len u32, name_off u32, name_len u32, size u64, mtime u64` | `src/index.rs:169-179`、`ITEM_BYTES=32`（`139`）、编译期断言 `232` |
| 目录标记 | `ITEM_FLAG_DIR = 1 << 63`（目录条目 `size` 最高位置位，真实大小 0） | `src/index.rs:182-195` |
| DirRec | `path_off u32, path_len u32, mtime u64`，`DIR_BYTES=16` | `src/index.rs:197-204`、`140` |
| 升序要求 | items 按完整路径字符串升序（`prefix_bounds` 用二分区间，`src/index.rs:934-952`）；dirs 同样升序 | `src/index.rs:934-952`、`954-965` |
| 载入校验 | 偏移必须在 blob 内且落在 UTF-8 边界；blob/dir_blob 全段校验 UTF-8 | `src/index.rs:4063-4072`、`4157-4166` |

### 3.2 合成参数（`make_synthetic_index.ps1` 默认值）

| 项 | 值 |
|---|---|
| 条目数 | **6,000,000**（含目录条目） |
| 目录条目 / 文件条目 | 5,995 / 5,994,005（每个目录 1 条目录条目 + 约 1000 条文件条目） |
| 路径形态 | `C:/syn/<d8>/<f8>.dat`（15 B / 28 B）与 `D:/syn/...`；`d8` = 8 位目录号（按盘连续），`f8` = 8 位**全局**文件号 |
| 盘分布 | C: / D: 各一半目录（C: 2997 个目录，D: 2998 个） |
| 文件 size / mtime | 1024 / `built_unix`（目录条目 size = `1<<63`，mtime 同） |
| 布局推算 | blob 167,922,065 B（160.14 MiB）/ items 183.11 MiB / dir_blob 89,925 B / pad1=7 / pad2=3 |
| 文件总长 | **360,107,984 B（343.43 MiB）** |
| flags | `1`（complete） |
| usn_count | `0`（无水位段） |

**升序是直接写出来的，不是排出来的**：目录号与文件号都是定宽零填充，因此
`<目录条目>` < `<该目录下的文件>`（前缀短者先），且全局字典序天然成立。
生成器按此顺序一次顺序写 blob → items，600 万条**未做任何排序**（`Sort-Object` 600 万条既慢又吃内存）。
写入器是内嵌 C#（`Add-Type`），单遍 `FileStream` 顺序写：**生成耗时 0.84–1.04 s**。

### 3.3 生成后自检（脚本自身执行，任一不符即失败）

读回整份文件并校验：magic / 头字段 / `dirs_end == 文件长度` / blob 与 dir_blob 全 ASCII（⇒ 合法 UTF-8）/
items **严格**升序（逐条 compare）/ dirs 严格升序 / 每条 `path_off+path_len` 与 `name_off+name_len` 在界内 /
`name` 不含 `/` / 条目形状（目录 = 8 B 名 + 15 B 路径，文件 = 12 B 名 + 28 B 路径）/
items 中的目录条目数 == `dir_count`。600 万条目自检耗时 **约 0.9–1.0 s**。

实际输出（当前 fixture）：

```
magic = 52 53 4B 49 44 58 07 00 (RSKIDX v7)  OK
blob_len = 167922065 / item_count = 6000000 / flags = 1 (bit0 complete = True)
dir_blob_len = 89925 / dir_count = 5995 / usn_count = 0
layout: pad1 = 7 / items_start = 167922136 / dir_blob_start = 359922136 / pad2 = 3 / dirs_start = 360012064 / dirs_end = 360107984
file length self-consistent = 360107984 B  OK
blob ASCII-only (=> valid UTF-8)  OK
items strictly ascending  OK (6000000 items: dirs 5995 + files 5994005)
first item = C:/syn/00000000
last  item = D:/syn/00005994/05994004.dat
dirs strictly ascending  OK (5995 dirs)
ALL CHECKS OK
```

> 落地过程如实记录：首版 `Verify` 忘了跳过 blob 与 items 之间的 `pad1=7`、items 与 dirs 之间的 `pad2=3`，
> 被自检当场抓出（`item[0] name out of path`），修正后 100k 冒烟与 600 万正式生成均通过。
> 这正是「读回自检」要拦的那类格式错误。

## 4. 环境

| 项 | 值 |
|---|---|
| 机器 | 16 逻辑核；总内存 63.73 GiB；F: 可用 173.2 GiB（一次 fixture 占 343.43 MiB） |
| OS | Microsoft Windows 11 专业工作站版 10.0.26200 |
| Shell | PowerShell 7.7.0 |
| 被测二进制 | `F:\projects\rust-seek\target\verify\release\rust-seek.exe`，9,738,240 B，mtime 2026-11-30 10:13:41，v5.14.0，sha256 `A4A0A17EE03890CD189A26FA0E22F722018A8579B601DDB552C1B81B8FBF0F24` |
| 合成缓存 | `F:\projects\rust-seek\target\synthetic\rust-seek\index-v1.bin`，360,107,984 B |
| 真实缓存 | `C:\Users\UserX\AppData\Local\rust-seek\index-v1.bin`，GUI 写者 PID 15936（**本切片未触碰**） |
| 读者模式 | `LOCALAPPDATA=<synthetic>` + `RUST_SEEK_READONLY=1` + `RUST_SEEK_NO_UPDATE=1` |
| 规模降级 | **无**：600 万条目一次跑通（文件 343.43 MiB，F: 余量 173 GiB，items/blob 校验与三次测量均未受内存/磁盘限制） |

## 5. 原始数字

### 5.1 三次运行总览

| 项 | run1 | run2 | run3 |
|---|---|---|---|
| 产物 | `scale-mcp-6000000.json` | `scale-mcp-6000000.run2.json` | `scale-mcp-6000000.rebuild-check.json` |
| 时间戳 | 10:44:02 | 10:44:04 | 10:45:12 |
| fixture `built_unix` 年龄 | 55 s | 57 s | **3 s（测量前重建）** |
| fixture sha256 | `B97104D4…9F1` | `B97104D4…9F1` | `D6E89969…D08` |
| 条目数（响应 `index_entries`） | 6,000,000 | 6,000,000 | 6,000,000 |
| 各组 `sources` | 全 `index` | 全 `index` | 全 `index` |
| 子进程退出码 / 残留 / stderr | 0 / 无 / 0 B | 0 / 无 / 0 B | 0 / 无 / 0 B |
| 隔离目录运行前后 | 未变 | 未变 | 未变 |
| 真实缓存本窗口内 | 未变 | 未变 | 未变 |
| 峰值 WS | 358.94 MiB | 358.86 MiB | 359.86 MiB |

> fixture 由 bench 在超龄时重建，`built_unix` 不同 ⇒ 文件 sha256 不同（同一 `built_unix` 下生成字节级可复现）；条目数、布局与尺寸不变。上表 sha 是该次运行实际加载的那份缓存。

### 5.2 各组 wall / 内部耗时（ms）

| 组 | 指标 | run1 | run2 | run3 |
|---|---|---:|---:|---:|
| `hit`（全表扫描） | wall min / **p50** / **p95** / max / mean | 6.44 / **6.98** / **7.69** / 7.70 / 7.04 | 7.16 / **7.88** / **8.81** / 9.34 / 7.95 | 6.77 / **7.59** / **8.41** / 9.42 / 7.70 |
| `hit` | 内部 `elapsed_ms` min / p50 / p95 / max | 5 / 6 / 6 / 7 | 6 / 6 / 8 / 8 | 6 / 6 / 7 / 8 |
| `hit` | count / truncated | 12 / false | 12 / false | 12 / false |
| `zero`（全表扫描） | wall min / **p50** / **p95** / max / mean | 7.14 / **7.43** / **8.17** / 9.42 / 7.60 | 7.63 / **8.15** / **9.04** / 10.69 / 8.36 | 7.70 / **9.42** / **11.99** / 15.52 / 9.89 |
| `zero` | 内部 `elapsed_ms` min / p50 / p95 / max | 6 / 6 / 7 / 8 | 6 / 7 / 8 / 9 | 6 / 8 / 10 / 14 |
| `zero` | count / truncated | 0 / false | 0 / false | 0 / false |
| `dense`（100 条早停） | wall min / p50 / **p95** / max / mean | 1.09 / 1.32 / **1.78** / 2.03 / 1.42 | 1.10 / 1.40 / **1.91** / 2.10 / 1.47 | 1.23 / 1.49 / **2.48** / 3.40 / 1.65 |
| `dense` | 内部 `elapsed_ms` min / p50 / p95 / max | 0 / 0 / 1 / 1 | 0 / 0 / 0 / 1 | 0 / 0 / 1 / 1 |
| `dense` | count / truncated | 100 / true | 100 / true | 100 / true |

### 5.3 启动与加载代理

| 指标（ms） | run1 | run2 | run3 |
|---|---:|---:|---:|
| 进程启动 → `initialize` 响应 | 53.73 | 60.53 | 70.72 |
| **首次 search（加载代理）** | **46.48** | **49.25** | **47.94** |
| 首次 search 内部 `elapsed_ms` | 43 | 46 | 45 |
| 首次 search 响应 | `source=index, count=12, index_entries=6000000, index_built_at=<缓存头>, truncated=false` | 同左 | 同左 |

首次 search 减去同口径查询内部耗时（约 6 ms）⇒ **mmap 载入 + UTF-8 平行校验 ≈ 37–43 ms**（页缓存热，见第 8 节第 3 条）。

### 5.4 可复现性

三次运行量级一致：hit wall P95 7.69 / 8.81 / 8.41 ms（极差 1.12 ms），zero wall P95 8.17 / 9.04 / 11.99 ms
（run3 的 zero 尾部略高，`index_age_ms` 仅 5 s、页面刚由重建写过，属噪声不是趋势）。
内部 `elapsed_ms` P95 全在 6–10 ms 区间，比 wall 小 1–2 ms（IPC + PowerShell 读行的固定开销）。

## 6. 与 288 万真实索引基线的对比

| 指标 | 288 万真实索引（[baseline.md](./baseline.md) run1 / run2） | 600 万合成索引（本文件 run1–run3） | 说明 |
|---|---:|---:|---|
| 命中 wall P95 | 13.36 / 14.43 ms | **7.69 / 8.81 / 8.41 ms** | 口径不同：基线命中 100 条早停，本口径 12 条**全表扫描** |
| 零命中 wall P95 | 8.94 / 23.62 ms | **8.17 / 9.04 / 11.99 ms** | 同为全表扫描；本口径 `source=index`（基线是 `index+journal`） |
| 内部 `elapsed_ms` P95（零命中） | 8 / 23 ms | 7 / 8 / 10 ms | 服务端成本 |
| 首次 search（加载代理） | 104.24 / 95.10 ms | 46.48 / 49.25 / 47.94 ms | **不可直接比较**：本口径页缓存热、路径池更小（167.9 MB vs 331.9 MB） |
| 进程启动 → initialize | 50.14 / 46.08 ms | 53.73 / 60.53 / 70.72 ms | 量级一致 |

解读（严格区分「更快」和「更便宜」）：

1. **条目数翻倍但查询数字更低，原因是口径与数据形状，不是代码变快**：合成路径短、扩展名单一、
   `name` 与 `path` 几乎同长，`memcmp`/正则的代价更低；并且本口径命中查询是 12 条的全表扫描，
   比基线的「凑满 100 条即停」扫得更彻底，但单条匹配更廉价。
2. 因此**本文件不用于证明「比基线快」**，只用于证明「在 ≥600 万条目规模上，P95 仍远低于 30 ms 门槛」。
   与基线的横向对照按 acceptance.md 第 4 节的红线执行：回退 > 10% 才阻塞，
   而那需要同口径重跑（本切片不修改源码，故不做 A/B）。
3. 零命中组本口径是纯 `source=index`（内部 6–10 ms），基线是 `index+journal`（内部 6–23 ms）。
   两者都满足 ≤30 ms；纯索引值才是 M1.1 Delta 落地后要对照的「当前基线」。

## 7. 判定

- **热查询 P95 ≤ 30 ms：PASS**。600 万条目、全表扫描口径下 7.69 / 8.81 / 8.41 ms，余量 3.4–3.9×。
- **零命中 P95 ≤ 30 ms：PASS**。8.17 / 9.04 / 11.99 ms，余量 2.5–3.7×。
- **首查（加载代理）≤ 50 ms：不作判定**。46.5–49.2 ms 是「进程已起 + 页缓存热」条件下的
  「mmap + UTF-8 校验 + 首查询」；M1 门槛的 `load_ms` 语义只含载入，且需要 T1.4 的 `index_stats` 官方字段
  （当前 `src/mcp.rs` 无该字段）。数字不冒充 `load_ms`，也不据此判 PASS/FAIL。
- 另外两点**未覆盖**（本切片范围外）：增量刷新 P95 ≤ 15 ms（需要写者/监听路径）、
  `index_stats` 全部字段（T1.4 未实现）。

## 8. Caveats（引用数字前必读）

1. **GUI 写者仍在跑**：真实缓存窗口内的 size/mtime 变化只由 GUI（PID 15936）重发布造成；
   本切片所有子进程都用 `LOCALAPPDATA` 隔离，运行前后真实缓存的 size/mtime 在**每次运行内**均未变
   （JSON `real_cache.unchanged_during_run=true`），隔离目录逐字节未变。
2. **合成数据形状失真**：路径 15–28 B（真实平均约 115 B）、扩展名单一 `.dat`、目录最大 1000 文件、
   全机仅 5,995 个目录（真实 461,951 个）。真实场景的 blob 更大、目录表更宽，
   `prefix_bounds` 的二分区间定位与页访问会更分散。**绝对数字偏乐观。**
3. **页缓存热**：fixture 由本脚本在测量前数秒写出，首次 search 的 mmap 页几乎全在 OS 页缓存里，
   所以 46–49 ms 是**乐观值**；基线 95–104 ms 的 472 MB 缓存页缓存偏冷（且主 GUI 在持续写）。
   真正的 `load_ms` 必须在 T1.4 落地后用官方字段、在同一页缓存状态下测。
4. **零命中为什么是纯 `index` 而不是 `index+journal`**：读者判 stale 依赖同目录 `dirty-since` 标记
   （`dirty_after_snapshot`，`src/index.rs:113-121`）；合成目录里没有该文件 ⇒ 不判 stale；
   且 `index_age_ms`（56–59 s / 5 s）远小于 `READER_STALE_MS = 180 s`。若 fixture 超龄，
   这个组会退化成 `index+journal` 甚至 walk——所以 bench 会在 120 s 时重建 fixture（见 2.4 节）。
5. **`scanned` 为 null**：索引命中响应不含该字段（只有 walk 路径才有），与基线口径一致，不是漏测。
6. **命中查询不是最坏情况的上界**：`max_results=100` 但只命中 12 条，所以确实扫了全表；
   但真实全表最坏情况还要叠加大路径池的 cache miss，见第 2 条。
7. **幂等/安全**：`make_synthetic_index.ps1 -Clean` 只删 `<OutDir>\rust-seek` 下的 `index-v1.bin` 与 `*.tmp`，
   不碰其它目录；两个脚本都会在 `OutDir` 指向真实缓存时直接拒绝执行。
8. **未做**：`cargo test`、真实索引同口径 A/B、`-Clean` 的实机删除演练（脚本逻辑已审阅但未在 343 MB fixture 上执行，
   避免误删待复跑数据）、冷页缓存条件下的载入测量（需清 OS 页缓存，超出只读权限范围）。

## 9. 复现清单

```powershell
# 1) 造 600 万条目合成缓存（默认 -OutDir F:\projects\rust-seek\target\synthetic）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\make_synthetic_index.ps1
#    → target\synthetic\rust-seek\index-v1.bin（360,107,984 B），自带读回自检

# 2) 测（默认产物 target\acceptance\scale-mcp-6000000.json；超龄 fixture 会自动重建）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_scale.ps1
#    复跑第二次（换产物名，避免覆盖）
pwsh -NoProfile -File F:\projects\rust-seek\scripts\acceptance\bench_scale.ps1 `
     -OutFile F:\projects\rust-seek\target\acceptance\scale-mcp-6000000.run2.json

# 3) 残留自查（应只剩 GUI 15936；不应出现 bench 拉起的 --mcp 进程）
Get-Process -Name 'rust-seek','seek' -ErrorAction SilentlyContinue | Select-Object Id,Path
```

产物：`scripts/acceptance/{make_synthetic_index,bench_scale}.ps1`、
`target/synthetic/rust-seek/index-v1.bin`（343.43 MiB，可 `-Clean` 回收）、
`target/acceptance/scale-mcp-6000000*.json`。
