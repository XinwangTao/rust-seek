#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek MCP 热查询基线测量（同进程、换行分隔 JSON-RPC 2.0）。

.DESCRIPTION
    用 .NET Process 起 "<exe> --mcp"（RUST_SEEK_READONLY=1），先 initialize，
    再对两组整盘查询各跑 Warmup 次预热（丢弃）+ Iterations 次测量：
      A 命中查询     pattern = "Cargo.toml"                roots = ["C:/","D:/"]  max_results = 100
      B 零命中查询   pattern = "zzz_acceptance_no_hit_9f3a" roots = ["C:/","D:/"]  max_results = 100
    另测「进程启动 -> initialize 响应」与「initialize 后首次 search」（索引加载代理指标）。

    统计口径：nearest-rank（rank = ceil(p * N)，1-based），与 acceptance.md 一致。
    结果 JSON 含 exe sha256、时间戳、各组 p50/p95/min/max、内部 elapsed_ms、scanned、source。

.NOTES
    只读：不写源码、不写缓存目录；子进程退出后做残留检查（残留则记录并返回非 0）。
#>
[CmdletBinding()]
param(
    [string]$Exe        = 'F:\projects\rust-seek\target\verify\release\rust-seek.exe',
    [string]$OutFile    = 'F:\projects\rust-seek\target\acceptance\baseline-mcp.json',
    [int]$Iterations    = 20,
    # 预热次数：默认 5。实测（2026-12-01）进程内连发 60 次查询时，唯一 >30 ms 的就是第 1 次
    # （v8 缓存 mmap 冷页 + 后台哈希校验启动），warmup=2 不足以把这些一次性成本吃掉，
    # 会让 p95 被冷启动污染。要复现旧口径可显式传 -Warmup 2。
    [int]$Warmup        = 5,
    [string]$Label      = 'baseline',
    [int]$CallTimeoutMs = 180000,
    [string]$WorkDir    = 'F:\projects\rust-seek'
)

$ErrorActionPreference = 'Stop'

$HitPattern  = 'Cargo.toml'
$ZeroPattern = 'zzz_acceptance_no_hit_9f3a'
$Roots       = @('C:/', 'D:/')
$MaxResults  = 100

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

function Read-RpcLine {
    param([System.Diagnostics.Process]$Proc, [int]$TimeoutMs)
    $task = $Proc.StandardOutput.ReadLineAsync()
    if (-not $task.Wait($TimeoutMs)) {
        throw "MCP 响应超时（$TimeoutMs ms）"
    }
    return $task.Result
}

function Invoke-Mcp {
    param(
        [System.Diagnostics.Process]$Proc,
        [string]$Method,
        $Params,
        [int]$TimeoutMs
    )
    $script:RpcId++
    $req = [ordered]@{ jsonrpc = '2.0'; id = $script:RpcId; method = $Method }
    if ($null -ne $Params) { $req.params = $Params }
    $line = $req | ConvertTo-Json -Compress -Depth 12
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $Proc.StandardInput.WriteLine($line)
    $Proc.StandardInput.Flush()
    $respText = Read-RpcLine -Proc $Proc -TimeoutMs $TimeoutMs
    $sw.Stop()
    if ([string]::IsNullOrEmpty($respText)) {
        throw "MCP 服务器提前关闭 stdout（HasExited=$($Proc.HasExited)）"
    }
    $obj = $respText | ConvertFrom-Json
    [pscustomobject]@{
        Ms  = $sw.Elapsed.TotalMilliseconds
        Raw = $respText
        Obj = $obj
    }
}

function Invoke-Search {
    param(
        [System.Diagnostics.Process]$Proc,
        [string]$Pattern,
        [int]$TimeoutMs
    )
    $params = @{
        name      = 'search_files'
        arguments = @{
            pattern     = $Pattern
            roots       = $Roots
            max_results = $MaxResults
        }
    }
    $r = Invoke-Mcp -Proc $Proc -Method 'tools/call' -Params $params -TimeoutMs $TimeoutMs
    $res = $r.Obj.result
    $inner = $null
    $innerErr = $null
    $content = @()
    if ($null -ne $res -and $null -ne $res.content) { $content = @($res.content) }
    if ($content.Count -gt 0 -and $content[0].text) {
        try { $inner = $content[0].text | ConvertFrom-Json } catch { $innerErr = "$_" }
    }
    [pscustomobject]@{
        Ms         = $r.Ms
        IsError    = [bool]($null -ne $res -and $res.isError)
        Inner      = $inner
        InnerError = $innerErr
    }
}

function Measure-Group {
    param(
        [System.Diagnostics.Process]$Proc,
        [string]$Name,
        [string]$Pattern,
        [int]$WarmupCount,
        [int]$IterCount,
        [int]$TimeoutMs
    )
    Write-Host ("  [{0}] 预热 {1} 次（丢弃）..." -f $Name, $WarmupCount)
    for ($i = 0; $i -lt $WarmupCount; $i++) {
        $null = Invoke-Search -Proc $Proc -Pattern $Pattern -TimeoutMs $TimeoutMs
    }
    $calls = [System.Collections.Generic.List[object]]::new()
    Write-Host ("  [{0}] 测量 {1} 次..." -f $Name, $IterCount)
    for ($i = 0; $i -lt $IterCount; $i++) {
        $call = Invoke-Search -Proc $Proc -Pattern $Pattern -TimeoutMs $TimeoutMs
        $calls.Add($call)
        if ((($i + 1) % 5 -eq 0) -or (($i + 1) -eq $IterCount)) {
            Write-Host ("    {0}/{1} 次，最近 {2:N1} ms" -f ($i + 1), $IterCount, $call.Ms)
        }
    }

    $wall     = [double[]]@($calls | ForEach-Object { $_.Ms })
    $internal = [double[]]@($calls | Where-Object { $null -ne $_.Inner -and $null -ne $_.Inner.elapsed_ms } | ForEach-Object { [double]$_.Inner.elapsed_ms })
    $scanned  = [double[]]@($calls | Where-Object { $null -ne $_.Inner -and $null -ne $_.Inner.scanned } | ForEach-Object { [double]$_.Inner.scanned })
    $counts   = [double[]]@($calls | Where-Object { $null -ne $_.Inner -and $null -ne $_.Inner.count } | ForEach-Object { [double]$_.Inner.count })
    $sources  = @($calls | Where-Object { $null -ne $_.Inner -and $null -ne $_.Inner.source } | ForEach-Object { [string]$_.Inner.source } | Sort-Object -Unique)
    $last     = $calls[$calls.Count - 1].Inner

    [ordered]@{
        name                = $Name
        pattern             = $Pattern
        roots               = $Roots
        max_results         = $MaxResults
        warmup              = $WarmupCount
        iterations          = $IterCount
        wall_ms             = Get-NearestRankStats -Values $wall
        internal_elapsed_ms = Get-NearestRankStats -Values $internal
        scanned             = Get-NearestRankStats -Values $scanned
        result_count        = [ordered]@{
            min = if ($counts.Count) { [int]($counts | Measure-Object -Minimum).Minimum } else { $null }
            max = if ($counts.Count) { [int]($counts | Measure-Object -Maximum).Maximum } else { $null }
        }
        sources             = $sources
        any_error           = [bool](@($calls | Where-Object { $_.IsError }).Count -gt 0)
        any_inner_parse_fail = [bool](@($calls | Where-Object { $_.InnerError }).Count -gt 0)
        last_response_fields = if ($null -ne $last) {
            [ordered]@{
                source         = $last.source
                count          = $last.count
                index_entries  = $last.index_entries
                index_age_ms   = $last.index_age_ms
                index_state    = $last.index_state
                index_complete = $last.index_complete
                index_stale    = $last.index_stale
                timed_out      = $last.timed_out
                truncated      = $last.truncated
                elapsed_ms     = $last.elapsed_ms
                scanned        = $last.scanned
            }
        } else { $null }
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

$exeHash  = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
$exeItem  = Get-Item -LiteralPath $Exe
$cachePath = Join-Path $env:LOCALAPPDATA 'rust-seek\index-v1.bin'
$cacheBefore = Get-IndexCacheInfo -Path $cachePath

$cs = Get-CimInstance -ClassName Win32_ComputerSystem
$os = Get-CimInstance -ClassName Win32_OperatingSystem

$psi = [System.Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $Exe
$psi.ArgumentList.Add('--mcp')
$psi.WorkingDirectory = $WorkDir
$psi.UseShellExecute = $false
$psi.CreateNoWindow = $true
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$utf8 = [System.Text.UTF8Encoding]::new($false)
$psi.StandardInputEncoding  = $utf8
$psi.StandardOutputEncoding = $utf8
$psi.StandardErrorEncoding  = $utf8
$psi.Environment['RUST_SEEK_READONLY'] = '1'
$psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'

$script:RpcId = 0
$startupSw = [System.Diagnostics.Stopwatch]::StartNew()
$proc = [System.Diagnostics.Process]::Start($psi)
$errTask = $proc.StandardError.ReadToEndAsync()
$pidValue = $proc.Id
$initMs = $null
$firstSearchMs = $null
$firstSearchDetail = $null
$groups = [ordered]@{}
$exitCode = $null
$residual = $null
$stderr = ''

try {
    Write-Host "MCP 基线：$Exe"
    Write-Host "  sha256 = $exeHash"
    Write-Host "  pid    = $pidValue"

    $initParams = @{
        protocolVersion = '2025-06-18'
        capabilities    = @{}
        clientInfo      = @{ name = 'rust-seek-acceptance'; version = '1.0.0' }
    }
    $initResp = Invoke-Mcp -Proc $proc -Method 'initialize' -Params $initParams -TimeoutMs 60000
    $startupSw.Stop()
    $initMs = [math]::Round($startupSw.Elapsed.TotalMilliseconds, 3)
    Write-Host ("  initialize 耗时 {0:N1} ms（含进程启动），serverInfo={1}" -f $initMs, ($initResp.Obj.result.serverInfo | ConvertTo-Json -Compress))

    $first = Invoke-Search -Proc $proc -Pattern $HitPattern -TimeoutMs $CallTimeoutMs
    $firstSearchMs = [math]::Round($first.Ms, 3)
    $firstSearchDetail = if ($null -ne $first.Inner) {
        [ordered]@{
            source        = $first.Inner.source
            count         = $first.Inner.count
            index_entries = $first.Inner.index_entries
            index_age_ms  = $first.Inner.index_age_ms
            index_state   = $first.Inner.index_state
            elapsed_ms    = $first.Inner.elapsed_ms
            scanned       = $first.Inner.scanned
            timed_out     = $first.Inner.timed_out
        }
    } else { $null }
    Write-Host ("  首次 search {0:N1} ms（source={1}, count={2}, index_entries={3}）" -f $firstSearchMs, $firstSearchDetail.source, $firstSearchDetail.count, $firstSearchDetail.index_entries)

    $groups['hit']  = Measure-Group -Proc $proc -Name 'hit'  -Pattern $HitPattern  -WarmupCount $Warmup -IterCount $Iterations -TimeoutMs $CallTimeoutMs
    $groups['zero'] = Measure-Group -Proc $proc -Name 'zero' -Pattern $ZeroPattern -WarmupCount $Warmup -IterCount $Iterations -TimeoutMs $CallTimeoutMs

    Write-Host ("  命中组   wall p50={0} ms p95={1} ms" -f $groups['hit'].wall_ms.p50, $groups['hit'].wall_ms.p95)
    Write-Host ("  零命中组 wall p50={0} ms p95={1} ms" -f $groups['zero'].wall_ms.p50, $groups['zero'].wall_ms.p95)
}
finally {
    try { $proc.StandardInput.Close() } catch { }
    if (-not $proc.WaitForExit(10000)) {
        try { $proc.Kill($true) } catch { }
        $null = $proc.WaitForExit(10000)
    }
    try { $stderr = $errTask.GetAwaiter().GetResult() } catch { $stderr = "stderr read failed: $_" }
    $exitCode = $proc.ExitCode
    Start-Sleep -Milliseconds 200
    $residual = [bool](Get-Process -Id $pidValue -ErrorAction SilentlyContinue)
    if ($residual) { Write-Warning "MCP 子进程 $pidValue 退出后仍有残留！" }
    $proc.Dispose()
}

$cacheAfter = Get-IndexCacheInfo -Path $cachePath

$result = [ordered]@{
    label           = $Label
    kind            = 'mcp-hot-query'
    timestamp       = (Get-Date).ToString('o')
    exe             = [ordered]@{
        path    = $Exe
        sha256  = $exeHash
        bytes   = $exeItem.Length
        mtime   = $exeItem.LastWriteTime.ToString('o')
        version = '5.14.0'
    }
    machine         = [ordered]@{
        logical_cores = [Environment]::ProcessorCount
        mem_total_gb  = [math]::Round([double]$cs.TotalPhysicalMemory / 1GB, 2)
        mem_free_gb   = [math]::Round([double]$os.FreePhysicalMemory / 1MB, 2)
        os            = $os.Caption
        os_version    = $os.Version
        pwsh          = $PSVersionTable.PSVersion.ToString()
    }
    cache           = [ordered]@{
        before = $cacheBefore
        after  = $cacheAfter
    }
    startup_ms      = $initMs
    first_search_ms = $firstSearchMs
    first_search    = $firstSearchDetail
    groups          = $groups
    process         = [ordered]@{
        pid            = $pidValue
        exit_code      = $exitCode
        residual_after = $residual
        stderr_bytes   = if ($stderr) { $stderr.Length } else { 0 }
        stderr_head    = if ($stderr) { $stderr.Substring(0, [Math]::Min(1500, $stderr.Length)) } else { '' }
    }
    env             = [ordered]@{
        RUST_SEEK_READONLY = '1'
        RUST_SEEK_NO_UPDATE = '1'
        workdir             = $WorkDir
    }
}

$json = $result | ConvertTo-Json -Depth 24
Set-Content -LiteralPath $OutFile -Value $json -Encoding utf8NoBOM
Write-Host ""
Write-Host "已写出 $OutFile"
if ($residual) { exit 1 }
if ($exitCode -ne 0) { Write-Warning "MCP 子进程退出码 $exitCode（非 0）"; exit 1 }
exit 0
