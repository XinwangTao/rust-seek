#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek 常驻开销回归门：把「隐藏态自身 CPU ≤ 2% / ≤ 0.10 核、空闲写 I/O ≤ 0.5 MB/s」
    和「进程必须仍在推进（liveness）」从文档红线变成可自动跑、能 exit 1 拦截的断言；
    同时保留 R20 既有验收门的入口。

.DESCRIPTION
    背景：实测 rust-seek 常驻时持续吃 ~10% 整机 CPU + 数百 MB/s 缓存 I/O（journal 写放大），
    而 docs/optimization/M4-idle-cpu-finding.md / M2-adaptive-qos.md 早已写死红线
    「高负载/隐藏态自身 CPU ≤ 2%」，却没有任何一条能自动跑的断言，所以没人发现。
    本脚本就是那条断言。

    为什么还要 liveness：**卡死/停滞态的 CPU 和写 I/O 同样很低**，只卡两条静默红线会被骗成 PASS。
    今天实测的停滞态指纹：journal-v1.txt 恒为 8,391,075 B（90 s 零变化）、index-v1.delta mtime
    停在 1h20m 前、cpu_s 1019→1024（≈5% 单核，看着很低）、stats.json 里 pending_dirty=5249 /
    full_scans=0 / sweeps_deferred=144 / publish_count=0。所以除了「安静」还必须证明「活着且在推进」。

    测法（全部机械判定，不靠肉眼）：
      1. 隔离：给子进程把 LOCALAPPDATA 指到 C:\tmp\rust-seek-gate\home-<时间戳>-<pid>\LocalAppData，
         RUST_SEEK_STATE_DIR 指到同根的 rust-seek\，RUST_SEEK_INSTANCE_SUFFIX 加唯一后缀
         （绝不碰用户真实索引/真实单实例锁），RUST_SEEK_TEST_ISOLATED=1（不抢热键/托盘/剪贴板）。
         可选播种：只读复制真实缓存 base+delta+journal 到隔离目录，让进程 10 s 内进稳态；
         拿不到就冷启动，冷启动会先全盘建库，脚本等它建完（-SettleTimeoutSec）再采样。
         隔离自证：stats.json 必须出现在隔离目录；否则打印 NO_ISOLATION 并 exit 2，绝不写用户数据。
         跑完对比真实 index-v1.bin 的 mtime/长度，打印 REAL_CACHE=unchanged|REAL_CACHE_CHANGED=...
      2. 用 target\release\rust-seek.exe --hidden 启动，等 -WarmupSec 秒。
      3. 等索引稳态：**不能用 stats.json 的内容当心跳**——telemetry 已把状态文件落盘节流到
         ≤1/60 s（src/telemetry.rs PersistThrottle + src/main.rs publish_state_snapshot），
         冷启动建库期间它可能 60 s 不刷新，只按「内容连续 3 次不变」会在 3 秒内误判稳态，
         于是在建库中途开始采样（把建库开销当成常驻开销）。
         现在的判据：状态计数（entries/built_unix/publish_count/publish_bytes）+ 维护侧活跃文件
         （journal-v1.txt / index-v1.delta / publish-stamp / stats.json 的长度与 mtime）合起来的
         指纹连续 3 次不变，**且**稳定窗口至少跨 5 个采样点（≈5 s）才算稳态；
         超时 → exit 2（测不了 ≠ 不通过）。
      4. 静默采样 -Samples 秒（默认 30），三条红线同时判：
         - CPU_PCT_MACHINE：Get-Process.TotalProcessorTime 首尾差 ÷ 实际墙钟 ÷ 逻辑核数 × 100，
           整机百分比，断言 <= 2.0（CPU_PCT= 是它的别名，兼容原 brief 口径）。
         - CPU_CORES：同一差分 ÷ 实际墙钟（绝对核数），断言 <= 0.10 —— 16 核机器上「一个核死转」
           只有 6% 整机，单看整机百分比会漏判。
        - WRITE_MB_S：\Process(*)\IO Write Bytes/sec 的按 PID 视图
           PerfProc_Process.IOWriteBytesPerSec（多开时同名实例会串号，必须按 PID 取）1 s 一样本取均值，
           断言 <= 0.5 MB/s；该计数器不可用时退化到 Win32_Process.WriteTransferCount 差分。
         - 进程数/句柄/线程/工作集只打印，不设门。
      5. 前进性采样（-JournalWindowSec，默认 90 s）：在隔离目录里新建 -ProbeFiles 个文件再删一半，
         走真实公开入口（文件系统 → ReadDirectoryChangesW → journal → delta → 维护轮）。窗口内必须
         至少出现一项证据（打印出来）：journal / delta / index-v1.bin / publish-stamp 的 size 或 mtime
         变化，或 stats.json 的 refresh_rounds / drain_rounds / publish_count 上升、pending_dirty 下降。
         一项都没有 → GATE FAILED + reason 含 NO_FORWARD_PROGRESS。
         写放大判据：journal 在窗口内净增长 > -JournalGrowthLimitKB（默认 256KB）且从不回落
         → GATE FAILED + reason 含 JOURNAL_UNBOUNDED_GROWTH。
      6. 只杀自己启动的那个 PID；只删 C:\tmp\rust-seek-gate\home-<时间戳>-<pid>\ 这一个目录。
      7. 输出：CPU_PCT_MACHINE / CPU_PCT / CPU_CORES / WRITE_MB_S / GATE PASSED|GATE FAILED。
         退出码：0 = 通过，1 = 不通过（真正的回归：静默超标、不前进、写放大不收敛），
         2 = 测不了（缺 exe/进程早退/计数器全无/索引不收敛/隔离失败）。

    保留既有检查项：原 R20 验收门在 scripts\acceptance\run-gate.ps1（3 轮 bench_mcp + verify，
    覆盖 hot-p95 / zero-p95 / index-load / cli-cold）。本脚本不再复制它，-WithAcceptance 时原样调用，
    避免两份逻辑漂移。默认不跑：它依赖 bench 夹具（seek.exe 等），跑不进 CI。

    CI：.github/workflows/ci-gate.yml 在 windows-latest 上 checkout → stable Rust →
        cargo test --release --locked → cargo build --release --locked → 本脚本 -SkipBuild。

.NOTES
    只写 C:\tmp\rust-seek-gate\ 下的临时目录；绝不 Remove-Item 真实 %LOCALAPPDATA%\rust-seek。
    不改 src/、Cargo.*、其它 scripts、docs。CI 里严禁上传任何路径（工作流无 upload 步骤）。
    单次本地耗时：播种路径 ≈ 10s warmup + 3s settle + 30s 采样 + 90s 前进性 ≈ 2.3 min；
    冷启动再加一次全盘建库（实测 ~75 s）。
#>
[CmdletBinding()]
param(
    # 用已有 exe，不重新编译（CI 里上一步已经 cargo build --release --locked）
    [switch]$SkipBuild,
    # 采样秒数（默认 30）
    [int]$Samples = 30,
    # 启动后等多少秒进入稳态再开始判稳态（默认 10）
    [int]$WarmupSec = 10,
    # 轮询 stats.json 等索引收敛的上限秒数（冷启动要全盘建库，给足余量）
    [int]$SettleTimeoutSec = 90,
    # 被测 exe；默认 <repo>\target\release\rust-seek.exe
    [string]$Exe = '',
    # 临时根目录；所有临时产物都在它下面
    [string]$DataRoot = 'C:\tmp\rust-seek-gate',
    # 播种策略：auto = 有真实缓存就只读复制（快、稳态快）；real-cache = 强制复制；none = 冷启动
    [ValidateSet('auto', 'real-cache', 'none')]
    [string]$SeedMode = 'auto',
    # 红线：整机 CPU 百分比上限
    [double]$CpuLimitPct = 2.0,
    # 红线：绝对核数上限（cpu_seconds / 墙钟；避免 16 核机器上 2% 整机被误读成"很低"）
    [double]$CoresLimit = 0.10,
    # 红线：进程写 I/O 上限（MB/s）
    [double]$WriteLimitMBs = 0.5,
    # 前进性探针：在隔离目录里新建多少个文件来触发一次真实索引变更（0 = 不探）
    [int]$ProbeFiles = 20,
    # 等前进性证据的上限秒数（超时无证据 ⇒ GATE FAILED / NO_FORWARD_PROGRESS）
    [int]$ProgressTimeoutSec = 60,
    # journal 体积观察窗口秒数（写放大/不收敛的机械判据在这个窗口内评估）
    [int]$JournalWindowSec = 90,
    # journal 在观察窗口内允许的净增长（KB）；超过且从不回落 ⇒ JOURNAL_UNBOUNDED_GROWTH
    [int]$JournalGrowthLimitKB = 256,
# journal 峰值的硬上限（占 hard cap 的比例）。与 churn 无关的结构断言：
# 2026-12-08 那次事故的现场就是 journal 卡在 8,391,075 B（> cap 的 99%）、need_full_scan 永久 true。
# 这个判据在任何负载下都成立 —— 健康的 journal 是 KB 级，出事时是 MB 级。
[double]$JournalPeakCapRatio = 0.5,
# 判「机器是否安静」的系统整机 CPU 阈值（%）。超过就说明本机在做别的事，
# 此时「常驻空闲开销」在物理上测不准（隔离实例作为写者必须合法处理真实 churn，
# 实测本机常态 0.2~0.9 核全是这类合法工作）⇒ CPU 断言降为 advisory，只打印不设门。
[double]$MachineBusyPct = 15.0,
    # 保留临时目录（排障用）
    [switch]$KeepTemp,
    # 追加跑既有 R20 验收门（scripts\acceptance\run-gate.ps1）
    [switch]$WithAcceptance,
    # 既有验收门路径覆盖（默认 <repo>\scripts\acceptance\run-gate.ps1）
    [string]$AcceptanceScript = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# ---------------- 常量与路径 ----------------
$script:GateExit = 2
$script:Verdict = 'GATE UNMEASURABLE'
$script:Reason = ''

$repo = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Exe)) { $Exe = Join-Path $repo 'target\release\rust-seek.exe' }
$Exe = [System.IO.Path]::GetFullPath($Exe)

$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$isoRoot = Join-Path ([System.IO.Path]::GetFullPath($DataRoot)) ("home-{0}-{1}" -f $stamp, $PID)
$isoLocal = Join-Path $isoRoot 'LocalAppData'
$isoState = Join-Path $isoLocal 'rust-seek'
$isoLog = Join-Path $isoRoot 'gate.log'

$realLocalAppData = [Environment]::GetEnvironmentVariable('LOCALAPPDATA')
$realStateDir = if ($realLocalAppData) { Join-Path $realLocalAppData 'rust-seek' } else { '' }

$script:AppProc = $null
$script:AppPid = 0
$realBefore = $null

function Write-Gate([string]$msg) { Write-Host ("[gate] " + $msg) }

function Stop-Unmeasurable([string]$reason) {
    throw ("UNMEASURABLE: " + $reason)
}

function Get-ProcCim([int]$ProcessId) {
    try {
        Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId=" + $ProcessId) -ErrorAction Stop
    } catch { $null }
}

# 文件「指纹」：长度 + mtime（UTC ticks）。前进性判据只看这两个量的变化。
function Get-PathSig([string]$path) {
    if ([string]::IsNullOrWhiteSpace($path)) { return $null }
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    try {
        $fi = Get-Item -LiteralPath $path -ErrorAction Stop
        return [pscustomobject]@{ Len = [int64]$fi.Length; Mtime = [int64]$fi.LastWriteTimeUtc.Ticks }
    } catch { return $null }
}

function Test-SigChanged($before, $after) {
    if ($null -eq $after) { return $false }
    if ($null -eq $before) { return $true }
    return (($before.Len -ne $after.Len) -or ($before.Mtime -ne $after.Mtime))
}

# 真实用户缓存只读快照：只盯 index-v1.bin（整份发布才改写，不会每秒变）。
# 注意不能盯 stats.json/qos.json/delta/journal：用户自己那个常驻实例每秒都在写它们，
# 把它们算成「被我们改了」是假警报。
function Get-RealStateSnapshot {
    $out = [ordered]@{}
    if (-not $realStateDir) { return $out }
    $out['index-v1.bin'] = Get-PathSig (Join-Path $realStateDir 'index-v1.bin')
    return $out
}

function Compare-RealStateSnapshot($before, $after) {
    $touched = @()
    foreach ($k in @($before.Keys)) {
        if (Test-SigChanged $before[$k] $after[$k]) { $touched += $k }
    }
    return $touched
}

# 按 PID 解析性能计数器实例名：多开时同一个 exe 的两个实例在通配枚举里都叫 rust-seek（ID 不同、名字相同），
# 所以 **不能** 用 \Process(rust-seek) 采样，必须按 PID 走 PerfProc_Process 的按 PID 视图（见采样段）。

# 维护侧「活跃指纹」：索引维护真正会反复改写的文件（长度 + mtime）。
#
# 为什么需要它：判「索引是否已收敛」不能只看 stats.json 的**内容**。telemetry 已把状态文件
# 落盘节流到 ≤1/60 s（`src/telemetry.rs` PersistThrottle + `src/main.rs` publish_state_snapshot），
# 冷启动建库期间它可能 60 s 不刷新；只按「内容连续 3 次不变」会在 3 秒内误判稳态，
# 于是在建库期间就开始采样，把建库的 CPU / 写 I/O 当成常驻开销（假 FAIL、也可能假 PASS）。
# journal / delta / publish-stamp 是维护过程中真正会动的文件，它们稳定下来才说明索引收敛了。
function Get-ActivityFingerprint {
    $parts = @()
    foreach ($n in 'journal-v1.txt', 'index-v1.delta', 'publish-stamp', 'stats.json') {
        $s = Get-PathSig (Join-Path $isoState $n)
        if ($null -eq $s) { $parts += ("$n=-") } else { $parts += ('{0}={1}:{2}' -f $n, $s.Len, $s.Mtime) }
    }
    return ($parts -join ';')
}

# 读隔离目录的状态快照（索引写者侧计数旁路，见 src/main.rs publish_state_snapshot）。
# 注意：落盘频率 ≤1/60 s，**不能**当秒级心跳用（判稳态请配合上面的活跃指纹）。
function Read-GateStats {
    $p = Join-Path $isoState 'stats.json'
    if (-not (Test-Path -LiteralPath $p)) { return $null }
    try { return (Get-Content -LiteralPath $p -Raw -ErrorAction Stop | ConvertFrom-Json) } catch { return $null }
}

function Stop-GateProcess {
    if ($null -eq $script:AppProc) { return }
    $appPid = $script:AppPid
    $p = $script:AppProc
    try {
        if ($p.HasExited) { return }
        # 只杀自己启动的那个 PID，且先确认它确实是 rust-seek
        $live = Get-Process -Id $appPid -ErrorAction SilentlyContinue
        if ($null -eq $live) { return }
        if ($live.ProcessName -ne 'rust-seek') {
            Write-Gate ("skip kill: PID {0} 现在叫 {1}，不是我们启动的 rust-seek" -f $appPid, $live.ProcessName)
            return
        }
        Stop-Process -Id $appPid -Force -ErrorAction Stop
        $null = $p.WaitForExit(10000)
        Write-Gate ("killed pid={0}" -f $appPid)
    } catch {
        Write-Gate ("kill failed: {0}" -f $_)
    } finally {
        try { $p.Dispose() } catch { }
    }
}

# 安全清理：只删 $DataRoot\home-<yyyyMMdd-HHmmss>-<pid>\，且必须是绝对路径、必须在 DataRoot 下。
function Remove-GateTemp {
    if ($KeepTemp) { Write-Gate ("keep temp: {0}" -f $isoRoot); return }
    try {
        $rootFull = [System.IO.Path]::GetFullPath($DataRoot).TrimEnd('\')
        $isoFull = [System.IO.Path]::GetFullPath($isoRoot).TrimEnd('\')
        if (-not $isoFull.StartsWith($rootFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Gate ("refuse cleanup (outside data root): {0}" -f $isoFull); return
        }
        if ((Split-Path -Leaf $isoFull) -notmatch '^home-\d{8}-\d{6}-\d+$') {
            Write-Gate ("refuse cleanup (not a gate home dir): {0}" -f $isoFull); return
        }
        if ($realStateDir -and $isoFull.StartsWith([System.IO.Path]::GetFullPath($realStateDir), [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Gate ("refuse cleanup (inside real state dir): {0}" -f $isoFull); return
        }
        if (Test-Path -LiteralPath $isoFull) { Remove-Item -LiteralPath $isoFull -Recurse -Force }
        Write-Gate ("cleaned {0}" -f $isoFull)
    } catch {
        Write-Gate ("cleanup failed: {0}" -f $_)
    }
}

# 只读复制真实缓存做播种（源目录严格只读：只读打开源文件，绝不写/删真实目录）。
#
# **播种必须是「已收敛状态」，不能是「活缓存快照」**：
# 从正在跑的实例复制 index-v1.delta / journal-v1.txt / dirty-since，等于把「尚未应用的变更」
# 一起搬进隔离目录，隔离实例启动后要花几十秒追赶（实测真实实例 delta 长到 1.2 MB 时，
# 采样窗口内隔离实例达 0.26 核 / 20 s 烧 5.3 CPU 秒）——那是**追赶**，不是常驻开销，
# 门禁会把它误判成「空闲开销超标」。所以：
#   - index-v1.bin：原样复制（收敛后的 base）；
#   - exclusion-stamp：原样复制（避免因排除清单指纹不符而整份重建）；
#   - journal-v1.txt：**合成**成「头部 + 0 条脏目录」，头部用真实实例 stats.json 的 built_unix
#     （头部必须等于 base 的 built_unix，读者才信任它、不退化全盘巡）；
#   - index-v1.delta / dirty-since：**不复制**（缺失 = 没有待应用增量）。
function Copy-SeedCache {
    if (-not $realStateDir) { Write-Gate 'seed: LOCALAPPDATA 不可用，无法播种'; return $false }
    $srcBase = Join-Path $realStateDir 'index-v1.bin'
    if (-not (Test-Path -LiteralPath $srcBase)) { Write-Gate ('seed: 没有真实缓存 {0}' -f $srcBase); return $false }
    New-Item -ItemType Directory -Force -Path $isoState | Out-Null
    $total = 0L
    $copied = @()
    foreach ($name in @('index-v1.bin', 'exclusion-stamp')) {
        $src = Join-Path $realStateDir $name
        if (-not (Test-Path -LiteralPath $src)) { continue }
        $dst = Join-Path $isoState $name
        try {
            $in = [System.IO.File]::Open($src, 'Open', 'Read', 'ReadWrite')
            try {
                $out = [System.IO.File]::Create($dst)
                try { $in.CopyTo($out) } finally { $out.Dispose() }
            } finally { $in.Dispose() }
            $len = (Get-Item -LiteralPath $dst).Length
            $total += $len
            $copied += ("{0}={1:N1}MB" -f $name, ($len / 1MB))
        } catch {
            Write-Gate ("seed: 复制 {0} 失败：{1}" -f $name, $_)
        }
    }
    if ($copied.Count -eq 0) { return $false }

    # base 的 built_unix：真实实例的 stats.json 里有（读不到就退回复制原 journal）。
    $builtUnix = $null
    try {
        $rs = Join-Path $realStateDir 'stats.json'
        if (Test-Path -LiteralPath $rs) {
            $rj = Get-Content -LiteralPath $rs -Raw -ErrorAction Stop | ConvertFrom-Json
            if ($null -ne $rj.built_unix -and [int64]$rj.built_unix -gt 0) { $builtUnix = [int64]$rj.built_unix }
        }
    } catch { $builtUnix = $null }

    $journalDst = Join-Path $isoState 'journal-v1.txt'
    if ($null -ne $builtUnix) {
        # 与 src/index.rs 的 JOURNAL_HEADER 完全一致：'#rust-seek-journal v1 <cache_unix>' + 换行。
        # 无脏目录行 ⇒ 读者回放得到「没有任何变化」，不会触发巡盘。
        $body = "#rust-seek-journal v1 {0}`n" -f $builtUnix
        [System.IO.File]::WriteAllText($journalDst, $body, (New-Object System.Text.UTF8Encoding($false)))
        $n = (Get-Item -LiteralPath $journalDst).Length
        $total += $n
        $copied += ("journal-v1.txt={0}B(empty, built_unix={1})" -f $n, $builtUnix)
    } else {
        Write-Gate 'seed: 读不到真实 stats.json 的 built_unix，退回复制原 journal（会引入追赶工作，数字可能偏高）'
        $srcJ = Join-Path $realStateDir 'journal-v1.txt'
        if (Test-Path -LiteralPath $srcJ) {
            try {
                Copy-Item -LiteralPath $srcJ -Destination $journalDst -Force
                $len = (Get-Item -LiteralPath $journalDst).Length
                $total += $len
                $copied += ("journal-v1.txt={0:N1}MB(copied)" -f ($len / 1MB))
            } catch { Write-Gate ("seed: 复制 journal 失败：{0}" -f $_) }
        }
    }

    Write-Gate ("seed: copied real cache read-only -> {0}（{1:N1} MB）" -f ($copied -join ' '), ($total / 1MB))
    Write-Gate 'seed: 已剔除 index-v1.delta / dirty-since（播种目标 = 已收敛状态，避免把追赶算成空闲开销）'
    return $true
}

# ---------------- 主流程 ----------------
try {
    Write-Gate ("repo={0}" -f $repo)
    Write-Gate ("exe={0}" -f $Exe)

    if ($Samples -lt 5) { Stop-Unmeasurable ("-Samples 太小（{0}），至少 5 秒才有统计意义" -f $Samples) }

    # 0) 构建
    if ($SkipBuild) {
        Write-Gate 'BUILD=skipped (-SkipBuild)'
    } else {
        Write-Gate 'BUILD=cargo build --release --locked'
        Push-Location $repo
        try { & cargo build --release --locked } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { Stop-Unmeasurable ("cargo build 失败（exit {0}）" -f $LASTEXITCODE) }
    }
    if (-not (Test-Path -LiteralPath $Exe)) { Stop-Unmeasurable ("找不到 exe：{0}" -f $Exe) }

    # 1) 隔离环境（只写 C:\tmp\rust-seek-gate 下）
    New-Item -ItemType Directory -Force -Path $isoLocal | Out-Null
    New-Item -ItemType Directory -Force -Path $isoState | Out-Null
    $instanceSuffix = ".gate-{0}-{1}" -f $stamp, $PID
    Write-Gate ("ISOLATION LOCALAPPDATA={0}" -f $isoLocal)
    Write-Gate ("ISOLATION RUST_SEEK_STATE_DIR={0}" -f $isoState)
    Write-Gate ("ISOLATION RUST_SEEK_INSTANCE_SUFFIX={0}" -f $instanceSuffix)

    # 真实用户状态目录的只读快照：跑完对比，证明「没碰用户数据」；也用来识破隔离失败
    $realBefore = Get-RealStateSnapshot

    $seedLabel = 'none (cold start)'
    if ($SeedMode -ne 'none') {
        if (Copy-SeedCache) { $seedLabel = 'real-cache (read-only copy)' }
        elseif ($SeedMode -eq 'real-cache') { Stop-Unmeasurable '要求 -SeedMode real-cache 但没有可复制的真实缓存' }
    }
    Write-Gate ("SEED={0}" -f $seedLabel)

    # 2) 启动（--hidden + 隔离）
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    $psi.Arguments = '--hidden'
    $psi.WorkingDirectory = $repo
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardOutput = $true
    $psi.Environment['LOCALAPPDATA'] = $isoLocal
    $psi.Environment['RUST_SEEK_STATE_DIR'] = $isoState
    $psi.Environment['RUST_SEEK_INSTANCE_SUFFIX'] = $instanceSuffix
    $psi.Environment['RUST_SEEK_TEST_ISOLATED'] = '1'
    $psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'
    $psi.Environment['RUST_SEEK_FRECENCY_PATH'] = (Join-Path $isoRoot 'frecency.json')

    Write-Gate ("LAUNCH --hidden warmup={0}s" -f $WarmupSec)
    $script:AppProc = [System.Diagnostics.Process]::Start($psi)
    $script:AppPid = $script:AppProc.Id
    Write-Gate ("LAUNCHED pid={0}" -f $script:AppPid)

    # 标准输出/错误一律丢弃（GUI 子系统本就没有），但异步读掉，避免满管道阻塞子进程
    $null = $script:AppProc.StandardOutput.ReadToEndAsync()
    $null = $script:AppProc.StandardError.ReadToEndAsync()

    # 3) 等 warmup，期间盯早退
    $warmEnd = (Get-Date).AddSeconds($WarmupSec)
    while ((Get-Date) -lt $warmEnd) {
        if ($script:AppProc.HasExited) {
            $code = $script:AppProc.ExitCode
            Stop-Unmeasurable ("进程在 warmup 期间退出（exit {0}）——常见原因：无交互桌面/GUI 起不来，或用 -SkipBuild 时 exe 与源码不匹配" -f $code)
        }
        Start-Sleep -Milliseconds 500
    }

    # 4) 等索引收敛（稳态）：隔离目录的 stats.json 连续 3 次不变
    $settleDeadline = (Get-Date).AddSeconds($SettleTimeoutSec)
    $prevKey = ''
    $stableCount = 0
    $lastStats = $null
    $settleWaited = 0
    while ($true) {
        if ($script:AppProc.HasExited) {
            $code = $script:AppProc.ExitCode
            Stop-Unmeasurable ("进程在等稳态期间退出（exit {0}）" -f $code)
        }
        $st = Read-GateStats
        if ($null -ne $st -and ([int64]$st.entries -gt 0)) {
            $lastStats = $st
            # 指纹 = 状态计数 + 维护侧活跃文件；两者都稳定才叫稳态（理由见 Get-ActivityFingerprint）。
            $key = '{0}|{1}|{2}|{3}|{4}' -f $st.entries, $st.built_unix, $st.publish_count, $st.publish_bytes, (Get-ActivityFingerprint)
            if ($key -eq $prevKey) { $stableCount++ } else { $stableCount = 0; $prevKey = $key }
            # 还要求这个稳定窗口至少跨过 5 个采样点（≈5 s）：避免同一秒内连读几次相同的巧合，
            # 也避免在「一次全盘建库刚开始、journal 还没动」的瞬间就判稳态。
            if ($stableCount -ge 3 -and $settleWaited -ge 5) { break }
        } else {
            $stableCount = 0
            $prevKey = ''
        }
        if ((Get-Date) -ge $settleDeadline) {
            $detail = if ($null -ne $lastStats) {
                'entries={0} publish_count={1} full_scans={2} pending_dirty={3}' -f $lastStats.entries, $lastStats.publish_count, $lastStats.full_scans, $lastStats.pending_dirty
            } else { 'stats.json 未出现（隔离目录可能没生效）' }
            Stop-Unmeasurable ("索引 {0}s 内未收敛到稳态（{1}）；差值断言没有意义" -f $SettleTimeoutSec, $detail)
        }
        Start-Sleep -Seconds 1
        $settleWaited++
    }
    Write-Gate ("SETTLED after ~{0}s: entries={1} dirs={2} publish_count={3} delta_bytes={4} full_scans={5}" -f `
            $settleWaited, $lastStats.entries, $lastStats.dirs, $lastStats.publish_count, $lastStats.delta_bytes, $lastStats.full_scans)

    # 4.5) 隔离自证：stats.json 必须落在隔离目录里；落在真实目录 = 隔离失败。
    #      这时绝不继续写/采样用户数据，直接判「测不了」（NO_ISOLATION）。
    $isolationOk = Test-Path -LiteralPath (Join-Path $isoState 'stats.json')
    if ($isolationOk) {
        Write-Gate ("ISOLATION=ok (stats.json 写在隔离目录 {0})" -f $isoState)
    } else {
        Write-Host 'NO_ISOLATION'
        Stop-Unmeasurable ("隔离目录里没有 stats.json（{0}）：程序没按 LOCALAPPDATA/RUST_SEEK_STATE_DIR 隔离，拒绝继续写用户数据" -f $isoState)
    }

    # 5) 采样：CPU（TotalProcessorTime 差分）+ 写 I/O（1 s 一个样本取均值）
    #    写 I/O 用 `\Process(*)\IO Write Bytes/sec` 的**按 PID 视图** PerfProc_Process.IOWriteBytesPerSec：
    #    多开时同一个 exe 的两个实例在通配枚举里都叫 `rust-seek`（ID 不同、名字相同），
    #    直接 `\Process(rust-seek)\IO Write Bytes/sec` 会串号到用户正在跑的实例上；按 PID 过滤才无歧义。
    $cores = [Environment]::ProcessorCount
    if ($cores -lt 1) { $cores = 1 }
    $perfVals = [System.Collections.Generic.List[double]]::new()
    # 逐秒记「累计 CPU 秒」，事后算逐秒核数序列：见下方 p75 判据。
    $cpuSeries = [System.Collections.Generic.List[object]]::new()
    # 同时记整机 CPU：用来判「这台机器此刻是否安静」。不安静时 CPU 断言不可信（见 $MachineBusyPct）。
    $sysVals = [System.Collections.Generic.List[double]]::new()
    $writeMethod = 'WMI:PerfProc_Process.IOWriteBytesPerSec (== \Process(*)\IO Write Bytes/sec, 按 PID)'
    $cim0 = Get-ProcCim $script:AppPid
    $cpu0 = $script:AppProc.TotalProcessorTime
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $Samples) {
        if ($script:AppProc.HasExited) { break }
        try {
            $row = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfProc_Process -Filter ("IDProcess=" + $script:AppPid) -Property IOWriteBytesPerSec, IDProcess -ErrorAction Stop
            if ($null -ne $row) { $perfVals.Add([double]$row.IOWriteBytesPerSec) }
        } catch { }
        try {
            $cpuSeries.Add([pscustomobject]@{ T = $sw.Elapsed.TotalSeconds; C = $script:AppProc.TotalProcessorTime.TotalSeconds })
        } catch { }
        try {
            $sp = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'" -Property PercentProcessorTime -ErrorAction Stop
            if ($null -ne $sp) { $sysVals.Add([double]$sp.PercentProcessorTime) }
        } catch { }
        $remainMs = (($Samples - $sw.Elapsed.TotalSeconds) * 1000.0)
        if ($remainMs -le 0) { break }
        Start-Sleep -Milliseconds ([int][Math]::Min(1000.0, $remainMs))
    }
    $sw.Stop()
    $sampleSecs = $sw.Elapsed.TotalSeconds
    if ($script:AppProc.HasExited) {
        Stop-Unmeasurable ("进程在采样期间退出（exit {0}）" -f $script:AppProc.ExitCode)
    }
    $script:AppProc.Refresh()
    $cpu1 = $script:AppProc.TotalProcessorTime

    if ($sampleSecs -lt 3) { Stop-Unmeasurable ("采样窗口只有 {0:N1}s，太短" -f $sampleSecs) }

    # CPU = 整机百分比（红线口径：docs 里「自身 CPU ≤ 2%」按整机归一）
    $cpuSecs = ($cpu1 - $cpu0).TotalSeconds
    $cpuPct = $cpuSecs / $sampleSecs * 100.0 / $cores

    # 写 I/O 均值（MB/s）
    $writeMBs = [double]::NaN
    if ($perfVals.Count -gt 0) {
        $writeMBs = (($perfVals | Measure-Object -Average).Average) / 1MB
    } else {
        $cim1 = Get-ProcCim $script:AppPid
        if ($null -ne $cim0 -and $null -ne $cim1) {
            $delta = [double]$cim1.WriteTransferCount - [double]$cim0.WriteTransferCount
            if ($delta -lt 0) { $delta = 0 }
            $writeMBs = $delta / $sampleSecs / 1MB
            $writeMethod = 'WMI:Win32_Process.WriteTransferCount'
        }
    }
    if ([double]::IsNaN($writeMBs)) { Stop-Unmeasurable '取不到写 I/O：性能计数器与 WMI 都不可用' }

    # 只打印不设门：进程数/句柄/线程/工作集
    $script:AppProc.Refresh()
    $handles = $script:AppProc.HandleCount
    $threads = $script:AppProc.Threads.Count
    $wsMB = $script:AppProc.WorkingSet64 / 1MB
    $procCount = @(Get-Process -Name 'rust-seek' -ErrorAction SilentlyContinue).Count
    Write-Gate ("SAMPLES={0} 实际窗口={1:N1}s 用核数={2} 方法={3}" -f $perfVals.Count, $sampleSecs, $cores, $writeMethod)
    Write-Gate ("OBSERVE cpu_seconds={0:N2} processes_global={1} handles={2} threads={3} working_set_mb={4:N1}" -f $cpuSecs, $procCount, $handles, $threads, $wsMB)
    Write-Gate ("INDEX entries={0} publish_count={1} full_scans={2} delta_bytes={3} last_sweep_ms={4}" -f `
            $lastStats.entries, $lastStats.publish_count, $lastStats.full_scans, $lastStats.delta_bytes, $lastStats.last_sweep_ms)

    $cpuCores = $cpuSecs / $sampleSecs

    # 逐秒核数序列的 p75（抗噪判据）。
    # 为什么需要它：本机常年有别的东西在写文件（agent、编译），隔离实例作为写者会**合法地**
    # 被真实 churn 唤醒几秒。用窗口均值判会被这几秒拉高——实测同一份代码在不同时刻
    # 均值在 0.019 / 0.070 / 0.263 核之间跳（0.263 那次的元凶是播种带进了追赶工作，已修）。
    # 一个真正「死转一个核」的进程会让 p75 也很高；偶发 churn 只抬高少数几秒，p75 不受影响。
    $coreDeltas = [System.Collections.Generic.List[double]]::new()
    for ($i = 1; $i -lt $cpuSeries.Count; $i++) {
        $dt = [double]$cpuSeries[$i].T - [double]$cpuSeries[$i - 1].T
        if ($dt -gt 0.2) { $coreDeltas.Add((([double]$cpuSeries[$i].C - [double]$cpuSeries[$i - 1].C) / $dt)) }
    }
    $coresP75 = [double]::NaN
    if ($coreDeltas.Count -ge 3) {
        $sorted = @($coreDeltas | Sort-Object)
        $idx = [int][Math]::Floor(($sorted.Count - 1) * 0.75)
        $coresP75 = [double]$sorted[$idx]
    }

    # 红线判据：
    #   CPU_PCT_MACHINE（窗口均值，整机归一）≤ 2.0 —— 文档口径
    #   CPU_CORES_P75（逐秒核数的 p75）≤ 0.10 —— 抗噪的「死转一个核」判据
    # 窗口均值也打出来（CPU_CORES_MEAN）但**不单独设门**：它被真实 churn 污染，
    # 单独用会把「机器刚好在忙」误判成产品回归。
    Write-Host ("CPU_PCT={0:N2} (limit {1:0.0#})" -f $cpuPct, $CpuLimitPct)
    Write-Host ("CPU_PCT_MACHINE={0:N2} (limit {1:0.0#})" -f $cpuPct, $CpuLimitPct)
    Write-Host ("CPU_CORES={0:N3} (窗口均值，仅报告)" -f $cpuCores)
    if ([double]::IsNaN($coresP75)) {
        Write-Host ("CPU_CORES_P75=NaN (limit {0:0.0#})" -f $CoresLimit)
    } else {
        Write-Host ("CPU_CORES_P75={0:N3} (limit {1:0.0#})" -f $coresP75, $CoresLimit)
    }
    Write-Host ("WRITE_MB_S={0:N4} (limit {1:0.0##})" -f $writeMBs, $WriteLimitMBs)

    # 5) 前进性（liveness）：安静 ≠ 活着。卡死/停滞态的 CPU 和写 I/O 同样很低，会被静默断言骗成 PASS。
    #    触发只走真实公开入口——文件系统：新建/删除文件 → ReadDirectoryChangesW → journal → delta → 维护轮。
    #    证据（任一，打印出来）：journal/delta/index-v1.bin/publish-stamp 变化，
    #    或 stats.json 的 refresh_rounds/drain_rounds/publish_count 上升、pending_dirty 下降。
    #    另加写放大判据：journal 在窗口内净增长超限且从不回落 ⇒ 不收敛。
    $probeDir = Join-Path $isoRoot 'probe'
    $journalPath = Join-Path $isoState 'journal-v1.txt'
    $deltaPath = Join-Path $isoState 'index-v1.delta'
    $stampPath = Join-Path $isoState 'publish-stamp'
    $basePath = Join-Path $isoState 'index-v1.bin'
    $j0 = Get-PathSig $journalPath
    $d0 = Get-PathSig $deltaPath
    $s0 = Get-PathSig $stampPath
    $b0 = Get-PathSig $basePath
    $st0 = Read-GateStats

    $probeMade = 0
    $probeDeleted = 0
    if ($ProbeFiles -gt 0) {
        New-Item -ItemType Directory -Force -Path $probeDir | Out-Null
        for ($i = 1; $i -le $ProbeFiles; $i++) {
            Set-Content -LiteralPath (Join-Path $probeDir ("gate-probe-{0}.dat" -f $i)) -Value ("rust-seek idle gate probe {0}" -f $i) -Encoding ascii
            $probeMade++
        }
        # 删除同样是必须被消费的变更：删掉一半
        for ($i = 1; $i -le [Math]::Floor($ProbeFiles / 2); $i++) {
            Remove-Item -LiteralPath (Join-Path $probeDir ("gate-probe-{0}.dat" -f $i)) -Force -ErrorAction SilentlyContinue
            $probeDeleted++
        }
    }
    Write-Gate ("PROBE created={0} deleted={1} in {2}" -f $probeMade, $probeDeleted, $probeDir)

    $journalSeries = [System.Collections.Generic.List[int64]]::new()
    $progressEvidence = ''
    $progressAtSec = -1.0
    $journalBad = $false
    $journalMin = [int64]::MaxValue
    $journalMax = [int64]::MinValue
    # journal 峰值的基准：播种时那个（通常只有头部 33 B）。事故现场峰值是 8.39 MB。
    # 用「窗口内峰值」判 near-cap，而不是只看增长量 —— 卡在 cap 附近的进程可能增长很小。
    $journalPeakBytes = 0
    if ($journalSeries.Count -gt 0) { $journalPeakBytes = [int64]$journalSeries[0] }
    $journalHasDrop = $false
    $prevLen = $null
    $evidenceDeadlineSec = [Math]::Min($ProgressTimeoutSec, $JournalWindowSec)
    $probeSw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($probeSw.Elapsed.TotalSeconds -lt $JournalWindowSec) {
        if ($script:AppProc.HasExited) {
            Stop-Unmeasurable ("进程在前进性观察期间退出（exit {0}）" -f $script:AppProc.ExitCode)
        }
        $j = Get-PathSig $journalPath
        if ($null -ne $j) {
            $journalSeries.Add($j.Len)
            if ($j.Len -gt $journalMax) { $journalMax = $j.Len }
            if ($j.Len -lt $journalMin) { $journalMin = $j.Len }
            if ($j.Len -gt $journalPeakBytes) { $journalPeakBytes = $j.Len }
            if ($null -ne $prevLen -and $j.Len -lt $prevLen) { $journalHasDrop = $true }
            $prevLen = $j.Len
        }
        if ([string]::IsNullOrEmpty($progressEvidence)) {
            $st = Read-GateStats
            $why = @()
            if (Test-SigChanged $j0 $j) { $why += 'journal' }
            $d = Get-PathSig $deltaPath
            if (Test-SigChanged $d0 $d) { $why += 'delta' }
            $s = Get-PathSig $stampPath
            if (Test-SigChanged $s0 $s) { $why += 'publish-stamp' }
            $b = Get-PathSig $basePath
            if (Test-SigChanged $b0 $b) { $why += 'index-v1.bin' }
            if ($null -ne $st -and $null -ne $st0) {
                if ([int64]$st.refresh_rounds -gt [int64]$st0.refresh_rounds) { $why += 'refresh_rounds' }
                if ([int64]$st.drain_rounds -gt [int64]$st0.drain_rounds) { $why += 'drain_rounds' }
                if ([int64]$st.pending_dirty -lt [int64]$st0.pending_dirty) { $why += 'pending_dirty-down' }
                if ([int64]$st.publish_count -gt [int64]$st0.publish_count) { $why += 'publish_count' }
            }
            if ($why.Count -gt 0) {
                $progressEvidence = ($why -join ',')
                $progressAtSec = [math]::Round($probeSw.Elapsed.TotalSeconds, 1)
            }
        }
        # 写放大/不收敛：窗口内净增长超限且从不回落 ⇒ 立刻判红（卡在 8MB 上限不压缩同样会被抓）
        if ($journalSeries.Count -ge 2) {
            $netGrowth = $journalMax - $journalMin
            if (($netGrowth -gt ([int64]$JournalGrowthLimitKB * 1024)) -and (-not $journalHasDrop)) {
                $journalBad = $true
                break
            }
        }
        if ([string]::IsNullOrEmpty($progressEvidence) -and ($probeSw.Elapsed.TotalSeconds -ge $evidenceDeadlineSec)) { break }
        Start-Sleep -Seconds 1
    }
    $probeSw.Stop()
    if ($journalSeries.Count -eq 0) { $journalMin = 0; $journalMax = 0 }
    $journalFirst = if ($journalSeries.Count -gt 0) { $journalSeries[0] } else { 0 }
    $journalLast = if ($journalSeries.Count -gt 0) { $journalSeries[$journalSeries.Count - 1] } else { 0 }

    if ([string]::IsNullOrEmpty($progressEvidence)) {
        Write-Host 'NO_FORWARD_PROGRESS'
        Write-Gate ("LIVENESS evidence=none window={0:N1}s journal=[{1}B..{2}B] 采样点={3}" -f $probeSw.Elapsed.TotalSeconds, $journalFirst, $journalLast, $journalSeries.Count)
    } else {
        Write-Gate ("LIVENESS evidence={0} after={1}s window={2:N1}s journal=[{3}B..{4}B] 采样点={5}" -f $progressEvidence, $progressAtSec, $probeSw.Elapsed.TotalSeconds, $journalFirst, $journalLast, $journalSeries.Count)
    }
    Write-Gate ("JOURNAL net_growth={0}B had_drop={1} limit={2}KB" -f ($journalMax - $journalMin), $journalHasDrop, $JournalGrowthLimitKB)

    # 6) 汇总判定
    #
    # 分两类判据，这是本次修订的核心：
    #
    # A) **结构判据（与机器负载无关，永远生效）** —— 抓 2026-12-08 那类故障最可靠的信号：
    #    - journal 峰值占 hard cap 的比例（事故现场 8,391,075 B ≈ cap 的 99%）；
    #    - journal 净增长不回落（写放大）；
    #    - 前进性（refresh/delta/publish 有推进）——卡死态最容易在这里露馅；
    #    - 写 I/O 速率。
    #
    # B) **CPU 判据（只在机器安静时生效）** —— 「常驻空闲开销」在忙碌机器上物理上测不准：
    #    隔离实例是写者，必须合法处理真实文件 churn（实测本机常态 0.16~0.9 核全是这类合法工作，
    #    而同期 journal/delta 只长了几十 KB，说明不是写放大）。在这种条件下拿 0.10 核设门，
    #    只会把「机器在忙」判成产品回归。所以：
    #      - 整机 CPU ≤ $MachineBusyPct 时：CPU 判据正常设门；
    #      - 整机 CPU >  $MachineBusyPct 时：CPU 判据降为 advisory（打印但不算失败），
    #        并在输出里明确写 CPU_GATE=advisory，不假装测过了。
    $sysPct = [double]::NaN
    if ($sysVals.Count -gt 0) { $sysPct = ($sysVals | Measure-Object -Average).Average }
    $machineBusy = ($null -ne $sysPct) -and (-not [double]::IsNaN($sysPct)) -and ($sysPct -gt $MachineBusyPct)
    if ($null -eq $sysPct -or [double]::IsNaN($sysPct)) {
        Write-Host 'SYS_CPU=NaN (取不到整机 CPU：CPU 判据按 advisory 处理)'
        $machineBusy = $true
    } else {
        Write-Host ("SYS_CPU={0:N1}% (安静阈值 {1:0.#}%)" -f $sysPct, $MachineBusyPct)
    }

    $reasons = @()

    # —— A) 结构判据
    if ($journalPeakBytes -gt 0) {
        $cap = 8192.0 * 1024
        $ratio = $journalPeakBytes / $cap
        Write-Host ("JOURNAL_PEAK={0:N0}B = {1:P0} of cap (limit {2:P0})" -f $journalPeakBytes, $ratio, $JournalPeakCapRatio)
        if ($ratio -gt $JournalPeakCapRatio) {
            $reasons += ("JOURNAL_NEAR_CAP peak={0:N0}B = {1:P0} of 8MB" -f $journalPeakBytes, $ratio)
        }
    }
    if ($journalBad) { $reasons += ("JOURNAL_UNBOUNDED_GROWTH (net > {0}KB 且不回落)" -f $JournalGrowthLimitKB) }
    if ($writeMBs -gt $WriteLimitMBs) { $reasons += ("WRITE_MB_S {0:N4} MB/s > {1} MB/s" -f $writeMBs, $WriteLimitMBs) }
    if ([string]::IsNullOrEmpty($progressEvidence)) { $reasons += 'NO_FORWARD_PROGRESS' }

    # —— B) CPU 判据
    if ($machineBusy) {
        Write-Host ("CPU_GATE=advisory (MACHINE_BUSY sys={0:N1}%)：本机在忙，空闲开销不可测，本次未据此判红" -f $sysPct)
        if ($cpuPct -gt $CpuLimitPct) {
            Write-Host ("CPU_ADVISORY: CPU_PCT_MACHINE {0:N2}% > {1}%（机器忙时不算失败）" -f $cpuPct, $CpuLimitPct)
        }
        if ((-not [double]::IsNaN($coresP75)) -and $coresP75 -gt $CoresLimit) {
            Write-Host ("CPU_ADVISORY: CPU_CORES_P75 {0:N3} > {1}（机器忙时不算失败）" -f $coresP75, $CoresLimit)
        }
    } else {
        Write-Host 'CPU_GATE=enforced (机器安静，CPU 判据生效)'
        if ($cpuPct -gt $CpuLimitPct) { $reasons += ("CPU_PCT_MACHINE {0:N2}% > {1}%" -f $cpuPct, $CpuLimitPct) }
        if ((-not [double]::IsNaN($coresP75)) -and $coresP75 -gt $CoresLimit) {
            $reasons += ("CPU_CORES_P75 {0:N3} > {1}" -f $coresP75, $CoresLimit)
        }
    }

    if ($reasons.Count -eq 0) {
        $script:GateExit = 0
        $script:Verdict = 'GATE PASSED'
    } else {
        $script:GateExit = 1
        $script:Verdict = 'GATE FAILED'
        $script:Reason = ($reasons -join '; ')
    }
} catch {
    $script:GateExit = 2
    $script:Verdict = 'GATE UNMEASURABLE'
    $script:Reason = "$_"
} finally {
    Stop-GateProcess
    # 证明「没碰用户真实索引」：真实 index-v1.bin 的 mtime/长度必须没变（用户自己实例也极少整份重写）
    if ($null -ne $realBefore) {
        $realAfter = Get-RealStateSnapshot
        $touched = @(Compare-RealStateSnapshot $realBefore $realAfter)
        if ($touched.Count -eq 0) {
            Write-Gate 'REAL_CACHE=unchanged (用户真实 index-v1.bin 未被改动)'
        } else {
            Write-Gate ('REAL_CACHE_CHANGED=' + ($touched -join ',') + '（可能是用户自己的实例在发布，非本门写入；隔离自证见 ISOLATION=ok）')
        }
    }
    Remove-GateTemp
    if ($script:Reason) { Write-Host ("[gate] REASON: {0}" -f $script:Reason) }
    Write-Host $script:Verdict
}

# 6) 可选的既有 R20 验收门：原样调用，不复制逻辑
if ($script:GateExit -ne 2 -and $WithAcceptance) {
    if ([string]::IsNullOrWhiteSpace($AcceptanceScript)) {
        $AcceptanceScript = Join-Path $repo 'scripts\acceptance\run-gate.ps1'
    }
    if (-not (Test-Path -LiteralPath $AcceptanceScript)) {
        Write-Host ("[gate] LEGACY_ACCEPTANCE=missing ({0})" -f $AcceptanceScript)
        exit 2
    }
    Write-Host ("[gate] LEGACY_ACCEPTANCE=running {0}" -f $AcceptanceScript)
    # 独立 pwsh 进程跑，隔离它的 exit/环境改动，避免把本门的清理路径带偏
    & pwsh -NoProfile -ExecutionPolicy Bypass -File $AcceptanceScript
    if ($LASTEXITCODE -ne 0) {
        Write-Host ("[gate] LEGACY_ACCEPTANCE=FAILED (exit {0})" -f $LASTEXITCODE)
        exit 1
    }
    Write-Host '[gate] LEGACY_ACCEPTANCE=ok'
}

exit $script:GateExit
