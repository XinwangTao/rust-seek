# MCP stdio smoke test for rust-seek (Windows PowerShell 5.1 compatible).
# Usage:  powershell -NoProfile -ExecutionPolicy Bypass -File tools\mcp-smoke.ps1 [-Exe path] [-Roots 'F:/'] [-Pattern 'Cargo.toml']
# Sends initialize / tools/list / tools/call(search_files), closes stdin, then asserts every response.
param(
    [string]$Exe = "$PSScriptRoot\..\target\release\rust-seek.exe",
    [string]$Roots = 'F:/',
    [string]$Pattern = 'Cargo.toml'
)
$ErrorActionPreference = 'Stop'
if (-not (Test-Path $Exe)) { Write-Output "FAIL exe not found: $Exe"; exit 2 }

$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = (Resolve-Path $Exe).Path
$psi.Arguments = '--mcp'
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.UseShellExecute = $false
$psi.CreateNoWindow = $true
$p = [System.Diagnostics.Process]::Start($psi)
# PowerShell 5.1（.NET Framework）没有 StandardInputEncoding：手动换成 UTF-8 写入器，
# 否则中文/非 ASCII 参数会按控制台代码页写进去，MCP 侧看到非法 UTF-8。
$p.StandardInput = New-Object System.IO.StreamWriter($p.StandardInput.BaseStream, (New-Object System.Text.UTF8Encoding($false)))

$requests = @(
    @{ jsonrpc = '2.0'; id = 1; method = 'initialize'; params = @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'smoke'; version = '0' } } },
    @{ jsonrpc = '2.0'; id = 2; method = 'tools/list'; params = @{} },
    @{ jsonrpc = '2.0'; id = 3; method = 'tools/call'; params = @{ name = 'search_files'; arguments = @{ pattern = $Pattern; regex = $false; roots = @($Roots); budget_ms = 20000; max_results = 5 } } }
)

$sw = [System.Diagnostics.Stopwatch]::StartNew()
foreach ($req in $requests) {
    $p.StandardInput.WriteLine(($req | ConvertTo-Json -Compress -Depth 10))
    $p.StandardInput.Flush()
}
$p.StandardInput.Close()
$readTask = $p.StandardOutput.ReadToEndAsync()
if (-not $readTask.Wait(180000)) {
    Write-Output 'FAIL timeout: mcp server did not exit within 180s'
    try { $p.Kill() } catch {}
    exit 1
}
$stdout = $readTask.Result
$sw.Stop()
try { $p.WaitForExit(10000) | Out-Null } catch {}
$stderr = $p.StandardError.ReadToEnd()

$fail = 0
$byId = @{}
foreach ($line in ($stdout -split "`r?`n")) {
    if ($line.Trim() -eq '') { continue }
    try { $obj = $line | ConvertFrom-Json } catch { Write-Output "FAIL bad json line: $line"; $fail++; continue }
    $byId[[string]$obj.id] = $obj
}
if (-not $byId.ContainsKey('1')) { Write-Output 'FAIL no initialize response'; $fail++ }
else { Write-Output ("OK initialize server={0} version={1}" -f $byId['1'].result.serverInfo.name, $byId['1'].result.serverInfo.version) }

if (-not $byId.ContainsKey('2')) { Write-Output 'FAIL no tools/list response'; $fail++ }
else {
    $names = @($byId['2'].result.tools | ForEach-Object { $_.name })
    Write-Output ("OK tools/list [{0}]" -f ($names -join ', '))
    foreach ($want in @('search_files', 'search_text', 'list_drives')) {
        if ($names -notcontains $want) { Write-Output "FAIL missing tool $want"; $fail++ }
    }
}

if (-not $byId.ContainsKey('3')) { Write-Output 'FAIL no search_files response'; $fail++ }
elseif ($null -ne $byId['3'].error) { Write-Output ("FAIL search_files error: {0}" -f $byId['3'].error.message); $fail++ }
else {
    $payload = $byId['3'].result.content[0].text | ConvertFrom-Json
    $files = @($payload.files)
    if ($files.Count -eq 0) { $files = @($payload.results) }
    Write-Output ("OK search_files elapsed_total={0}ms n={1} source={2} index_complete={3} index_stale={4} index_state={5} timed_out={6} entries={7}" -f `
        $sw.ElapsedMilliseconds, $files.Count, $payload.source, $payload.index_complete, $payload.index_stale, $payload.index_state, $payload.timed_out, $payload.index_entries)
    foreach ($res in @($files | Select-Object -First 3)) { Write-Output ("   -> " + $res.path) }
    if ($files.Count -eq 0) { Write-Output 'FAIL search_files returned zero hits for Cargo.toml (expected matches)'; $fail++ }
}
if ($stderr.Trim() -ne '') { Write-Output ('STDERR: ' + $stderr.Trim()) }
if ($fail -gt 0) { Write-Output "SMOKE FAILED: $fail check(s)"; exit 1 }
Write-Output 'SMOKE PASSED'
exit 0
