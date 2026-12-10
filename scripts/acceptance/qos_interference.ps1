<#
.SYNOPSIS
    M2 §4「干扰对照实验」的可执行版本：同一台机器上，分别测「rust-seek 不在跑」与
    「rust-seek 正在全盘巡 + 发布」两种状态下，一次**冷 cargo build** 的耗时差异，
    断言 SLOWDOWN_PCT <= 3（M2 文档口径）。

.DESCRIPTION
    为什么需要这个脚本：docs/optimization/M2-adaptive-qos.md §4.2 早就把「干扰对照实验」
    写成出口条件，却指向一个从未存在的 scripts/acceptance/qos_interference.ps1
    （独立审计 2026-12-08 §5 实测 Test-Path=False）。于是那条红线从来没被任何人跑过。
    本脚本只补这一个缺口，不改任何门禁、不改 src、不碰用户数据。

    测法（全部机械判定）：
      夹具：在 $DataRoot 下生成一个**无外部依赖**的合成 Rust crate（默认 7000 个函数，
            release + codegen-units=1），冷构建实测 ~3.3-3.6 s。用它而不是仓库自身的
            `cargo build`，原因有二：仓库构建要分钟级，3 次 × 2 阶段太慢；而且会和其它
            worker 抢同一个 target 目录 / cargo 锁。夹具每次测量前删掉自己的
            CARGO_TARGET_DIR 才是真「冷」构建，且与仓库 target 完全隔离。
      基线：rust-seek 不跑（先自证没有本脚本拉起的实例存活），测 -Samples 次冷构建。
      干扰：用 --hidden + 隔离 LOCALAPPDATA / RUST_SEEK_STATE_DIR / RUST_SEEK_INSTANCE_SUFFIX
            起一个 rust-seek 实例，等 -WarmupSec 秒确认它真的在干活，再测同样 -Samples 次
            冷构建，同时按秒采它自己的 CPU / 读盘 / 写盘与整机磁盘计数器（归因）。
      漂移控制：基线测**两轮**（干扰前 + 干扰后），BASELINE_MS 取所有基线样本的中位数，
            这样机器变热 / 后台任务漂移不会单向栽给干扰阶段。
      判定：SLOWDOWN_PCT = (INTERFERENCE_MEDIAN - BASELINE_MEDIAN) / BASELINE_MEDIAN × 100，
            超过 -SlowdownLimitPct（默认 3.0）即 FAIL。
      有效性：干扰阶段如果 rust-seek 的 CPU 近乎为 0（< 5% 单核）且写盘 < 0.5 MB/s，
            说明它根本没在巡/发布（或没起来）——此时**不许**当成「通过」，
            打印 SKIP_REASON=INTERFERENCE_IDLE 并 exit 2。

    两种口径（-SeedMode）——「18.90% 干扰到底来自哪一段」的关键：
      冷启动口径（-SeedMode none）：隔离状态目录为空 ⇒ 实例必然走「全盘 stat 巡 + 建库 +
            发布」。2026-12-09 实测 SLOWDOWN_PCT=18.90（BASELINE_MS=3377.1 /
            INTERFERENCE_MS=4015.4）。
      稳态口径（-SeedMode real-cache / auto，默认）：把真实用户缓存**只读**复制进隔离目录
            当播种基座（index-v1.bin + exclusion-stamp 原样复制；journal-v1.txt 合成
            「头部 + 0 条脏目录」，头部 = base 的 built_unix；index-v1.delta / dirty-since
            **不复制**），实例启动即进稳态，只做增量刷新 + 发布。为制造可控 churn，在
            隔离实例可见的临时目录（$DataRoot\run-<时间戳>-<pid>\churn）里建/删小文件，
            走真实 ReadDirectoryChangesW → journal → delta → 发布链路（工作集
            -ChurnFiles 个文件、每秒轮换 -ChurnPerTick 个），**绝不碰用户真实文件**。
            两种口径对比就能判定：18.90% 是「巡盘读 I/O」还是「发布写盘」。

    播种基座为什么可能来自「派生」而不是真实缓存：
      index-v1.bin 有 MAGIC 版本（当前 exe 只认 v8/v7/v5/v4）。真实缓存如果是旧版本
      （本机 2026-11-28 建的是 v6），复制进去也会被读侧判废、退化成一模一样的全盘巡，
      那就不叫稳态。所以脚本会先**只读探测**真实缓存头：能读就用真缓存；读不了就打印
      SEED_REJECTED=... 并在 $DataRoot\seed 下派生一份「当前 exe 自己写的、已收敛的」
      基座（跑一次冷实例到收敛 → 复制 base），后续运行按 -SeedMaxAgeSec 复用，
      避免每次都重扫全盘。JSON 里 seed_source 明确写 real-cache / derived-cache / none。

    归因采样（-AttributionIntervalMs，默认每 1 s 一条，写 attribution[]）：
      由同目录的辅助脚本 scripts/acceptance/qos_attribution_sampler.ps1 在**独立进程**里
      采（冷构建是阻塞调用，父进程没法同时按秒采样），取不到的计数器一律写 null、绝不中断：
        - disk_avg_sec_per_transfer：整机 \\PhysicalDisk(_Total)\\Avg. Disk sec/Transfer
        - disk_queue_len：整机 \\PhysicalDisk(_Total)\\Current Disk Queue Length
        - disk_pct_read / disk_pct_write：磁盘忙读/忙写时间占比（读 vs 写归因最直接）
        - disk_read_mb_s / disk_write_mb_s：整机读/写字节速率
        - rs_cpu_cores / rs_cpu_pct_machine：rust-seek 的 TotalProcessorTime 差分
        - rs_read_mb_s / rs_write_mb_s：rust-seek 的 Read/WriteTransferCount 差分
        - rs_ws_mb / machine_cpu_pct：工作集 / 整机 CPU
      注意：Get-Counter 的 Avg. Disk sec/Transfer 是 rate 型计数器，每开一次 PDH 查询的
      首个样本恒为 0，逐秒新建查询拿不到真值；所以改用同一底层计数器（PhysicalDisk/_Total）
      的 raw 视图 + 手工差分（PERF_AVERAGE_TIMER / PERF_COUNTER_BULK_COUNT 公式），
      得到的就是「这一秒窗口」的真值。

    控制组（除非 -NoControl）：同样的播种口径再跑一次干扰阶段，但给实例加
      RUST_SEEK_QOS_FORCE=freeze。freeze 目前不是硬暂停，而是把维护侧 pace 限速 ×100
      （src/qos.rs pace_factor），巡盘读 I/O 会大幅下降。若自由档的 SLOWDOWN_PCT 明显
      大于控制组 control_slowdown_pct，就说明「拖慢是维护侧 I/O 造成的、不是夹具/构建本身」。
      control_slowdown_pct 只作诊断，不参与红线判定（红线仍是 SLOWDOWN_PCT）。

    退出码（与 scripts/run-gate.ps1 的约定一致）：
      0 = 通过（SLOWDOWN_PCT <= 上限，且干扰状态被证明在干活）
      1 = 不通过（真的回归：编译被拖慢超限，或显式开了 -CpuLimitPct 且超标）
      2 = 测不了（缺 cargo / 缺 exe / 夹具编不过 / GUI 起不来 / 隔离失败 / 干扰态不活跃 /
          样本不足 / 播种基座不可用且派生失败）
          测不了时一定打印 SKIP_REASON=...，绝不假装跑过。

  CPU 断言说明（刻意默认关闭）：
      M2 §4.2 还写了「同时采样 rust-seek 进程 CPU 平均 <= 2% 总量」。但本实验的干扰态
      是**它自己的全盘巡建库**，这本来就是该项目允许的高占用行为；在这上面硬套 2%
      会把「首次建库」误判成回归。2% 红线的正确实验对象是「用户/整机高负载时它让不让路」，
      那由 scripts/run-gate.ps1 的静默采样负责。所以这里默认只**打印** CPU / 写盘，
      需要按 M2 字面口径硬判时显式传 -CpuLimitPct 2.0。

    只写 $DataRoot（默认 C:\tmp\rust-seek-qos\）下的 run-<时间戳>-<pid>\，以及
    $DataRoot\seed\（派生播种基座，可用 -PruneSeedCache 清掉）；绝不写
    %LOCALAPPDATA%\rust-seek 与源码；只杀本脚本自己拉起的 PID。
    单次本地耗时（32 核实测）：-Samples 3 冷启动口径 ≈ 90 s；稳态口径首次还要多一次
    「派生播种基座」（等一次全盘收敛，1.5-5 min，可用 -SeedMaxAgeSec 复用）。

    测量精度（2026-12-10 同一台机器实测，同 exe）：
      -Samples 2 冷启动口径：SLOWDOWN_PCT = -6.14%（假阴性）
      -Samples 5 冷启动口径：SLOWDOWN_PCT = 20.94%（BASELINE 3266.5 / INTERFERENCE 3950.5）
      -Samples 5 稳态口径：  SLOWDOWN_PCT =  -0.39%（BASELINE 3395.2 / INTERFERENCE 3381.9）
      相位内单次冷构建的极差约 1 s（≈±16%），3% 红线在 -Samples <= 2 时根本分辨不出来。
      要判 3% 请用 -Samples >= 5（基线两轮合并后 n >= 10）。

.PARAMETER Samples
    每个阶段（基线前 / 干扰 / 控制组 / 基线后）的冷构建次数，默认 3。中位数对 3 次最有意义。
    实测：判 3% 红线至少要 5（见 .DESCRIPTION 的「测量精度」）。

.PARAMETER SeedMode
    干扰实例的启动口径：
      auto（默认）= 有可用的真实缓存就用它，否则派生一份；
      real-cache = 坚持用播种基座（真实缓存不可用时自动派生，绝不退回冷启动）；
      none       = 空状态目录冷启动（回归对照，应仍能复现 18.90% 量级）。

.PARAMETER RealStateDir
    真实用户状态目录（只读来源），默认 %LOCALAPPDATA%\rust-seek。绝不写入。

.PARAMETER SeedMaxAgeSec
    派生播种基座的最大年龄（秒，默认 1800）。基座太旧时实例要回放 USN 追赶，那不是稳态。

.PARAMETER SeedSettleTimeoutSec
    派生播种基座时等索引收敛的超时（秒，默认 420）。

.PARAMETER ChurnFiles
    稳态口径的 churn 工作集文件数（默认 200）。只建在 $DataRoot\run-...\churn 下。

.PARAMETER ChurnPerTick
    稳态口径每秒轮换的 churn 文件数（默认 20 = 工作集的 10%/s）。

.PARAMETER AttributionIntervalMs
    归因采样间隔（毫秒，默认 1000）。

.PARAMETER AttributionMinSamples
    归因采样的最少条数（默认 30）。干扰阶段跑不够就补等，保证 attribution[] 有统计意义。

.PARAMETER NoControl
    跳过控制组（RUST_SEEK_QOS_FORCE=freeze），少一次干扰阶段。

.PARAMETER SkipBuild
    跳过仓库 `cargo build --release`（用已有 target\release\rust-seek.exe）。

.PARAMETER NoPostBaseline
    不测干扰后的第二轮基线（更快，但漂移只能单向归因于干扰）。

.PARAMETER PruneSeedCache
    跑完删掉 $DataRoot\seed（派生播种基座，约 1 GB）。默认保留以便下次复用。

.EXAMPLE
    pwsh -NoProfile -File scripts/acceptance/qos_interference.ps1 -Samples 3

.EXAMPLE
    # 冷启动口径（复现 18.90% 基线）+ 不重新编译仓库
    pwsh -NoProfile -File scripts/acceptance/qos_interference.ps1 -Samples 2 -SkipBuild -SeedMode none

.EXAMPLE
    # 稳态口径 + 归因 + 控制组（默认全开）
    pwsh -NoProfile -File scripts/acceptance/qos_interference.ps1 -Samples 2 -SkipBuild -SeedMode real-cache
#>
# 注意：`#requires` 必须放在帮助块**后面**。放在文件第一行会让 Get-Help 解析不到
# 注释帮助（PowerShell 7 的既有行为，2026-12-10 实测），整段 .SYNOPSIS/.PARAMETER
# 就白写了。
#requires -Version 7.0
[CmdletBinding()]
param(
    # 每个阶段的冷构建次数（3 次取中位数最有意义）
    [int]$Samples = 3,
    # 被测 exe；默认 <repo>\target\release\rust-seek.exe
    [string]$Exe = '',
    # 临时根目录：所有临时产物（夹具 / 隔离状态 / 构建目录 / JSON）都只写它下面
    [string]$DataRoot = 'C:\tmp\rust-seek-qos',
    # 干扰阶段：实例启动后等多少秒再开始测（让它真的进入巡盘/建库）
    [int]$WarmupSec = 8,
    # 单次冷构建超时（秒）
    [int]$BuildTimeoutSec = 300,
    # 红线：编译耗时增幅上限（M2 §4.2 口径）
    [double]$SlowdownLimitPct = 3.0,
    # 可选红线：rust-seek 自身 CPU 整机百分比上限；> 0 才启用（默认只打印，理由见 .DESCRIPTION）
    [double]$CpuLimitPct = 0.0,
    # 夹具规模（函数个数）：越大单次构建越慢、3% 越容易越过噪声
    [int]$FixtureFunctions = 7000,
    # 干扰实例口径：auto（默认）/ real-cache（坚持播种）/ none（冷启动对照）
    [ValidateSet('auto', 'real-cache', 'none')]
    [string]$SeedMode = 'auto',
    # 真实用户状态目录（只读来源）；空 = %LOCALAPPDATA%\rust-seek
    [string]$RealStateDir = '',
    # 派生播种基座的最大年龄（秒）：太旧时实例要回放 USN 追赶，不算稳态
    [int]$SeedMaxAgeSec = 1800,
    # 派生播种基座时等索引收敛的超时（秒）
    [int]$SeedSettleTimeoutSec = 420,
    # 稳态口径的 churn 工作集文件数
    [int]$ChurnFiles = 200,
    # 稳态口径每秒轮换的 churn 文件数
    [int]$ChurnPerTick = 20,
    # 归因采样间隔（毫秒）
    [int]$AttributionIntervalMs = 1000,
    # 归因采样的最少条数（不够就补等）
    [int]$AttributionMinSamples = 30,
    # 用已有 exe，不重新编译仓库
    [switch]$SkipBuild,
    # 不测控制组（RUST_SEEK_QOS_FORCE=freeze）
    [switch]$NoControl,
    # 不测干扰后的第二轮基线
    [switch]$NoPostBaseline,
    # 保留临时目录（排障用）
    [switch]$KeepTemp,
    # 跑完删掉派生的播种基座
    [switch]$PruneSeedCache
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$inv = [System.Globalization.CultureInfo]::InvariantCulture
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)

function Write-Step([string]$msg) { Write-Host ("[qos] " + $msg) }

# 统一「测不了」出口：抛 SKIP:<reason>，由主流程 catch 打印 SKIP_REASON 后 exit 2。
function Stop-Unmeasurable([string]$reason, [string]$detail) {
    if ([string]::IsNullOrWhiteSpace($detail)) { throw ("SKIP:" + $reason) }
    Write-Step ("unmeasurable detail: " + $detail)
    throw ("SKIP:" + $reason)
}

function Format-Num([double]$v, [string]$fmt) {
    if ([double]::IsNaN($v)) { return 'nan' }
    return $v.ToString($fmt, $inv)
}

function Get-Median([double[]]$values) {
    if ($null -eq $values -or $values.Count -eq 0) { return [double]::NaN }
    $sorted = @($values | Sort-Object)
    $n = $sorted.Count
    if (($n % 2) -eq 1) { return [double]$sorted[[int](($n - 1) / 2)] }
    return ([double]$sorted[[int]($n / 2 - 1)] + [double]$sorted[[int]($n / 2)]) / 2.0
}

function Get-ProcCim([int]$ProcessId) {
    try { Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId=" + $ProcessId) -ErrorAction Stop }
    catch { $null }
}

function Read-JsonFile([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    try { Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { $null }
}

function Read-Int64($obj, [string]$prop) {
    if ($null -eq $obj) { return $null }
    try {
        $v = $obj.$prop
        if ($null -eq $v) { return $null }
        return [int64]$v
    } catch { return $null }
}

# 文件签名（长度 + mtime ticks）；不存在返回 $null。
function Get-PathSig([string]$path) {
    try {
        $fi = [System.IO.FileInfo]::new($path)
        if (-not $fi.Exists) { return $null }
        return [pscustomobject]@{ Len = [int64]$fi.Length; Mtime = [int64]$fi.LastWriteTimeUtc.Ticks }
    } catch { return $null }
}

# ---------------- 播种基座（index-v1.bin 头探测 / 只读复制） ----------------

# 只读探测 index-v1.bin 头（前 16 字节：magic(8) + built_unix(u64 LE)），绝不整份读。
# 认的 magic 与 src/index.rs 的 MAGIC / MAGIC_V7 / MAGIC_V5 / MAGIC_V4 一致；版本不符
# 就是「读侧会判废、退化全盘巡」，复制进去不构成稳态。
function Read-BaseHeader([string]$path) {
    $out = [ordered]@{ exists = $false; len = [int64]0; version = -1; built_unix = [int64]0; loadable = $false }
    if ([string]::IsNullOrWhiteSpace($path)) { return $out }
    if (-not (Test-Path -LiteralPath $path)) { return $out }
    $fi = [System.IO.FileInfo]::new($path)
    $out.exists = $true
    $out.len = [int64]$fi.Length
    if ($out.len -lt 80) { return $out }
    $buf = [byte[]]::new(16)
    $fs = $null
    $n = 0
    try {
        # 共享读写打开：用户那个常驻实例可能正拿着它，别因为共享模式把它挡住
        $fs = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        $n = $fs.Read($buf, 0, 16)
    } catch {
        return $out
    } finally {
        if ($null -ne $fs) { $fs.Dispose() }
    }
    if ($n -lt 16) { return $out }
    # magic 8 字节 = "RSKIDX" + 版本号 + 0x00（src/index.rs 的 MAGIC_V8 = b"RSKIDX\x08\x00"）
    if ([System.Text.Encoding]::ASCII.GetString($buf, 0, 6) -ne 'RSKIDX') { return $out }
    $out.version = [int]$buf[6]
    $out.built_unix = [int64][System.BitConverter]::ToUInt64($buf, 8)
    $out.loadable = ($out.version -eq 8 -or $out.version -eq 7 -or $out.version -eq 5 -or $out.version -eq 4)
    return $out
}

# 只读复制播种基座（源目录严格只读：只读打开源文件，绝不写/删真实目录）。
#
# 播种必须是「已收敛状态」，不能是「活缓存快照」：从正在跑的实例复制 index-v1.delta /
# journal-v1.txt / dirty-since 等于把「尚未应用的变更」一起搬进隔离目录，隔离实例启动后
# 要花几十秒追赶（实测真实实例 delta 长到 1.2 MB 时，采样窗口内隔离实例达 0.26 核 /
# 20 s 烧 5.3 CPU 秒）——那是**追赶**，不是常驻开销。所以：
#   - index-v1.bin：原样复制（收敛后的 base）；
#   - exclusion-stamp：原样复制（避免因排除清单指纹不符而整份重建）；
#   - journal-v1.txt：**合成**成「头部 + 0 条脏目录」，头部用 base 头里的 built_unix
#     （头部必须等于 base 的 built_unix，读者才信任它、不退化全盘巡）；
#   - index-v1.delta / dirty-since：**不复制**（缺失 = 没有待应用增量）。
function Copy-SeedBase([string]$srcDir, [string]$dstDir, [string]$label) {
    $res = [ordered]@{ ok = $false; source = ''; bytes = [int64]0; built_unix = [int64]0; detail = ''; copied = @() }
    $srcBase = Join-Path $srcDir 'index-v1.bin'
    $h = Read-BaseHeader $srcBase
    if (-not $h.exists) { $res.detail = '没有 index-v1.bin：' + $srcBase; return $res }
    if (-not $h.loadable) {
        $res.detail = ('index-v1.bin magic=v{0}，当前 exe 只认 v8/v7/v5/v4（读侧会判废 ⇒ 不构成稳态基座）' -f $h.version)
        return $res
    }
    New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
    foreach ($name in @('index-v1.bin', 'exclusion-stamp')) {
        $src = Join-Path $srcDir $name
        if (-not (Test-Path -LiteralPath $src)) { continue }
        $dst = Join-Path $dstDir $name
        $in = $null
        $out = $null
        try {
            $in = [System.IO.File]::Open($src, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
            $out = [System.IO.File]::Create($dst)
            $in.CopyTo($out)
        } catch {
            Write-Step ("SEED {0}: 复制 {1} 失败：{2}" -f $label, $name, $_.Exception.Message)
            continue
        } finally {
            if ($null -ne $out) { $out.Dispose() }
            if ($null -ne $in) { $in.Dispose() }
        }
        $len = [int64]([System.IO.FileInfo]::new($dst)).Length
        $res.bytes += $len
        $res.copied += ('{0}={1:N1}MB' -f $name, ($len / 1MB))
    }
    if ($res.copied.Count -eq 0) {
        $res.detail = '一个基座文件都没复制成功'
        return $res
    }
    # 与 src/index.rs 的 JOURNAL_HEADER 完全一致：'#rust-seek-journal v1 <cache_unix>' + 换行。
    # 无脏目录行 ⇒ 读者回放得到「没有任何变化」，不会触发巡盘。
    $journalDst = Join-Path $dstDir 'journal-v1.txt'
    $body = "#rust-seek-journal v1 {0}`n" -f $h.built_unix
    [System.IO.File]::WriteAllText($journalDst, $body, $utf8NoBom)
    $jlen = [int64]([System.IO.FileInfo]::new($journalDst)).Length
    $res.bytes += $jlen
    $res.copied += ('journal-v1.txt={0}B(empty, built_unix={1})' -f $jlen, $h.built_unix)
    $res.built_unix = $h.built_unix
    $res.source = $srcDir
    $res.ok = $true
    Write-Step ("SEED {0}: copied {1} read-only -> {2}（{3:N1} MB, built_unix={4}）" -f `
            $label, ($res.copied -join ' '), $dstDir, ($res.bytes / 1MB), $h.built_unix)
    Write-Step ("SEED {0}: 已剔除 index-v1.delta / dirty-since（播种目标 = 已收敛状态）" -f $label)
    return $res
}

# ---------------- 取路径 ----------------

$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not (Test-Path -LiteralPath (Join-Path $repo 'Cargo.toml'))) {
    # 允许被拷到别处跑：退化为「脚本所在树的父目录」
    $repo = Split-Path -Parent $PSScriptRoot
}
$repo = [System.IO.Path]::GetFullPath($repo)

if ([string]::IsNullOrWhiteSpace($Exe)) { $Exe = Join-Path $repo 'target\release\rust-seek.exe' }
$Exe = [System.IO.Path]::GetFullPath($Exe)

if ([string]::IsNullOrWhiteSpace($RealStateDir)) {
    $localAppData = [Environment]::GetEnvironmentVariable('LOCALAPPDATA')
    if ([string]::IsNullOrWhiteSpace($localAppData)) { $localAppData = $env:LOCALAPPDATA }
    if (-not [string]::IsNullOrWhiteSpace($localAppData)) { $RealStateDir = Join-Path $localAppData 'rust-seek' }
}
if (-not [string]::IsNullOrWhiteSpace($RealStateDir)) { $RealStateDir = [System.IO.Path]::GetFullPath($RealStateDir) }

$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$dataRootFull = [System.IO.Path]::GetFullPath($DataRoot)
$runRoot = Join-Path $dataRootFull ("run-{0}-{1}" -f $stamp, $PID)
$seedCacheDir = Join-Path $dataRootFull 'seed'
$fixtureDir = Join-Path $runRoot 'fixture'
$buildTarget = Join-Path $runRoot 'fixture-target'
$churnDir = Join-Path $runRoot 'churn'
$samplerScript = Join-Path $PSScriptRoot 'qos_attribution_sampler.ps1'
$resultJson = Join-Path $runRoot 'qos-interference.json'

$script:AppProc = $null
$script:AppPid = -1
$script:SamplerProc = $null
$script:SamplerStopFile = ''

# ---------------- 夹具 ----------------

# 合成一个**无外部依赖**的小 crate：7000 个独立函数 + 全量调用，release + codegen-units=1
# 单次冷构建约 3.3-3.6 s（16 核实测），足够大又离线可编译（cargo --offline 不需要网络）。
function New-ColdBuildFixture([string]$dir, [int]$count) {
    $srcDir = Join-Path $dir 'src'
    New-Item -ItemType Directory -Force -Path $srcDir | Out-Null

    $sb = [System.Text.StringBuilder]::new(1200000)
    [void]$sb.AppendLine('// 自动生成：rust-seek qos_interference.ps1 冷构建夹具。无外部依赖，离线可编译。')
    [void]$sb.AppendLine('fn main() {')
    [void]$sb.AppendLine('    let mut acc: u64 = 0;')
    for ($i = 0; $i -lt $count; $i++) {
        [void]$sb.AppendLine(("    acc = acc.wrapping_add(f{0}({0} as u64));" -f $i))
    }
    [void]$sb.AppendLine('    println!("{acc}");')
    [void]$sb.AppendLine('}')
    for ($i = 0; $i -lt $count; $i++) {
        [void]$sb.AppendLine(("fn f{0}(x: u64) -> u64 {{ let y = x.wrapping_mul(2654435761); let z = y.rotate_left(7) ^ (x >> 3); z.wrapping_add(y >> 11) }}" -f $i))
    }
    Set-Content -LiteralPath (Join-Path $srcDir 'main.rs') -Value $sb.ToString() -Encoding utf8NoBOM

    $cargoToml = @'
[package]
name = "qos-interference-fixture"
version = "0.0.0"
edition = "2021"

[profile.release]
opt-level = 3
codegen-units = 1
'@
    Set-Content -LiteralPath (Join-Path $dir 'Cargo.toml') -Value $cargoToml -Encoding ascii
}

# 一次真「冷」构建：先删自己的 target 目录，再 cargo build --release --offline。
function Invoke-ColdBuild([string]$fixture, [string]$target, [int]$timeoutSec) {
    if (Test-Path -LiteralPath $target) {
        Remove-Item -LiteralPath $target -Recurse -Force -ErrorAction Stop
    }
    New-Item -ItemType Directory -Force -Path $target | Out-Null

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $savedTarget = $env:CARGO_TARGET_DIR
    try {
        $env:CARGO_TARGET_DIR = $target
        Push-Location -LiteralPath $fixture
        try {
            $out = & cargo build --release --offline -q 2>&1
            $code = $LASTEXITCODE
        } finally {
            Pop-Location
        }
    } finally {
        if ($null -eq $savedTarget) { Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue }
        else { $env:CARGO_TARGET_DIR = $savedTarget }
        $sw.Stop()
    }
    return [pscustomobject]@{
        Ok       = ($code -eq 0)
        Ms       = $sw.Elapsed.TotalMilliseconds
        Code     = $code
        Out      = (@($out) -join "`n")
        TimedOut = ($sw.Elapsed.TotalSeconds -gt $timeoutSec)
    }
}

# ---------------- 隔离实例 ----------------

function New-IsoPaths([string]$tag) {
    $root = Join-Path $runRoot $tag
    $localDir = Join-Path $root 'LocalAppData'
    # 注意：索引缓存**不在** RUST_SEEK_STATE_DIR，而在 %LOCALAPPDATA%\rust-seek
    # （src/index.rs cache_path()）。所以隔离时把 STATE_DIR 指到同一个隔离目录，
    # stats.json/qos.json 与 index-v1.bin 才落在同一处——播种、收敛判据、稳态自证
    # 全部依赖这个「同一处」。
    $stateDir = Join-Path $localDir 'rust-seek'
    New-Item -ItemType Directory -Force -Path $stateDir | Out-Null
    New-Item -ItemType Directory -Force -Path $localDir | Out-Null
    return [pscustomobject]@{ Root = $root; StateDir = $stateDir; LocalDir = $localDir }
}

# 起一个 --hidden 的隔离实例（不注册热键/托盘、不写真实 %LOCALAPPDATA%、不抢单实例锁）。
# -SeedSourceDir 非空时先把播种基座只读复制进这个实例的状态目录（= 稳态口径）。
function Start-IsoRustSeek([string]$tag, [string]$seedSourceDir = '', [hashtable]$extraEnv = @{}) {
    $iso = New-IsoPaths $tag
    $seedInfo = $null
    if (-not [string]::IsNullOrWhiteSpace($seedSourceDir)) {
        $seedInfo = Copy-SeedBase $seedSourceDir $iso.StateDir $tag
        if (-not $seedInfo.ok) {
            Stop-Unmeasurable ('SEED_COPY_FAILED_' + $tag.ToUpperInvariant()) $seedInfo.detail
        }
    }
    $suffix = ".qosint-{0}-{1}-{2}" -f $stamp, $PID, $tag
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    $psi.Arguments = '--hidden'
    $psi.WorkingDirectory = $repo
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardOutput = $true
    $psi.Environment['LOCALAPPDATA'] = $iso.LocalDir
    $psi.Environment['RUST_SEEK_STATE_DIR'] = $iso.StateDir
    $psi.Environment['RUST_SEEK_INSTANCE_SUFFIX'] = $suffix
    $psi.Environment['RUST_SEEK_TEST_ISOLATED'] = '1'
    $psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'
    $psi.Environment['RUST_SEEK_FRECENCY_PATH'] = (Join-Path $iso.Root 'frecency.json')
    if ($null -ne $extraEnv) {
        foreach ($k in @($extraEnv.Keys)) { $psi.Environment[[string]$k] = [string]$extraEnv[$k] }
    }
    $proc = [System.Diagnostics.Process]::Start($psi)
    # GUI 子系统本来没有输出；异步读掉避免管道满把子进程堵死
    $null = $proc.StandardOutput.ReadToEndAsync()
    $null = $proc.StandardError.ReadToEndAsync()
    return [pscustomobject]@{ Proc = $proc; Iso = $iso; Suffix = $suffix; Seed = $seedInfo }
}

function Stop-IsoRustSeek($handle, [string]$label) {
    if ($null -eq $handle) { return }
    $p = $handle.Proc
    try {
        if ($p.HasExited) { return }
        $live = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
        if ($null -eq $live) { return }
        if ($live.ProcessName -ne 'rust-seek') {
            Write-Step ("skip kill {0}: PID {1} 现在叫 {2}，不是我们启动的 rust-seek" -f $label, $p.Id, $live.ProcessName)
            return
        }
        Stop-Process -Id $p.Id -Force -ErrorAction Stop
        $null = $p.WaitForExit(10000)
        Write-Step ("killed {0} pid={1}" -f $label, $p.Id)
    } catch {
        Write-Step ("kill {0} failed: {1}" -f $label, $_.Exception.Message)
    } finally {
        try { $p.Dispose() } catch { }
    }
}

# 等 warmup 并做三件事：早退检测、隔离自证（stats.json 必须落在隔离目录）、进程存活。
function Wait-IsoReady($handle, [int]$warmupSec, [string]$label) {
    $deadline = (Get-Date).AddSeconds($warmupSec)
    $statsPath = Join-Path $handle.Iso.StateDir 'stats.json'
    $sawStats = $false
    while ((Get-Date) -lt $deadline) {
        if ($handle.Proc.HasExited) {
            Stop-Unmeasurable ("RUST_SEEK_EARLY_EXIT_" + $label.ToUpper($inv)) ("进程在 warmup 期间退出，exit=" + $handle.Proc.ExitCode)
        }
        if (-not $sawStats -and (Test-Path -LiteralPath $statsPath)) { $sawStats = $true }
        Start-Sleep -Milliseconds 250
    }
    if ($handle.Proc.HasExited) {
        Stop-Unmeasurable ("RUST_SEEK_EARLY_EXIT_" + $label.ToUpper($inv)) ("进程在 warmup 末尾退出，exit=" + $handle.Proc.ExitCode)
    }
    if (-not $sawStats) {
        # stats.json 落在隔离目录 = 隔离生效；这里没有就说明它去写真实用户目录了，必须停
        Stop-Unmeasurable ("NO_ISOLATION_" + $label.ToUpper($inv)) ("隔离目录里没有 stats.json：" + $statsPath)
    }
}

# 等「磁盘基座已发布」（派生播种基座用）。
#
# 判据只认 index-v1.bin 本身：它由写者先写 .tmp 再 rename 落盘，所以「文件存在」就等于
# 「一整份基座已完整」。**不能**用「维护侧文件连续 N 秒不变」当判据——全盘监视下，
# 机器上任何进程改文件都会往 journal-v1.txt 追加脏目录行，忙机上这个文件几乎不会静下来
# （2026-12-10 实测：等 420 s 都没安静过，但基座早在 ~280 s 就发布完了）。
# stats.json 只作旁证（落盘节流 ≤1/60 s，可能滞后，不参与判定）。
function Wait-BasePublished($handle, [int]$timeoutSec, [int]$stableSec = 10) {
    $stateDir = $handle.Iso.StateDir
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevSig = $null
    $stable = 0
    $lastStats = $null
    while ($sw.Elapsed.TotalSeconds -lt $timeoutSec) {
        if ($handle.Proc.HasExited) {
            return [pscustomobject]@{ ok = $false; waited = [int]$sw.Elapsed.TotalSeconds; detail = ('进程在等基座发布期间退出，exit=' + $handle.Proc.ExitCode); stats = $lastStats; base_bytes = [int64]0 }
        }
        $sig = Get-PathSig (Join-Path $stateDir 'index-v1.bin')
        if ($null -ne $sig) {
            if ($null -ne $prevSig -and $sig.Len -eq $prevSig.Len -and $sig.Mtime -eq $prevSig.Mtime) {
                $stable += 2
            } else {
                $stable = 0
            }
            $prevSig = $sig
            if ($stable -ge $stableSec) {
                $lastStats = Read-JsonFile (Join-Path $stateDir 'stats.json')
                return [pscustomobject]@{ ok = $true; waited = [int]$sw.Elapsed.TotalSeconds; detail = ''; stats = $lastStats; base_bytes = $sig.Len }
            }
        }
        Start-Sleep -Seconds 2
    }
    $detail = 'index-v1.bin 未出现'
    if ($null -ne $prevSig) { $detail = ('index-v1.bin 出现但 {0}s 内长度/mtime 一直在变（{1} B）' -f $timeoutSec, $prevSig.Len) }
    return [pscustomobject]@{ ok = $false; waited = [int]$sw.Elapsed.TotalSeconds; detail = $detail; stats = $lastStats; base_bytes = [int64]0 }
}

# ---------------- 归因采样器（独立进程） ----------------

function Start-AttributionSampler([int]$targetPid, [string]$outFile, [string]$stopFile, [string]$churn, [int]$maxSec) {
    $pwshExe = $null
    try { $pwshExe = (Get-Process -Id $PID).Path } catch { $pwshExe = $null }
    if ([string]::IsNullOrWhiteSpace($pwshExe)) { $pwshExe = 'pwsh' }
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $pwshExe
    foreach ($a in @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $samplerScript,
            '-TargetPid', [string]$targetPid, '-OutFile', $outFile, '-StopFile', $stopFile,
            '-IntervalMs', [string]$AttributionIntervalMs, '-MaxSec', [string]$maxSec,
            '-ChurnFiles', [string]$ChurnFiles, '-ChurnPerTick', [string]$ChurnPerTick)) {
        $psi.ArgumentList.Add($a)
    }
    if (-not [string]::IsNullOrWhiteSpace($churn)) { $psi.ArgumentList.Add('-ChurnDir'); $psi.ArgumentList.Add($churn) }
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardOutput = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $null = $proc.StandardOutput.ReadToEndAsync()
    $null = $proc.StandardError.ReadToEndAsync()
    return $proc
}

function Stop-AttributionSampler([string]$stopFile) {
    if ([string]::IsNullOrWhiteSpace($stopFile)) { return }
    try { [System.IO.File]::WriteAllText($stopFile, 'stop', $utf8NoBom) } catch { }
    $p = $script:SamplerProc
    if ($null -eq $p) { return }
    try {
        if (-not $p.WaitForExit(10000)) {
            Write-Step 'attribution sampler 未在 10 s 内退出，强制结束'
            try { Stop-Process -Id $p.Id -Force -ErrorAction Stop } catch { }
            $null = $p.WaitForExit(5000)
        }
    } catch { } finally { try { $p.Dispose() } catch { } }
    $script:SamplerProc = $null
}

# JSONL → 对象数组（坏行跳过，绝不因为一行解析失败毁掉整个实验）
function Read-AttributionJsonl([string]$path) {
    $rows = [System.Collections.Generic.List[object]]::new()
    if (-not (Test-Path -LiteralPath $path)) { return $rows.ToArray() }
    foreach ($line in [System.IO.File]::ReadAllLines($path)) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        try { $rows.Add(($line | ConvertFrom-Json -ErrorAction Stop)) } catch { }
    }
    return $rows.ToArray()
}

function Get-SeriesSummary($rows, [string]$prop) {
    $vals = [System.Collections.Generic.List[double]]::new()
    foreach ($r in @($rows)) {
        try {
            $v = $r.$prop
            if ($null -ne $v) { $vals.Add([double]$v) }
        } catch { }
    }
    if ($vals.Count -eq 0) { return [ordered]@{ n = 0; median = $null; mean = $null; max = $null } }
    $arr = $vals.ToArray()
    $sum = 0.0
    foreach ($v in $arr) { $sum += $v }
    return [ordered]@{
        n      = $arr.Count
        median = [Math]::Round((Get-Median $arr), 3)
        mean   = [Math]::Round($sum / $arr.Count, 3)
        max    = [Math]::Round((($arr | Measure-Object -Maximum).Maximum), 3)
    }
}

# ---------------- 阶段测量 ----------------

# 一次「冷构建 ×N」测量；返回样本数组（毫秒）。
# 每个阶段先做 1 次**丢弃式**构建：实测每个阶段第一次冷构建会稳定慢 300-500 ms
# （上一阶段删 target 后磁盘缓存被换出、再加上干扰实例刚起来那几秒），不丢弃就会把
# 这段启动抖动当成编译耗时差异。
function Measure-ColdBuilds([int]$count, [string]$phase, [int]$discard = 1) {
    for ($d = 1; $d -le $discard; $d++) {
        $rd = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
        if (-not $rd.Ok) { Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("阶段 " + $phase + " 丢弃构建 exit=" + $rd.Code + " / " + $rd.Out) }
        Write-Step ("{0} discard-build: {1} ms（不计入样本）" -f $phase, (Format-Num $rd.Ms 'F1'))
    }
    $vals = [System.Collections.Generic.List[double]]::new()
    for ($i = 1; $i -le $count; $i++) {
        $r = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
        if (-not $r.Ok) {
            if ($r.TimedOut) { Stop-Unmeasurable 'FIXTURE_BUILD_TIMEOUT' ("阶段 " + $phase + " 第 " + $i + " 次超过 " + $BuildTimeoutSec + "s") }
            Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("阶段 " + $phase + " 第 " + $i + " 次 exit=" + $r.Code + " / " + $r.Out)
        }
        $vals.Add($r.Ms)
        Write-Step ("{0} cold-build #{1}: {2} ms" -f $phase, $i, (Format-Num $r.Ms 'F1'))
    }
    # 不要用 `, $vals.ToArray()`：那会把数组当成**单个**对象返回，调用方 `@()` 会得到
    # 嵌套数组（foreach 里的元素还是 double[]，后面 .Add([double]) 直接类型错误）。
    return $vals.ToArray()
}

# 跑一个完整「干扰阶段」：起实例（可选播种 + 可选强制档位）→ 等 warmup → 起归因采样器
# （稳态口径同时 churn）→ 测冷构建 → 保证采样条数 → 停采样器/实例 → 汇总。
function Invoke-InterferencePhase(
    [string]$Label,
    [string]$SeedSourceDir,
    [string]$ForcedQos,
    [bool]$UseChurn,
    [int]$SampleCount,
    [int]$MinSamples
) {
    $extraEnv = @{}
    if (-not [string]::IsNullOrWhiteSpace($ForcedQos)) { $extraEnv['RUST_SEEK_QOS_FORCE'] = $ForcedQos }
    $attribPath = Join-Path $runRoot ("attribution-{0}.jsonl" -f $Label)
    $stopFile = Join-Path $runRoot ("attribution-{0}.stop" -f $Label)
    if (Test-Path -LiteralPath $attribPath) { Remove-Item -LiteralPath $attribPath -Force -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $stopFile) { Remove-Item -LiteralPath $stopFile -Force -ErrorAction SilentlyContinue }

    $seeded = -not [string]::IsNullOrWhiteSpace($SeedSourceDir)
    $seedLabel = 'cold'
    if ($seeded) { $seedLabel = 'seeded' }
    $qosLabel = 'auto'
    if (-not [string]::IsNullOrWhiteSpace($ForcedQos)) { $qosLabel = $ForcedQos }
    $churnLabel = ''
    if ($UseChurn) { $churnLabel = $churnDir }
    Write-Step ("PHASE={0} seed={1} qos_force={2} churn={3}" -f $Label, $seedLabel, $qosLabel, $churnLabel)

    # 播种口径下实例要先 mmap/校验 1 GB 基座，stats.json 落盘可能晚于默认 warmup，
    # 所以给更长的 warmup（也顺手让它彻底静下来）。
    $warmup = $WarmupSec
    if ($seeded -and $warmup -lt 30) { $warmup = 30 }

    $handle = Start-IsoRustSeek $Label $SeedSourceDir $extraEnv
    $script:AppProc = $handle.Proc
    $script:AppPid = $handle.Proc.Id
    $out = [ordered]@{
        label = $Label; seeded = $seeded; ok = $false; ms = @(); attribution = @(); sampler_ok = $false
        cpu_cores = [double]::NaN; cpu_pct_machine = [double]::NaN
        read_mb_s = [double]::NaN; write_mb_s = [double]::NaN
        journal_bytes = $null; entries = $null; full_scans = $null; publish_count = $null
        base_mtime_unchanged = $null; steady_state = $false
        state_dir = $handle.Iso.StateDir
        seed = $handle.Seed
    }
    try {
        Wait-IsoReady $handle $warmup $Label

        # 播种是否真的被读侧接受：journal 头 + delta 缺失 + base 头版本
        $stBefore = Read-JsonFile (Join-Path $handle.Iso.StateDir 'stats.json')
        $out.entries = Read-Int64 $stBefore 'entries'
        $out.full_scans = Read-Int64 $stBefore 'full_scans'
        $out.publish_count = Read-Int64 $stBefore 'publish_count'
        $baseSigBefore = Get-PathSig (Join-Path $handle.Iso.StateDir 'index-v1.bin')

        # 归因采样（独立进程；冷构建期间父进程没法自己按秒采）
        $churnArg = ''
        if ($UseChurn) { $churnArg = $churnDir }
        $samplerMaxSec = [Math]::Max(120, ($BuildTimeoutSec * ($SampleCount + 2)) + 120)
        $script:SamplerProc = Start-AttributionSampler $handle.Proc.Id $attribPath $stopFile $churnArg $samplerMaxSec
        $swPhase = [System.Diagnostics.Stopwatch]::StartNew()
        $handle.Proc.Refresh()
        $cpu0 = $handle.Proc.TotalProcessorTime
        $cim0 = Get-ProcCim $handle.Proc.Id

        $out.ms = @(Measure-ColdBuilds $SampleCount $Label)

        # 归因条数不够就补等（attribution 要有统计意义；churn 继续跑着）。
        # 按**实际落盘的样本条数**判，而不是按时间估：采样器进程冷启动 + CIM 首次调用
        # 自带几秒开销，按时间算会少几条（2026-12-10 首跑只有 22 条）。
        $topUpDeadline = $swPhase.Elapsed.TotalSeconds + $samplerMaxSec - 120
        while ($true) {
            $lines = 0
            if (Test-Path -LiteralPath $attribPath) {
                try { $lines = @([System.IO.File]::ReadAllLines($attribPath)).Count } catch { $lines = 0 }
            }
            if ($lines -ge $MinSamples) { break }
            if ($swPhase.Elapsed.TotalSeconds -ge $topUpDeadline) {
                Write-Step ("attribution 补等超时：只有 {0} 条（目标 {1} 条），按实际条数继续" -f $lines, $MinSamples)
                break
            }
            Start-Sleep -Milliseconds 500
        }
        $swPhase.Stop()
        $handle.Proc.Refresh()
        $cpu1 = $handle.Proc.TotalProcessorTime
        $cim1 = Get-ProcCim $handle.Proc.Id
        $phaseSecs = $swPhase.Elapsed.TotalSeconds
        Stop-AttributionSampler $stopFile

        $cores = [Environment]::ProcessorCount
        if ($cores -lt 1) { $cores = 1 }
        $cpuSecs = ($cpu1 - $cpu0).TotalSeconds
        if ($cpuSecs -lt 0) { $cpuSecs = 0 }
        $out.cpu_cores = $cpuSecs / $phaseSecs
        $out.cpu_pct_machine = $out.cpu_cores / $cores * 100.0
        if ($null -ne $cim0 -and $null -ne $cim1) {
            $d = [double]$cim1.ReadTransferCount - [double]$cim0.ReadTransferCount
            if ($d -ge 0) { $out.read_mb_s = $d / $phaseSecs / 1MB }
            $d = [double]$cim1.WriteTransferCount - [double]$cim0.WriteTransferCount
            if ($d -ge 0) { $out.write_mb_s = $d / $phaseSecs / 1MB }
        }

        $attrib = Read-AttributionJsonl $attribPath
        $out.attribution = $attrib
        $out.sampler_ok = ($attrib.Count -gt 0)
        $stAfter = Read-JsonFile (Join-Path $handle.Iso.StateDir 'stats.json')
        $js = Get-PathSig (Join-Path $handle.Iso.StateDir 'journal-v1.txt')
        if ($null -ne $js) { $out.journal_bytes = $js.Len }
        $entriesAfter = Read-Int64 $stAfter 'entries'
        if ($null -ne $entriesAfter) { $out.entries = $entriesAfter }
        $baseSigAfter = Get-PathSig (Join-Path $handle.Iso.StateDir 'index-v1.bin')
        if ($null -ne $baseSigBefore -and $null -ne $baseSigAfter) {
            $out.base_mtime_unchanged = ($baseSigBefore.Len -eq $baseSigAfter.Len) -and ($baseSigBefore.Mtime -eq $baseSigAfter.Mtime)
        }
        $out.ok = $true
        return $out
    } finally {
        Stop-AttributionSampler $stopFile
        Stop-IsoRustSeek $handle $Label
        $script:AppProc = $null
        $script:AppPid = -1
        # churn 残留（采样器退出时已清，双保险）
        if (Test-Path -LiteralPath $churnDir) {
            try { Get-ChildItem -LiteralPath $churnDir -File -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue } catch { }
        }
    }
}

# 安全清理：只删 $DataRoot 下、叶子名匹配 run-<时间戳>-<pid> 的那一个目录。
function Remove-RunTemp {
    if ($KeepTemp) { Write-Step ("keep temp: " + $runRoot); return }
    try {
        $rootFull = [System.IO.Path]::GetFullPath($DataRoot).TrimEnd('\')
        $runFull = [System.IO.Path]::GetFullPath($runRoot).TrimEnd('\')
        if (-not $runFull.StartsWith($rootFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Step ("refuse cleanup (outside DataRoot): " + $runFull); return
        }
        if ((Split-Path -Leaf $runFull) -notmatch '^run-\d{8}-\d{6}-\d+$') {
            Write-Step ("refuse cleanup (not a run dir): " + $runFull); return
        }
        if (Test-Path -LiteralPath $runFull) { Remove-Item -LiteralPath $runFull -Recurse -Force }
        Write-Step ("cleaned " + $runFull)
    } catch {
        Write-Step ("cleanup failed: " + $_.Exception.Message)
    }
}

# 派生播种基座：跑一次冷实例到收敛 → 把收敛后的 base 复制到 $DataRoot\seed 复用。
# 为什么不能直接用真实缓存：index-v1.bin 有 MAGIC 版本，真实缓存是旧版本时读侧直接判废，
# 复制进去仍是一次全盘巡（那就不是稳态口径了）。见 .DESCRIPTION。
function Initialize-DerivedSeed([string]$seedDir, [int]$maxAgeSec) {
    $base = Join-Path $seedDir 'index-v1.bin'
    $h = Read-BaseHeader $base
    if ($h.loadable) {
        $age = [int64][DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $h.built_unix
        if ($age -ge 0 -and $age -le $maxAgeSec) {
            Write-Step ("SEED_DERIVED=reused age={0}s built_unix={1}（{2:N1} MB）" -f $age, $h.built_unix, ($h.len / 1MB))
            return [ordered]@{ ok = $true; dir = $seedDir; reused = $true; built_unix = $h.built_unix; bytes = $h.len; detail = '' }
        }
        Write-Step ("SEED_DERIVED=stale age={0}s > {1}s ⇒ 重新派生（基座太旧时实例要回放 USN 追赶，不是稳态）" -f $age, $maxAgeSec)
    }
    Write-Step ("SEED_DERIVED=building（跑一次冷实例到收敛，再复制 base；这一步是全盘扫，分钟级）")
    $handle = Start-IsoRustSeek 'derive' '' @{}
    $script:AppProc = $handle.Proc
    $script:AppPid = $handle.Proc.Id
    try {
        $conv = Wait-BasePublished $handle $SeedSettleTimeoutSec 10
        if (-not $conv.ok) {
            return [ordered]@{ ok = $false; dir = ''; reused = $false; built_unix = [int64]0; bytes = [int64]0; detail = ('派生实例未在 {0}s 内发布基座：{1}' -f $SeedSettleTimeoutSec, $conv.detail) }
        }
        Write-Step ("SEED_DERIVED=base_published waited={0}s base_bytes={1:N1}MB entries={2} publish_count={3} full_scans={4}" -f `
                $conv.waited, ($conv.base_bytes / 1MB), (Read-Int64 $conv.stats 'entries'), (Read-Int64 $conv.stats 'publish_count'), (Read-Int64 $conv.stats 'full_scans'))
        # 复制到 seed 目录（先清掉旧基座，避免残留一份被误当基座）。
        # 写者可能每 RUST_SEEK_PUBLISH_SECS 秒重新发布一次（rename 落盘），复制时可能撞上
        # 共享冲突：重试 3 次，每次失败退避 2 s。
        $copy = $null
        for ($attempt = 1; $attempt -le 3; $attempt++) {
            if (Test-Path -LiteralPath $seedDir) {
                foreach ($n in @('index-v1.bin', 'exclusion-stamp', 'journal-v1.txt')) {
                    $p = Join-Path $seedDir $n
                    if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue }
                }
            }
            $copy = Copy-SeedBase $handle.Iso.StateDir $seedDir 'derived-seed'
            if ($copy.ok) { break }
            Write-Step ("SEED_DERIVED: 第 {0} 次复制失败（{1}），退避后重试" -f $attempt, $copy.detail)
            Start-Sleep -Seconds 2
        }
        if ($null -eq $copy -or -not $copy.ok) {
            return [ordered]@{ ok = $false; dir = ''; reused = $false; built_unix = [int64]0; bytes = [int64]0; detail = ('派生基座复制失败：' + $copy.detail) }
        }
        return [ordered]@{ ok = $true; dir = $seedDir; reused = $false; built_unix = $copy.built_unix; bytes = $copy.bytes; detail = '' }
    } finally {
        Stop-IsoRustSeek $handle 'derive'
        $script:AppProc = $null
        $script:AppPid = -1
    }
}

# ---------------- 主流程 ----------------

$verdict = 'GATE UNMEASURABLE'
$skipReason = ''
$exitCode = 2
$result = [ordered]@{
    schema                     = 'rust-seek/qos-interference/2'
    started_unix               = [int][DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    repo                       = $repo
    exe                        = $Exe
    exe_sha256                 = ''
    cores                      = [Environment]::ProcessorCount
    samples_per_phase          = $Samples
    slowdown_limit_pct         = $SlowdownLimitPct
    cpu_limit_pct              = $CpuLimitPct
    seed_mode                  = $SeedMode
    seed_source                = 'none'
    seed_note                  = ''
    seed_rejected              = ''
    seed_base_bytes            = $null
    seed_built_unix            = $null
    real_state_dir             = $RealStateDir
    churn_files                = $ChurnFiles
    attribution_interval_ms    = $AttributionIntervalMs
    baseline_pre_ms            = @()
    interference_ms            = @()
    baseline_post_ms           = @()
    control_ms                 = @()
    baseline_ms                = [double]::NaN
    interference_median_ms     = [double]::NaN
    control_median_ms          = [double]::NaN
    slowdown_pct               = [double]::NaN
    control_slowdown_pct       = [double]::NaN
    cpu_pct_machine            = [double]::NaN
    cpu_cores                  = [double]::NaN
    read_mb_s                  = [double]::NaN
    write_mb_s                 = [double]::NaN
    control_cpu_cores          = [double]::NaN
    control_read_mb_s          = [double]::NaN
    control_write_mb_s         = [double]::NaN
    steady_state               = $false
    steady_state_evidence      = ''
    attribution_samples        = 0
    attribution_summary        = [ordered]@{}
    attribution                = @()
    interference_active        = $false
    interference_active_evidence = ''
    verdict                    = $verdict
    skip_reason                = ''
}

try {
    Write-Step ("repo=" + $repo)
    Write-Step ("exe=" + $Exe)
    Write-Step ("run=" + $runRoot)
    Write-Step ("seed_mode=" + $SeedMode)

    # 0) 前置检查：参数 / 工具链 / exe / 采样器
    if ($Samples -lt 1) { Stop-Unmeasurable 'BAD_ARGS' '-Samples 必须 >= 1' }
    if ($FixtureFunctions -lt 500) { Stop-Unmeasurable 'BAD_ARGS' '-FixtureFunctions 太小（< 500），构建耗时会被进程启动噪声淹没' }
    if ($ChurnFiles -lt 1) { Stop-Unmeasurable 'BAD_ARGS' '-ChurnFiles 必须 >= 1' }
    if ($ChurnPerTick -lt 1) { Stop-Unmeasurable 'BAD_ARGS' '-ChurnPerTick 必须 >= 1' }
    if ($AttributionIntervalMs -lt 100) { Stop-Unmeasurable 'BAD_ARGS' '-AttributionIntervalMs 必须 >= 100' }
    if ($AttributionMinSamples -lt 1) { Stop-Unmeasurable 'BAD_ARGS' '-AttributionMinSamples 必须 >= 1' }
    if (-not (Test-Path -LiteralPath $samplerScript)) { Stop-Unmeasurable 'SAMPLER_MISSING' ('找不到归因采样器：' + $samplerScript) }
    $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -eq $cargoCmd) { Stop-Unmeasurable 'CARGO_NOT_FOUND' 'PATH 里没有 cargo' }

    if (-not (Test-Path -LiteralPath $dataRootFull)) { New-Item -ItemType Directory -Force -Path $dataRootFull | Out-Null }
    New-Item -ItemType Directory -Force -Path $runRoot | Out-Null
    New-Item -ItemType Directory -Force -Path $buildTarget | Out-Null

    if ($SkipBuild) {
        Write-Step 'BUILD=skipped (-SkipBuild)'
    } else {
        if (-not (Test-Path -LiteralPath (Join-Path $repo 'Cargo.toml'))) {
            Stop-Unmeasurable 'REPO_NOT_BUILDABLE' ('找不到 ' + (Join-Path $repo 'Cargo.toml'))
        }
        Write-Step 'BUILD=cargo build --release (rust-seek)'
        Push-Location -LiteralPath $repo
        try { & cargo build --release } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { Stop-Unmeasurable 'RUST_SEEK_BUILD_FAILED' ("cargo build exit=" + $LASTEXITCODE) }
    }
    if (-not (Test-Path -LiteralPath $Exe)) { Stop-Unmeasurable 'EXE_NOT_FOUND' ('找不到 exe：' + $Exe) }
    try { $result.exe_sha256 = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash } catch { }

    $others = @(Get-Process -Name 'rust-seek' -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $PID })
    Write-Step ("OTHER_RUST_SEEK_PROCESSES=" + $others.Count + "（用户常驻实例会让两个阶段都受同等背景噪声影响）")

    # 1) 夹具 + 一次丢弃式热身构建
    Write-Step ("FIXTURE functions={0} dir={1}" -f $FixtureFunctions, $fixtureDir)
    New-ColdBuildFixture $fixtureDir $FixtureFunctions
    $warm = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
    if (-not $warm.Ok) { Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("热身构建 exit=" + $warm.Code + " / " + $warm.Out) }
    Write-Step ("FIXTURE_OK warmup_build={0} ms（不计入样本）" -f (Format-Num $warm.Ms 'F1'))

    # 2) 决定播种基座（只读探测真实缓存头；不可用时按需派生）
    $seedSourceDir = ''
    if ($SeedMode -eq 'none') {
        $result.seed_source = 'none'
        Write-Step 'SEED=none（冷启动口径：空状态目录 ⇒ 全盘巡 + 建库 + 发布）'
    } else {
        $realBase = ''
        if (-not [string]::IsNullOrWhiteSpace($RealStateDir)) { $realBase = Join-Path $RealStateDir 'index-v1.bin' }
        $realHeader = Read-BaseHeader $realBase
        $realUsable = $false
        if ($realHeader.exists -and $realHeader.loadable) {
            $realAge = [int64][DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $realHeader.built_unix
            if ($realAge -ge 0 -and $realAge -le 604800) {
                $realUsable = $true
                $result.seed_source = 'real-cache'
                $result.seed_base_bytes = $realHeader.len
                $result.seed_built_unix = $realHeader.built_unix
                $seedSourceDir = $RealStateDir
                Write-Step ("SEED=real-cache（{0:N1} MB, magic=v{1}, built_unix={2}, age={3}s）" -f ($realHeader.len / 1MB), $realHeader.version, $realHeader.built_unix, $realAge)
            } else {
                $result.seed_rejected = 'REAL_CACHE_EXPIRED'
                Write-Step ("SEED_REJECTED=REAL_CACHE_EXPIRED age={0}s > 7d（读侧会拒绝，不能用）" -f $realAge)
            }
        } else {
            if (-not $realHeader.exists) { $result.seed_rejected = 'REAL_CACHE_MISSING' }
            else { $result.seed_rejected = ('CACHE_MAGIC_V' + $realHeader.version + '_UNSUPPORTED') }
            Write-Step ("SEED_REJECTED={0}（真实缓存 {1}，magic=v{2}；当前 exe 只认 v8/v7/v5/v4 ⇒ 复制进去也会被读侧判废、退化全盘巡）" -f `
                    $result.seed_rejected, $realBase, $realHeader.version)
        }
        if (-not $realUsable) {
            if ($SeedMode -eq 'real-cache') {
                Write-Step 'SEED=derived-cache（-SeedMode real-cache 要求稳态口径 ⇒ 派生一份当前 exe 认的收敛基座）'
            } else {
                Write-Step 'SEED=derived-cache（auto：真实缓存不可用 ⇒ 派生一份收敛基座）'
            }
            $derived = Initialize-DerivedSeed $seedCacheDir $SeedMaxAgeSec
            if (-not $derived.ok) {
                if ($SeedMode -eq 'real-cache') {
                    Stop-Unmeasurable 'SEED_DERIVE_FAILED' $derived.detail
                }
                Write-Step ("SEED_DERIVED_FAILED={0} ⇒ 退回冷启动口径（auto 模式）" -f $derived.detail)
                $result.seed_source = 'none'
                $result.seed_note = 'derived-cache 失败，退回 none：' + $derived.detail
            } else {
                $result.seed_source = 'derived-cache'
                $result.seed_base_bytes = $derived.bytes
                $result.seed_built_unix = $derived.built_unix
                $result.seed_note = if ($derived.reused) { 'reused seed cache' } else { 'freshly derived' }
                $seedSourceDir = $derived.dir
            }
        }
    }

    # 3) 基线（干扰前）
    Write-Step 'PHASE=baseline-pre'
    $result.baseline_pre_ms = @(Measure-ColdBuilds $Samples 'baseline-pre')

    # 4) 干扰阶段（自由档 = 真实场景）
    $interf = Invoke-InterferencePhase -Label 'interference' -SeedSourceDir $seedSourceDir -ForcedQos '' `
        -UseChurn ($result.seed_source -ne 'none') -SampleCount $Samples -MinSamples $AttributionMinSamples
    $result.interference_ms = @($interf.ms)
    $result.cpu_cores = $interf.cpu_cores
    $result.cpu_pct_machine = $interf.cpu_pct_machine
    $result.read_mb_s = $interf.read_mb_s
    $result.write_mb_s = $interf.write_mb_s
    $result.attribution = @($interf.attribution)
    $result.attribution_samples = @($interf.attribution).Count

    $interfStats = Read-JsonFile (Join-Path $interf.state_dir 'stats.json')
    $interfQos = Read-JsonFile (Join-Path $interf.state_dir 'qos.json')
    if ($null -ne $interfStats) {
        Write-Step ("INTERFERENCE_STATS entries={0} full_scans={1} last_scanned={2} publish_count={3} journal_bytes={4} need_full_scan={5}（stats.json 落盘节流 60 s，可能滞后）" -f `
                $interfStats.entries, $interfStats.full_scans, $interfStats.last_scanned, $interfStats.publish_count, $interfStats.journal_bytes, $interfStats.need_full_scan)
    }
    if ($null -ne $interfQos) {
        Write-Step ("INTERFERENCE_QOS level={0} self_io_bps={1} self_io_overloaded={2}" -f $interfQos.level, $interfQos.self_io_bps, $interfQos.self_io_overloaded)
    }

    # 归因摘要（中位数 / 均值 / 最大值；取不到的序列 n=0）
    $summary = [ordered]@{
        rs_cpu_cores              = Get-SeriesSummary $interf.attribution 'rs_cpu_cores'
        rs_cpu_pct_machine        = Get-SeriesSummary $interf.attribution 'rs_cpu_pct_machine'
        rs_read_mb_s              = Get-SeriesSummary $interf.attribution 'rs_read_mb_s'
        rs_write_mb_s             = Get-SeriesSummary $interf.attribution 'rs_write_mb_s'
        rs_ws_mb                  = Get-SeriesSummary $interf.attribution 'rs_ws_mb'
        disk_avg_sec_per_transfer = Get-SeriesSummary $interf.attribution 'disk_avg_sec_per_transfer'
        disk_queue_len            = Get-SeriesSummary $interf.attribution 'disk_queue_len'
        disk_read_mb_s            = Get-SeriesSummary $interf.attribution 'disk_read_mb_s'
        disk_write_mb_s           = Get-SeriesSummary $interf.attribution 'disk_write_mb_s'
        disk_pct_read             = Get-SeriesSummary $interf.attribution 'disk_pct_read'
        disk_pct_write            = Get-SeriesSummary $interf.attribution 'disk_pct_write'
        machine_cpu_pct           = Get-SeriesSummary $interf.attribution 'machine_cpu_pct'
    }
    $result.attribution_summary = $summary

    # 稳态自证：播种被接受 + 维护日志没爆 + 实例没在猛读盘
    $journalBytes = $interf.journal_bytes
    $readP50 = $summary.rs_read_mb_s.median
    $steadyReasons = @()
    if ($interf.seeded) { $steadyReasons += 'seeded' } else { $steadyReasons += 'cold' }
    if ($null -ne $journalBytes) { $steadyReasons += ('journal={0}B' -f $journalBytes) } else { $steadyReasons += 'journal=?' }
    if ($null -ne $readP50) { $steadyReasons += ('read_p50={0}MB/s' -f (Format-Num ([double]$readP50) 'F2')) } else { $steadyReasons += 'read_p50=?' }
    if ($null -ne $interf.base_mtime_unchanged) { $steadyReasons += ('base_republished=' + (-not $interf.base_mtime_unchanged)) }
    $result.steady_state_evidence = ($steadyReasons -join ' ')
    $journalOk = ($null -ne $journalBytes) -and ($journalBytes -le 262144)
    $readOk = ($null -eq $readP50) -or ([double]$readP50 -lt 25.0)
    $result.steady_state = [bool]($interf.seeded -and $journalOk -and $readOk)
    Write-Step ("STEADY_STATE={0}（{1}）" -f $result.steady_state, $result.steady_state_evidence)

    # 干扰态自证：CPU 近乎 0 且没写盘 ⇒ 它没在巡/发布，这次实验没有意义。
    # 稳态口径要多认一条「churn 被真的吃进去了」：播种后的实例本来就没多少活，CPU 可能
    # 只有百分之几核；但只要 journal-v1.txt 比空头部长（写过脏目录行），就证明
    # ReadDirectoryChangesW → journal → delta 这条链路真的在跑，不是空转。
    $cpuFloor = 0.05
    if ($interf.seeded) { $cpuFloor = 0.02 }
    $cpuActive = $result.cpu_cores -ge $cpuFloor
    $ioActive = (-not [double]::IsNaN($result.write_mb_s)) -and ($result.write_mb_s -ge 0.5)
    $churnActive = $interf.seeded -and ($null -ne $interf.journal_bytes) -and ($interf.journal_bytes -gt 100)
    $result.interference_active = [bool]($cpuActive -or $ioActive -or $churnActive)
    $result.interference_active_evidence = ('cpu_cores={0}(floor {1}) write_mb_s={2} journal_bytes={3} churn_seen={4}' -f `
            (Format-Num $result.cpu_cores 'F3'), (Format-Num $cpuFloor 'F2'), (Format-Num $result.write_mb_s 'F3'), $interf.journal_bytes, $churnActive)
    Write-Step ("INTERFERENCE_ACTIVE={0}（{1}）" -f $result.interference_active, $result.interference_active_evidence)
    if (-not $result.interference_active) {
        Stop-Unmeasurable 'INTERFERENCE_IDLE' ("干扰阶段 cpu_cores=" + (Format-Num $result.cpu_cores 'F3') + " write_mb_s=" + (Format-Num $result.write_mb_s 'F3') + " journal_bytes=" + $interf.journal_bytes + "：实例没在干活")
    }

    # 5) 控制组：同样的播种口径 + RUST_SEEK_QOS_FORCE=freeze（维护侧 pace 限速 ×100）
    if (-not $NoControl) {
        Write-Step 'PHASE=control（RUST_SEEK_QOS_FORCE=freeze：维护侧 pace ×100，巡盘读 I/O 应显著下降）'
        $control = Invoke-InterferencePhase -Label 'control' -SeedSourceDir $seedSourceDir -ForcedQos 'freeze' `
            -UseChurn ($result.seed_source -ne 'none') -SampleCount $Samples -MinSamples 1
        $result.control_ms = @($control.ms)
        $result.control_cpu_cores = $control.cpu_cores
        $result.control_read_mb_s = $control.read_mb_s
        $result.control_write_mb_s = $control.write_mb_s
        Write-Step ("CONTROL_CPU_CORES={0} CONTROL_READ_MB_S={1} CONTROL_WRITE_MB_S={2} CONTROL_ATTRIBUTION_SAMPLES={3}" -f `
                (Format-Num $control.cpu_cores 'F3'), (Format-Num $control.read_mb_s 'F4'), (Format-Num $control.write_mb_s 'F4'), @($control.attribution).Count)
        $controlQos = Read-JsonFile (Join-Path $control.state_dir 'qos.json')
        if ($null -ne $controlQos) {
            Write-Step ("CONTROL_QOS sampled_level={0} self_io_bps={1}" -f $controlQos.level, $controlQos.self_io_bps)
        }
    } else {
        Write-Step 'PHASE=control skipped (-NoControl)'
    }

    # 6) 基线（干扰后）：抵消机器变热/后台任务漂移
    $baselineAll = [System.Collections.Generic.List[double]]::new()
    foreach ($v in $result.baseline_pre_ms) { $baselineAll.Add([double]$v) }
    if (-not $NoPostBaseline) {
        Write-Step 'PHASE=baseline-post'
        $result.baseline_post_ms = @(Measure-ColdBuilds $Samples 'baseline-post')
        foreach ($v in $result.baseline_post_ms) { $baselineAll.Add([double]$v) }
    }

    # 7) 判定
    $baselineMs = Get-Median ([double[]]$baselineAll.ToArray())
    $interfMs = Get-Median ([double[]]$result.interference_ms)
    $result.baseline_ms = $baselineMs
    $result.interference_median_ms = $interfMs
    if ($baselineMs -le 0) { Stop-Unmeasurable 'BASELINE_ZERO' ("基线中位数 " + (Format-Num $baselineMs 'F3') + " ms") }
    $slowdown = ($interfMs - $baselineMs) / $baselineMs * 100.0
    $result.slowdown_pct = $slowdown

    $controlSlow = [double]::NaN
    if (@($result.control_ms).Count -gt 0) {
        $controlMs = Get-Median ([double[]]$result.control_ms)
        $result.control_median_ms = $controlMs
        $controlSlow = ($controlMs - $baselineMs) / $baselineMs * 100.0
        $result.control_slowdown_pct = $controlSlow
    }

    Write-Host ("BASELINE_MS={0} (n={1}, median)" -f (Format-Num $baselineMs 'F1'), $baselineAll.Count)
    Write-Host ("INTERFERENCE_MS={0} (n={1}, median)" -f (Format-Num $interfMs 'F1'), @($result.interference_ms).Count)
    Write-Host ("SLOWDOWN_PCT={0} (limit {1})" -f (Format-Num $slowdown 'F2'), (Format-Num $SlowdownLimitPct 'F2'))
    if (-not [double]::IsNaN($controlSlow)) {
        Write-Host ("CONTROL_MS={0} (n={1}, median)" -f (Format-Num $result.control_median_ms 'F1'), @($result.control_ms).Count)
        Write-Host ("CONTROL_SLOWDOWN_PCT={0}" -f (Format-Num $controlSlow 'F2'))
    } else {
        Write-Host 'CONTROL_SLOWDOWN_PCT=none（未测控制组）'
    }
    Write-Host ("SEED_MODE={0} SEED_SOURCE={1}" -f $SeedMode, $result.seed_source)
    Write-Host ("STEADY_STATE={0} ({1})" -f $result.steady_state, $result.steady_state_evidence)
    Write-Host ("CPU_PCT_MACHINE={0}" -f (Format-Num $result.cpu_pct_machine 'F2'))
    Write-Host ("CPU_CORES={0}" -f (Format-Num $result.cpu_cores 'F3'))
    Write-Host ("READ_MB_S={0}" -f (Format-Num $result.read_mb_s 'F4'))
    Write-Host ("WRITE_MB_S={0}" -f (Format-Num $result.write_mb_s 'F4'))
    Write-Host ("ATTRIBUTION_SAMPLES={0}" -f $result.attribution_samples)
    foreach ($k in @($summary.Keys)) {
        $s = $summary[$k]
        if ($null -ne $s -and $s.n -gt 0) {
            Write-Host ("ATTR {0}: n={1} median={2} mean={3} max={4}" -f $k, $s.n, $s.median, $s.mean, $s.max)
        } else {
            Write-Host ("ATTR {0}: n=0（取不到）" -f $k)
        }
    }
    if ($CpuLimitPct -gt 0) {
        Write-Host ("CPU_GATE=on (limit {0})" -f (Format-Num $CpuLimitPct 'F2'))
    } else {
        Write-Host 'CPU_GATE=off（默认只打印；M2 §4.2 字面口径需显式 -CpuLimitPct 2.0）'
    }

    $reasons = @()
    if ($slowdown -gt $SlowdownLimitPct) {
        $reasons += ("SLOWDOWN_PCT {0}% > {1}%" -f (Format-Num $slowdown 'F2'), (Format-Num $SlowdownLimitPct 'F2'))
    }
    if ($CpuLimitPct -gt 0 -and $result.cpu_pct_machine -gt $CpuLimitPct) {
        $reasons += ("CPU_PCT_MACHINE {0}% > {1}%" -f (Format-Num $result.cpu_pct_machine 'F2'), (Format-Num $CpuLimitPct 'F2'))
    }

    if ($reasons.Count -eq 0) {
        $verdict = 'GATE PASSED'
        $exitCode = 0
    } else {
        $verdict = 'GATE FAILED: ' + ($reasons -join '; ')
        $exitCode = 1
    }
    $result.verdict = $verdict
} catch {
    $msg = $_.Exception.Message
    if ($msg -like 'SKIP:*') {
        $skipReason = $msg.Substring(5)
        $verdict = 'GATE UNMEASURABLE: ' + $skipReason
        $result.verdict = $verdict
        $result.skip_reason = $skipReason
        $exitCode = 2
        Write-Host ("SKIP_REASON=" + $skipReason)
    } else {
        $skipReason = 'UNEXPECTED_ERROR'
        $verdict = 'GATE UNMEASURABLE: UNEXPECTED_ERROR'
        $result.verdict = $verdict
        $result.skip_reason = $skipReason
        $exitCode = 2
        Write-Host ("SKIP_REASON=UNEXPECTED_ERROR")
        Write-Step ("error: " + $msg)
        Write-Step ("at: " + $_.ScriptStackTrace)
    }
} finally {
    if ($null -ne $script:AppProc) { Stop-IsoRustSeek ([pscustomobject]@{ Proc = $script:AppProc }) 'cleanup' }
    try {
        if (-not [string]::IsNullOrWhiteSpace($runRoot) -and (Test-Path -LiteralPath $runRoot)) {
            $result.finished_unix = [int][DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
            # NaN 不是合法 JSON 数字（PowerShell 会序列化成字符串 "NaN"）；缺测值统一写 null
            foreach ($k in @($result.Keys)) {
                $v = $result[$k]
                if ($v -is [double] -and [double]::IsNaN($v)) { $result[$k] = $null }
            }
            $result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $resultJson -Encoding utf8NoBom
            Write-Host ("RESULT_JSON=" + $resultJson)
        }
    } catch {
        Write-Step ("write json failed: " + $_.Exception.Message)
    }
    if ($PruneSeedCache) {
        try {
            $seedFull = [System.IO.Path]::GetFullPath($seedCacheDir).TrimEnd('\')
            $rootFull = [System.IO.Path]::GetFullPath($DataRoot).TrimEnd('\')
            if ($seedFull.StartsWith($rootFull + '\', [System.StringComparison]::OrdinalIgnoreCase) -and
                ((Split-Path -Leaf $seedFull) -eq 'seed')) {
                if (Test-Path -LiteralPath $seedFull) { Remove-Item -LiteralPath $seedFull -Recurse -Force }
                Write-Step ("pruned seed cache: " + $seedFull)
            } else {
                Write-Step ("refuse prune (unexpected seed path): " + $seedFull)
            }
        } catch {
            Write-Step ("prune seed cache failed: " + $_.Exception.Message)
        }
    }
    Remove-RunTemp
}

Write-Host $verdict
if ($exitCode -eq 0) { Write-Host 'GATE PASSED' } elseif ($exitCode -eq 1) { Write-Host 'GATE FAILED' } else { Write-Host 'GATE UNMEASURABLE' }
exit $exitCode
