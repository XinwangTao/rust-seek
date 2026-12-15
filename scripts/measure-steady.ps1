#requires -Version 7.0
<#
.SYNOPSIS
    常驻开销验收：用「每轮刷新的 CPU 毫秒数」代替「核数」，判断某个版本是否真的让
    常驻开销变贵，输出 MS_PER_ROUND / COMPARABLE / VERDICT（退出码 0 / 1 / 2）。

.DESCRIPTION
    为什么不能用核数（2026-12-15 实测结论，两条污染各自独立）：
      1. **累计平均被启动成本摊薄**：同一台机器上 v6.2.0 跑 67.9 h 摊出 0.0075 核，
         v6.2.3 跑 15.43 h 摊出 0.0173 核。启动相的固定成本在 67.9 h 里被摊成
         0.002 核、在 15.43 h 里被摊成 0.009 核——**同一份代码能差 4 倍**。
      2. **瞬时核数被外部 churn 污染**：其它进程（安全软件、编辑器、本机 agent）
         吐出的文件事件会诱发刷新 / compaction / 815 MB 整份重写。同一进程内连续
         18 分钟实测到 0.011 → 0.729 核（66 倍摆幅），且与整机 CPU% 的相关系数
         只有 0.21——「机器不忙」并不等于「rust-seek 不忙」。
    两个都排除之后，唯一可比的是**每单位工作的成本**：

        ms_per_round = Δ(refresh_cpu_us) / 1000 / Δ(refresh_rounds)

    `refresh_cpu_us` 是刷新线程自己的 CPU 时间（不是 wall time，不含 condvar / 锁 /
    I/O 等待，也不含别的线程），所以它不随「机器忙不忙」变；再除以本轮真正干活的
    轮数，启动成本就被摊到 1–2 轮里（占比可忽略），而「机器吵所以多刷了几轮」会
    同时抬高分子和分母、彼此抵消。

    用法（同一台机器、A/B 交替、每段 ≥2 h，这是唯一能抵消 churn 日历的做法）：

        # 1) 先跑基线版本（比如 v6.2.0），采一个窗口存起来
        pwsh -File scripts\measure-steady.ps1 -Mode baseline -IntervalSec 3600

        # 2) 部署候选版本，再采一个同长度窗口
        pwsh -File scripts\measure-steady.ps1 -Mode candidate -IntervalSec 3600

    判据（机械判定，不靠肉眼）：
      · Δrefresh_rounds < -MinRounds                        => INSUFFICIENT_ROUNDS（分母太小，比值不可信）
      · 进程 uptime < -UptimeGuardMin 分钟                   => TOO_EARLY（启动相最多污染 1–2 轮，但缓存校验/
                                                                 首次发布仍在跑，先等）
      · 两窗口 churn（Δdirty_dropped_total/h）相差 > -MaxChurnRatio 倍 => INCOMPARABLE（工作负载不同，比值无意义）
      · ms_per_round 比基线高 > -MaxRegressionRatio 倍        => REGRESSED
      · 其余                                                 => STEADY
      退出码：0 = STEADY / 1 = REGRESSED / 2 = 测不了（TOO_EARLY / INSUFFICIENT_ROUNDS /
      INCOMPARABLE / NO_BASELINE / DEGRADED）。与 scripts\verify-deployed-build.ps1 的
      0/1/2 约定一致，**不抛裸异常**。

    只读保证（硬约束）：
      · 只**读** `%LOCALAPPDATA%\rust-seek\stats.json`，绝不写该目录下任何文件；
      · 唯一会写的是 -BaselineFile（默认在 $env:TEMP 下），用于跨两次调用保存基线；
      · 不启动 / 不停止 / 不重启任何 rust-seek 进程（-ProcessId 只用于读 uptime 与
        TotalProcessorTime，不做任何控制）；
      · 不改任何仓库文件。

.PARAMETER StatsPath
    写者进程落盘的 stats.json 路径。默认 $env:LOCALAPPDATA\rust-seek\stats.json。

.PARAMETER IntervalSec
    两次采样之间的秒数。默认 300（5 分钟）。真正做 A/B 时建议 3600（1 h）以上：
    窗口越长，单次 compaction / 整份发布对比值的影响越小。

.PARAMETER MinRounds
    窗口内至少要有多少轮刷新才出结论。默认 200。低于它就判 INSUFFICIENT_ROUNDS：
    分母太小时，「1 轮 13.6 s 的 compaction」就能把 ms_per_round 抬到天上。

.PARAMETER UptimeGuardMin
    进程 uptime 至少多少分钟才接受本次结果。默认 30。启动相（载入 815 MB 缓存、
    后台全份哈希校验、首次整份发布）不该混进稳态验收。

.PARAMETER DegradedUptimeGuardMin
    降级口径（生产版还没有 `refresh_cpu_us`、退化成 Δ进程 CPU）时使用的启动相闸，
    默认 90 分钟。为什么比 30 严：降级口径把**整段启动相成本**也算进窗口，而本机实测
    启动相长达 78.5 min（载入 815 MB → 后台全份哈希校验 → 首次 815 MB 整份发布才收尾）。
    取 90 = 实测值 + 余量；不改这一项就等于重犯「累计平均被启动相污染」的错。

.PARAMETER ProcessId
    写者进程 PID。**必填**（v2）：没有 uptime 就无法证明已经过启动相，而启动相在本机
    实测长达 78.5 min —— 不设这道闸等于让启动成本重新污染比值。用途：(a) 算 uptime 过
    `-UptimeGuardMin` / 降级模式下的 `-DegradedUptimeGuardMin` 闸；(b) 在
    `refresh_cpu_us` 缺失（旧二进制）时降级用 TotalProcessorTime 差分。

.PARAMETER Mode
    baseline = 采一个窗口并写入 -BaselineFile；candidate = 采一个窗口并与基线比较。
    默认 candidate。

.PARAMETER BaselineFile
    基线结果文件。默认 $env:TEMP\rust-seek-steady-baseline.json（**不在产品目录里**）。

.PARAMETER MaxChurnRatio
    两窗口 churn 的可比上限（倍数）。默认 2.0：超过就判 INCOMPARABLE。

.PARAMETER MaxRegressionRatio
    允许的回归倍数。默认 1.2（+20% 以内算噪声：项目里 T1.1 各切片的实测噪声量级
    在 ±15% 以内）。

.PARAMETER NoMachineCpu
    跳过整机 CPU% 采样（只作为共变量记录，不参与判定；-NoMachineCpu 时该字段为 <skipped>）。

.EXAMPLE
    pwsh -NoProfile -File scripts\measure-steady.ps1 -Mode baseline -IntervalSec 3600 -ProcessId 40044
    采一段基线并存盘。

.EXAMPLE
    pwsh -NoProfile -File scripts\measure-steady.ps1 -IntervalSec 3600 -ProcessId 40044
    采一段候选窗口，与基线比较，打印 VERDICT。

.NOTES
    与 scripts\verify-deployed-build.ps1 的分工：
      · verify-deployed-build.ps1 回答「机器上跑的是不是当前源码构建的」（部署漂移）；
      · measure-steady.ps1    回答「这个版本跑起来是不是更贵」（性能回归）。
    两者都用 VERDICT + 0/1/2 退出码，可串在同一个发布后检查里。
#>
[CmdletBinding()]
param(
    [string]$StatsPath = (Join-Path $env:LOCALAPPDATA 'rust-seek\stats.json'),
    [int]$IntervalSec = 300,
    [int]$MinRounds = 200,
    [int]$UptimeGuardMin = 30,
    [int]$DegradedUptimeGuardMin = 90,
    [int]$ProcessId = 0,
    [ValidateSet('baseline', 'candidate')]
    [string]$Mode = 'candidate',
    [string]$BaselineFile = (Join-Path $env:TEMP 'rust-seek-steady-baseline.json'),
    [double]$MaxChurnRatio = 2.0,
    [double]$MaxRegressionRatio = 1.2,
    [switch]$NoMachineCpu
)

$ErrorActionPreference = 'Stop'

function Write-Field {
    param([string]$Name, [AllowNull()][object]$Value)
    $text = if ($null -eq $Value) { '<null>' } elseif ($Value -is [string] -and [string]::IsNullOrWhiteSpace($Value)) { '<empty>' } else { [string]$Value }
    '{0,-24} {1}' -f $Name, $text
}

function Exit-With {
    param([int]$Code, [string]$Reason)
    Write-Field 'REASON' $Reason
    exit $Code
}

# 读一次 stats.json：返回 字段快照 + 采样时刻。缺文件 / 非法 JSON 一律返回 $null
# （绝不让 ConvertFrom-Json 抛裸异常：写者可能正好在写这个文件）。
function Read-StatsSnapshot {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    try {
        $raw = Get-Content -LiteralPath $Path -Raw -ErrorAction Stop
        if ([string]::IsNullOrWhiteSpace($raw)) { return $null }
        $j = $raw | ConvertFrom-Json -ErrorAction Stop
    } catch {
        return $null
    }
    [pscustomobject]@{
        At                    = Get-Date
        RefreshRounds         = [int64]$j.refresh_rounds
        RefreshCpuUs          = if ($null -ne $j.refresh_cpu_us) { [int64]$j.refresh_cpu_us } else { $null }
        RefreshCpuUsPresent   = ($null -ne $j.refresh_cpu_us)
        DirtyDropped          = if ($null -ne $j.dirty_dropped_total) { [int64]$j.dirty_dropped_total } else { 0 }
        DirsEnumerated        = if ($null -ne $j.dirs_enumerated_total) { [int64]$j.dirs_enumerated_total } else { $null }
        EntriesEnumerated     = if ($null -ne $j.entries_enumerated_total) { [int64]$j.entries_enumerated_total } else { $null }
        PendingDirty          = [int64]$j.pending_dirty
        Entries               = if ($null -ne $j.entries) { [int64]$j.entries } else { 0 }
        LastRefreshUs         = if ($null -ne $j.last_refresh_us) { [int64]$j.last_refresh_us } else { 0 }
        LoadMs               = if ($null -ne $j.load_ms) { [int64]$j.load_ms } else { 0 }
        FullScans             = if ($null -ne $j.full_scans) { [int64]$j.full_scans } else { 0 }
        Raw                   = $raw
    }
}

function Get-MachineCpuPercent {
    # 单点读整机 CPU%（Win32 性能计数器，只读）。读不到返回 $null。
    try {
        $c = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'" -ErrorAction Stop
        if ($null -ne $c.PercentProcessorTime) { return [double]$c.PercentProcessorTime }
    } catch { }
    return $null
}

# ---------- 0. 预检 ----------
if (-not (Test-Path -LiteralPath $StatsPath)) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "stats.json 不存在：$StatsPath（写者没跑 / 路径不对 / 读者模式没有 stats）"
}

$proc = $null
$uptimeMin = $null
if ($ProcessId -gt 0) {
    $proc = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($null -eq $proc) {
        Write-Field 'VERDICT' 'UNKNOWN'
        Exit-With 2 "PID $ProcessId 不存在（进程已退出？）"
    }
    $uptimeMin = ((Get-Date) - $proc.StartTime).TotalMinutes
    # 降级路径要用：窗口起点的进程累计 CPU（秒）。null = 没给 PID，无法降级。
    $procCpuAtStart = $proc.TotalProcessorTime.TotalSeconds
} else {
    $procCpuAtStart = $null
}

$s1 = Read-StatsSnapshot -Path $StatsPath
if ($null -eq $s1) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "stats.json 读了但解析失败（写者正在写？重试一次）"
}

# ---------- 1. 采窗口（顺带采整机 CPU 作共变量） ----------
$machineSamples = @()
if (-not $NoMachineCpu) {
    $m = Get-MachineCpuPercent
    if ($null -ne $m) { $machineSamples += $m }
}

$elapsed = 0
$step = [Math]::Min(10, [Math]::Max(1, $IntervalSec))
while ($elapsed -lt $IntervalSec) {
    $nap = [Math]::Min($step, $IntervalSec - $elapsed)
    Start-Sleep -Seconds $nap
    $elapsed += $nap
    if (-not $NoMachineCpu -and ($elapsed % 10) -eq 0) {
        $m = Get-MachineCpuPercent
        if ($null -ne $m) { $machineSamples += $m }
    }
}

$s2 = Read-StatsSnapshot -Path $StatsPath
if ($null -eq $s2) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "第二次读 stats.json 失败（写者可能刚重启）"
}

# ---------- 2. 算增量 ----------
$wallSec = ($s2.At - $s1.At).TotalSeconds
if ($wallSec -le 0) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "两次采样时刻相同（时钟跳变？）"
}

$dRounds = $s2.RefreshRounds - $s1.RefreshRounds
$dDirty  = $s2.DirtyDropped - $s1.DirtyDropped
$hours   = $wallSec / 3600.0
$dirtyPerHour = if ($hours -gt 0) { [Math]::Round($dDirty / $hours, 1) } else { 0 }

Write-Field 'MODE' $Mode
Write-Field 'WINDOW_SEC' ([Math]::Round($wallSec, 0))
Write-Field 'ROUNDS' $dRounds
Write-Field 'DIRTY_DROPPED' $dDirty
Write-Field 'DIRTY_PER_HOUR' $dirtyPerHour
Write-Field 'PENDING_DIRTY_END' $s2.PendingDirty
Write-Field 'ENTRIES' $s2.Entries
if ($machineSamples.Count -gt 0) {
    $avg = [Math]::Round(($machineSamples | Measure-Object -Average).Average, 1)
    Write-Field 'MACHINE_CPU_PCT' "$avg (n=$($machineSamples.Count))"
} else {
    Write-Field 'MACHINE_CPU_PCT' '<skipped>'
}
if ($null -ne $uptimeMin) {
    Write-Field 'PROCESS_UPTIME_MIN' ([Math]::Round($uptimeMin, 1))
} else {
    Write-Field 'PROCESS_UPTIME_MIN' '<unknown>'
}

# ---------- 3. 主指标：ms_per_round ----------
$degraded = $false
$degradedReason = ''
$dCpuUs = $null
$cpuSource = 'refresh_cpu_us'

if ($s1.RefreshCpuUsPresent -and $s2.RefreshCpuUsPresent) {
    $dCpuUs = $s2.RefreshCpuUs - $s1.RefreshCpuUs
} elseif ($null -ne $procCpuAtStart) {
    # 优雅降级：老二进制没有 refresh_cpu_us（R2 计数器之前构建的）。退化成
    # Δ进程 TotalProcessorTime / Δrefresh_rounds 并标 DEGRADED=true。
    # 口径比主指标脏：含 watcher 回调、查询线程、GUI/剪贴板线程的 CPU，
    # 正是主指标要排除的那部分污染，所以只当粗略证据、不能当验收依据。
    $degraded = $true
    $cpuSource = 'process_TotalProcessorTime'
    $procEnd = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($null -ne $procEnd) {
        $dCpuUs = [int64](($procEnd.TotalProcessorTime.TotalSeconds - $procCpuAtStart) * 1e6)
    }
}

if ($null -eq $dCpuUs) {
    Write-Field 'CPU_SOURCE' $cpuSource
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 '拿不到刷新 CPU：stats.json 缺 refresh_cpu_us，且没给 -ProcessId（降级口径也需要它）'
}

Write-Field 'CPU_SOURCE' $cpuSource
Write-Field 'REFRESH_CPU_US' $dCpuUs
Write-Field 'DEGRADED' ($degraded.ToString().ToLower())

if ($dRounds -lt $MinRounds) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "Δrefresh_rounds=$dRounds < MinRounds=$MinRounds（分母太小，单次 compaction 就能把比值抬飞）"
}

$msPerRound = [Math]::Round(($dCpuUs / 1000.0) / [double]$dRounds, 3)
Write-Field 'MS_PER_ROUND' $msPerRound

if ($null -ne $s2.DirsEnumerated -and $null -ne $s1.DirsEnumerated) {
    $dDirs = $s2.DirsEnumerated - $s1.DirsEnumerated
    Write-Field 'DIRS_ENUMERATED' $dDirs
    if ($dDirs -gt 0) {
        Write-Field 'US_PER_DIR' ([Math]::Round([double]$dCpuUs / [double]$dDirs, 2))
    }
}
if ($null -ne $s2.EntriesEnumerated -and $null -ne $s1.EntriesEnumerated) {
    $dEnt = $s2.EntriesEnumerated - $s1.EntriesEnumerated
    Write-Field 'ENTRIES_ENUMERATED' $dEnt
    if ($dEnt -gt 0) {
        Write-Field 'US_PER_ENTRY' ([Math]::Round([double]$dCpuUs / [double]$dEnt, 3))
    }
}

# ---------- 3b. R2b：整份重写的归因（旧版本没有这些字段时静默跳过） ----------
# 用途：验收时顺手回答「这次 815 MB 重写是被什么触发的」。体积阈值（32 MB / 8192 段）
# 与身份失配的代价天差地别——前者是设计，后者是「一次瞬时失败直达整份重写」。
$dkNames = @('none', 'segments', 'bytes', 'identity', 'corrupt', 'iofail', 'nobase')
try {
    $raw2 = $s2.Raw | ConvertFrom-Json
    if ($null -ne $raw2.delta_need_compaction_reason) {
        $ri = [int]$raw2.delta_need_compaction_reason
        $rn = if ($ri -ge 0 -and $ri -lt $dkNames.Count) { $dkNames[$ri] } else { "unknown($ri)" }
        Write-Field 'COMPACTION_REASON' $rn
        $parts = @()
        foreach ($k in $dkNames[1..6]) {
            $v = $raw2."dk_reason_$k"
            if ($null -ne $v) { $parts += ('{0}={1}' -f $k, $v) }
        }
        if ($parts.Count -gt 0) { Write-Field 'DK_REASON_COUNTS' ($parts -join ' ') }
    }
} catch { }

# ---------- 4. 启动相闸 ----------
#
# 降级口径（Δ进程 TotalProcessorTime）会把**整段启动相成本**算进窗口：本机实测启动相
# 长达 78.5 min（载入 815 MB 缓存 → 后台全份哈希校验 → 直到首次 815 MB 整份发布才收尾，
# 见 journal 头 unix 1797245453 = 2026-12-14 18:50:53）。所以在降级模式下把闸抬到
# max(UptimeGuardMin, DegradedUptimeGuardMin=90)，否则就会原地重犯「累计平均被启动相
# 污染」的错——那正是本脚本存在的理由。
$effectiveGuardMin = $UptimeGuardMin
if ($degraded) {
    $effectiveGuardMin = [Math]::Max($UptimeGuardMin, $DegradedUptimeGuardMin)
    Write-Field 'DEGRADED_UPTIME_GUARD_MIN' $effectiveGuardMin
}
if ($null -eq $uptimeMin) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 '必须给 -ProcessId：没有 uptime 就无法证明已过启动相（启动相最长可达 ~79 min）'
}
if ($uptimeMin -lt $effectiveGuardMin) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "进程 uptime=$([Math]::Round($uptimeMin,1)) min < $effectiveGuardMin min（启动相不该进稳态验收）"
}

# ---------- 5. 基线 / 比较 ----------
$record = [pscustomobject]@{
    CapturedAt    = (Get-Date).ToString('o')
    MsPerRound    = $msPerRound
    RefreshCpuUs  = $dCpuUs
    Rounds        = $dRounds
    DirtyPerHour  = $dirtyPerHour
    WindowSec     = [Math]::Round($wallSec, 0)
}

if ($Mode -eq 'baseline') {
    try {
        $record | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $BaselineFile -Encoding utf8 -ErrorAction Stop
    } catch {
        Write-Field 'VERDICT' 'UNKNOWN'
        Exit-With 2 "基线写不进 $BaselineFile：$($_.Exception.Message)"
    }
    Write-Field 'BASELINE_FILE' $BaselineFile
    Write-Field 'VERDICT' 'BASELINE_SAVED'
    exit 0
}

if (-not (Test-Path -LiteralPath $BaselineFile)) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "没有基线文件：$BaselineFile（先跑一次 -Mode baseline）"
}
try {
    $base = Get-Content -LiteralPath $BaselineFile -Raw | ConvertFrom-Json
} catch {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "基线文件读不出来：$BaselineFile"
}
if ($null -eq $base.MsPerRound -or [double]$base.MsPerRound -le 0) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "基线 ms_per_round 非法：$($base.MsPerRound)"
}

Write-Field 'BASELINE_MS_PER_ROUND' ([double]$base.MsPerRound)
Write-Field 'BASELINE_DIRTY_PER_HOUR' ([double]$base.DirtyPerHour)

# 可比性：两窗口 churn 差 > MaxChurnRatio ⇒ 工作负载不同，比值无意义。
$churnLo = [Math]::Min([double]$base.DirtyPerHour, [double]$dirtyPerHour)
$churnHi = [Math]::Max([double]$base.DirtyPerHour, [double]$dirtyPerHour)
$churnRatio = if ($churnLo -gt 0) { [Math]::Round($churnHi / $churnLo, 2) } else { '<∞>' }
Write-Field 'CHURN_RATIO' $churnRatio

if ($churnLo -le 0 -or $churnRatio -eq '<∞>' -or [double]$churnRatio -gt $MaxChurnRatio) {
    Write-Field 'COMPARABLE' 'false'
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "两窗口 churn 差 $churnRatio 倍 (>$MaxChurnRatio)：工作负载不同，ms_per_round 不可比。请在相近 churn 时段重采，或做交错 A/B。"
}

Write-Field 'COMPARABLE' 'true'
$ratio = [Math]::Round($msPerRound / [double]$base.MsPerRound, 3)
Write-Field 'REGRESSION_RATIO' $ratio

if ($ratio -gt $MaxRegressionRatio) {
    Write-Field 'VERDICT' 'REGRESSED'
    Exit-With 1 "ms_per_round $msPerRound 是基线 $($base.MsPerRound) 的 $ratio 倍 (>$MaxRegressionRatio)：常驻开销回归"
}

Write-Field 'VERDICT' 'STEADY'
Write-Field 'REASON' "ms_per_round $msPerRound vs 基线 $($base.MsPerRound)（$ratio 倍，≤$MaxRegressionRatio），churn 比 $churnRatio 倍（≤$MaxChurnRatio）"
exit 0
