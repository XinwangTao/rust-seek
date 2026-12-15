# M6 · 部署版本漂移（机器上跑的是 v6.1.0，落后 master 十天）

> 用途：下次「rust-seek 又吃 CPU 了 / 又卡了」时，**先花 10 秒确认部署的二进制是不是当前 master 构建的**，再谈优化。
> 事实来源：2026-12-11 本机实测（部署 exe 指纹、`%LOCALAPPDATA%\rust-seek\stats.json` / `qos.json` / `journal-v1.txt`）
> + `git log`（`D:\Project\rust-seek`）。行号会变，**字段名、提交短哈希、路径才是锚点**。
> 配套脚本：`scripts/verify-deployed-build.ps1`（只读，一条命令出 `VERDICT=OK|STALE|UNKNOWN`）。

## 0. 一句话结论

不是新代码慢，是**部署的二进制没跟上仓库**：机器上跑的是 v6.1.0（2026-12-01 构建），
落后 master 的 2026-12-08/09 那批修复，于是「journal 写放大 + 索引维护活锁」的原始形态被原样跑了一遍。
本文只记录**根因与检测手段**；部署动作与前后测量由 Lead 执行，本文不声称「已修复 CPU」。

## 1. 现象（用户视角）

| 观测项 | 实测值 | 说明 |
|---|---|---|
| 4 小时累计 CPU 时间 | **2,083 s** | ≈ 14.5% 单核持续占用，用户报「4 小时吃了 2083 秒 CPU」 |
| 单线程 CPU | **0.92 核** | 16 核机器上整机只有 ≈5.8%，**单看整机百分比会漏判** |
| 进程 | 2 个 `rust-seek.exe`（PID 23900 / 28624，启动于 2026-12-11 10:27 / 10:30） | 都指向部署位；进程启动时间早于部署位被替换的时间（见 §5.1），**在跑的是旧映像** |

## 2. 证据

### 2.1 journal 里 99.6% 是「永远不会被索引的目录」

| 指标 | 事故快照（2026-12-10/11） |
|---|---|
| `journal-v1.txt` 行数 | **17,344** |
| 其中被排除规则命中的行 | **17,270（99.6%）** |
| 压缩后唯一目录 | **13** |

Top churn（按行数）：`.gradle/caches` **6,896**、`.cache` **2,221**，其余为零散缓存/构建目录。
⇒ 这 17,270 条脏事件进队后**必然被剪枝掉**，除了把 journal 撑大、让维护轮空转，没有任何产出。
master 的 `dir_key_is_pruned`（`src/index.rs`）就是在**入口**把这类目录丢掉（`journal 不再为永不索引的目录记账`）。

### 2.2 维护侧追不上（活着但空转）

| 字段（`stats.json`） | 实测 | 判读 |
|---|---|---|
| `pending_dirty` | 在 **1.0–2.0 万** 之间摆动（15:52 复测 11,662） | 脏队列长期上万 = 消费速度 < 产生速度 |
| `sweeps_deferred` | 1,454 | 维护在持续自我退避 |
| `refresh_skipped` / `slot_busy` | 249 / 344 | 维护轮被占满、跳过 |
| `publish_count` | 2 | 长时间几乎不发布（脏的没变成可查的） |

补充铁证：这份 `stats.json` **根本没有** `journal_bytes` / `journal_cap` / `journal_base` /
`need_full_scan` / `dirty_dropped_total` / `dirty_overflowed_total` / `build_paced` 这些字段——
它们是 38ea36b 才加进 `IndexStats` 的。**写出这个文件的进程早于 38ea36b**。

### 2.3 QoS 档位在 15% 阈值附近抖动，且 Turbo 不限速

`qos.json` 在 2026-12-11 15:47–15:49 的 2 分 19 秒里翻转 **8 次**：

| 切换 | `cpu_pct` | `reason` |
|---|---|---|
| turbo → balanced | 8.7 / 18.4 / 15.6 / 17.0 | `conservative_immediate` |
| balanced → turbo | 14.2 / 9.9 / 11.1 / 10.7 | `eager_upgrade_5s` |

阈值是 `telemetry::CPU_TURBO_BELOW_PCT = 15.0`（单点、无迟滞）；`qos::factor_for` 里
**Turbo 的 pace 倍数 = 0（不限速）**、Balanced = 1、Eco = 10、Freeze = 100。
⇒ 「越闲越跑满 → 跑满触发降档 → 降档后变闲 → 升回 Turbo」的自我振荡，
CPU 消耗的正是本可以用来收敛 `pending_dirty` 的那部分。

### 2.4 部署二进制指纹

| 项 | 值 |
|---|---|
| 路径 | `C:\Users\Administrator\rust-seek\target\release\rust-seek.exe` |
| `--version` | `rust-seek 6.1.0` |
| 大小 / mtime | 10,736,128 B / `2026-12-10T16:16:40`（事故期间） |
| sha256 | `56C3113436BFEA86AA240FFF820132A88967854491AE24B1E289C617991EFF19`（事故期间） |
| 仓库 HEAD（同一时刻） | `a386d84`，2026-12-10T13:14:14，`v6.1.0-20-g…` |

### 2.5 关键判据：二进制里没有 12-08 之后才有的字符串

`dirty_dropped_total` 是 38ea36b 新增的 stats 字段名，在 release 二进制里是**字符串字面量**：

| 二进制 | `dirty_dropped_total` |
|---|---|
| 部署位 exe | **ABSENT** |
| 仓库 `target\release\rust-seek.exe`（2026-12-10 13:31 构建） | **FOUND@9,240,649** |

⇒ 部署二进制确实早于 38ea36b，不是「同一份代码的另一次构建」。

## 3. 根因

1. **部署 v6.1.0 缺 2026-12-08/09 的全部修复**，其中直接相关的是：
   - `38ea36b` journal 写放大 + 索引维护活锁根治：**入口过滤**（`dir_key_is_pruned`）、
     内存去重缓冲（4096 条 / 500 ms）、相对阈值压缩、撞 cap 先压缩不早退；
   - `f715953` journal 压缩改**相对阈值**（把 O(n) 全量重写变成 O(新增)）；
   - `596c721` **假全屏误判**修复（`QUNS_BUSY(2)` 不再折叠成 fullscreen）+ `usn` PollBackoff 200→1000 ms；
   - `a386d84` 发布节奏 T2.3（Eco/Freeze 时推迟发布、块边界让出）。
2. **入口不过滤**：旧二进制对每个事件都先记账再判排除，17,270 条无用目录照样进 journal，
   压缩判据又是绝对阈值 ⇒ 写放大回归。
3. **没有任何「部署版本 vs 仓库 HEAD」的检测手段**：`--version` 从 2026-12-01 起就是 `6.1.0`
   没 bump 过，所以「版本号相同」既不能证明是同一份代码，也没人能在 10 秒内发现漂移——
   这次只能靠事后翻 journal 倒推。

## 4. 检测手段（本次新增，只读）

```powershell
# 默认检查本机部署位；漂移则 exit 1
pwsh -NoProfile -File scripts\verify-deployed-build.ps1

# 收紧「多久没重新部署」的容忍度
pwsh -NoProfile -File scripts\verify-deployed-build.ps1 -MaxAgeDays 7

# 检查任意发布产物是否由该仓库当前 HEAD 构建
pwsh -NoProfile -File scripts\verify-deployed-build.ps1 -DeployedPath D:\ci\drop\rust-seek.exe -RepoPath D:\src\rust-seek
```

| 参数 | 默认 | 含义 |
|---|---|---|
| `-DeployedPath` | `C:\Users\Administrator\rust-seek\target\release\rust-seek.exe` | 正在跑的 exe |
| `-RepoPath` | `D:\Project\rust-seek` | 源码仓库根（含 `.git` / `Cargo.toml`） |
| `-MaxAgeDays` | `14` | mtime 距今超过这么多天即 STALE |
| `-VersionProbeTimeoutSec` | `20` | 单次 `--version` 探测超时 |
| `-BuildArtifactPath` | `<RepoPath>\target\release\rust-seek.exe` | **权威基准**：与部署 exe 逐字节比较；文件不存在则退化为「mtime vs HEAD」 |

判定规则与退出码（与 `scripts\run-gate.ps1` 的 0/1/2 约定一致，**不抛裸异常**）：

| 退出码 | `VERDICT` | 触发条件 |
|---|---|---|
| 0 | `OK` | 未命中任何一条 |
| 1 | `STALE` | ① 仓库构建产物存在且与部署 exe **sha256 不等**（`BINARY_DIFFERS_FROM_REPO_BUILD`）；② 无构建产物时退化为「部署 exe mtime **早于仓库 HEAD 提交时间**」；③ mtime 距今 **> `-MaxAgeDays`**；④ `--version` **≠** `Cargo.toml` 版本 |
| 2 | `UNKNOWN` | 部署 exe 不存在 / 版本读不到 / `git` 不可用 / 目录不是 git 仓库 / HEAD 时间无法解析 |

**为什么先认逐字节比较、而不认 mtime**（2026-12-11 实测踩到）：只有 `#[cfg(test)]` 的提交
（`5e9788c` 就是）**不进 release 二进制**，但它的提交时间晚于构建时间 ⇒ 纯时间戳判据会把
「部署位就是当前源码的产物」误报成 STALE（首版脚本实测 `VERDICT=STALE` / exit 1）。
仓库里 `target\release\rust-seek.exe` 若按当前源码构建，sha256 相等才是「部署位 == 这份源码产物」
的硬证据；实测 `FD0161D7…` 两侧一致 ⇒ `VERDICT=OK` / exit 0。

输出的关键行：`DEPLOYED_VERSION` / `DEPLOYED_SHA256` / `DEPLOYED_MTIME` / `DEPLOYED_AGE_DAYS` /
`REPO_HEAD` / `REPO_HEAD_COMMIT_TIME` / `REPO_HEAD_DESCRIBE` / `REPO_CARGO_VERSION` /
`REPO_DIRTY_FILES` / `REPO_BUILD_ARTIFACT` / `REPO_BUILD_SHA256` / `BINARY_MATCHES_REPO_BUILD` /
`REASON` / `VERDICT`。

**只读保证**：脚本绝不替换 / 移动 / 删除 exe，不启动常驻进程（只做一次带隔离环境变量的
`--version` 短命探测，超时强杀，临时目录在 `finally` 里删除），不写真实 `%LOCALAPPDATA%`
（探测进程的 `LOCALAPPDATA` / `RUST_SEEK_STATE_DIR` 指向 `$env:TEMP` 下的唯一目录，
并设 `RUST_SEEK_TEST_ISOLATED=1`）。

## 5. 现状与未闭环

### 5.1 事实记录：部署与修复结果（Lead 执行）

| 时刻 | 部署位 exe | 说明 |
|---|---|---|
| 2026-12-11 15:26 首次读取 | sha256 `56C3113…`，10,736,128 B，mtime `2026-12-10T16:16:40` | 旧二进制（早于 38ea36b） |
| 2026-12-11 15:52 | sha256 `FD0161D…`，10,825,728 B，mtime `2026-12-10T13:31:56`，CreationTime `2026-12-11T15:52:42` | 与仓库 `target\release` 构建**逐字节相同** |
| 2026-12-11 15:55:50 | 新进程 PID 28816 启动（旧 10:27 进程已停止） | 新映像生效 |

**修复前后实测（同一台机、同一索引、`--hidden` 常驻）**：

| 指标 | 修复前（v6.1.0 旧二进制） | 修复后（master 构建） |
|---|---|---|
| `journal-v1.txt` | 2,019,026 B / 17,344 行 | **190 B / 6 行**（稳态 80 B） |
| `pending_dirty` | 10,198 ↔ 19,758 摆动 | **1–3** |
| `dirty_dropped_total` | 字段不存在 | **4,879**（入口过滤在丢弃永不索引的目录） |
| 自身 CPU（60 s 窗口） | 0.894 核 | 0.02–0.12 核 |
| 自身 CPU（8 min 窗口） | — | **0.014 核**（6.9 s / 480 s） |
| 自身 CPU（20 min 窗口） | — | **0.012 核**（14.5 s / 1200 s）⇒ 折合 4 小时 ≈ **174 CPU 秒**（修复前 2,083–2,869 s） |
| `sweeps_deferred` / `last_sweep_ms` | 1454 / 53,634 ms | 0 / 0（20 min 窗口内未再触发全盘巡） |

即：**4 小时 CPU 从 2,083–2,869 秒降到约 174 秒（约 −92%）**；journal 从 2 MB 收敛到 190 B。

### 5.2 未闭环 1：SKIP_DIRS 的覆盖率是决策，不是 bug

`src/searcher.rs` 的 `SKIP_DIRS` 只有 17 项（`$recycle.bin` / `$extend` /
`system volume information` / `winsxs` / `node_modules` / `.git` / `.hg` / `.svn` / `target` /
`__pycache__` / `.venv` / `venv` / `.tox` / `.cache` / `.gradle` / `.next` / `.nuxt`），
`is_noise_dir_name` 再补 4 项（含 `recovery`）。
`.bun` / `.rustup` / `go/pkg` / `AppData` 等目录**不在其中**，它们在本机持续 churn。
加不加属于「索引覆盖率 vs 常驻开销」的产品决策，**本文不替它下结论**，需另立任务评估。

### 5.3 未闭环 2：QoS 15% 阈值抖动需加迟滞

`CPU_TURBO_BELOW_PCT = 15.0` 是单点阈值、无迟滞，实测在 15% 附近每分钟翻转数次（§2.3）。
修法（迟滞 / 双阈值 / 最短驻留时间）需另立任务，且必须与 `run-gate.ps1` 的
「整机 CPU ≤15% 才设门」判据一起改，否则门禁本身会跟着抖。

### 5.4 已闭环：发布通道（v6.2.0，2026-12-11）

本次漂移能发生十天的根本原因是「修复早在 master 上、但从未发过 release」——
`v6.1.0`（2026-12-01）之后有 **23 个提交已推送到 origin/master 却没有 tag**，
而自动更新只读 GitHub Release 的 `latest.json`。于是：

- 2026-12-10 15:15 自动更新把本机装成 v6.1.0（含 0.92 核缺陷）；
- 2026-12-11 才被人肉发现。

已处置：
1. `Cargo.toml` 6.1.0 → **6.2.0**，提交 `42c4808`，tag `v6.2.0`，推 master + tag；
2. GitHub Release（非草稿）产出 `windows_x64` / `windows_arm64` 的 exe+zip 与
   `latest.json`（version 6.2.0，两架构 sha256 齐全）；
3. 本机用新脚本 `release-deploy.ps1` 完成部署，`DEPLOY_VERDICT=OK`，
   在跑进程为 v6.2.0、`StartTime` 晚于替换时刻；
4. 升级代价（一次性）：排除清单指纹升到 `exclusion-v4` ⇒ 首次启动全盘重建，
   实测 `dirs` 382,584 → 366,666（−15,918，即被新排除层剪掉的缓存子树），
   重建后稳态 **0.009 核**、`journal` 80 B、`pending_dirty` 1。

仍未闭环：**发布本身没有自动化**（仍要人手打 tag）。下一步建议在
`.github/workflows/` 加一条「master 连续 N 天/累计 M 个提交未发版则提醒」，
或在 `run-gate` 里加一条「距上个 tag 的提交数」软告警。

### 5.5 已闭环：残余 0.11 核是整机噪声，不是事件处理成本

修完部署漂移后仍留一个疑点：某 24 分钟窗口 `dirty_dropped_total` +582k
（≈400 事件/秒）期间自身 CPU 从 25.8 s 涨到 186.4 s（**+0.11 核**）。
当时怀疑成本落在「watcher 事件摄取 + 逐事件剪枝判定」。本轮把它测清楚了。

**微基准**（离线，N=200,000/路径，独立 `CARGO_TARGET_DIR`，见
`C:\tmp\rust-seek-residual\bench\`）：

| 被测函数 | ns/事件 | 说明 |
|---|---:|---|
| `dir_key_is_pruned`（7 路径混合轮转） | **1438** | 最坏混合情况（含 home 相对路径逐段比较） |
| `dir_key_is_pruned`（`<盘>/cache/temp` 前缀命中） | 8.1 | 最快路径 |
| `dir_key_is_pruned`（home 相对路径命中/不命中） | 277–314 | 组件比较开销 |
| `collect_changes` 全回调（解码+规范化+replace+rfind+push，8 事件批次） | 1633/批次 ≈ 204/事件 | 完整回调 |

**外推到 400 事件/秒**：剪枝判定 **0.000575 核**，整个回调 **0.000082 核**。
即使事件率飙到 400/s，这条路径的理论上限也只有 **~0.0006 核**——比观测到的
0.11 核小**两个数量级**。

**相关性实验**（15 s 粒度 × 43 段，同一实例，原始 CSV：
`C:\tmp\rust-seek-residual\corr-series.csv`）：

| 分段 | 段数 | 自身 CPU 中位 |
|---|---:|---:|
| 事件率 **= 0** | 36 | **0.0183 核**（最高段就在这里，0.06 核） |
| 事件率 **≥ 100/s** | 4 | **0.0055 核** |

⇒ **CPU 与事件率负相关**，0.11 核不可能归因于事件处理。当时整机在跑
DeepSeek Harness / msedgewebview2 / 安全软件 `ztsmedr`+`ztsmrtp` / System
（CSV 的 `top_cpu` / `top_writer` 列有逐段快照），rust-seek 只是被动跟着调度。

**结论（不改代码）**：
- 不实施「噪声子树不下发 watch」「事件合并窗口」——按上面的量级，收益 < 0.001 核，
  却要承担漏事件风险与时效性损失；
- `dirty_dropped_total` 继续保留为可观测字段：它证明入口过滤在工作，**不**证明成本；
- 稳态复核（部署后 5 分钟窗口）：**0.004 核**，4 小时折合 **61 秒**。

**教训**：在这台机器上，「某窗口 CPU 涨了」不能直接归因给本进程的工作量——
先用微基准算出该工作的理论上限，再看相关性。上限比观测小一个数量级以上时，
问题在测量环境，不在代码。

### 5.6 已闭环：`need_full_scan` 卡 true 的**错误假设**与真实结论

v6.2.0 连续跑 67.9 小时后 `need_full_scan` 从 `false` 变 `true` 再没回去。
判别方法有效：**另起一个 `seek --stats` 进程从磁盘缓存载入报 `false`** ⇒ 持久化状态
干净，是运行时标志。

**第一版假设（错，已回滚）**：`refresh_with_mode` 里 `if trusted || ok { return }` 早退，
永远走不到能清标志的 USN 增量与全盘巡 ⇒ 活锁。理由是「`refresh_dirty_only` 从不把
标志清回 false」。

**实测推翻**（v6.2.1 改成继续走 USN，v6.2.2 加 60 s 节流）：
- `untrusted_recover_tries` 稳定增长（节流确实放行），但 `need_full_scan` **始终 true**
  ⇒ 走到的 USN 增量返回 **Unavailable**；
- 于是信任只能由全盘巡恢复，而全盘巡被 `may_run_sync_sweep` / 退避 / 跨进程租约
  **按设计**挡住（单轮 20 s、61.9 万目录，本就不该在后台频繁跑）；
- 净效果：稳态 CPU 0.008 → 0.0133 核（v6.2.1 一度 0.05 核），**零收益**。

**真实结论**：这是「本机 USN 增量不可用 + 全盘巡被有意节流」，**不是死锁**。
`need_full_scan=true` 的用户可感知影响实测为 **0**：零命中搜索 0.42 s、
索引 800 万条目正常、`cache_corrupt=false`、`delta_degraded=false`。
正确性没有受损，只是标志位不干净。

**v6.2.3 处置**：回滚无收益的恢复尝试（CPU 回到基线 0.0154 核，落在 v6.2.0 早期
采样带 0.009–0.026 内），**保留三个诊断字段**——这才是本次真正的交付物：

| 字段 | 含义 |
|---|---|
| `usn_poll_outcome` | 上一轮 USN 轮询结论（0=Idle 1=Empty 2=Records 3=Unavailable） |
| `untrusted_recover_tries` | 真正发起恢复信任尝试的次数 |
| `untrusted_recover_throttled` | 因节流跳过的次数 |

它们在本次排查前**完全不存在**，而 GUI 子系统的 stderr 在 `--hidden` 下是空的、
debug 输出拿不到，只能靠猜。有了它们，下一个人一眼就能看出「USN 不可用」。

**仍未闭环（另立任务）**：USN 为什么返回 Unavailable（权限？卷 ID 失配？日志被重建？）。
这是唯一能让该标志恢复的手段，但它**不影响正确性**，优先级 P3。

**方法论教训（最重要的一条）**：
1. 「某标志一直是 X」不等于「有代码在错误地设 X」——先证明**设它的路径真的被走到**。
   本次若不实测 `usn_poll_outcome`，会一直以为「早退挡路」，而真相是「走到了但 USN 不可用」。
2. 修一个**零用户影响**的标志位，不值得引入 CPU 回归。先量化影响，再决定要不要修。
3. 回滚要彻底但**不要连观测手段一起回滚**——诊断字段是这次唯一的净收益。

### 5.7 真正的根因与修复（v6.2.4，2026-12-15）

§5.6 的结论「USN 不可用」是对的，但**为什么**不可用直到这一轮才查清。

**根因（四环，全部有实测证据）**：

1. **`can_resume` 用错下界**。`src/usn.rs` 原来判 `start_usn >= info.lowest_valid`，
   而 NTFS 的 `LowestValidUsn` 在 C: 上**恒为 0**（`fsutil usn queryjournal C:` 实测）：

   | 字段 | C: 实测值 | 含义 |
   |---|---|---|
   | `First Usn` | `0x0b0c800000` | 日志里**还留着的最早记录** ← 该用这个 |
   | `Lowest Valid Usn` | `0x0000000000000000` | 恒 0，**不能**判「记录是否被回收」 |
   | 缓存水位 | `0x0afc14c410` | 落后 FirstUsn 约 268 MB ≈ 8 个日志轮回 |

   ⇒ 判据恒成立 ⇒ **谎报可续接**。

2. **`read_from` 不区分错误码**：`DeviceIoControl` 返回 0 就 `None`，把
   「水位过期（`ERROR_JOURNAL_ENTRY_DELETED`=1181，换个起点还有救）」与
   「没权限 / 卷不可读」混为一谈。

3. **没有任何路径推进水位**：`spawn_refresh_async` 只在 `!ok && needs_full_scan()` 时触发，
   而 `pending_dirty` 恒 2–5（从不为 0）⇒ 脏目录消费成功 ⇒ `ok=true` ⇒ 后台巡**永不 spawn**。

4. **即使巡了也不写水位**：后台巡的两处 `let _ = &sweep;` 故意不提交 `index.usn`。
   而水位只在 base 整份重写时才落盘（`append_delta_to` 不带水位）⇒ 水位永久冻结。

**v6.2.4 的修复**（提交 `0d4ffcb` / `57ffcd6`）：
- `JournalInfo` 加 `first_usn`，`can_resume` 下界改用 `first_usn`；
- 新增 `ReadOutcome{Ok, Stale, Unavailable}` + `classify_read_error`（1181 ⇒ Stale）；
- `need_sweep = needs_full_scan()`（去掉 `!ok &&`），让恢复路径真的能跑到；
- 后台巡成功后 `if !stat_failed { index.usn = sweep; }` —— **这是闭环的最后一环**。

**仍未闭环（P3，已知且故意不改）**：重启后 `need_full_scan=false` 由
`journal-v1.txt` 回放（另一套机制）清除，所以后台巡不会跑，**水位也就不会自愈**。
部署后实测：`need_full_scan=false`、`untrusted_sweep_total=0`，而持久化水位
`0x0afc14c410` 仍早于 `FirstUsn=0x0b10000000` ⇒ `can_resume` 仍为 false。

影响评估：**trusted 状态下根本不调用 USN**（`refresh_with_mode` 里 `if trusted { return }`），
所以这条不影响当前正确性；它只意味着「一旦变成 untrusted，廉价恢复（毫秒级 USN 增量）
用不了，只能退回 20 s 全盘巡」——而那正是设计好的兜底。且第一次真正需要巡盘时
（watcher 溢出 / 日龄超限），修复后的代码会**同时**把水位修好，属于自愈。
要提前修，可在 `adopt_cache` 回放成功时补一次「回放前取快照 → 回放后提交」，
成本低但要再动一次这条已经改过两轮的路径，**暂缓**。

### 5.8 观测面向（v6.2.4）——这次真正的可复用产出

排查花了三轮，根本原因是这些路径**零计数零日志**，而 `--hidden` 进程的 stderr
重定向为空、debug 输出拿不到。现在 `--stats --json` 能直接回答下面每个问题：

| 问题 | 字段 |
|---|---|
| 标志现在是什么 | `need_full_scan` |
| 它被置过几次 / 清过几次 | `need_full_scan_set_total` / `need_full_scan_cleared_total` |
| **谁置的** | `need_full_scan_set_{watch_overflow,watch_fail,watch_start_fail,watch_zero,usn_stale,other}` |
| 监听有没有丢事件 | `watch_overflow_total` / `watch_fail_total` / `watch_zero_total` / `watch_buffer_kb` |
| 恢复巡盘试了几次 | `untrusted_sweep_total` / `sweeps_deferred` / `last_sweep_ms` |
| 干了多少活 | `dirs_enumerated_total` / `entries_enumerated_total` / `refresh_cpu_us` |
| 为什么 compaction | `delta_need_compaction_reason` + `dk_reason_{segments,bytes,identity,corrupt,iofail,nobase}` |

`usn_stale` 桶按设计**恒为 0**——USN 过期只会让标志*保持*，从不*设置*它。恒 0 本身是信息。

**⚠️ `usn_poll_outcome` 不能用来判断「有没有走到 USN」（此处曾写错，2026-12-15 实测纠正）**：
快刷线程每 200–1000 ms 就调 `usn_poll_outcome_take()` 把它 `swap` 回 `IDLE`
（`src/index.rs` 约 L6019 / L6132），而 `stats.json` 是 60 s 节流落盘——
**两者撞不上**，所以生产上读到的几乎恒为 `0`。它反映的是「最后一次快刷线程取走时的值」，
不是「这个进程有没有用过 USN」。

正确的 USN 验收方式（已在隔离实例上实测验证）：
| 信号 | 含义 |
|---|---|
| `need_full_scan` 转 `false` 并保持 | 信任恢复 |
| `untrusted_sweep_total` **不涨** | 不是靠全盘巡恢复的（增量路径自己成功了） |
| `dirs_enumerated_total` **远小于**全巡量 | 实测增量 17,518 vs 全巡 153,521（便宜 8.8 倍） |
| 停机期间新增的文件能搜到 | 内容可见性（最硬） |

### 5.11 `0d4ffcb` 修复的经验验证（2026-12-15，隔离实例）

**A. 水位合法时，USN 增量真的能用**（这是修复前不可能出现的结果）：
- `can_resume` 输入：`id=0x01dcbcd39692c909`（两侧一致）、
  `start=47558428024 > first=47521464320`、`start <= next`；
- 日志：`usn C: records=907 parents=56 dirs=56 failed=0` → `dirty=Some(66)→Some(72)`
  → `refresh_in_place ok=true`；
- 事后：`need_full_scan=false`、`untrusted_sweep_total=0`（**没走全盘巡**）、
  `dirs_enumerated_total=17518`（对照全巡 153521）；
- **内容可见性**：用 `--use-index` 找到了「进程停机那 5 秒」才存在的 5 个文件
  （`count=5`、`source=index`、`journal_overlay=false`）；同法建的对照文件 `count=0`。

**B. 水位过期时正确拒绝，不崩、不漏**：
- `usn C: 不能续 id_saved=… id_now=… start=47178892304 first=47521464320 lowest=0`
  —— `lowest=0` 正是旧判据恒真的地方；
- 进程存活、`need_full_scan` 保持 true、`sweeps_deferred=16→untrusted_sweep_total=1`
  （巡了一次，164 s）；**期间新增的文件事后仍可查到**（没静默漏变更）；
- 只读复现：`fsutil usn readjournal C: startusn=47178892304` ⇒
  `Error 1181: The journal entry has been deleted`。

**`ReadOutcome::Stale` 目前逻辑上不可达**（`can_resume` 修好后会先拦住），
只剩 `query→read` 之间的裁剪竞态。保留它是为了将来放宽判据时不丢语义。

### 5.12 环境教训：给子任务指定 `CARGO_TARGET_DIR` 不要用会被索引的路径

2026-12-15 派发并行 agent 时，我把 `CARGO_TARGET_DIR` 设成 `C:\tmp\*target`
（本意是避免抢主 target 锁）。但 **`C:\tmp` 不在排除清单里**（排除规则是
`<盘>/cache/{temp,tmp,.temp}` 与用户缓存路径），于是三个 target 目录
（`usnverify-target` 1978 文件、`usnverify-head-target` 1957、`qosv-target` 2229）
**全部进了生产索引**，制造了 8708 条 `C:/tmp` 条目（其中约 1100 条是已删残留）。

正确做法：把构建目录放在**已被排除的路径**下，例如
`$env:LOCALAPPDATA\Temp\rust-seek-agent-<name>`（`LOCAL_APP_DATA_CACHE_RULES` 覆盖它），
或者显式确认该路径命中 `path_is_user_cache_noise`。

**另一个教训（由子 agent 主动披露，值得记）**：隔离实例必须**同时**设
`LOCALAPPDATA` 和 `RUST_SEEK_STATE_DIR`——`cache_path()` **不吃** `RUST_SEEK_STATE_DIR`
（只认 `LOCALAPPDATA`）。只设后者会导致隔离实例写到生产状态目录。
这次实测后果很轻（`cache_corrupt=false`、`delta_degraded=false`、`index-v1.bin` 未被重写、
未 deletejournal、生产进程未受影响），但机制上必须两个都设。

### 5.9 一个真实的结构性缺陷（已定位，未修）

现场抓到一次 **815 MB 整份重写 + `last_compact_ms=13,621 ms`**。但事发时
`delta_bytes=2.1 MB`（阈值 32 MB）、`delta_segments=41`（阈值 8192）——
**两个体积阈值都不是原因**，走的是身份失配 / 瞬时 IO 失败出口。
也就是说：**一次瞬时失败就直达 O(8M) compaction + 815 MB 重写，中间没有任何缓冲**
（既没有「先自压缩 delta」，也没有「本次变更量小就跳过」）。

v6.2.4 只加了 `dk_reason_*` 观测、**行为一行未改**。判读方式：
- `dk_reason_identity` / `dk_reason_iofail` 在涨 ⇒ 该修结构（加缓冲级）；
- 只有 `dk_reason_segments` / `dk_reason_bytes` 在涨 ⇒ 说明阈值偏紧，该调阈值。

### 5.10 验收度量：不要再用「累计平均核数」

同一台机器两个版本：v6.2.0 跑 67.9 h = **0.0075 核**；v6.2.3 跑 15.4 h = **0.0173 核**（2.3×）。
但 `git diff v6.2.0..HEAD -- src` 当时只有 stats 字段与注释（+125/−2），热路径一致。
2.3× 全部来自窗口的 churn / 维护工作量差异：
- 单次 base compaction 就吃掉 89.8 s（0.32 核 × 281 s）；
- 18 分钟内实测摆幅 **0.011 → 0.729 核（66×）**；
- 18 分钟内「累计平均」自己就从 0.0176 漂到 0.0197（+12%）。

`TotalProcessorTime` 是**真实 CPU 记账**，不是调度份额（2 s 粒度实测连续 38 s 稳定 0.90 核），
所以那些尖峰是真的在干活——只是活是被外部 churn 诱发的。

**正确指标**：`scripts/measure-steady.ps1` 的 `ms_per_round = Δrefresh_cpu_us / Δrefresh_rounds`。
churn 涨会同时抬分子分母；启动最多污染 1–2 轮。它内置三道闸：
`MinRounds`（分母太小）、`UptimeGuardMin`（启动相；降级路径抬到 90 min，
因为本机实测启动相长达 **78.5 min**）、`CHURN_RATIO>2 ⇒ COMPARABLE=false`。
**不要**用整机 CPU 当闸门——实测它与自身核数的 Pearson r 只有 **0.21**。

### 5.13 度量指标自身的致命限制：15.625 ms 量子（2026-12-15 实测）

`refresh_cpu_us` / `refresh_round_cpu_us` / `refresh_external_cpu_us` 都基于
`GetThreadTimes` 差分。**Windows 按线程时间片量子更新该计数**，实测增量全部是
**15,625 µs 的整数倍**：

```
t+25s  Δrounds= 0  Δinplace= 0  Δrefresh_cpu_us=      0  Δround_cpu_us=      0  (15625 倍数? True)
t+50s  Δrounds=12  Δinplace=12  Δrefresh_cpu_us= 31,250  Δround_cpu_us=187,500  (15625 倍数? True)
t+75s  Δrounds= 0  Δinplace= 0  Δrefresh_cpu_us=      0  Δround_cpu_us=      0
```

**后果**：`ms_per_round = 量子数 × 15.625 / 轮数`，而待测的真实每轮成本约
**5.8 ms** —— 比一个量子还小。所以这个指标在轮数少时测的是
**「刷新线程拿到几个调度量子」**，不是「花了多少 CPU」。

**分辨率公式**：`15.625 / N` ms（N = 窗口内轮数）。
| N | 分辨率 |
|---|---|
| 12（60 s 窗口） | **1.3 ms** —— 与待测量同量级，不可用 |
| 60（5 min） | 0.26 ms |
| 300（25 min） | 0.05 ms —— 可用 |

**结论**：只有 **N ≥ 约 200 轮**（≥15–20 min）时，量子化误差才降到待测量的 10% 以下。
这解释了为什么 300 s 窗口的 `ms_per_round` 会给出假 `REGRESSED`——不是负载变了，
是分子只有 2–3 个量子的分辨率。
`measure-steady.ps1` 的 `MinRounds` 闸就是为这个设的；**不要**为了「快速验证」把它调低。

**替代思路**（未实现）：用 `QueryProcessCycleTime` / `QueryThreadCycleTime`
（TSC 周期，分辨率远高于时间片），代价是随降频失真、需按频率归一。
若将来真要做「短窗口验收」，这是唯一可行的方向。

### 5.14 写者启动载入 delta（静默陈旧窗口）——实机验证通过

**缺陷**（已用 RED 测试证明）：`try_load` 原来 `reader_mode()` 时载 base+delta，
**写者只载 base**。而 `reset_journal_after_delta()` 每追加一段 delta 就把 journal
清成只剩 pending（生产实测 `journal-v1.txt` 144 B / 4 个目录 vs delta 40 段 / 3548 op），
`adopt_cache` 又只看 journal 头匹配就清 `NEED_FULL_SCAN`。
⇒ 重启后写者 = 旧 base + 几个目录，**对已删文件报存在、对新增文件报不存在**，
直到下一次全盘巡（132–395 s，可能被 backlog 推迟到 30 min+）。

**修法**：写者走 `load_cache_for_writer()` —— 载 base + `attach_delta_overlay`
+ **立刻 `materialize_overlay` 折进内存 base**。为什么必须折而不能只挂：
`refresh_in_place_impl` 对非 delta 模式的小表会**直接 `overlay = default()`**，
只挂的话第一轮刷新就丢光。

**兜底不变量**（写进函数文档）：写者内存内容只有两种合法状态——
① delta 完整载入 ⇒ 可清 `NEED_FULL_SCAN`；② delta 有内容但没完整载入
（`Stale` / `Degraded` / 路径池溢出）⇒ **必须**保持 `NEED_FULL_SCAN=true`。
**绝不允许第三态**：「delta 有变更、却没载入、又认为新鲜」。

**实机验证**（部署 v6.2.6 后 45 s）：
```
need_full_scan=False   set_tot=0   cleared_tot=1
untrusted_sweep_total=0   sweeps_deferred=0   last_sweep_ms=0
写者 entries=8,113,890（> 部署前 8,107,300）
```
标志是被清的，但**没有全盘巡**（`sweep_tot=0`、`last_sweep_ms=0`）⇒ 只可能走了
`DeltaTrust::Complete` 分支 ⇒ delta 被完整载入。**这是该修复的直接实机证据。**

启动成本实测：`materialize_overlay` 50–55 ms（355 万条 base + 3596 op）；
`load_delta_overlay` 上限 140 ms（20.6 MB / 8192 段），生产 566 KB / 40 段折算 ~4 ms；
base 独占 memcpy ~103 ms / 580 MB。一次性 ≈0.15–0.3 s，换来省掉 132–395 s 的全盘巡。

## 6. 已知陷阱（判读前先读这一节）

- **mtime 不是构建时间**。`Copy-Item` 会把**源文件 mtime 带过来**，而 `CreationTime` 才是落地时间：
  本机实测部署位 `CreationTime=2026-12-11T15:52:42`、`mtime=2026-12-10T13:31:56`。
  任何只拿 mtime 当「构建时间」的推论都会错，**除非**你确认文件没被复制过。
- **版本号不代表代码**。`Cargo.toml` 的版本从 v6.1.0（2026-12-01）起没 bump 过，
  两个 `--version` 都是 `6.1.0` 的二进制可能差 20+ 个提交。这也是本脚本要同时看
  「mtime 早于 HEAD 提交时间」和「版本不一致」两条启发式的原因。
- **权威判据只有一条**：用当前 HEAD 重新构建、比 sha256。脚本已把它做成主判据
  （`BINARY_MATCHES_REPO_BUILD`），只在仓库没有 `target\release\rust-seek.exe` 时才退化到
  「mtime 早于 HEAD」这条启发式——后者会**误判**（构建后仓库又提交了只含测试/文档的提交，
  二进制没缺任何东西但 mtime 早于新 HEAD；2026-12-11 实测踩到）也会**漏判**
  （HEAD 因无关提交前移、二进制确实缺修复，只要 mtime 够新就报 OK）。
  「版本不一致」这条同理只能抓跨版本漂移，抓不到同版本内落后 20+ 提交的情况。
- **进程活着 ≠ 正常**。`pending_dirty` 上万摆动 + 0.92 核 = 活着但空转；此时
  「不写 journal / 不发布」不是省电，是增量通道在空转（同 M5 §4 第 2 条）。
- **`stats.json` / `qos.json` 落盘被节流到 ≤1 次/60 s**（M5 §0），判前进性优先看
  `journal-v1.txt` / `index-v1.delta` / `publish-stamp` 的 size/mtime。
- **部署 exe 是 GUI 子系统**（`build.rs` 里 `/SUBSYSTEM:WINDOWS`），直接 `& exe --version`
  可能拿不到 stdout；必须重定向（本脚本就是这么做的）或读 `VersionInfo.FileVersion` 兜底。
- **`--version` 探测会起一个短命进程**。这不是「启动常驻进程」：不传 `--hidden`、
  不碰 GUI/托盘/热键，且用 `RUST_SEEK_TEST_ISOLATED=1` + 隔离状态目录 + 20 s 超时。
- **本机进程创建本身很慢**（安全软件 `ztsmedr`/`ztsmrtp` 干预）：单次 `git` 或 exe
  spawn 实测 **~15 s**，`Get-CimInstance Win32_Process` 可达 **数十秒**。后果是
  「轮询重启」和「多次 git 查询」都会假超时：
  - `release-deploy.ps1` 首版用 CIM 轮询，30 s 窗口只跑了 2 次轮询（诊断行
    `poll=1 elapsed=2s → poll=2 elapsed=59s`），把**已成功**的重启报成
    `RESTART_TIMEOUT` / `DEPLOY_VERDICT=FAILED`。已改成 `Get-Process` 快照 +
    `RESTART_WAIT` 诊断行 + 超时 60 s + 计划任务启不动时直起兜底。
  - `verify-deployed-build.ps1` 原用 6 次独立 git spawn，整轮 **123.5 s** 且单次
    偶发失败即 UNKNOWN；改为一次 `git log -1 --format=%h%n%H%n%cI` 取齐 + 重试 +
    sha 匹配时**跳过 `--version` 探测**（懒探测），降到 **61.4 s**。
- **判据的可靠性排序**（本机实测）：sha 逐字节比较 > 版本号 > mtime。
  `--version` 在 sha 已匹配时是纯冗余（60 s 换一个已知答案），所以脚本把 sha 比较
  提到探测之前。**任何依赖「多起几次子进程」的判据在这台机器上都不可靠**——
  先想办法把子进程数降到最少，再谈超时。

## 7. 一条命令复核

```powershell
pwsh -NoProfile -File scripts\verify-deployed-build.ps1
# 关注：VERDICT / REASON / BINARY_MATCHES_REPO_BUILD / DEPLOYED_MTIME / REPO_HEAD_DESCRIBE
git -C D:\Project\rust-seek log -1 --format='%h %cI %s'
git -C D:\Project\rust-seek rev-list --count v6.1.0..HEAD   # 落后 release tag 多少个提交
```

**部署后的运行时复核**（CPU 是否真的降了，不能只看 exe 换了）：

```powershell
$pid2 = (Get-CimInstance Win32_Process -Filter "Name='rust-seek.exe'" |
         Where-Object { $_.CommandLine -like '*--hidden*' }).ProcessId
$p = Get-Process -Id $pid2; $c = $p.TotalProcessorTime.TotalSeconds; $t = Get-Date
Start-Sleep -Seconds 120; $p.Refresh()
$cores = ($p.TotalProcessorTime.TotalSeconds - $c) / ((Get-Date) - $t).TotalSeconds
"cores=$cores"                      # 健康：<= 0.10；故障态：~0.9
Get-Content "$env:LOCALAPPDATA\rust-seek\stats.json" -Raw   # pending_dirty 应 <= 10
```

**关键**：换 exe 之后必须确认**在跑的进程**是新映像（看 `StartTime` 晚于替换时刻），
否则旧映像会继续烧 CPU，而 `verify-deployed-build.ps1` 仍报 `VERDICT=OK`。

### 5.15 `need_full_scan` 在稳态 churn 下翻转（v6.2.7 修，已实机验证）

**现象**（v6.2.6 实测）：`need_full_scan` 不是卡住，而是**反复翻转**——
每 60 s 被置位 2–7 次，而 `pending_dirty` 只有 1–20、`rate_limited` 恒 0：

```
时刻   nfs   Δset_other  pending  rounds  churn_cooling
 20s   True      0          2       0          2
 40s   False     7          8      12          7
160s   True      3          4      12         15
220s   False     5        141      12          2
```

作为健康信号它已经废了：分不清「真要巡」和「这轮没跑完」。

**根因**：`refresh_in_place` 的**墙钟预算打断**被当成「索引不可信」置位。
预算按 `1u64 << ROUND_ABORT_STREAK` 放大（后台基础 80 ms），而
`ROUND_ABORT_STREAK` 在**任何未被打断的轮都清零** ⇒
「打断（80 ms 不够）→ 成功（160 ms 够）→ 打断」循环，预算永远回基础档，
于是某个巨大脏目录（`Temp` 类，数万子项）隔轮失败一次，标志跟着翻转。

**修法**：`refresh_in_place` 改为返回 `Result<(), RefreshFail>`，区分
| 变体 | 性质 | 处理 |
|---|---|---|
| `BudgetAbort` | 瞬时（脏目录已回队列，下轮预算更大） | 连续 `RUST_SEEK_NFS_STRIKES`（默认 3）次才置位 |
| `NoDrives` / `MassiveDrop` / `DriveRootApply` | 确定性 | 立即置位 |

并把 `NeedScanSrc::Other` 拆成 14 个具名桶（`BudgetInterrupt` /
`DirtyRefreshFail` / `MassiveDrop` / `DriveRootApplyFail` / `DriveRootExpandFail` …）
+ `NEED_SCAN_SRC_ALL` 表驱动生成 stats，**加变体不会再漏某一处**。

**正确性**：脏目录已 `note_dirty` 回队列、`built_unix` 不推进、
预算打断还置 `incomplete_dirs` ⇒ 晚 N 轮置位只影响健康信号，不影响正确性。

**实机验证**（v6.2.7 / v6.2.8 部署后）：
```
need_full_scan=False   set_total=0   cleared=1   分来源桶全 0
```
对比 v6.2.6 的「每 60 s 2–7 次」⇒ **翻转消失**。

**已知残余（未治）**：被打断那一轮仍白跑（脏目录多等一轮 ≈5 s）。
根治要让预算「成功后衰减而非清零」，但会牵动 80 ms 的查询延迟保护
（1.2 s 持锁会让热查询 P95 从 22 ms 掉到 40–56 ms），属调参见长。

### 5.16 delta v2：USN 水位随内容落盘（v6.2.7 / v6.2.8）

**为什么必须与内容同文件**：若单独写水位文件，重启会「载入旧 base B + 从新水位 W
读 USN」⇒ 跳过 `(B, W]` 的全部变更 ⇒ **永久假阴性**。

**格式**：`DELTA_MAGIC` 的 `[6]` 是版本槽位（v1=`\x01`, v2=`\x02`）。
```
段头 40 B：magic[0..8] | seq u64[8..16] | base_unix u64[16..24]
          | ops_count u32[24..28] | tag u32[28..32]
          | usn_count u32[32..36] | _pad u32[36..40]
水位区：usn_count × 24 B（复用 base 的 USN_BYTES 编码）
ops 区：起点 = 40 + usn_count*24
```
`reserved u32[28..32]` 已被 `base_tag_of` 占用，无现成扩展位 ⇒ 必须升版本。
2 块盘每段 +56 B；生产 8–62 段 ⇒ 合计 +0.5–3.5 KB。

**关键设计：水位必须与 ops 配对，不能在 flush 时刻现取。**
ops 在 `refresh_in_place`（持锁）里产生，flush 在锁外；两者之间若另一刷新轮
推进了 `index.usn`，段头就会记下**超前**水位 ⇒ 重载后跳过中间区间。
修法：线程本地 `DELTA_USN_TLS`，在 `refresh_in_place_verdict` 拿到 `&mut Index`
的**那一刻**抓快照；抓不到 ⇒ `usn_count = 0`（宁可少记，绝不多记）。
为此删掉了 `usn_watermark_snapshot()`（锁外 `lock()` 现取的捷径）。

**v6.2.8 补的第二个顺序坑**：配对快照在 `refresh_in_place` **返回前**抓，
而巡盘 / USN 是在**返回后**才 `index.usn = sweep / commits` ⇒ 新水位永远进不了
下一段 delta。真机证据（v6.2.7）：追加 19 段、`C:next_usn` 恒为 47620239624 不动。
修法：三处推进水位后补 `delta_usn_note(&index.usn)`。

**读侧**：`scan_delta_segments` / `parse_delta_tail` 按 `DELTA_MAGIC[6]` **逐段**分派
⇒ 混合文件（v1 段后接 v2 段）可解析。只有「每段身份匹配 + 每段解码成功 + seq 严格递增」
才取**最后一段**水位；失配/损坏 ⇒ 水位作废 + `DeltaTrust::Incomplete` ⇒
`need_full_scan` 保持 true。

**实机验证**（v6.2.8）：生产 delta **46/54 段全部 v2**，每段带 2 条水位记录；
`delta_degraded=False`、`delta_segments` 计数正常 ⇒ v1→v2 过渡成功。

**未实机验证的一条**：`need_full_scan` 修好后扫盘极少发生（`untrusted_sweep_total=0`），
所以「扫盘推进的新水位随 delta 落盘」这条链路目前只有单测证据
（`paired_watermark_follows_advanced_index_usn`），真实场景要等下一次 untrusted 事件。
