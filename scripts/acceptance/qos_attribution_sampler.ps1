<#
.SYNOPSIS
    qos_interference.ps1 的归因采样器（辅助脚本，不单独对外）：每 -IntervalMs 采一次
    「整机磁盘 + 目标 rust-seek 进程」计数器，逐条追加 JSONL，供父脚本折算成 attribution[]。

.DESCRIPTION
    为什么单独开一个进程：干扰阶段的冷构建是**阻塞**调用（`cargo build`），父脚本在构建期间
    没法同时按秒采样；而 Get-Counter 的 rate 型计数器（Avg. Disk sec/Transfer 等）每开一次
    PDH 查询的首个样本恒为 0，逐秒新建查询拿不到真值。所以改成「同一底层计数器
    （PhysicalDisk / _Total）的 raw 视图 + 手工差分」：raw 视图给的是**累计值**，
    两次采样的差分除以真实经过时间，就是这一秒窗口的窗口值（等价于 Get-Counter 稳定
    采样后的 CookedValue，而且比它更适合逐秒归因）。

    计数器口径（取不到一律写 null，绝不中断采样）：
      - disk_avg_sec_per_transfer：PERF_AVERAGE_TIMER，Δ(AvgDisksecPerTransfer) / Δ(_Base) / 1e7
        （= '\PhysicalDisk(_Total)\Avg. Disk sec/Transfer'）
      - disk_queue_len：CurrentDiskQueueLength 瞬时值（= '\PhysicalDisk(_Total)\Current Disk Queue Length'）
      - disk_read_mb_s / disk_write_mb_s：Δ(DiskReadBytesPersec / DiskWriteBytesPersec) / Δt / 1MB
      - disk_pct_read / disk_pct_write：Δ(PercentDiskReadTime) / Δ(_Base)
        —— 直接回答「磁盘在忙读还是在忙写」，比字节速率更能区分归因
      - rs_cpu_cores / rs_cpu_pct_machine：Δ(TotalProcessorTime) / Δt（核秒 → 整机百分比）
      - rs_read_mb_s / rs_write_mb_s：Δ(Win32_Process.ReadTransferCount / WriteTransferCount) / Δt
      - rs_ws_mb：WorkingSet64 瞬时值
      - machine_cpu_pct：Win32_PerfFormattedData_PerfOS_Processor(_Total).PercentProcessorTime

    churn（可选 -ChurnDir）：在**隔离实例自己看得见的临时目录**里建/删小文件，制造真实的
    ReadDirectoryChangesW → journal → delta → 发布 链路（稳态口径必须有 churn，否则实例
    不动就没有可归因的干扰）。工作集 -ChurnFiles 个文件，每 tick 轮换 -ChurnPerTick 个。
    只写 -ChurnDir 下面（父脚本传 $DataRoot\run-<时间戳>-<pid>\churn），绝不碰用户文件。

    停止：父脚本创建 -StopFile 即退出；另有 -MaxSec 兜底（绝不留下野进程）。
#>
[CmdletBinding()]
param(
    # 被采样的 rust-seek 隔离实例 PID（只读计数器，不发信号）
    [Parameter(Mandatory)][int]$TargetPid,
    # 采样结果（JSONL，一行一个样本）
    [Parameter(Mandatory)][string]$OutFile,
    # 父脚本创建的停止标记文件；出现即退出
    [Parameter(Mandatory)][string]$StopFile,
    # 采样间隔（毫秒）
    [int]$IntervalMs = 1000,
    # 兜底最长运行时间（秒），防止父进程崩了留下野采样器
    [int]$MaxSec = 900,
    # 可选 churn 目录（空 = 不 churn）
    [string]$ChurnDir = '',
    # churn 工作集文件数
    [int]$ChurnFiles = 200,
    # 每 tick 轮换的文件数
    [int]$ChurnPerTick = 20
)

Set-StrictMode -Version Latest
# 采样器绝不允许因为某个计数器取不到而抛错退出（任务硬约束：取不到记 null，不许中断）
$ErrorActionPreference = 'Continue'

$utf8 = [System.Text.UTF8Encoding]::new($false)
$cores = [Environment]::ProcessorCount
if ($cores -lt 1) { $cores = 1 }
if ($IntervalMs -lt 100) { $IntervalMs = 100 }
if ($ChurnPerTick -lt 0) { $ChurnPerTick = 0 }
if ($ChurnPerTick -gt $ChurnFiles) { $ChurnPerTick = $ChurnFiles }

function Write-Line([string]$text) {
    try { [System.IO.File]::AppendAllText($OutFile, $text + "`n", $utf8) } catch { }
}

function Get-RawDisk {
    try { return Get-CimInstance -ClassName Win32_PerfRawData_PerfDisk_PhysicalDisk -Filter "Name='_Total'" -ErrorAction Stop } catch { return $null }
}

function Get-ProcCounters([int]$procId) {
    $out = [ordered]@{ alive = $false; cpu_sec = $null; read_bytes = $null; write_bytes = $null; ws_bytes = $null }
    $p = $null
    try { $p = Get-Process -Id $procId -ErrorAction Stop } catch { }
    if ($null -ne $p) {
        $out.alive = $true
        try { $out.cpu_sec = [double]$p.TotalProcessorTime.TotalSeconds } catch { }
        try { $out.ws_bytes = [double]$p.WorkingSet64 } catch { }
        $p.Dispose()
    }
    try {
        $c = Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId=" + $procId) -ErrorAction Stop
        if ($null -ne $c) {
            $out.alive = $true
            try { $out.read_bytes = [double]$c.ReadTransferCount } catch { }
            try { $out.write_bytes = [double]$c.WriteTransferCount } catch { }
        }
    } catch { }
    return $out
}

function Get-MachineCpuPct {
    try {
        $o = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'" -ErrorAction Stop
        if ($null -ne $o) { return [double]$o.PercentProcessorTime }
    } catch { }
    return $null
}

function Get-DeltaRate($prev, $cur, [double]$dtSec) {
    if ($null -eq $prev -or $null -eq $cur -or $dtSec -le 0) { return $null }
    $d = [double]$cur - [double]$prev
    if ($d -lt 0) { return $null }
    return $d / $dtSec
}

# churn 状态
$churnRing = [System.Collections.Generic.Queue[string]]::new()
$churnSeq = 0
if (-not [string]::IsNullOrWhiteSpace($ChurnDir)) {
    try { New-Item -ItemType Directory -Force -Path $ChurnDir | Out-Null } catch { }
}

$sw = [System.Diagnostics.Stopwatch]::StartNew()
$prevTs = $null
$prevDisk = $null
# 首个样本没有前值 ⇒ 所有差分字段留 null（不是 0：0 会被误读成「确实没 I/O」）
$prevProc = [ordered]@{ alive = $false; cpu_sec = $null; read_bytes = $null; write_bytes = $null; ws_bytes = $null }
$tick = 0

try {
    while ($sw.Elapsed.TotalSeconds -lt $MaxSec) {
        if (Test-Path -LiteralPath $StopFile) { break }
        $tick++

        # ---- churn：先删旧、再建新（工作集恒定，避免磁盘被填满） ----
        $created = 0
        $deleted = 0
        if (-not [string]::IsNullOrWhiteSpace($ChurnDir) -and $ChurnPerTick -gt 0) {
            for ($i = 0; $i -lt $ChurnPerTick; $i++) {
                if ($churnRing.Count -eq 0) { break }
                $victim = $churnRing.Dequeue()
                try { Remove-Item -LiteralPath $victim -Force -ErrorAction Stop; $deleted++ } catch { }
            }
            for ($i = 0; $i -lt $ChurnPerTick; $i++) {
                $churnSeq++
                $path = Join-Path $ChurnDir ('churn-{0:d6}.txt' -f $churnSeq)
                try {
                    [System.IO.File]::WriteAllText($path, ("qos churn {0} {1}`n" -f $churnSeq, [guid]::NewGuid().ToString('N')), $utf8)
                    $churnRing.Enqueue($path)
                    $created++
                } catch { }
            }
        }

        # ---- 采样 ----
        $disk = Get-RawDisk
        $proc = Get-ProcCounters $TargetPid
        $machineCpu = Get-MachineCpuPct
        $ts = $null
        if ($null -ne $disk) {
            try { $ts = [double]$disk.Timestamp_PerfTime } catch { $ts = $null }
        }
        if ($null -eq $ts) { $ts = [double]([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() * 10000) }

        $dtSec = $null
        if ($null -ne $prevTs) { $dtSec = ($ts - $prevTs) / 1e7 }
        if ($null -ne $dtSec -and $dtSec -le 0) { $dtSec = $null }

        $sample = [ordered]@{
            t_sec                      = [Math]::Round($sw.Elapsed.TotalSeconds, 3)
            dt_s                       = if ($null -eq $dtSec) { $null } else { [Math]::Round($dtSec, 3) }
            rs_alive                   = [bool]$proc.alive
            machine_cpu_pct            = if ($null -eq $machineCpu) { $null } else { [Math]::Round([double]$machineCpu, 2) }
            rs_cpu_cores               = $null
            rs_cpu_pct_machine         = $null
            rs_read_mb_s               = $null
            rs_write_mb_s              = $null
            rs_ws_mb                   = if ($null -eq $proc.ws_bytes) { $null } else { [Math]::Round([double]$proc.ws_bytes / 1MB, 1) }
            disk_avg_sec_per_transfer  = $null
            disk_queue_len             = $null
            disk_read_mb_s             = $null
            disk_write_mb_s            = $null
            disk_pct_read              = $null
            disk_pct_write             = $null
            churn_created              = $created
            churn_deleted              = $deleted
        }

        if ($null -ne $dtSec) {
            $r = Get-DeltaRate $prevProc.cpu_sec $proc.cpu_sec $dtSec
            if ($null -ne $r) {
                $sample.rs_cpu_cores = [Math]::Round($r, 3)
                $sample.rs_cpu_pct_machine = [Math]::Round($r / $cores * 100.0, 3)
            }
            $r = Get-DeltaRate $prevProc.read_bytes $proc.read_bytes $dtSec
            if ($null -ne $r) { $sample.rs_read_mb_s = [Math]::Round($r / 1MB, 3) }
            $r = Get-DeltaRate $prevProc.write_bytes $proc.write_bytes $dtSec
            if ($null -ne $r) { $sample.rs_write_mb_s = [Math]::Round($r / 1MB, 3) }
        }

        if ($null -ne $disk) {
            try { $sample.disk_queue_len = [Math]::Round([double]$disk.CurrentDiskQueueLength, 2) } catch { }
            if ($null -ne $dtSec) {
                $r = Get-DeltaRate $prevDisk.DiskReadBytesPersec $disk.DiskReadBytesPersec $dtSec
                if ($null -ne $r) { $sample.disk_read_mb_s = [Math]::Round($r / 1MB, 3) }
                $r = Get-DeltaRate $prevDisk.DiskWriteBytesPersec $disk.DiskWriteBytesPersec $dtSec
                if ($null -ne $r) { $sample.disk_write_mb_s = [Math]::Round($r / 1MB, 3) }
            }
            # PERF_AVERAGE_TIMER：Δ(累计时间 100ns) / Δ(操作数) / 1e7 = 每次传输平均秒数
            if ($null -ne $prevDisk) {
                try {
                    $dNum = [double]$disk.AvgDisksecPerTransfer - [double]$prevDisk.AvgDisksecPerTransfer
                    $dDen = [double]$disk.AvgDisksecPerTransfer_Base - [double]$prevDisk.AvgDisksecPerTransfer_Base
                    if ($dDen -gt 0 -and $dNum -ge 0) { $sample.disk_avg_sec_per_transfer = [Math]::Round($dNum / $dDen / 1e7, 6) }
                    $dNum = [double]$disk.PercentDiskReadTime - [double]$prevDisk.PercentDiskReadTime
                    $dDen = [double]$disk.PercentDiskReadTime_Base - [double]$prevDisk.PercentDiskReadTime_Base
                    if ($dDen -gt 0 -and $dNum -ge 0) { $sample.disk_pct_read = [Math]::Round($dNum / $dDen * 100.0, 2) }
                    $dNum = [double]$disk.PercentDiskWriteTime - [double]$prevDisk.PercentDiskWriteTime
                    $dDen = [double]$disk.PercentDiskWriteTime_Base - [double]$prevDisk.PercentDiskWriteTime_Base
                    if ($dDen -gt 0 -and $dNum -ge 0) { $sample.disk_pct_write = [Math]::Round($dNum / $dDen * 100.0, 2) }
                } catch { }
            }
        }

        try { Write-Line ($sample | ConvertTo-Json -Compress -Depth 4) } catch { }

        $prevTs = $ts
        $prevDisk = $disk
        $prevProc = $proc

        # 睡到下一个 tick（把采样本身的开销算进去，保持 ~1 s 节奏）
        $remain = $IntervalMs - [int](($sw.Elapsed.TotalMilliseconds) % $IntervalMs)
        if ($remain -lt 50) { $remain = 50 }
        Start-Sleep -Milliseconds $remain
    }
} finally {
    # 退出前把 churn 残留文件清掉（只动自己建的）
    if (-not [string]::IsNullOrWhiteSpace($ChurnDir)) {
        while ($churnRing.Count -gt 0) {
            $victim = $churnRing.Dequeue()
            try { Remove-Item -LiteralPath $victim -Force -ErrorAction SilentlyContinue } catch { }
        }
    }
}
