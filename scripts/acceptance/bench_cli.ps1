#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek CLI 冷启动测量（seek.exe，wall-clock 含进程启动 + 索引缓存载入）。

.DESCRIPTION
    用 .NET Process 跑两组 seek.exe 命令各 Runs 次（默认 5），记录每次总 wall-clock、
    退出码、命中数与输出字节：
      A json   seek --search "Cargo.toml" --machine --json --max 20
      B count  seek --search "Cargo.toml" --machine --count
    每组给出 nearest-rank p50/p95/min/max/mean。冷启动指标（cli-cold）取 A 组 p50：
    每次都包含进程启动 + 457MB 缓存 mmap 载入 + 一次整盘索引查询，是本机可复现的最短口径。

.NOTES
    只读：设置 RUST_SEEK_READONLY=1 / RUST_SEEK_NO_UPDATE=1，不写源码与缓存目录。
#>
[CmdletBinding()]
param(
    [string]$Exe      = 'F:\projects\rust-seek\target\verify\release\seek.exe',
    [string]$OutFile  = 'F:\projects\rust-seek\target\acceptance\baseline-cli.json',
    [int]$Runs        = 5,
    [string]$Label    = 'baseline',
    [int]$TimeoutMs   = 300000,
    [string]$WorkDir  = 'F:\projects\rust-seek'
)

$ErrorActionPreference = 'Stop'

function Get-NearestRankStats {
    param([double[]]$Values)
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sorted = [double[]]($Values | Sort-Object)
    $n = $sorted.Count
    $r50 = [int][math]::Ceiling(0.50 * $n) - 1
    $r95 = [int][math]::Ceiling(0.95 * $n) - 1
    $mean = ($sorted | Measure-Object -Average).Average
    [ordered]@{
        count  = $n
        min    = [math]::Round($sorted[0], 3)
        p50    = [math]::Round($sorted[$r50], 3)
        p95    = [math]::Round($sorted[$r95], 3)
        max    = [math]::Round($sorted[$n - 1], 3)
        mean   = [math]::Round([double]$mean, 3)
        values = [double[]]($sorted | ForEach-Object { [math]::Round($_, 3) })
    }
}

function Invoke-Seek {
    param(
        [string]$Exe,
        [string[]]$ArgList,
        [string]$WorkDir,
        [int]$TimeoutMs
    )
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    foreach ($a in $ArgList) { $psi.ArgumentList.Add($a) }
    $psi.WorkingDirectory = $WorkDir
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    $psi.StandardOutputEncoding = $utf8
    $psi.StandardErrorEncoding = $utf8
    $psi.Environment['RUST_SEEK_READONLY'] = '1'
    $psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $proc = [System.Diagnostics.Process]::Start($psi)
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit($TimeoutMs)) {
        try { $proc.Kill($true) } catch { }
        $null = $proc.WaitForExit(10000)
        $sw.Stop()
        throw "seek.exe 超时（$TimeoutMs ms）：$($ArgList -join ' ')"
    }
    $sw.Stop()
    $stdout = ''
    $stderr = ''
    try { $stdout = $outTask.GetAwaiter().GetResult() } catch { }
    try { $stderr = $errTask.GetAwaiter().GetResult() } catch { }
    $exit = $proc.ExitCode
    $proc.Dispose()
    [pscustomobject]@{
        Ms        = $sw.Elapsed.TotalMilliseconds
        Exit      = $exit
        StdOut    = $stdout
        StdErr    = $stderr
        OutBytes  = if ($stdout) { $utf8.GetByteCount($stdout) } else { 0 }
    }
}

function Get-IndexCacheInfo {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $fi = Get-Item -LiteralPath $Path
    $info = [ordered]@{
        path        = $Path
        bytes       = $fi.Length
        mtime       = $fi.LastWriteTime.ToString('o')
        magic       = $null
        built_unix  = $null
        built_local = $null
        item_count  = $null
        dir_count   = $null
        blob_len    = $null
    }
    try {
        $fs = [System.IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
        try {
            $buf = New-Object byte[] 64
            $read = $fs.Read($buf, 0, 64)
        } finally { $fs.Dispose() }
        if ($read -ge 64) {
            $info.magic = ([System.Text.Encoding]::ASCII.GetString($buf, 0, 8)) -replace '[^\x20-\x7e]', '.'
            $built = [BitConverter]::ToUInt64($buf, 8)
            $info.built_unix  = $built
            $info.built_local = [DateTimeOffset]::FromUnixTimeSeconds([long]$built).ToLocalTime().ToString('o')
            $info.blob_len    = [BitConverter]::ToUInt64($buf, 16)
            $info.item_count  = [BitConverter]::ToUInt64($buf, 24)
            $info.dir_count   = [BitConverter]::ToUInt64($buf, 48)
        }
    } catch {
        $info.header_error = "$_"
    }
    return $info
}

# ---------------- main ----------------
if (-not (Test-Path -LiteralPath $Exe)) { throw "找不到 exe：$Exe" }
$outDir = Split-Path -Parent $OutFile
if (-not (Test-Path -LiteralPath $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }

$exeHash = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
$exeItem = Get-Item -LiteralPath $Exe
$cachePath = Join-Path $env:LOCALAPPDATA 'rust-seek\index-v1.bin'
$cacheBefore = Get-IndexCacheInfo -Path $cachePath

$cs = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem

$variantDefs = @(
    [ordered]@{ name = 'json';  args = @('--search', 'Cargo.toml', '--machine', '--json', '--max', '20'); desc = 'JSON 输出（--max 20）' },
    [ordered]@{ name = 'count'; args = @('--search', 'Cargo.toml', '--machine', '--count');             desc = '仅计数（--count）' }
)

$variants = @()
$allRuns = [System.Collections.Generic.List[object]]::new()
foreach ($def in $variantDefs) {
    Write-Host ("[{0}] seek.exe {1}" -f $def.name, ($def.args -join ' '))
    $runRows = @()
    for ($i = 0; $i -lt $Runs; $i++) {
        $r = Invoke-Seek -Exe $Exe -ArgList $def.args -WorkDir $WorkDir -TimeoutMs $TimeoutMs
        $count = $null
        $elapsedMs = $null
        try {
            if ($def.name -eq 'json') {
                $obj = $r.StdOut | ConvertFrom-Json
                $count = [int]$obj.count
                $elapsedMs = [double]$obj.elapsed_ms
            } else {
                $count = [int]($r.StdOut.Trim())
            }
        } catch { }
        $entry = [ordered]@{
            run        = $i + 1
            ms         = [math]::Round($r.Ms, 3)
            exit       = $r.Exit
            count      = $count
            elapsed_ms = $elapsedMs
            out_bytes  = $r.OutBytes
            stderr     = if ($r.StdErr) { $r.StdErr.Substring(0, [Math]::Min(500, $r.StdErr.Length)) } else { '' }
        }
        $runRows += $entry
        $allRuns.Add($entry)
        Write-Host ("  run {0}/{1}: {2:N1} ms  exit={3}  count={4}" -f ($i + 1), $Runs, $r.Ms, $r.Exit, $count)
    }
    $wall = [double[]]@($runRows | ForEach-Object { $_.ms })
    $variants += [ordered]@{
        name    = $def.name
        desc    = $def.desc
        args    = $def.args
        runs    = $Runs
        stats   = Get-NearestRankStats -Values $wall
        details = $runRows
        any_nonzero_exit = [bool](@($runRows | Where-Object { $_.exit -ne 0 }).Count -gt 0)
    }
}

$cacheAfter = Get-IndexCacheInfo -Path $cachePath
$jsonVariant  = $variants | Where-Object { $_.name -eq 'json' }  | Select-Object -First 1
$countVariant = $variants | Where-Object { $_.name -eq 'count' } | Select-Object -First 1

$result = [ordered]@{
    label     = $Label
    kind      = 'cli-cold-process'
    timestamp = (Get-Date).ToString('o')
    exe       = [ordered]@{
        path    = $Exe
        sha256  = $exeHash
        bytes   = $exeItem.Length
        mtime   = $exeItem.LastWriteTime.ToString('o')
        version = '5.14.0'
    }
    machine   = [ordered]@{
        logical_cores = [Environment]::ProcessorCount
        mem_total_gb  = [math]::Round([double]$cs.TotalPhysicalMemory / 1GB, 2)
        mem_free_gb   = [math]::Round([double]$os.FreePhysicalMemory / 1MB, 2)
        os            = $os.Caption
        os_version    = $os.Version
        pwsh          = $PSVersionTable.PSVersion.ToString()
    }
    cache     = [ordered]@{
        before = $cacheBefore
        after  = $cacheAfter
    }
    summary   = [ordered]@{
        cli_cold_ms  = if ($jsonVariant)  { $jsonVariant.stats.p50 }  else { $null }
        cli_cold_min = if ($jsonVariant)  { $jsonVariant.stats.min }  else { $null }
        cli_cold_p95 = if ($jsonVariant)  { $jsonVariant.stats.p95 }  else { $null }
        cli_cold_max = if ($jsonVariant)  { $jsonVariant.stats.max }  else { $null }
        count_p50    = if ($countVariant) { $countVariant.stats.p50 } else { $null }
        count_min    = if ($countVariant) { $countVariant.stats.min } else { $null }
    }
    variants  = $variants
    env       = [ordered]@{
        RUST_SEEK_READONLY = '1'
        RUST_SEEK_NO_UPDATE = '1'
        workdir             = $WorkDir
    }
}

Set-Content -LiteralPath $OutFile -Value ($result | ConvertTo-Json -Depth 24) -Encoding utf8NoBOM
Write-Host ""
Write-Host ("cli-cold（json p50）= {0} ms；count p50 = {1} ms" -f $result.summary.cli_cold_ms, $result.summary.count_p50)
Write-Host "已写出 $OutFile"
$bad = @($variants | Where-Object { $_.any_nonzero_exit }).Count -gt 0
if ($bad) { Write-Warning "存在非 0 退出码的 run（见 details）"; exit 1 }
exit 0
