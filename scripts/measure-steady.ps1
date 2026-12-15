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

    基线落在哪、下次怎么用：
      · 默认 -BaselineFile = $env:TEMP\rust-seek-steady-baseline.json（**不在产品目录**，
        不碰 %LOCALAPPDATA%\rust-seek）；内容 = ms_per_round / Δrefresh_cpu_us / 轮数 /
        dirty_per_hour + 来源指纹（PID / exe 路径 / uptime / 落盘窗口 / 尖峰占比）。
      · 下次把候选版本部署到**同一台机器**后，跑一次 -Mode candidate（默认）即可：脚本先
        用 Δdirty_dropped_total/h 判断两窗口工作负载是否可比，再按 ms_per_round 比值出
        STEADY / REGRESSED。%TEMP% 会被系统清理，长期对比请用 -BaselineFile 指到仓库外
        的固定路径（例如 D:\perf\rust-seek-baseline.json）。

    ⚠ 已知口径缺陷（2026-12-15 在 v6.2.4 / PID 55028 上确认；修好之前本脚本只报数不出结论）：
      分子 refresh_cpu_us 由 RefreshCpuGuard 记在 refresh_in_place **入口**（src/index.rs:7910），
      覆盖**所有** refresh_in_place 调用；分母 refresh_rounds 只在 refresh_now_mode 里 +1
      （src/index.rs:3906）。spawn_refresh_async 的后台补轮（4116 / 4132）与
      live_drive_root_reconcile（14990 / 15010）都调 refresh_in_place ⇒ CPU 进分子、轮数不进分母。
      再叠加「每轮工作量差 15–20 倍」（同机 dr=12 的 60 s 窗口，ΔCPU 15,625–359,375 us，23 倍；
      每轮目录数 1.3–19.7），裸 ms_per_round 既不可复现、也不是「单位工作成本」。
      实测后果：同一进程、同一二进制、期间未部署，连续两个 300 s 窗口给出 8.594 与
      11.118 ms/轮（+29%，越过 1.2 倍闸 ⇒ 假 REGRESSED）；60 s 子窗口摆幅 1.302–89.844（69 倍）。
      ⇒ 回归判定改用**同机交错 A/B**：等长窗口 ≥1 h、≥3 组交替、比比值中位数。

    判据（机械判定，不靠肉眼）：
      · Δrefresh_rounds < -MinRounds                        => INSUFFICIENT_ROUNDS（分母太小，比值不可信）
      · 进程 uptime < -UptimeGuardMin 分钟                   => TOO_EARLY（启动相最多污染 1–2 轮，但缓存校验/
                                                                 首次发布仍在跑，先等）
      · 两窗口 churn（Δdirty_dropped_total/h）相差 > -MaxChurnRatio 倍 => INCOMPARABLE（工作负载不同，比值无意义）
      · METRIC_SUSPECT（口径/尖峰/窗内抖动任一命中）：默认恒判 UNKNOWN，退出码 2，不落基线
      · 单个落盘子窗口占 Δrefresh_cpu_us > -MaxBurstShare  => UNKNOWN（本窗口由一次尖峰主导）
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

.PARAMETER MaxBurstShare
    单个落盘子窗口（≤60 s）占整个窗口 Δrefresh_cpu_us 的比例上限，默认 0.5。
    超过就判 UNKNOWN（退出码 2：测不了），不落基线也不出回归结论。为什么必须有这道闸
    （2026-12-15 真机实测，同一进程、同一二进制、没有部署）：连续两个 300 s 窗口的
    ms_per_round 是 8.594 与 11.118（+29%，判成假 REGRESSED），而其中 70% 的 CPU 来自
    一个 359 ms 的尖峰；60 s 子窗口的比值摆幅是 1.30 → 89.84 ms/轮（69 倍）。
    子窗口数 < 3（例如 -IntervalSec ≤ 120，或伪造 stats 的回归测试）时不启用此闸，
    以免改变既有 A/B/C/D 语义。

.PARAMETER AllowUnvalidatedMetric
    显式豁免「口径未修复」的拒判。默认不给结论：不加这个开关时 METRIC_SUSPECT 恒为 true、
    VERDICT=UNKNOWN、退出码 2，且 -Mode baseline 拒绝落基线。存在的唯一理由是让伪造 stats 的
    自测（BASELINE_SAVED / STEADY / REGRESSED / UNKNOWN 四条路径）仍可断言；
    **生产验收不要用它**。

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
    [double]$MaxBurstShare = 0.5,
    [switch]$AllowUnvalidatedMetric,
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
    # 落盘时刻（mtime）。写者用的是「先写临时文件再 rename」（src/main.rs write_state_file），
    # 所以 mtime 就是这一份内容被原子换上的时刻。stats.json 节流 60 s 落盘（实测 60.1 s/次、
    # 读侧滞后 11.4–56.6 s），只有 mtime 能把 Δ 计数器对应回它真正覆盖的窗口。
    $writeAt = $null
    try { $writeAt = (Get-Item -LiteralPath $Path -ErrorAction Stop).LastWriteTime } catch { }
    [pscustomobject]@{
        At                    = Get-Date
        WriteAt               = $writeAt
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
        Compactions           = if ($null -ne $j.compactions) { [int64]$j.compactions } else { 0 }
        DeltaCompactions      = if ($null -ne $j.delta_compactions) { [int64]$j.delta_compactions } else { 0 }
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

# ---------- 0b. 启动相闸（前置） ----------
# 老顺序是先采满一个窗口（默认 300 s，A/B 时 3600 s）再判 uptime，白等一整个窗口才回
# TOO_EARLY。判据完全不变，只是把同一道闸提前；下面第 4 节那段保留作防御（只有
# 「s1 有 refresh_cpu_us、s2 没有」这种不可能的组合才会走到）。
$preGuardMin = $UptimeGuardMin
if (-not $s1.RefreshCpuUsPresent) {
    $preGuardMin = [Math]::Max($UptimeGuardMin, $DegradedUptimeGuardMin)
}
if ($null -eq $uptimeMin) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 '必须给 -ProcessId：没有 uptime 就无法证明已过启动相（启动相最长可达 ~79 min）'
}
if ($uptimeMin -lt $preGuardMin) {
    Write-Field 'PROCESS_UPTIME_MIN' ([Math]::Round($uptimeMin, 1))
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "进程 uptime=$([Math]::Round($uptimeMin,1)) min < $preGuardMin min（启动相不该进稳态验收）；本次未采窗口"
}

# ---------- 1. 采窗口（顺带采整机 CPU 作共变量） ----------
$machineSamples = @()
if (-not $NoMachineCpu) {
    $m = Get-MachineCpuPercent
    if ($null -ne $m) { $machineSamples += $m }
}

# 子采样间隔 = 落盘节流周期（实测 60.1 s/次）：再密也只会重复读到同一份快照。
# 用途只有一个：把一个窗口拆成若干落盘子窗口，看清「整窗的 ms_per_round 是不是由
# 单个尖峰主导」——真机上单点判定不可复现的主因就在这里。
$subStep = [Math]::Min(60, [Math]::Max(1, $IntervalSec))
$subSamples = [System.Collections.Generic.List[object]]::new()
if ($null -ne $s1.RefreshCpuUs) {
    $subSamples.Add([pscustomobject]@{ Rounds = $s1.RefreshRounds; Cpu = $s1.RefreshCpuUs })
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
    # 只在「窗口还没结束」时取子样本：最后一个必须由紧接着的 $s2 充当，否则 $s2 与
    # 最后一个子样本是同一次落盘，BURST_SHARE 的分母会少一段。
    if ($subSamples.Count -gt 0 -and $IntervalSec -gt $subStep -and
        ($elapsed % $subStep) -eq 0 -and $elapsed -lt $IntervalSec) {
        $ss = Read-StatsSnapshot -Path $StatsPath
        if ($null -ne $ss -and $null -ne $ss.RefreshCpuUs) {
            $subSamples.Add([pscustomobject]@{ Rounds = $ss.RefreshRounds; Cpu = $ss.RefreshCpuUs })
        }
    }
}

$s2 = Read-StatsSnapshot -Path $StatsPath
if ($null -eq $s2) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "第二次读 stats.json 失败（写者可能刚重启）"
}

# 把窗口终点并入子样本序列：否则最后那段 ≤60 s 片段不进 BURST_SHARE 的分母，
# 「尖峰占比」会被系统性地算大。
if ($subSamples.Count -gt 0 -and $null -ne $s2.RefreshCpuUs) {
    $subSamples.Add([pscustomobject]@{ Rounds = $s2.RefreshRounds; Cpu = $s2.RefreshCpuUs })
}

# ---------- 2. 算增量 ----------
$wallSec = ($s2.At - $s1.At).TotalSeconds
if ($wallSec -le 0) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "两次采样时刻相同（时钟跳变？）"
}

$dRounds = $s2.RefreshRounds - $s1.RefreshRounds
$dDirty  = $s2.DirtyDropped - $s1.DirtyDropped

# 窗口长度有两个：读侧墙上时间（$wallSec）与**数据真正覆盖**的窗口（落盘 mtime 差分）。
# stats.json 是节流落盘（实测 60.1 s/次，读侧滞后 11.4–56.6 s），所以 Δ 计数器覆盖的是
# 「两次落盘之间」而不是「两次读取之间」：300 s 窗口上两者可差 ±61 s（±20%）。
#   · ms_per_round 不受影响：分子分母取自**同一份快照**，比值与窗口边界无关
#     （实测核对：整窗 Δrefresh_cpu_us=515625 / Δrounds=60 ⇒ 8.594，与 60 s 子窗口
#      逐段手算的加权平均完全一致）；
#   · DIRTY_PER_HOUR / CHURN_RATIO 必须用落盘窗口，否则可比性闸自己就带 20% 抖。
$snapSec = $null
if ($null -ne $s1.WriteAt -and $null -ne $s2.WriteAt) {
    $snapDelta = ($s2.WriteAt - $s1.WriteAt).TotalSeconds
    if ($snapDelta -gt 0) { $snapSec = $snapDelta }
}
$churnSec = if ($null -ne $snapSec) { $snapSec } else { $wallSec }
$hours   = $churnSec / 3600.0
$dirtyPerHour = if ($hours -gt 0) { [Math]::Round($dDirty / $hours, 1) } else { 0 }

Write-Field 'MODE' $Mode
Write-Field 'WINDOW_SEC' ([Math]::Round($wallSec, 0))
$snapText = if ($null -ne $snapSec) { [Math]::Round($snapSec, 0) } else { '<unknown>' }
Write-Field 'SNAPSHOT_WINDOW_SEC' $snapText
$lagText = if ($null -ne $s2.WriteAt) { [Math]::Round(($s2.At - $s2.WriteAt).TotalSeconds, 1) } else { '<unknown>' }
Write-Field 'SNAPSHOT_LAG_SEC' $lagText
Write-Field 'ROUNDS' $dRounds
Write-Field 'DIRTY_DROPPED' $dDirty
Write-Field 'DIRTY_PER_HOUR' $dirtyPerHour
Write-Field 'PENDING_DIRTY_END' $s2.PendingDirty
Write-Field 'ENTRIES' $s2.Entries
# 轮型混合的共变量：全盘巡/compaction 各自的 CPU 都不在同一口径里（全盘巡的 stat 工作
# 在辅助线程上、base compaction 在 RefreshCpuGuard 之外），所以它们的出现会直接改变
# ms_per_round 的分母含义。必须与主指标一起记录，否则无法解释窗口间差异。
Write-Field 'FULL_SCANS' ($s2.FullScans - $s1.FullScans)
Write-Field 'COMPACTIONS' ($s2.Compactions - $s1.Compactions)
Write-Field 'DELTA_COMPACTIONS' ($s2.DeltaCompactions - $s1.DeltaCompactions)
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
    # 默认 -IntervalSec 300 与默认 -MinRounds 200 在这台机器上是**互斥**的：实测
    # 11.4–11.7 轮/min（317 s 采到 60 轮），300 s 窗口只有 ~55 轮 ⇒ 默认组合必然 exit 2。
    # 所以这里把实测速率与「至少需要多长窗口」直接打出来，而不是让用户自己猜。
    $perMin = if ($dRounds -gt 0 -and $wallSec -gt 0) { [Math]::Round($dRounds / ($wallSec / 60.0), 1) } else { 0 }
    $needSec = if ($perMin -gt 0) { [int][Math]::Ceiling($MinRounds / $perMin * 60.0) } else { 0 }
    Write-Field 'ROUNDS_PER_MIN' $perMin
    Write-Field 'METRIC_SUSPECT' 'true'
    Write-Field 'METRIC_SUSPECT_REASONS' 'insufficient_rounds'
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 "Δrefresh_rounds=$dRounds < MinRounds=$MinRounds（$perMin 轮/min ⇒ 至少需要 $needSec s 窗口）：分母太小，单次 compaction 就能把比值抬飞"
}

$msPerRound = [Math]::Round(($dCpuUs / 1000.0) / [double]$dRounds, 3)
Write-Field 'MS_PER_ROUND' $msPerRound

# ---------- 3a. 口径与可复现性判定（METRIC_SUSPECT） ----------
# 两条**独立**缺陷，任一都足以让 ms_per_round 不能当回归判据：
#   ① 口径不同源（2026-12-15 逐行确认）：分子 refresh_cpu_us 由 RefreshCpuGuard 在
#      refresh_in_place 入口记账（src/index.rs:7910），覆盖**所有** refresh_in_place 调用；
#      分母 refresh_rounds 只在 refresh_now_mode 里 +1（src/index.rs:3906）。而
#      spawn_refresh_async 的后台补轮（src/index.rs:4116 / 4132）与
#      live_drive_root_reconcile（src/index.rs:14990 / 15010）都会调 refresh_in_place，
#      于是「CPU 进了分子、轮数不进分母」——比值是两个事件集合相除。
#   ② 每轮工作量差 15–20 倍：同机实测 dr=12 的 26 个 60 s 窗口，ΔCPU 从 15,625 到
#      359,375 us（23 倍）；每轮目录数 1.3–19.7 ⇒ 3.9–13.9 ms/轮。分母是「去抖批次」，
#      不是「单位工作」。
# 所以这里不只报数，还要机械判定「这次能不能出结论」：
#   · cpu_without_rounds：某子窗口 ΔCPU>0 而 Δrounds==0（无歧义的口径撕裂证据）；
#   · subwindow_spread  ：子窗口 ms_per_round 的 max/min（>1.5 即本窗口内就抖 >50%）；
#   · burst_share       ：最大子窗口占 ΔCPU（>MaxBurstShare 即整窗被一个尖峰主导）；
#   · scope_unvalidated ：默认恒成立——口径修好前本指标不得用于回归判定；自测
#                         A/B/C/D 时用 -AllowUnvalidatedMetric 显式豁免。
$burstShare = $null
$medianMpr = $null
$subSpread = $null
$cpuWithoutRounds = 0
if ($subSamples.Count -ge 4) {
    $subCpu = @()
    $subMpr = @()
    for ($i = 1; $i -lt $subSamples.Count; $i++) {
        $dc = [int64]$subSamples[$i].Cpu - [int64]$subSamples[$i - 1].Cpu
        $dr = [int64]$subSamples[$i].Rounds - [int64]$subSamples[$i - 1].Rounds
        if ($dc -gt 0 -and $dr -eq 0) { $cpuWithoutRounds++ }
        if ($dc -gt 0) { $subCpu += $dc }
        if ($dc -gt 0 -and $dr -gt 0) { $subMpr += (($dc / 1000.0) / [double]$dr) }
    }
    if ($subCpu.Count -gt 0) {
        $sumC = ($subCpu | Measure-Object -Sum).Sum
        $maxC = ($subCpu | Measure-Object -Maximum).Maximum
        if ($sumC -gt 0) { $burstShare = [Math]::Round([double]$maxC / [double]$sumC, 3) }
    }
    if ($subMpr.Count -gt 0) {
        $sortedMpr = @($subMpr | Sort-Object)
        $mid = [int][Math]::Floor($sortedMpr.Count / 2)
        $medianMpr = if ($sortedMpr.Count % 2 -eq 1) {
            [Math]::Round([double]$sortedMpr[$mid], 3)
        } else {
            [Math]::Round(([double]$sortedMpr[$mid - 1] + [double]$sortedMpr[$mid]) / 2.0, 3)
        }
    }
    if ($subMpr.Count -ge 2) {
        $mnMpr = ($subMpr | Measure-Object -Minimum).Minimum
        $mxMpr = ($subMpr | Measure-Object -Maximum).Maximum
        if ($mnMpr -gt 0) { $subSpread = [Math]::Round($mxMpr / $mnMpr, 2) }
    }
}
Write-Field 'SUB_WINDOWS' $subSamples.Count
$burstText = if ($null -ne $burstShare) { $burstShare } else { '<skipped>' }
Write-Field 'BURST_SHARE' $burstText
$medianText = if ($null -ne $medianMpr) { $medianMpr } else { '<skipped>' }
Write-Field 'MS_PER_ROUND_MEDIAN' $medianText
$spreadText = if ($null -ne $subSpread) { $subSpread } else { '<skipped>' }
Write-Field 'SUBWINDOW_SPREAD' $spreadText
Write-Field 'CPU_WITHOUT_ROUNDS' $cpuWithoutRounds
Write-Field 'METRIC_SCOPE_WARNING' 'numerator=refresh_cpu_us over ALL refresh_in_place (src/index.rs:7910) vs denominator=refresh_rounds only in refresh_now_mode (src/index.rs:3906)'

$suspectReasons = @()
if (-not $AllowUnvalidatedMetric) { $suspectReasons += 'scope_unvalidated' }
if ($cpuWithoutRounds -gt 0) { $suspectReasons += "cpu_without_rounds($cpuWithoutRounds)" }
if ($null -ne $subSpread -and $subSpread -gt 1.5) { $suspectReasons += "subwindow_spread($subSpread)x" }
if ($null -ne $burstShare -and $burstShare -gt $MaxBurstShare) { $suspectReasons += "burst_share($burstShare)" }
$metricSuspect = $suspectReasons.Count -gt 0
Write-Field 'METRIC_SUSPECT' ($metricSuspect.ToString().ToLower())
$reasonText = if ($suspectReasons.Count -gt 0) { $suspectReasons -join ',' } else { '-' }
Write-Field 'METRIC_SUSPECT_REASONS' $reasonText

if ($metricSuspect) {
    Write-Field 'VERDICT' 'UNKNOWN'
    Exit-With 2 ("ms_per_round 不可用（$reasonText）：分子 refresh_cpu_us 计所有 refresh_in_place，" +
        "分母 refresh_rounds 只计 refresh_now_mode 轮次（src/index.rs:7910 vs 3906），且每轮工作量本身差 15–20 倍。" +
        "口径修好前不得用于回归判定——请用同机交错 A/B（等长窗口 ≥1 h、≥3 组、取比值中位数）。")
}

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
# 基线只存「比值所需的最小事实」+ 来源指纹。来源指纹是给未来的人看的：这份基线是在
# 哪个 PID / 哪个二进制 / 多老的进程上采的、覆盖多长的落盘窗口。没有它，一年后打开
# 一个 %TEMP% 里的 json 就只能猜它属于哪个版本（%TEMP% 还会被系统清理）。
$record = [pscustomobject]@{
    CapturedAt    = (Get-Date).ToString('o')
    MsPerRound    = $msPerRound
    RefreshCpuUs  = $dCpuUs
    Rounds        = $dRounds
    DirtyPerHour  = $dirtyPerHour
    WindowSec     = [Math]::Round($wallSec, 0)
    SnapshotWindowSec = if ($null -ne $snapSec) { [Math]::Round($snapSec, 0) } else { $null }
    Pid           = $ProcessId
    UptimeMin     = if ($null -ne $uptimeMin) { [Math]::Round($uptimeMin, 1) } else { $null }
    ExePath       = if ($null -ne $proc) { $proc.Path } else { $null }
    StatsPath     = $StatsPath
    BurstShare    = $burstShare
    MedianMsPerRound = $medianMpr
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
if ($churnLo -le 0 -and $churnHi -le 0) {
    # 两个窗口都没有 churn：工作负载**完全一致**，是最可比的组合。
    # 旧实现让它落进 '<∞>' 分支 ⇒ 判 INCOMPARABLE，把最干净的一次对比否掉了（假阴性）。
    $churnRatio = [double]1
} elseif ($churnLo -gt 0) {
    $churnRatio = [Math]::Round($churnHi / $churnLo, 2)
} else {
    $churnRatio = '<∞>'
}
Write-Field 'CHURN_RATIO' $churnRatio

if ($churnRatio -is [string] -or [double]$churnRatio -gt $MaxChurnRatio) {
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
