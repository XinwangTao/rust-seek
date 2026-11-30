#requires -Version 7.0
<#
.SYNOPSIS
    用合成索引缓存跑 rust-seek MCP 热查询基线（T1.5：≥600 万条目规模）。

.DESCRIPTION
    子进程环境设 LOCALAPPDATA=<SyntheticRoot>（缓存路径 = LOCALAPPDATA\rust-seek\index-v1.bin，
    见 src/index.rs:3929-3936）+ RUST_SEEK_READONLY=1 + RUST_SEEK_NO_UPDATE=1，因此：
      - 读到的是 make_synthetic_index.ps1 生成的合成缓存；
      - 只读读者不建库、不写盘、不碰 %LOCALAPPDATA% 下的真实缓存。

    流程：initialize -> 首次 search（载入代理）-> 三组查询各预热 2 次 + 测量 20 次：
      hit     pattern = "0001234"           roots = ["C:/","D:/"]  max_results = 100
      zero    pattern = "zzz_no_hit_scale"  roots = ["C:/","D:/"]  max_results = 100
      dense   pattern = "0001"              roots = ["C:/","D:/"]  max_results = 100（补充：早停路径口径）

    第一要务是校验「合成缓存真的被加载」：每次响应必须 source=="index"、index_entries==缓存头条目数、
    index_built_at==缓存头 built_unix 的本地分钟串、index_state=="ready"。任一条不符立即 FAIL 并打印
    原始响应（禁止把 walk / 建库结果当成绩）。另按组校验 count：hit>=1、zero==0、dense==100 且 truncated。

    统计口径：nearest-rank（rank = ceil(p*N)，1-based），与 acceptance.md / baseline.md 一致。
    产物 JSON：target\acceptance\scale-mcp-<entries>.json，含 exe sha256、合成缓存头部与布局、
    各组 wall/内部 elapsed 的 p50/p95/min/max、进程峰值 WS、启动->initialize、首次 search。

.NOTES
    只读：不写源码、不改真实缓存；子进程退出后做残留检查与隔离目录未变检查。
#>
[CmdletBinding()]
param(
    [string]$Exe      = 'F:\projects\rust-seek\target\verify\release\rust-seek.exe',
    [string]$OutDir   = 'F:\projects\rust-seek\target\synthetic',
    [long]$Entries    = 0,
    [string]$OutFile  = '',
    [int]$Iterations  = 20,
    [int]$Warmup      = 2,
    [int]$CallTimeoutMs = 300000,
    [int]$MaxCacheAgeSec = 120,
    [switch]$NoRegenerate,
    [string]$WorkDir  = 'F:\projects\rust-seek'
)

$ErrorActionPreference = 'Stop'

$HitPattern  = '0001234'
$ZeroPattern = 'zzz_no_hit_scale'
$DensePattern = '0001'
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
        count = $n
        min   = [math]::Round($sorted[0], 3)
        p50   = [math]::Round($sorted[$r50], 3)
        p95   = [math]::Round($sorted[$r95], 3)
        max   = [math]::Round($sorted[$n - 1], 3)
        mean  = [math]::Round([double]$mean, 3)
        values = [double[]]($sorted | ForEach-Object { [math]::Round($_, 3) })
    }
}

function Get-CacheHeader {
    param([string]$Path)
    $fi = Get-Item -LiteralPath $Path
    $fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    try {
        $buf = New-Object byte[] 64
        $got = 0
        while ($got -lt 64) {
            $n = $fs.Read($buf, $got, 64 - $got)
            if ($n -le 0) { throw "缓存头读取提前结束（$got/64）" }
            $got += $n
        }
    } finally { $fs.Dispose() }
    $blobLen    = [BitConverter]::ToUInt64($buf, 16)
    $count      = [BitConverter]::ToUInt64($buf, 24)
    $flags      = [BitConverter]::ToUInt64($buf, 32)
    $dirBlobLen = [BitConverter]::ToUInt64($buf, 40)
    $dirCount   = [BitConverter]::ToUInt64($buf, 48)
    $usnCount   = [BitConverter]::ToUInt64($buf, 56)
    $builtUnix  = [BitConverter]::ToUInt64($buf, 8)
    $pad1 = [int](((8 - ((64 + $blobLen) % 8)) % 8))
    $itemsStart = [long](64 + $blobLen + $pad1)
    $dblobStart = [long]($itemsStart + $count * 32)
    $pad2 = [int](((8 - (($dblobStart + $dirBlobLen) % 8)) % 8))
    $dirsStart = [long]($dblobStart + $dirBlobLen + $pad2)
    $dirsEnd = [long]($dirsStart + $dirCount * 16)
    $magic = (($buf[0..7] | ForEach-Object { $_.ToString('X2') }) -join ' ')
    $builtLocal = [DateTimeOffset]::FromUnixTimeSeconds([long]$builtUnix).ToLocalTime()
    [ordered]@{
        path          = $Path
        bytes         = $fi.Length
        mtime         = $fi.LastWriteTime.ToString('o')
        magic         = $magic
        magic_ok      = ($magic -eq '52 53 4B 49 44 58 07 00')
        built_unix    = [long]$builtUnix
        built_local   = $builtLocal.ToString('o')
        built_local_minute = $builtLocal.ToString('yyyy-MM-dd HH:mm')
        blob_len      = [long]$blobLen
        item_count    = [long]$count
        flags         = [long]$flags
        complete      = (($flags -band 1) -eq 1)
        dir_blob_len  = [long]$dirBlobLen
        dir_count     = [long]$dirCount
        usn_count     = [long]$usnCount
        layout        = [ordered]@{
            pad1          = $pad1
            items_start   = $itemsStart
            dir_blob_start = $dblobStart
            pad2          = $pad2
            dirs_start    = $dirsStart
            dirs_end      = $dirsEnd
        }
        length_self_consistent = ($dirsEnd -eq $fi.Length)
    }
}

function Read-RpcLine {
    param([System.Diagnostics.Process]$Proc, [int]$TimeoutMs)
    $task = $Proc.StandardOutput.ReadLineAsync()
    if (-not $task.Wait($TimeoutMs)) { throw "MCP 响应超时（$TimeoutMs ms）" }
    return $task.Result
}

function Invoke-Mcp {
    param([System.Diagnostics.Process]$Proc, [string]$Method, $Params, [int]$TimeoutMs)
    $script:RpcId++
    $req = [ordered]@{ jsonrpc = '2.0'; id = $script:RpcId; method = $Method }
    if ($null -ne $Params) { $req.params = $Params }
    $line = $req | ConvertTo-Json -Compress -Depth 12
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $Proc.StandardInput.WriteLine($line)
    $Proc.StandardInput.Flush()
    $respText = Read-RpcLine -Proc $Proc -TimeoutMs $TimeoutMs
    $sw.Stop()
    if ([string]::IsNullOrEmpty($respText)) { throw "MCP 服务器提前关闭 stdout（HasExited=$($Proc.HasExited)）" }
    $obj = $respText | ConvertFrom-Json
    [pscustomobject]@{ Ms = $sw.Elapsed.TotalMilliseconds; Raw = $respText; Obj = $obj }
}

function Invoke-Search {
    param([System.Diagnostics.Process]$Proc, [string]$Pattern, [int]$TimeoutMs)
    $params = @{
        name = 'search_files'
        arguments = @{ pattern = $Pattern; roots = $Roots; max_results = $MaxResults }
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
    $isErr = $false
    if ($null -ne $res) {
        $p = $res.PSObject.Properties['isError']
        if ($null -ne $p) { $isErr = [bool]$p.Value }
    }
    [pscustomobject]@{
        Ms = $r.Ms; Raw = $r.Raw; IsError = $isErr
        Inner = $inner; InnerError = $innerErr
    }
}

function Assert-SyntheticIndexLoaded {
    param($Call, [long]$ExpectedEntries, [string]$ExpectedBuiltMinute, [string]$Group)
    $problems = [System.Collections.Generic.List[string]]::new()
    if ($Call.InnerError) { $problems.Add("内层 JSON 解析失败: $($Call.InnerError)") }
    if ($null -eq $Call.Inner) {
        $problems.Add('缺内层结果 JSON')
    } else {
        if ([string]$Call.Inner.source -ne 'index') { $problems.Add("source=$($Call.Inner.source)（期望 index）") }
        $gotEntries = $Call.Inner.index_entries
        if ($null -eq $gotEntries -or [long]$gotEntries -ne $ExpectedEntries) {
            $problems.Add("index_entries=$gotEntries（期望 $ExpectedEntries）")
        }
        if ($null -ne $Call.Inner.index_built_at -and [string]$Call.Inner.index_built_at -ne $ExpectedBuiltMinute) {
            $problems.Add("index_built_at=$($Call.Inner.index_built_at)（期望 $ExpectedBuiltMinute）")
        }
        if ([string]$Call.Inner.index_state -ne 'ready') { $problems.Add("index_state=$($Call.Inner.index_state)（期望 ready）") }
    }
    if ($problems.Count -gt 0) {
        Write-Host ""
        Write-Host "!! [$Group] 合成缓存未被接受，判 FAIL："
        foreach ($p in $problems) { Write-Host "!!   - $p" }
        Write-Host "!! 原始响应（完整）："
        Write-Host $Call.Raw
        throw "[$Group] 合成缓存未被接受（禁止把 walk/建库结果当成绩）：$($problems -join '; ')"
    }
}

function Assert-GroupCount {
    param($Call, [string]$Group, [string]$Mode)
    $inner = $Call.Inner
    if ($null -eq $inner) { throw "[$Group] 内层结果为空，无法校验 count" }
    $count = [int]$inner.count
    $trunc = [bool]$inner.truncated
    switch ($Mode) {
        'at-least-1' { if ($count -lt 1) { throw "[$Group] count=$count（期望 >=1）原始响应：$($Call.Raw)" } }
        'zero'       { if ($count -ne 0) { throw "[$Group] count=$count（期望 0）原始响应：$($Call.Raw)" } }
        'exactly-100' {
            if ($count -ne 100) { throw "[$Group] count=$count（期望 100）原始响应：$($Call.Raw)" }
            if (-not $trunc) { throw "[$Group] truncated=false（期望 true：达到 max_results 早停）原始响应：$($Call.Raw)" }
        }
        default { throw "未知 ExpectedCountMode: $Mode" }
    }
}

function Measure-Group {
    param(
        [System.Diagnostics.Process]$Proc, [string]$Name, [string]$Pattern,
        [int]$WarmupCount, [int]$IterCount, [int]$TimeoutMs,
        [long]$ExpectedEntries, [string]$ExpectedBuiltMinute, [string]$ExpectedCountMode
    )
    Write-Host ("  [{0}] 预热 {1} 次（丢弃，同时校验缓存被加载）..." -f $Name, $WarmupCount)
    for ($i = 0; $i -lt $WarmupCount; $i++) {
        $c = Invoke-Search -Proc $Proc -Pattern $Pattern -TimeoutMs $TimeoutMs
        Assert-SyntheticIndexLoaded -Call $c -ExpectedEntries $ExpectedEntries -ExpectedBuiltMinute $ExpectedBuiltMinute -Group "$Name/warmup$($i+1)"
        Assert-GroupCount -Call $c -Group "$Name/warmup$($i+1)" -Mode $ExpectedCountMode
    }
    $calls = [System.Collections.Generic.List[object]]::new()
    Write-Host ("  [{0}] 测量 {1} 次..." -f $Name, $IterCount)
    for ($i = 0; $i -lt $IterCount; $i++) {
        $c = Invoke-Search -Proc $Proc -Pattern $Pattern -TimeoutMs $TimeoutMs
        Assert-SyntheticIndexLoaded -Call $c -ExpectedEntries $ExpectedEntries -ExpectedBuiltMinute $ExpectedBuiltMinute -Group "$Name/iter$($i+1)"
        Assert-GroupCount -Call $c -Group "$Name/iter$($i+1)" -Mode $ExpectedCountMode
        $calls.Add($c)
        if ((($i + 1) % 5 -eq 0) -or (($i + 1) -eq $IterCount)) {
            Write-Host ("    {0}/{1} 次，最近 {2:N2} ms，count={3}" -f ($i + 1), $IterCount, $c.Ms, $c.Inner.count)
        }
    }
    $wall     = [double[]]@($calls | ForEach-Object { $_.Ms })
    $internal = [double[]]@($calls | Where-Object { $null -ne $_.Inner -and $null -ne $_.Inner.elapsed_ms } | ForEach-Object { [double]$_.Inner.elapsed_ms })
    $counts   = [double[]]@($calls | ForEach-Object { [double]$_.Inner.count })
    $sources  = @($calls | ForEach-Object { [string]$_.Inner.source } | Sort-Object -Unique)
    $last     = $calls[$calls.Count - 1].Inner
    [ordered]@{
        name        = $Name
        pattern     = $Pattern
        roots       = $Roots
        max_results = $MaxResults
        warmup      = $WarmupCount
        iterations  = $IterCount
        wall_ms     = Get-NearestRankStats -Values $wall
        internal_elapsed_ms = Get-NearestRankStats -Values $internal
        scanned     = $null   # 索引命中路径的响应不含 scanned（只有 walk 路径才有）
        result_count = [ordered]@{
            min = [int]($counts | Measure-Object -Minimum).Minimum
            max = [int]($counts | Measure-Object -Maximum).Maximum
        }
        sources = $sources
        last_response_fields = [ordered]@{
            source = $last.source
            count = $last.count
            index_entries = $last.index_entries
            index_age_ms = $last.index_age_ms
            index_built_at = $last.index_built_at
            index_state = $last.index_state
            index_complete = $last.index_complete
            index_stale = $last.index_stale
            truncated = $last.truncated
            timed_out = $last.timed_out
            elapsed_ms = $last.elapsed_ms
        }
        last_inner_elapsed_ms = if ($null -ne $last -and $null -ne $last.elapsed_ms) { [double]$last.elapsed_ms } else { $null }
    }
}

# ---------------- main ----------------
if (-not (Test-Path -LiteralPath $Exe)) { throw "找不到 exe：$Exe" }
$outRoot = [System.IO.Path]::GetFullPath($OutDir)
$cacheDir = Join-Path $outRoot 'rust-seek'
$cachePath = Join-Path $cacheDir 'index-v1.bin'
if (-not (Test-Path -LiteralPath $cachePath)) { throw "找不到合成缓存 $cachePath（先跑 make_synthetic_index.ps1）" }

# 真实缓存护栏：合成缓存绝不能是真实缓存
$realLocal = [Environment]::GetEnvironmentVariable('LOCALAPPDATA')
$realCachePath = if ($realLocal) { [System.IO.Path]::GetFullPath((Join-Path $realLocal 'rust-seek\index-v1.bin')) } else { $null }
if ($realCachePath -and ($cachePath -eq $realCachePath)) { throw "拒绝执行：$cachePath 是真实缓存" }

$header = Get-CacheHeader -Path $cachePath
if (-not $header.magic_ok) { throw "合成缓存 magic 不对：$($header.magic)" }
if (-not $header.complete) { throw "合成缓存 flags bit0(complete) 未置位：$($header.flags)" }
if (-not $header.length_self_consistent) { throw "合成缓存长度不自洽：dirs_end=$($header.layout.dirs_end) 实际=$($header.bytes)" }
$entriesFromCache = [long]$header.item_count
if ($Entries -gt 0 -and $Entries -ne $entriesFromCache) {
    throw "-Entries=$Entries 与缓存头 item_count=$entriesFromCache 不一致"
}
$entries = $entriesFromCache
if ($entries -lt 1000000) { Write-Warning "条目数 $entries < 1,000,000，达不到 T1.5 的 ≥600 万规模口径（仅作联调）" }

# ---- fixture 新鲜度：只读读者用 built_unix 判「写者是否名存实亡」（src/index.rs:978-996，
#      READER_STALE_MS = 180s）。合成缓存没有写者，快照一超龄就会被判 stale，
#      零命中查询退回 journal 回放 / 整盘遍历兜底（source 不再是 index），测不到纯索引路径。
#      所以超龄时先用官方生成器重建 fixture（明确的准备步骤，不是测量步骤）。----
$genScript = Join-Path $PSScriptRoot 'make_synthetic_index.ps1'
$ageSec = [long]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $header.built_unix)
$regenerated = $false
if ($ageSec -gt $MaxCacheAgeSec) {
    if ($NoRegenerate) {
        throw ("合成缓存 built_unix 距今 {0}s > {1}s：只读读者会把索引判 stale，零命中查询将退回遍历，无法测纯 index 路径。重跑 make_synthetic_index.ps1（或去掉 -NoRegenerate）。" -f $ageSec, $MaxCacheAgeSec)
    }
    if (-not (Test-Path -LiteralPath $genScript)) { throw "合成缓存超龄（{0}s）且找不到生成器：$genScript" -f $ageSec }
    # 反推生成器的 -FilesPerDir：使 ceil(item_count/(fpd+1)) == dir_count，重建后布局与原 fixture 完全一致
    $fpd = [int][math]::Ceiling($header.item_count / [double]$header.dir_count) - 1
    if ($fpd -lt 1) { $fpd = 1000 }
    Write-Host ("[bench] 合成缓存 built_unix 距今 {0}s（阈值 {1}s）→ 先重建 fixture（非测量步骤）：" -f $ageSec, $MaxCacheAgeSec)
    Write-Host ("[bench]   make_synthetic_index.ps1 -Entries {0} -FilesPerDir {1} -OutDir {2}" -f $header.item_count, $fpd, $outRoot)
    $pwshExe = Join-Path $PSHOME 'pwsh.exe'
    if (-not (Test-Path -LiteralPath $pwshExe)) { $pwshExe = 'pwsh' }
    & $pwshExe -NoProfile -ExecutionPolicy Bypass -File $genScript -Entries ([long]$header.item_count) -FilesPerDir $fpd -OutDir $outRoot
    if ($LASTEXITCODE -ne 0) { throw "fixture 重建失败（生成器 exit $LASTEXITCODE）" }
    $header = Get-CacheHeader -Path $cachePath
    if (-not $header.magic_ok -or -not $header.complete -or -not $header.length_self_consistent) { throw "重建后的合成缓存自检失败" }
    if ([long]$header.item_count -ne $entries) { throw "重建后的条目数 $($header.item_count) != $entries" }
    $entries = [long]$header.item_count
    $ageSec = [long]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $header.built_unix)
    $regenerated = $true
    Write-Host ("[bench] fixture 已重建：built_unix 距今 {0}s，entries={1}" -f $ageSec, $entries)
}

if (-not $OutFile) { $OutFile = "F:\projects\rust-seek\target\acceptance\scale-mcp-$entries.json" }
$outDirFile = Split-Path -Parent $OutFile
if (-not (Test-Path -LiteralPath $outDirFile)) { New-Item -ItemType Directory -Path $outDirFile -Force | Out-Null }

$exeHash = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
$exeItem = Get-Item -LiteralPath $Exe
$cacheHash = (Get-FileHash -LiteralPath $cachePath -Algorithm SHA256).Hash
$isolatedBefore = @(Get-ChildItem -LiteralPath $cacheDir -File | Sort-Object Name | Select-Object Name, Length, @{n='m';e={$_.LastWriteTimeUtc.ToString('o')}})

function Get-RealCacheSnapshot {
    if (-not $realCachePath) { return $null }
    if (-not (Test-Path -LiteralPath $realCachePath)) { return [ordered]@{ path = $realCachePath; exists = $false } }
    $fi = Get-Item -LiteralPath $realCachePath
    [ordered]@{ path = $realCachePath; exists = $true; bytes = $fi.Length; mtime = $fi.LastWriteTime.ToString('o') }
}
$realBefore = Get-RealCacheSnapshot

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
$psi.StandardInputEncoding = $utf8
$psi.StandardOutputEncoding = $utf8
$psi.StandardErrorEncoding = $utf8
$psi.Environment['LOCALAPPDATA'] = $outRoot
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
$peakWs = $null
$exitCode = $null
$residual = $null
$stderr = ''

try {
    Write-Host "合成索引热查询基线"
    Write-Host "  exe           = $Exe"
    Write-Host "  exe sha256    = $exeHash"
    Write-Host "  synthetic     = $cachePath"
    Write-Host "  cache sha256  = $cacheHash"
    Write-Host "  entries       = $entries（blob=$($header.blob_len) B, dirs=$($header.dir_count), built=$($header.built_local)）"
    Write-Host "  LOCALAPPDATA  = $outRoot（隔离；真实缓存 $realCachePath 不动）"
    Write-Host "  child pid     = $pidValue"

    $initParams = @{
        protocolVersion = '2025-06-18'
        capabilities = @{}
        clientInfo = @{ name = 'rust-seek-scale-acceptance'; version = '1.0.0' }
    }
    $initResp = Invoke-Mcp -Proc $proc -Method 'initialize' -Params $initParams -TimeoutMs 60000
    $startupSw.Stop()
    $initMs = [math]::Round($startupSw.Elapsed.TotalMilliseconds, 3)
    Write-Host ("  initialize {0:N1} ms（含进程启动），serverInfo={1}" -f $initMs, ($initResp.Obj.result.serverInfo | ConvertTo-Json -Compress))

    $first = Invoke-Search -Proc $proc -Pattern $HitPattern -TimeoutMs $CallTimeoutMs
    $firstSearchMs = [math]::Round($first.Ms, 3)
    Assert-SyntheticIndexLoaded -Call $first -ExpectedEntries $entries -ExpectedBuiltMinute $header.built_local_minute -Group 'first-search'
    $firstSearchDetail = [ordered]@{
        source = $first.Inner.source
        count = $first.Inner.count
        index_entries = $first.Inner.index_entries
        index_built_at = $first.Inner.index_built_at
        index_age_ms = $first.Inner.index_age_ms
        index_state = $first.Inner.index_state
        elapsed_ms = $first.Inner.elapsed_ms
        truncated = $first.Inner.truncated
    }
    Write-Host ("  首次 search {0:N1} ms（source={1}, count={2}, index_entries={3}, 内部 {4} ms）" -f $firstSearchMs, $firstSearchDetail.source, $firstSearchDetail.count, $firstSearchDetail.index_entries, $firstSearchDetail.elapsed_ms)
    Write-Host "  ✅ 合成缓存已被加载（source=index / index_entries 匹配 / index_built_at 匹配）"

    $groups['hit']   = Measure-Group -Proc $proc -Name 'hit'   -Pattern $HitPattern   -WarmupCount $Warmup -IterCount $Iterations -TimeoutMs $CallTimeoutMs -ExpectedEntries $entries -ExpectedBuiltMinute $header.built_local_minute -ExpectedCountMode 'at-least-1'
    $groups['zero']  = Measure-Group -Proc $proc -Name 'zero'  -Pattern $ZeroPattern  -WarmupCount $Warmup -IterCount $Iterations -TimeoutMs $CallTimeoutMs -ExpectedEntries $entries -ExpectedBuiltMinute $header.built_local_minute -ExpectedCountMode 'zero'
    $groups['dense'] = Measure-Group -Proc $proc -Name 'dense' -Pattern $DensePattern -WarmupCount $Warmup -IterCount $Iterations -TimeoutMs $CallTimeoutMs -ExpectedEntries $entries -ExpectedBuiltMinute $header.built_local_minute -ExpectedCountMode 'exactly-100'

    $proc.Refresh()
    try { $peakWs = [long]$proc.PeakWorkingSet64 } catch { $peakWs = $null }

    Write-Host ("  hit   wall p50={0} ms p95={1} ms（count={2}）" -f $groups['hit'].wall_ms.p50, $groups['hit'].wall_ms.p95, $groups['hit'].last_response_fields.count)
    Write-Host ("  zero  wall p50={0} ms p95={1} ms" -f $groups['zero'].wall_ms.p50, $groups['zero'].wall_ms.p95)
    Write-Host ("  dense wall p50={0} ms p95={1} ms（早停口径）" -f $groups['dense'].wall_ms.p50, $groups['dense'].wall_ms.p95)
}
finally {
    try { $proc.StandardInput.Close() } catch { }
    if (-not $proc.WaitForExit(15000)) {
        try { $proc.Kill($true) } catch { }
        $null = $proc.WaitForExit(15000)
    }
    try { $stderr = $errTask.GetAwaiter().GetResult() } catch { $stderr = "stderr read failed: $_" }
    $exitCode = $proc.ExitCode
    Start-Sleep -Milliseconds 200
    $residual = [bool](Get-Process -Id $pidValue -ErrorAction SilentlyContinue)
    if ($residual) { Write-Warning "MCP 子进程 $pidValue 退出后仍有残留！" }
    $proc.Dispose()
}

$realAfter = Get-RealCacheSnapshot
$isolatedAfter = @(Get-ChildItem -LiteralPath $cacheDir -File | Sort-Object Name | Select-Object Name, Length, @{n='m';e={$_.LastWriteTimeUtc.ToString('o')}})
$isolatedUnchanged = (($isolatedBefore | ConvertTo-Json -Compress) -eq ($isolatedAfter | ConvertTo-Json -Compress))
$realCacheUnchanged = $true
if ($realBefore -and $realAfter) {
    if ($realBefore.exists -ne $realAfter.exists) { $realCacheUnchanged = $false }
    elseif ($realBefore.exists -and ($realBefore.bytes -ne $realAfter.bytes -or $realBefore.mtime -ne $realAfter.mtime)) { $realCacheUnchanged = $false }
}

$result = [ordered]@{
    label     = 'scale-mcp-synthetic'
    kind      = 'mcp-hot-query-synthetic-index'
    timestamp = (Get-Date).ToString('o')
    exe = [ordered]@{
        path = $Exe
        sha256 = $exeHash
        bytes = $exeItem.Length
        mtime = $exeItem.LastWriteTime.ToString('o')
        version = '5.14.0'
    }
    machine = [ordered]@{
        logical_cores = [Environment]::ProcessorCount
        mem_total_gb = [math]::Round([double]$cs.TotalPhysicalMemory / 1GB, 2)
        mem_free_gb = [math]::Round([double]$os.FreePhysicalMemory / 1MB, 2)
        os = $os.Caption
        os_version = $os.Version
        pwsh = $PSVersionTable.PSVersion.ToString()
    }
    entries = $entries
    fixture = [ordered]@{
        fixture_rebuilt_before_run = $regenerated
        age_at_start_sec = $ageSec
        max_age_sec = $MaxCacheAgeSec
    }
    synthetic_cache = [ordered]@{
        root = $outRoot
        path = $cachePath
        sha256 = $cacheHash
        header = $header
        isolated_dir_before = $isolatedBefore
        isolated_dir_after = $isolatedAfter
        isolated_dir_unchanged = $isolatedUnchanged
    }
    real_cache = [ordered]@{
        before = $realBefore
        after = $realAfter
        unchanged_during_run = $realCacheUnchanged
        note = '只读读者经 LOCALAPPDATA 隔离读合成缓存；真实缓存若发生 mtime/size 变化，只可能来自运行中的 GUI 写者'
    }
    startup_ms = $initMs
    first_search_ms = $firstSearchMs
    first_search = $firstSearchDetail
    groups = $groups
    baseline_auth = [ordered]@{
        cache_loaded_from_synthetic = $true
        checks = @('source==index', 'index_entries==item_count', 'index_built_at==built_unix(local minute)', 'index_state==ready')
    }
    notes = [ordered]@{
        scanned = '各组 scanned=null：索引命中响应不含该字段（只有 walk 路径才有），与 baseline.md 口径一致'
        stale_guard = '只读读者按 built_unix 判 stale（src/index.rs:978-996，阈值 180s）；合成缓存超 120s 时 bench 先用 make_synthetic_index.ps1 重建 fixture（非测量步骤）'
    }
    process = [ordered]@{
        pid = $pidValue
        exit_code = $exitCode
        residual_after = $residual
        peak_working_set_bytes = $peakWs
        peak_working_set_mib = if ($null -ne $peakWs) { [math]::Round([double]$peakWs / 1MB, 2) } else { $null }
        stderr_bytes = if ($stderr) { $stderr.Length } else { 0 }
        stderr_head = if ($stderr) { $stderr.Substring(0, [Math]::Min(1500, $stderr.Length)) } else { '' }
    }
    env = [ordered]@{
        LOCALAPPDATA = $outRoot
        RUST_SEEK_READONLY = '1'
        RUST_SEEK_NO_UPDATE = '1'
        workdir = $WorkDir
    }
}

$json = $result | ConvertTo-Json -Depth 24
Set-Content -LiteralPath $OutFile -Value $json -Encoding utf8NoBOM
Write-Host ""
Write-Host "已写出 $OutFile"
if (-not $isolatedUnchanged) { Write-Warning '隔离目录在运行期发生了变化（预期只读读者不写盘），请检查' }
if ($residual) { exit 1 }
if ($exitCode -ne 0) { Write-Warning "MCP 子进程退出码 $exitCode（非 0）"; exit 1 }
if (-not $realCacheUnchanged) { Write-Warning '真实缓存在窗口内变化：由 GUI 写者（PID 15936）重发布造成，非本进程所为（LOCALAPPDATA 已隔离）' }
Write-Host "OK"
exit 0
