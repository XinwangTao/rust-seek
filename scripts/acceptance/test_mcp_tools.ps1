#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek MCP 6 工具 + CLI 的自动化集成测试（M3 出口条件，一条命令验收）。

.DESCRIPTION
    用 .NET Process 起 "rust-seek.exe --mcp"（换行分隔 JSON-RPC 2.0，stdio），
    env RUST_SEEK_READONLY=1 / RUST_SEEK_NO_UPDATE=1，逐项断言并输出 PASS/FAIL 表格：

      协议      initialize / ping / 未知方法 -32601 / 非法 JSON -32700（进程不退）
      tools     tools/list 恰好 6 个工具、inputSchema 形状、serverInfo.rust_seek_schema=3
      search_files  compact 与 full 无损等价、rank 三种取值、rank_scope
      token 预算    max_output_chars=1500 字节上限、truncated/next_cursor、cursor 续查 3 页不重不漏
      search_text   files[].matches[].line/text、max_matches_per_file
      index_stats   字段齐全（含 delta_segments / overlay_entries）、mode ∈ {writer,reader}
      read_snippet  区间读、around_line+context、E_NOT_FOUND / E_IS_DIRECTORY / E_BINARY_FILE
      recent         since_minutes 过滤（3 个文件，其中 1 个 mtime 改老）
      结构化错误     pattern="(" → E_BAD_PATTERN + isError:true，随后 ping 仍应答
      CLI            seek --drives / --stats --json
      只读性         测试前后 %LOCALAPPDATA%\rust-seek\index-v1.bin size/mtime 不变；夹具清理干净

    夹具全部在 target/m3test-<时间戳>-<pid> 下创建，结束后删除。脚本可重复运行、失败打印实际响应片段。

.PARAMETER Exe
    rust-seek.exe（MCP server）路径。默认 <repo>/target/verify-m3test/release/rust-seek.exe。

.PARAMETER SeekExe
    seek.exe（CLI）路径。默认与 -Exe 同目录。

.PARAMETER WorkDir
    项目根，默认本脚本上两级（F:/projects/rust-seek）；同时作为 MCP 子进程工作目录。

.PARAMETER CallTimeoutMs
    单次 JSON-RPC 响应超时（毫秒），默认 120000。

.PARAMETER KeepFixture
    保留临时夹具目录（默认删除；仅调试用）。

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/acceptance/test_mcp_tools.ps1

.NOTES
    只读：不写源码、不加依赖、不写缓存目录；不碰用户正在运行的 rust-seek 实例。
    退出码：0 = 全部 PASS；1 = 有 FAIL；2 = Exe/SeekExe 缺失等前置错误。
#>
[CmdletBinding()]
param(
    [string]$Exe = '',
    [string]$SeekExe = '',
    [string]$WorkDir = '',
    [int]$CallTimeoutMs = 120000,
    [switch]$KeepFixture
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$nl = [Environment]::NewLine
$script:Rows = [System.Collections.Generic.List[object]]::new()
$script:FailCount = 0
$script:RpcId = 0

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
if (-not $Exe) { $Exe = Join-Path $repoRoot 'target\verify-m3test\release\rust-seek.exe' }
if (-not $WorkDir) { $WorkDir = $repoRoot }
if (-not $SeekExe) { $SeekExe = Join-Path (Split-Path -Parent $Exe) 'seek.exe' }

# ---------------- 断言 / 输出 ----------------

function Get-Snippet {
    param($Value, [int]$Max = 700)
    if ($null -eq $Value) { return '' }
    $s = $null
    if ($Value -is [string]) {
        $s = $Value
    } else {
        try { $s = $Value | ConvertTo-Json -Compress -Depth 16 } catch { $s = [string]$Value }
    }
    if ($null -eq $s) { return '' }
    $s = $s -replace '\r?\n', ' '
    if ($s.Length -gt $Max) { return $s.Substring(0, $Max) + '...' }
    return $s
}

function Add-Check {
    param([string]$Id, [string]$Check, [bool]$Ok, [string]$Detail = '')
    $line = [pscustomobject]@{ Id = $Id; Check = $Check; Verdict = $(if ($Ok) { 'PASS' } else { 'FAIL' }); Detail = "$Detail" }
    $script:Rows.Add($line)
    if (-not $Ok) {
        $script:FailCount++
        Write-Host ("FAIL [{0}] {1}" -f $Id, $Check) -ForegroundColor Red
        if ($Detail) { Write-Host ("     诊断: " + (Get-Snippet $Detail 900)) -ForegroundColor DarkYellow }
    }
}

function Convert-UnixToLocalMinute {
    param([long]$Unix)
    if ($Unix -le 0) { return '' }
    return [DateTimeOffset]::FromUnixTimeSeconds($Unix).ToLocalTime().ToString('yyyy-MM-dd HH:mm')
}

function Test-OrdinalSorted {
    param([string[]]$Values)
    for ($i = 1; $i -lt $Values.Count; $i++) {
        if ([string]::CompareOrdinal($Values[$i - 1], $Values[$i]) -gt 0) { return $false }
    }
    return $true
}

# compact（schema_version 3）目录前缀树展开：节点 [段名, 父下标, files]，根父下标 -1。
function Expand-CompactFiles {
    param($Dirs)
    $out = [System.Collections.Generic.List[object]]::new()
    if ($null -eq $Dirs) { return @() }
    $paths = [System.Collections.Generic.List[string]]::new()
    foreach ($node in @($Dirs)) {
        if ($null -eq $node -or @($node).Count -lt 3) { continue }
        $name = [string]$node[0]
        $parent = [int]$node[1]
        $dirPath = $name
        if ($parent -ge 0) { $dirPath = $paths[$parent] + '/' + $name }
        $paths.Add($dirPath)
        foreach ($f in @($node[2])) {
            $out.Add([pscustomobject]@{
                path  = "$dirPath/$($f[0])"
                size  = [long]$f[1]
                mtime = [long]$f[2]
                kind  = [string]$f[3]
            })
        }
    }
    return $out.ToArray()
}

function Expand-CompactText {
    param($Dirs)
    $out = [System.Collections.Generic.List[object]]::new()
    if ($null -eq $Dirs) { return @() }
    $paths = [System.Collections.Generic.List[string]]::new()
    foreach ($node in @($Dirs)) {
        if ($null -eq $node -or @($node).Count -lt 3) { continue }
        $name = [string]$node[0]
        $parent = [int]$node[1]
        $dirPath = $name
        if ($parent -ge 0) { $dirPath = $paths[$parent] + '/' + $name }
        $paths.Add($dirPath)
        foreach ($f in @($node[2])) {
            $matches = [System.Collections.Generic.List[object]]::new()
            foreach ($mm in @($f[4])) {
                $matches.Add([pscustomobject]@{ line = [int]$mm[0]; text = [string]$mm[1] })
            }
            $out.Add([pscustomobject]@{
                path        = "$dirPath/$($f[0])"
                size        = [long]$f[1]
                mtime       = [long]$f[2]
                match_count = [int]$f[3]
                matches     = $matches.ToArray()
            })
        }
    }
    return $out.ToArray()
}

# ---------------- MCP 子进程（JSON-RPC over stdio，一行一条消息） ----------------

function Start-McpServer {
    param([string]$Path, [string]$WorkingDirectory)
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Path
    $psi.ArgumentList.Add('--mcp')
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardInputEncoding = $utf8NoBom
    $psi.StandardOutputEncoding = $utf8NoBom
    $psi.StandardErrorEncoding = $utf8NoBom
    $psi.Environment['RUST_SEEK_READONLY'] = '1'
    $psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'
    $proc = [System.Diagnostics.Process]::Start($psi)
    $errTask = $proc.StandardError.ReadToEndAsync()
    [pscustomobject]@{ Proc = $proc; ErrTask = $errTask }
}

function Send-RpcLine {
    param($Ctx, [string]$Line)
    $Ctx.Proc.StandardInput.WriteLine($Line)
    $Ctx.Proc.StandardInput.Flush()
}

function Read-RpcLine {
    param($Ctx, [int]$TimeoutMs = 120000)
    $task = $Ctx.Proc.StandardOutput.ReadLineAsync()
    if (-not $task.Wait($TimeoutMs)) {
        throw ("等待 MCP 响应超时（{0} ms）" -f $TimeoutMs)
    }
    $line = $task.Result
    if ($null -eq $line) {
        throw ("MCP 服务器提前关闭 stdout（HasExited={0}）" -f $Ctx.Proc.HasExited)
    }
    return $line
}

function Invoke-Mcp {
    param($Ctx, [string]$Method, $Params, [int]$TimeoutMs = 120000)
    $script:RpcId++
    $id = $script:RpcId
    $req = [ordered]@{ jsonrpc = '2.0'; id = $id; method = $Method }
    if ($null -ne $Params) { $req['params'] = $Params }
    $line = $req | ConvertTo-Json -Compress -Depth 20
    Send-RpcLine -Ctx $Ctx -Line $line
    $raw = Read-RpcLine -Ctx $Ctx -TimeoutMs $TimeoutMs
    $obj = $null
    $parseError = $null
    try { $obj = $raw | ConvertFrom-Json } catch { $parseError = "$_" }
    [pscustomobject]@{ Id = $id; Raw = $raw; Obj = $obj; ParseError = $parseError }
}

# tools/call 封装：工具级错误走 result.content[0].text + isError，不是 JSON-RPC error。
function Invoke-Tool {
    param($Ctx, [string]$Name, $Arguments, [int]$TimeoutMs = 120000)
    $params = [ordered]@{ name = $Name; arguments = $Arguments }
    $rpc = Invoke-Mcp -Ctx $Ctx -Method 'tools/call' -Params $params -TimeoutMs $TimeoutMs
    $isError = $false
    $text = $null
    $payload = $null
    $payloadError = $null
    if ($null -ne $rpc.Obj -and $null -ne $rpc.Obj.result) {
        if ($rpc.Obj.result.isError) { $isError = $true }
        $content = $rpc.Obj.result.content
        if ($null -ne $content -and @($content).Count -gt 0) { $text = [string]$content[0].text }
    }
    if ($text) {
        try { $payload = $text | ConvertFrom-Json } catch { $payloadError = "$_" }
    }
    [pscustomobject]@{
        Rpc          = $rpc
        Raw          = $rpc.Raw
        IsError      = $isError
        Text         = $text
        Bytes        = $(if ($null -ne $text) { [System.Text.Encoding]::UTF8.GetByteCount($text) } else { -1 })
        Payload      = $payload
        PayloadError = $payloadError
    }
}

function Get-ErrorCode {
    param($Payload)
    if ($null -eq $Payload) { return '' }
    if ($null -eq $Payload.error) { return '' }
    return [string]$Payload.error.code
}

# ---------------- 只读快照 ----------------

function Get-CacheSnapshot {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) {
        return [pscustomobject]@{ Exists = $false; Length = 0; MtimeTicks = 0; Mtime = '' }
    }
    $fi = Get-Item -LiteralPath $Path
    [pscustomobject]@{
        Exists     = $true
        Length     = [long]$fi.Length
        MtimeTicks = [long]$fi.LastWriteTimeUtc.Ticks
        Mtime      = $fi.LastWriteTimeUtc.ToString('o')
    }
}

function Test-CacheUnchanged {
    param($Before, $After)
    if ($Before.Exists -ne $After.Exists) { return $false }
    if (-not $Before.Exists) { return $true }
    return ($Before.Length -eq $After.Length) -and ($Before.MtimeTicks -eq $After.MtimeTicks)
}

function Stop-McpServer {
    param($Ctx)
    if ($null -eq $Ctx) { return $null }
    $p = $Ctx.Proc
    try { $p.StandardInput.Close() } catch { }
    $exited = $false
    try { $exited = $p.WaitForExit(10000) } catch { $exited = $true }
    if (-not $exited) {
        try { $p.Kill($true) } catch { }
        try { $null = $p.WaitForExit(10000) } catch { }
    }
    $stderr = ''
    try { $stderr = $Ctx.ErrTask.GetAwaiter().GetResult() } catch { $stderr = "stderr 读取失败: $_" }
    $exitCode = $null
    try { if ($p.HasExited) { $exitCode = $p.ExitCode } } catch { }
    $residual = $false
    try { $residual = [bool](Get-Process -Id $p.Id -ErrorAction SilentlyContinue) } catch { }
    [pscustomobject]@{
        Exited   = $p.HasExited
        ExitCode = $exitCode
        Stderr   = $stderr
        Residual = $residual
    }
}

# ---------------- 前置检查 ----------------

if (-not (Test-Path -LiteralPath $Exe)) {
    Write-Host ("EXE 不存在：{0}" -f $Exe) -ForegroundColor Red
    Write-Host '先构建：cargo build --release --bins --target-dir F:/projects/rust-seek/target/verify-m3test'
    exit 2
}
$Exe = (Resolve-Path -LiteralPath $Exe).Path
if (-not (Test-Path -LiteralPath $SeekExe)) {
    Write-Host ("seek.exe 不存在：{0}" -f $SeekExe) -ForegroundColor Red
    exit 2
}
$SeekExe = (Resolve-Path -LiteralPath $SeekExe).Path
$exeSha = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
$cachePath = Join-Path $env:LOCALAPPDATA 'rust-seek\index-v1.bin'
$cacheBefore = Get-CacheSnapshot -Path $cachePath

$fixture = $null
$mcp = $null

try {
    # ================= 夹具 =================
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $fixture = Join-Path (Join-Path $WorkDir 'target') ("m3test-{0}-{1}" -f $stamp, $PID)
    $filesDir = Join-Path $fixture 'files'
    $pagesDir = Join-Path $fixture 'pages'
    $textDir = Join-Path $fixture 'text'
    $recentDir = Join-Path $fixture 'recent'
    foreach ($d in @($fixture, $filesDir, $pagesDir, $textDir, $recentDir)) {
        New-Item -ItemType Directory -Path $d -Force | Out-Null
    }

    $fileNames = @('m3_alpha_one.txt', 'm3_beta_two.log', 'm3_gamma_three.rs', 'm3_delta_four.md', 'm3_epsilon_five.json', 'm3_zeta_six.txt')
    foreach ($n in $fileNames) {
        [System.IO.File]::WriteAllText((Join-Path $filesDir $n), ("m3 fixture {0}{1}" -f $n, $nl), $utf8NoBom)
    }

    # 分页夹具：200 个小文件，compact + 1500 B 上限约 5-8 条/页 → 需要 >4 页。
    $pageFileCount = 200
    for ($i = 0; $i -lt $pageFileCount; $i++) {
        $name = 'item_{0:000}.txt' -f $i
        [System.IO.File]::WriteAllText((Join-Path $pagesDir $name), ("m3 page item {0}{1}" -f $i, $nl), $utf8NoBom)
    }

    # 内容搜索夹具：many.txt 有 10 行命中，single.txt 1 行，plain.txt 0 行。
    $sb = [System.Text.StringBuilder]::new()
    for ($i = 1; $i -le 10; $i++) { [void]$sb.AppendLine("needle on line $i") }
    [System.IO.File]::WriteAllText((Join-Path $textDir 'many.txt'), $sb.ToString(), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $textDir 'single.txt'), ("only one needle here" + $nl), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $textDir 'plain.txt'), ("nothing matches here" + $nl), $utf8NoBom)

    # read_snippet 夹具：10 行文本 + 含 NUL 的二进制。
    $snippetPath = Join-Path $fixture 'snippet.txt'
    $snippetBody = ((1..10 | ForEach-Object { "line$_" }) -join $nl) + $nl
    [System.IO.File]::WriteAllText($snippetPath, $snippetBody, $utf8NoBom)
    $blobPath = Join-Path $fixture 'blob.bin'
    [System.IO.File]::WriteAllBytes($blobPath, [byte[]](65, 0, 66, 67))

    # recent 夹具：2 个新文件（now-60s / now-600s）+ 1 个老文件（now-3h），since_minutes=120 只应命中前两个。
    $recentFreshOne = Join-Path $recentDir 'recent_fresh_one.txt'
    $recentFreshTwo = Join-Path $recentDir 'recent_fresh_two.txt'
    $recentOld = Join-Path $recentDir 'recent_old.txt'
    foreach ($p in @($recentFreshOne, $recentFreshTwo, $recentOld)) {
        [System.IO.File]::WriteAllText($p, ("recent fixture" + $nl), $utf8NoBom)
    }
    $nowUtc = [DateTime]::UtcNow
    [System.IO.File]::SetLastWriteTimeUtc($recentFreshOne, $nowUtc.AddSeconds(-60))
    [System.IO.File]::SetLastWriteTimeUtc($recentFreshTwo, $nowUtc.AddSeconds(-600))
    [System.IO.File]::SetLastWriteTimeUtc($recentOld, $nowUtc.AddHours(-3))

    $filesFwd = $filesDir.Replace('\', '/')
    $pagesFwd = $pagesDir.Replace('\', '/')
    $textFwd = $textDir.Replace('\', '/')
    $recentFwd = $recentDir.Replace('\', '/')
    $fixtureFwd = $fixture.Replace('\', '/')
    $snippetFwd = $snippetPath.Replace('\', '/')
    $blobFwd = $blobPath.Replace('\', '/')

    Write-Host ("rust-seek MCP 集成测试：{0}" -f $Exe)
    Write-Host ("  sha256  = {0}" -f $exeSha)
    Write-Host ("  seek    = {0}" -f $SeekExe)
    Write-Host ("  fixture = {0}" -f $fixture)
    Write-Host ("  cache   = {0}" -f $cachePath)
    Write-Host ("  pwsh    = {0}" -f $PSVersionTable.PSVersion.ToString())
    Write-Host ''

    $mcp = Start-McpServer -Path $Exe -WorkingDirectory $WorkDir

    # ================= 1. 协议 =================
    $init = Invoke-Mcp -Ctx $mcp -Method 'initialize' -Params ([ordered]@{
            protocolVersion = '2025-06-18'
            capabilities    = [ordered]@{}
            clientInfo      = [ordered]@{ name = 'm3-acceptance'; version = '1.0.0' }
        }) -TimeoutMs $CallTimeoutMs
    $initResult = $null
    if ($null -ne $init.Obj) { $initResult = $init.Obj.result }
    $initOk = ($null -ne $initResult) -and ([string]$initResult.protocolVersion).Length -gt 0 -and
        ($null -ne $initResult.capabilities) -and ($null -ne $initResult.capabilities.tools) -and
        ($null -ne $initResult.serverInfo) -and ([string]$initResult.serverInfo.name -eq 'rust-seek') -and
        ([string]$initResult.serverInfo.version).Length -gt 0
    Add-Check 'P01' 'initialize 返回 protocolVersion/capabilities/serverInfo' $initOk ("protocolVersion=$($initResult.protocolVersion) serverInfo=" + (Get-Snippet $initResult.serverInfo 200))

    $ping = Invoke-Mcp -Ctx $mcp -Method 'ping' -Params $null -TimeoutMs $CallTimeoutMs
    $pingJson = ''
    if ($null -ne $ping.Obj) { $pingJson = $ping.Obj.result | ConvertTo-Json -Compress }
    Add-Check 'P02' 'ping 返回空对象 {}' ($pingJson -eq '{}') ("raw=" + (Get-Snippet $ping.Raw 300))

    $unknown = Invoke-Mcp -Ctx $mcp -Method 'm3/no-such-method' -Params ([ordered]@{}) -TimeoutMs $CallTimeoutMs
    $unknownCode = 0
    if ($null -ne $unknown.Obj -and $null -ne $unknown.Obj.error) { $unknownCode = [int]$unknown.Obj.error.code }
    Add-Check 'P03' '未知方法 → JSON-RPC 错误码 -32601' ($unknownCode -eq -32601) ("code=$unknownCode raw=" + (Get-Snippet $unknown.Raw 300))

    # 非法 JSON：直接写半截行，服务端应回 -32700（id=null）且进程不退。
    Send-RpcLine -Ctx $mcp -Line '{"jsonrpc":"2.0","id":900,"method":'
    $parseRaw = Read-RpcLine -Ctx $mcp -TimeoutMs $CallTimeoutMs
    $parseObj = $null
    try { $parseObj = $parseRaw | ConvertFrom-Json } catch { }
    $parseCode = 0
    if ($null -ne $parseObj -and $null -ne $parseObj.error) { $parseCode = [int]$parseObj.error.code }
    Add-Check 'P04' '非法 JSON → -32700（进程未退出）' (($parseCode -eq -32700) -and (-not $mcp.Proc.HasExited)) ("code=$parseCode exited=$($mcp.Proc.HasExited) raw=" + (Get-Snippet $parseRaw 400))

    $pingAfterParse = Invoke-Mcp -Ctx $mcp -Method 'ping' -Params $null -TimeoutMs $CallTimeoutMs
    $aliveAfterParse = (-not $mcp.Proc.HasExited) -and ($null -ne $pingAfterParse.Obj) -and (($pingAfterParse.Obj.result | ConvertTo-Json -Compress) -eq '{}')
    Add-Check 'P05' '解析错误之后进程仍存活且 ping 正常' $aliveAfterParse ("exited=$($mcp.Proc.HasExited) raw=" + (Get-Snippet $pingAfterParse.Raw 200))

    # ================= 2. tools/list =================
    $list = Invoke-Mcp -Ctx $mcp -Method 'tools/list' -Params ([ordered]@{}) -TimeoutMs $CallTimeoutMs
    $tools = @()
    if ($null -ne $list.Obj -and $null -ne $list.Obj.result) { $tools = @($list.Obj.result.tools) }
    $toolNames = @($tools | ForEach-Object { [string]$_.name })
    $expectedTools = @('search_files', 'search_text', 'list_drives', 'index_stats', 'read_snippet', 'recent_modified_files')
    $missingTools = @($expectedTools | Where-Object { $toolNames -notcontains $_ })
    $extraTools = @($toolNames | Where-Object { $expectedTools -notcontains $_ })
    $toolsOk = ($toolNames.Count -eq 6) -and ($missingTools.Count -eq 0) -and ($extraTools.Count -eq 0)
    Add-Check 'T01' 'tools/list 恰好 6 个工具且名字齐全' $toolsOk ("names=" + ($toolNames -join ', ') + " missing=" + ($missingTools -join ',') + " extra=" + ($extraTools -join ','))

    $schemaProblems = [System.Collections.Generic.List[string]]::new()
    $propsRequired = @('search_files', 'search_text', 'read_snippet', 'recent_modified_files')
    foreach ($t in $tools) {
        $n = [string]$t.name
        if ($null -eq $t.inputSchema) { $schemaProblems.Add("$($n): 缺少 inputSchema"); continue }
        if ([string]$t.inputSchema.type -ne 'object') { $schemaProblems.Add("$($n): inputSchema.type=$($t.inputSchema.type)"); continue }
        if ($null -eq $t.inputSchema.properties) { $schemaProblems.Add("$($n): 缺少 properties"); continue }
        if ($propsRequired -contains $n) {
            $propNames = @($t.inputSchema.properties.PSObject.Properties.Name)
            if ($propNames.Count -eq 0) { $schemaProblems.Add("$($n): properties 为空") }
        }
    }
    Add-Check 'T02' '每个工具的 inputSchema.type=object，4 个搜索/读取工具 properties 非空' ($schemaProblems.Count -eq 0) ($schemaProblems -join '; ')

    $schemaVer = $null
    if ($null -ne $initResult -and $null -ne $initResult.serverInfo) { $schemaVer = $initResult.serverInfo.rust_seek_schema }
    Add-Check 'T03' 'serverInfo.rust_seek_schema == 3' ($schemaVer -eq 3) ("rust_seek_schema=$schemaVer")

    # ================= 3. search_files：compact / full 无损 + rank =================
    $fullQuery = [ordered]@{ pattern = 'm3_'; roots = @($filesFwd); output = 'full'; max_output_chars = 0; max_results = 50; rank = 'path' }
    $compactQuery = [ordered]@{ pattern = 'm3_'; roots = @($filesFwd); output = 'compact'; max_output_chars = 0; max_results = 50; rank = 'path' }
    $full = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments $fullQuery -TimeoutMs $CallTimeoutMs
    $compact = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments $compactQuery -TimeoutMs $CallTimeoutMs
    $bothOk = (-not $full.IsError) -and ($null -ne $full.Payload) -and (-not $compact.IsError) -and ($null -ne $compact.Payload)
    $shapeOk = $bothOk -and ([int]$full.Payload.schema_version -eq 3) -and ([int]$compact.Payload.schema_version -eq 3) -and
        ([string]$full.Payload.mode -eq 'full') -and ([string]$compact.Payload.mode -eq 'compact') -and
        ([int]$full.Payload.count -eq 6) -and ([int]$compact.Payload.count -eq 6)
    Add-Check 'F01a' 'search_files compact/full 均正常：schema_version=3、mode、count=6' $shapeOk ("full.last=" + (Get-Snippet $full.Raw 300) + " compact.last=" + (Get-Snippet $compact.Raw 300))

    if (-not $shapeOk) {
        Add-Check 'F01b' 'compact 展开后与 full 多重集一致（path/size/kind/mtime）' $false '前置调用/F01a 失败，跳过比对'
    } else {
        $fullEntries = [System.Collections.Generic.List[object]]::new()
        foreach ($f in @($full.Payload.files)) {
            $kind = 'f'
            if ($f.is_dir) { $kind = 'd' }
            $mt = ''
            if ($null -ne $f.modified) { $mt = [string]$f.modified }
            $fullEntries.Add([pscustomobject]@{ path = [string]$f.path; size = [long]$f.size; kind = $kind; mtime = $mt })
        }
        $compactEntries = @(Expand-CompactFiles -Dirs $compact.Payload.dirs)
        $fullSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
        foreach ($e in $fullEntries) { [void]$fullSet.Add("$($e.path)|$($e.size)|$($e.kind)|$($e.mtime)") }
        $compactSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
        foreach ($e in $compactEntries) { [void]$compactSet.Add("$($e.path)|$($e.size)|$($e.kind)|$(Convert-UnixToLocalMinute $e.mtime)") }
        $lossless = ($fullSet.Count -eq $fullEntries.Count) -and ($compactSet.Count -eq $compactEntries.Count) -and $fullSet.SetEquals($compactSet)
        $diff = ''
        if (-not $lossless) {
            $onlyFull = @($fullSet | Where-Object { -not $compactSet.Contains($_) } | Select-Object -First 3)
            $onlyCompact = @($compactSet | Where-Object { -not $fullSet.Contains($_) } | Select-Object -First 3)
            $diff = "onlyFull=" + ($onlyFull -join ' ; ') + " onlyCompact=" + ($onlyCompact -join ' ; ')
        }
        Add-Check 'F01b' 'compact 展开后与 full 多重集一致（path/size/kind/mtime）' $lossless ("full=$($fullEntries.Count) compact=$($compactEntries.Count) " + $diff)
    }

    $rankProblems = [System.Collections.Generic.List[string]]::new()
    $rankPayloads = @{}
    foreach ($rm in @('relevance', 'path', 'recent')) {
        $q = [ordered]@{ pattern = 'm3_'; roots = @($filesFwd); output = 'full'; max_output_chars = 0; max_results = 50; rank = $rm }
        $rr = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments $q -TimeoutMs $CallTimeoutMs
        $rankPayloads[$rm] = $rr
        if ($rr.IsError -or $null -eq $rr.Payload) {
            $rankProblems.Add(("$($rm): isError/空 payload " + (Get-Snippet $rr.Raw 200)))
            continue
        }
        if ([string]$rr.Payload.rank -ne $rm) { $rankProblems.Add("$($rm): payload.rank=$($rr.Payload.rank)") }
        if (-not ($rr.Payload.rank_scope -in @('global', 'page'))) { $rankProblems.Add("$($rm): rank_scope=$($rr.Payload.rank_scope)") }
        if ([int]$rr.Payload.count -ne 6) { $rankProblems.Add("$($rm): count=$($rr.Payload.count)") }
    }
    if ($null -ne $rankPayloads['path'].Payload) {
        $pathOrder = @($rankPayloads['path'].Payload.files | ForEach-Object { [string]$_.path })
        if (-not (Test-OrdinalSorted -Values $pathOrder)) { $rankProblems.Add('rank=path 结果不是字典序') }
    }
    Add-Check 'F02' 'rank 三种取值均可用且 rank_scope ∈ {global,page}（path 为字典序）' ($rankProblems.Count -eq 0) ($rankProblems -join '; ')

    # ================= 4. token 预算 + cursor 分页 =================
    $budgetQuery = [ordered]@{ pattern = 'item_'; roots = @($pagesFwd); output = 'compact'; max_output_chars = 1500; max_results = 300; rank = 'path' }
    $page1 = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments $budgetQuery -TimeoutMs $CallTimeoutMs
    $budgetOk = (-not $page1.IsError) -and ($null -ne $page1.Payload) -and ($page1.Bytes -le 1500) -and
        ([bool]$page1.Payload.truncated) -and (-not [string]::IsNullOrEmpty([string]$page1.Payload.next_cursor)) -and
        ([string]$page1.Payload.truncate_reason -eq 'max_output_chars')
    Add-Check 'F03' 'max_output_chars=1500：文本 UTF-8 字节 ≤1500、truncated=true、next_cursor 存在' $budgetOk ("bytes=$($page1.Bytes) truncated=$($page1.Payload.truncated) reason=$($page1.Payload.truncate_reason) next_cursor_len=$(([string]$page1.Payload.next_cursor).Length)")

    if (-not $budgetOk) {
        Add-Check 'F04' 'cursor 续查 3 页：每页 ≤1500 B、无重复、并集 == 不分页前 N 条' $false '前置 F03 失败，跳过分页比对'
    } else {
        $union = [System.Collections.Generic.List[object]]::new()
        $seenPaths = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
        $dupCount = 0
        foreach ($e in @(Expand-CompactFiles -Dirs $page1.Payload.dirs)) {
            if (-not $seenPaths.Add($e.path)) { $dupCount++ }
            $union.Add($e)
        }
        $pageCount = 1
        $bytesOk = $true
        $allTruncated = $true
        $cursorErr = ''
        $token = [string]$page1.Payload.next_cursor
        $totalHint = [int]$page1.Payload.total_count
        for ($k = 0; $k -lt 3; $k++) {
            if ([string]::IsNullOrEmpty($token)) { $cursorErr = "续查第 $($k + 1) 页之前 next_cursor 已为空"; break }
            $cont = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{ cursor = $token }) -TimeoutMs $CallTimeoutMs
            if ($cont.IsError -or $null -eq $cont.Payload) {
                $cursorErr = "续查第 $($k + 1) 页失败：" + (Get-Snippet $cont.Raw 300)
                break
            }
            $pageCount++
            if ($cont.Bytes -gt 1500) { $bytesOk = $false }
            if (-not [bool]$cont.Payload.truncated) { $allTruncated = $false }
            if ([int]$cont.Payload.total_count -ne $totalHint) { $cursorErr = "续查 total_count 漂移：$($cont.Payload.total_count) != $totalHint" }
            foreach ($e in @(Expand-CompactFiles -Dirs $cont.Payload.dirs)) {
                if (-not $seenPaths.Add($e.path)) { $dupCount++ }
                $union.Add($e)
            }
            $token = [string]$cont.Payload.next_cursor
            if ([string]::IsNullOrEmpty($token)) { break }
        }

        $all = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{ pattern = 'item_'; roots = @($pagesFwd); output = 'full'; max_output_chars = 0; max_results = 300; rank = 'path' }) -TimeoutMs $CallTimeoutMs
        $expectedPaths = @()
        if ($null -ne $all.Payload) { $expectedPaths = @($all.Payload.files | ForEach-Object { [string]$_.path }) }
        $n = $union.Count
        $unionPaths = @($union | ForEach-Object { $_.path })
        $prefixOk = $false
        $prefixDetail = ''
        if ($n -gt 0 -and $n -le $expectedPaths.Count) {
            $expectedPrefix = @($expectedPaths[0..($n - 1)])
            $prefixOk = (($unionPaths -join $nl) -eq ($expectedPrefix -join $nl))
            if (-not $prefixOk) {
                $firstDiff = -1
                for ($i = 0; $i -lt $n; $i++) {
                    if ($unionPaths[$i] -ne $expectedPrefix[$i]) { $firstDiff = $i; break }
                }
                $prefixDetail = "首个差异下标=$firstDiff union=$($unionPaths[$firstDiff]) expected=$($expectedPrefix[$firstDiff])"
            }
        } else {
            $prefixDetail = "union=$n expectedCount=$($expectedPaths.Count)"
        }
        $pageOk = ($pageCount -eq 4) -and $allTruncated -and $bytesOk -and ($dupCount -eq 0) -and
            [string]::IsNullOrEmpty($cursorErr) -and ($n -gt 0) -and $prefixOk
        Add-Check 'F04' 'cursor 续查 3 页：每页 ≤1500 B、无重复、并集 == 不分页前 N 条' $pageOk ("pages=$pageCount union=$n dup=$dupCount bytesOk=$bytesOk allTruncated=$allTruncated prefixOk=$prefixOk err=$cursorErr $prefixDetail")
    }

    # ================= 5. search_text =================
    $textFullQuery = [ordered]@{ pattern = 'needle'; roots = @($textFwd); output = 'full'; max_output_chars = 0; max_files = 20; max_matches_per_file = 5; rank = 'path' }
    $textFull = Invoke-Tool -Ctx $mcp -Name 'search_text' -Arguments $textFullQuery -TimeoutMs $CallTimeoutMs
    $textProblems = [System.Collections.Generic.List[string]]::new()
    if ($textFull.IsError -or $null -eq $textFull.Payload) {
        $textProblems.Add('调用失败/空 payload: ' + (Get-Snippet $textFull.Raw 300))
    } else {
        if ([int]$textFull.Payload.schema_version -ne 3) { $textProblems.Add("schema_version=$($textFull.Payload.schema_version)") }
        if ([string]$textFull.Payload.mode -ne 'full') { $textProblems.Add("mode=$($textFull.Payload.mode)") }
        if ([int]$textFull.Payload.count -ne 2) { $textProblems.Add("count=$($textFull.Payload.count)（期望 2）") }
        $tfFiles = @($textFull.Payload.files)
        if ($tfFiles.Count -ne 2) { $textProblems.Add("files.Count=$($tfFiles.Count)") }
        foreach ($f in $tfFiles) {
            if ([string]$f.path -notlike "$textFwd/*") { $textProblems.Add("path 不在夹具内: $($f.path)") }
            if ($null -eq $f.match_count -or [int]$f.match_count -lt 1) { $textProblems.Add("$($f.path): match_count 非法") }
            $m = @($f.matches)
            if ($m.Count -lt 1) { $textProblems.Add("$($f.path): matches 为空"); continue }
            if ($m.Count -gt 5) { $textProblems.Add("$($f.path): matches=$($m.Count) > 5") }
            foreach ($mm in $m) {
                if ($null -eq $mm.line -or [int]$mm.line -lt 1) { $textProblems.Add("$($f.path): match.line 非法") }
                if ([string]$mm.text -notmatch 'needle') { $textProblems.Add("$($f.path): match.text 不含 needle") }
            }
        }
    }
    Add-Check 'G01' 'search_text 返回 files[].matches[].line/text 结构正确（full）' ($textProblems.Count -eq 0) ($textProblems -join '; ')

    $textCompactQuery = [ordered]@{ pattern = 'needle'; roots = @($textFwd); output = 'compact'; max_output_chars = 0; max_files = 20; max_matches_per_file = 5; rank = 'path' }
    $textCompact = Invoke-Tool -Ctx $mcp -Name 'search_text' -Arguments $textCompactQuery -TimeoutMs $CallTimeoutMs
    $textCompactProblems = [System.Collections.Generic.List[string]]::new()
    if ($textCompact.IsError -or $null -eq $textCompact.Payload) {
        $textCompactProblems.Add('调用失败/空 payload: ' + (Get-Snippet $textCompact.Raw 300))
    } else {
        $compactTextEntries = @(Expand-CompactText -Dirs $textCompact.Payload.dirs)
        if ($compactTextEntries.Count -ne 2) { $textCompactProblems.Add("compact 展开条目数=$($compactTextEntries.Count)") }
        if ($textProblems.Count -eq 0) {
            $fullPaths = @($textFull.Payload.files | ForEach-Object { [string]$_.path } | Sort-Object)
            $compactPaths = @($compactTextEntries | ForEach-Object { $_.path } | Sort-Object)
            if (($fullPaths -join '|') -ne ($compactPaths -join '|')) { $textCompactProblems.Add('compact 与 full 的文件集合不一致') }
        }
        foreach ($e in $compactTextEntries) {
            if ($null -eq $e.match_count -or $e.match_count -lt 1) { $textCompactProblems.Add("$($e.path): match_count 非法") }
            if (@($e.matches).Count -lt 1) { $textCompactProblems.Add("$($e.path): matches 为空"); continue }
            foreach ($mm in @($e.matches)) {
                if ($null -eq $mm.line -or [int]$mm.line -lt 1) { $textCompactProblems.Add("$($e.path): 行号非法") }
                if ([string]$mm.text -notmatch 'needle') { $textCompactProblems.Add("$($e.path): 文本不含 needle") }
            }
        }
    }
    Add-Check 'G02' 'search_text compact 元组 [line,text] 可展开且与 full 文件集合一致' ($textCompactProblems.Count -eq 0) ($textCompactProblems -join '; ')

    $textCapQuery = [ordered]@{ pattern = 'needle'; roots = @($textFwd); output = 'full'; max_output_chars = 0; max_files = 20; max_matches_per_file = 3 }
    $textCap = Invoke-Tool -Ctx $mcp -Name 'search_text' -Arguments $textCapQuery -TimeoutMs $CallTimeoutMs
    $capProblems = [System.Collections.Generic.List[string]]::new()
    if ($textCap.IsError -or $null -eq $textCap.Payload) {
        $capProblems.Add('调用失败/空 payload: ' + (Get-Snippet $textCap.Raw 300))
    } else {
        $manyEntry = @($textCap.Payload.files | Where-Object { ([string]$_.path).EndsWith('many.txt') })
        if ($manyEntry.Count -ne 1) {
            $capProblems.Add('未找到 many.txt')
        } else {
            $manyMatches = @($manyEntry[0].matches)
            if ($manyMatches.Count -ne 3) { $capProblems.Add("many.txt matches=$($manyMatches.Count)（期望 3）") }
            if ([int]$manyEntry[0].match_count -lt 3) { $capProblems.Add("many.txt match_count=$($manyEntry[0].match_count) 应 >= 3") }
        }
        foreach ($f in @($textCap.Payload.files)) {
            if (@($f.matches).Count -gt 3) { $capProblems.Add("$($f.path): matches=$(@($f.matches).Count) > max_matches_per_file=3") }
        }
    }
    Add-Check 'G03' 'search_text max_matches_per_file=3 生效' ($capProblems.Count -eq 0) ($capProblems -join '; ')

    # ================= 6. index_stats =================
    $stats = Invoke-Tool -Ctx $mcp -Name 'index_stats' -Arguments ([ordered]@{}) -TimeoutMs $CallTimeoutMs
    $statsFields = @('entries', 'dirs', 'cache_bytes', 'built_unix', 'mode', 'delta_len', 'tombstone_len',
        'last_refresh_us', 'last_query_us', 'last_scanned', 'full_scans', 'publish_count', 'publish_bytes',
        'load_ms', 'delta_segments', 'delta_bytes', 'delta_degraded', 'compactions', 'delta_compactions',
        'overlay_entries', 'schema_version')
    $statsProblems = [System.Collections.Generic.List[string]]::new()
    if ($stats.IsError -or $null -eq $stats.Payload) {
        $statsProblems.Add('调用失败/空 payload: ' + (Get-Snippet $stats.Raw 300))
    } else {
        $missing = @($statsFields | Where-Object { $null -eq $stats.Payload.PSObject.Properties[$_] })
        if ($missing.Count -gt 0) { $statsProblems.Add('缺字段: ' + ($missing -join ',')) }
        if (-not ([string]$stats.Payload.mode -in @('writer', 'reader'))) { $statsProblems.Add("mode=$($stats.Payload.mode)") }
        if ([int]$stats.Payload.schema_version -ne 3) { $statsProblems.Add("schema_version=$($stats.Payload.schema_version)") }
    }
    Add-Check 'S01' 'index_stats 字段齐全（含 delta_segments/overlay_entries）且 mode ∈ {writer,reader}' ($statsProblems.Count -eq 0) (($statsProblems -join '; ') + " mode=$($stats.Payload.mode) entries=$($stats.Payload.entries)")

    # ================= 7. read_snippet =================
    $snip = Invoke-Tool -Ctx $mcp -Name 'read_snippet' -Arguments ([ordered]@{ path = $snippetFwd; start_line = 2; end_line = 4 }) -TimeoutMs $CallTimeoutMs
    $snipProblems = [System.Collections.Generic.List[string]]::new()
    if ($snip.IsError -or $null -eq $snip.Payload) {
        $snipProblems.Add('调用失败/空 payload: ' + (Get-Snippet $snip.Raw 300))
    } else {
        $d = $snip.Payload
        if ([int]$d.start_line -ne 2) { $snipProblems.Add("start_line=$($d.start_line)") }
        if ([int]$d.end_line -ne 4) { $snipProblems.Add("end_line=$($d.end_line)") }
        if ([bool]$d.truncated) { $snipProblems.Add('truncated=true') }
        if ([int]$d.schema_version -ne 3) { $snipProblems.Add("schema_version=$($d.schema_version)") }
        $ls = @($d.lines)
        if ($ls.Count -ne 3) { $snipProblems.Add("lines.Count=$($ls.Count)") }
        else {
            for ($i = 0; $i -lt 3; $i++) {
                $wantLine = 2 + $i
                $wantText = "line$wantLine"
                if ([int]$ls[$i][0] -ne $wantLine) { $snipProblems.Add("第 $i 条行号=$($ls[$i][0])") }
                if ([string]$ls[$i][1] -ne $wantText) { $snipProblems.Add("第 $i 条文本=$($ls[$i][1])") }
            }
        }
    }
    Add-Check 'R01' 'read_snippet 显式区间 2-4 返回 [[2,line2],[3,line3],[4,line4]]' ($snipProblems.Count -eq 0) ($snipProblems -join '; ')

    $around = Invoke-Tool -Ctx $mcp -Name 'read_snippet' -Arguments ([ordered]@{ path = $snippetFwd; around_line = 5; context = 1 }) -TimeoutMs $CallTimeoutMs
    $aroundProblems = [System.Collections.Generic.List[string]]::new()
    if ($around.IsError -or $null -eq $around.Payload) {
        $aroundProblems.Add('调用失败/空 payload: ' + (Get-Snippet $around.Raw 300))
    } else {
        $d = $around.Payload
        if ([int]$d.start_line -ne 4) { $aroundProblems.Add("start_line=$($d.start_line)") }
        if ([int]$d.end_line -ne 6) { $aroundProblems.Add("end_line=$($d.end_line)") }
        $ls = @($d.lines)
        if ($ls.Count -ne 3) { $aroundProblems.Add("lines.Count=$($ls.Count)") }
        else {
            for ($i = 0; $i -lt 3; $i++) {
                if ([int]$ls[$i][0] -ne (4 + $i)) { $aroundProblems.Add("行号=$($ls[$i][0])") }
                if ([string]$ls[$i][1] -ne "line$(4 + $i)") { $aroundProblems.Add("文本=$($ls[$i][1])") }
            }
        }
    }
    Add-Check 'R02' 'read_snippet around_line=5 context=1 → 4-6 行' ($aroundProblems.Count -eq 0) ($aroundProblems -join '; ')

    $missingSnip = Invoke-Tool -Ctx $mcp -Name 'read_snippet' -Arguments ([ordered]@{ path = "$fixtureFwd/m3_missing_$stamp.txt" }) -TimeoutMs $CallTimeoutMs
    $missingCode = Get-ErrorCode $missingSnip.Payload
    Add-Check 'R03' 'read_snippet 不存在文件 → E_NOT_FOUND 结构化错误' ($missingSnip.IsError -and $missingCode -eq 'E_NOT_FOUND') ("isError=$($missingSnip.IsError) code=$missingCode raw=" + (Get-Snippet $missingSnip.Raw 400))

    $dirSnip = Invoke-Tool -Ctx $mcp -Name 'read_snippet' -Arguments ([ordered]@{ path = $fixtureFwd }) -TimeoutMs $CallTimeoutMs
    $dirCode = Get-ErrorCode $dirSnip.Payload
    Add-Check 'R04' 'read_snippet 目录 → 结构化错误（E_IS_DIRECTORY）' ($dirSnip.IsError -and $dirCode -eq 'E_IS_DIRECTORY') ("isError=$($dirSnip.IsError) code=$dirCode")

    $binSnip = Invoke-Tool -Ctx $mcp -Name 'read_snippet' -Arguments ([ordered]@{ path = $blobFwd }) -TimeoutMs $CallTimeoutMs
    $binCode = Get-ErrorCode $binSnip.Payload
    Add-Check 'R05' 'read_snippet 含 NUL 二进制 → E_BINARY_FILE' ($binSnip.IsError -and $binCode -eq 'E_BINARY_FILE') ("isError=$($binSnip.IsError) code=$binCode")

    # ================= 8. recent_modified_files =================
    $recent = Invoke-Tool -Ctx $mcp -Name 'recent_modified_files' -Arguments ([ordered]@{ roots = @($recentFwd); since_minutes = 120; max_results = 10; output = 'full'; max_output_chars = 0 }) -TimeoutMs $CallTimeoutMs
    $recentProblems = [System.Collections.Generic.List[string]]::new()
    if ($recent.IsError -or $null -eq $recent.Payload) {
        $recentProblems.Add('调用失败/空 payload: ' + (Get-Snippet $recent.Raw 300))
    } else {
        $d = $recent.Payload
        if ([int]$d.since_minutes -ne 120) { $recentProblems.Add("since_minutes=$($d.since_minutes)") }
        if ([string]$d.rank -ne 'recent') { $recentProblems.Add("rank=$($d.rank)") }
        if ([int]$d.count -ne 2) { $recentProblems.Add("count=$($d.count)（期望 2）") }
        if ([int]$d.matched_total -ne 2) { $recentProblems.Add("matched_total=$($d.matched_total)") }
        $rPaths = @($d.files | ForEach-Object { [string]$_.path })
        if (-not (@($rPaths | Where-Object { $_.EndsWith('recent_fresh_one.txt') }).Count -eq 1)) { $recentProblems.Add('缺少 recent_fresh_one.txt') }
        if (-not (@($rPaths | Where-Object { $_.EndsWith('recent_fresh_two.txt') }).Count -eq 1)) { $recentProblems.Add('缺少 recent_fresh_two.txt') }
        if (@($rPaths | Where-Object { $_.EndsWith('recent_old.txt') }).Count -ne 0) { $recentProblems.Add('旧文件 recent_old.txt 不应出现') }
        if ($rPaths.Count -gt 0 -and -not $rPaths[0].EndsWith('recent_fresh_one.txt')) { $recentProblems.Add("首条不是最新文件（$($rPaths[0])）") }
    }
    Add-Check 'M01' 'recent_modified_files since_minutes=120：只返回 2 个新文件、按 mtime 降序' ($recentProblems.Count -eq 0) (($recentProblems -join '; ') + " paths=" + ((@($recent.Payload.files | ForEach-Object { [string]$_.path })) -join ', '))

    # ================= 9. 结构化错误（非法正则） =================
    $bad = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{ pattern = '('; roots = @($filesFwd) }) -TimeoutMs $CallTimeoutMs
    $badCode = Get-ErrorCode $bad.Payload
    $errObj = $null
    if ($null -ne $bad.Payload -and $null -ne $bad.Payload.error) { $errObj = $bad.Payload.error }
    $errFieldsOk = ($null -ne $errObj) -and (-not [string]::IsNullOrEmpty([string]$errObj.error_code)) -and
        (-not [string]::IsNullOrEmpty([string]$errObj.hint)) -and (-not [string]::IsNullOrEmpty([string]$errObj.message)) -and
        (-not [string]::IsNullOrEmpty([string]$errObj.suggestion)) -and ($null -ne $errObj.PSObject.Properties['retryable'])
    $badOk = $bad.IsError -and ($badCode -eq 'E_BAD_PATTERN') -and $errFieldsOk -and ([int]$bad.Payload.schema_version -eq 3)
    Add-Check 'E01' '非法正则 "(" → E_BAD_PATTERN + isError:true + 错误对象字段齐全' $badOk ("isError=$($bad.IsError) code=$badCode fieldsOk=$errFieldsOk raw=" + (Get-Snippet $bad.Raw 500))

    $pingAfterToolError = Invoke-Mcp -Ctx $mcp -Method 'ping' -Params $null -TimeoutMs $CallTimeoutMs
    $aliveAfterToolError = (-not $mcp.Proc.HasExited) -and ($null -ne $pingAfterToolError.Obj) -and (($pingAfterToolError.Obj.result | ConvertTo-Json -Compress) -eq '{}')
    Add-Check 'E02' '工具错误之后进程不死且 ping 仍应答' $aliveAfterToolError ("exited=$($mcp.Proc.HasExited)")

    $missingArg = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{}) -TimeoutMs $CallTimeoutMs
    $missingArgCode = Get-ErrorCode $missingArg.Payload
    Add-Check 'E03' '缺少必填参数 → E_MISSING_ARGUMENT' ($missingArg.IsError -and $missingArgCode -eq 'E_MISSING_ARGUMENT') ("isError=$($missingArg.IsError) code=$missingArgCode")

    $badCursor = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{ pattern = 'm3_'; roots = @($filesFwd); cursor = '!!!not-a-cursor!!!' }) -TimeoutMs $CallTimeoutMs
    $badCursorCode = Get-ErrorCode $badCursor.Payload
    $cursorRetryable = $false
    if ($null -ne $badCursor.Payload -and $null -ne $badCursor.Payload.error) { $cursorRetryable = [bool]$badCursor.Payload.error.retryable }
    Add-Check 'E04' '伪造 cursor → E_CURSOR_EXPIRED（retryable=true）' ($badCursor.IsError -and $badCursorCode -eq 'E_CURSOR_EXPIRED' -and $cursorRetryable) ("isError=$($badCursor.IsError) code=$badCursorCode retryable=$cursorRetryable")

    $tooSmall = Invoke-Tool -Ctx $mcp -Name 'search_files' -Arguments ([ordered]@{ pattern = 'm3_'; roots = @($filesFwd); max_output_chars = 40 }) -TimeoutMs $CallTimeoutMs
    $tooSmallCode = Get-ErrorCode $tooSmall.Payload
    Add-Check 'E05' 'max_output_chars=40 太小 → E_OUTPUT_TOO_SMALL' ($tooSmall.IsError -and $tooSmallCode -eq 'E_OUTPUT_TOO_SMALL') ("isError=$($tooSmall.IsError) code=$tooSmallCode")

    # ================= 10. CLI =================
    try {
        $drivesOut = & $SeekExe --drives 2>$null
        $drivesExit = $LASTEXITCODE
        $drivesLine = @($drivesOut | Where-Object { "$_".Trim() }) | Select-Object -Last 1
        $drivesPayload = $null
        try { $drivesPayload = $drivesLine | ConvertFrom-Json } catch { }
        $cliDrivesProblems = [System.Collections.Generic.List[string]]::new()
        if ($drivesExit -ne 0) { $cliDrivesProblems.Add("exit=$drivesExit") }
        if ($null -eq $drivesPayload) { $cliDrivesProblems.Add('输出不是 JSON: ' + (Get-Snippet $drivesOut 300)) }
        else {
            $dr = @($drivesPayload.drives)
            if ($dr.Count -lt 1) { $cliDrivesProblems.Add('drives 为空') }
            foreach ($x in $dr) {
                if ([string]$x.root -notmatch '[/\\]$') { $cliDrivesProblems.Add("root 不以分隔符结尾: $($x.root)") }
                if ([string]::IsNullOrEmpty([string]$x.kind)) { $cliDrivesProblems.Add("kind 为空: $($x.root)") }
            }
        }
        Add-Check 'C01' 'CLI seek --drives：exit 0、drives 数组每项有 root/kind' ($cliDrivesProblems.Count -eq 0) ($cliDrivesProblems -join '; ')
    } catch {
        Add-Check 'C01' 'CLI seek --drives：exit 0、drives 数组每项有 root/kind' $false "$_"
    }

    try {
        $statsOut = & $SeekExe --stats --json 2>$null
        $statsExit = $LASTEXITCODE
        $statsLine = @($statsOut | Where-Object { "$_".Trim() }) | Select-Object -Last 1
        $cliStats = $null
        try { $cliStats = $statsLine | ConvertFrom-Json } catch { }
        $cliStatsProblems = [System.Collections.Generic.List[string]]::new()
        if ($statsExit -ne 0) { $cliStatsProblems.Add("exit=$statsExit") }
        if ($null -eq $cliStats) { $cliStatsProblems.Add('输出不是 JSON: ' + (Get-Snippet $statsOut 300)) }
        else {
            $cliFields = @('entries', 'dirs', 'cache_bytes', 'built_unix', 'mode', 'load_ms')
            $cliMissing = @($cliFields | Where-Object { $null -eq $cliStats.PSObject.Properties[$_] })
            if ($cliMissing.Count -gt 0) { $cliStatsProblems.Add('缺字段: ' + ($cliMissing -join ',')) }
            if (-not ([string]$cliStats.mode -in @('writer', 'reader'))) { $cliStatsProblems.Add("mode=$($cliStats.mode)") }
        }
        Add-Check 'C02' 'CLI seek --stats --json：exit 0、字段齐全、mode ∈ {writer,reader}' ($cliStatsProblems.Count -eq 0) ($cliStatsProblems -join '; ')
    } catch {
        Add-Check 'C02' 'CLI seek --stats --json：exit 0、字段齐全、mode ∈ {writer,reader}' $false "$_"
    }
}
catch {
    Add-Check 'HARNESS' '测试脚本自身未抛异常' $false ("$_" + " @ " + $_.ScriptStackTrace)
}
finally {
    # ================= 11. 收尾：退出码 / 只读性 / 清理 =================
    $teardown = Stop-McpServer -Ctx $mcp
    if ($null -eq $teardown) {
        Add-Check 'Z01' 'MCP 子进程在关闭 stdin 后正常退出（exit 0）' $false 'MCP 子进程未启动'
        Add-Check 'Z02' '测试后无残留子进程' $false 'MCP 子进程未启动'
    } else {
        $stderrShort = Get-Snippet $teardown.Stderr 300
        Add-Check 'Z01' 'MCP 子进程在关闭 stdin 后正常退出（exit 0）' ($teardown.Exited -and $teardown.ExitCode -eq 0) ("exited=$($teardown.Exited) exit=$($teardown.ExitCode) stderr=$stderrShort")
        Add-Check 'Z02' '测试后无残留子进程' (-not $teardown.Residual) ("residual=$($teardown.Residual)")
    }

    $cacheAfter = Get-CacheSnapshot -Path $cachePath
    $cacheOk = Test-CacheUnchanged -Before $cacheBefore -After $cacheAfter
    $cacheDetail = "exists=$($cacheAfter.Exists) len=$($cacheAfter.Length) mtime=$($cacheAfter.Mtime) beforeLen=$($cacheBefore.Length) beforeMtime=$($cacheBefore.Mtime)"
    Add-Check 'Z03' '只读性：index-v1.bin size/mtime 测试前后不变' $cacheOk $cacheDetail

    $cleanupOk = $true
    $cleanupDetail = ''
    if ($null -ne $fixture) {
        if ($KeepFixture) {
            $cleanupDetail = "KeepFixture 指定，保留：$fixture"
        } else {
            try { Remove-Item -LiteralPath $fixture -Recurse -Force -ErrorAction Stop } catch { }
            $cleanupOk = -not (Test-Path -LiteralPath $fixture)
            $cleanupDetail = "fixture=$fixture removed=$cleanupOk"
        }
    } else {
        $cleanupDetail = '未创建夹具'
    }
    Add-Check 'Z04' '测试用临时目录清理干净' $cleanupOk $cleanupDetail
}

# ---------------- 结果表格 ----------------
Write-Host ''
$display = @($script:Rows | ForEach-Object {
        $d = $_.Detail
        if ($d.Length -gt 120) { $d = $d.Substring(0, 120) + '...' }
        [pscustomobject]@{ Id = $_.Id; Check = $_.Check; Verdict = $_.Verdict; Detail = $d }
    })
$table = $display | Format-Table -Property Id, Check, Verdict, Detail -AutoSize | Out-String -Width 240
foreach ($line in ($table -split '\r?\n')) { if ($line.Trim()) { Write-Host $line } }

$passCount = @($script:Rows | Where-Object { $_.Verdict -eq 'PASS' }).Count
$failCount = @($script:Rows | Where-Object { $_.Verdict -eq 'FAIL' }).Count
$exitCode = 0
if ($failCount -gt 0) { $exitCode = 1 }
Write-Host ("汇总：PASS {0} / FAIL {1}    退出码 {2}" -f $passCount, $failCount, $exitCode)
exit $exitCode
