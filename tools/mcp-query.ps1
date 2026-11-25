# One-shot MCP query against rust-seek (Windows PowerShell 5.1 compatible).
# Prints the tool payload JSON (pretty) so callers can inspect every field.
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\mcp-query.ps1 -Tool search_files -Json '{"pattern":"^cache$","roots":["F:/"],"max_results":5}'
#   ... -Tool search_text -Json '{"pattern":"fn main","roots":["F:/"],"exts":["rs"],"max_files":3}'
#   ... -Tool list_drives -Json '{}'
param(
    [string]$Exe = "$PSScriptRoot\..\target\release\rust-seek.exe",
    [string]$Tool = 'search_files',
    [string]$Json = '{"pattern":"Cargo.toml","roots":["F:/"],"max_results":5}',
    [int]$TimeoutSec = 180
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

$reqs = @(
    @{ jsonrpc = '2.0'; id = 1; method = 'initialize'; params = @{ protocolVersion = '2025-06-18'; capabilities = @{}; clientInfo = @{ name = 'query'; version = '0' } } },
    @{ jsonrpc = '2.0'; id = 2; method = 'tools/call'; params = @{ name = $Tool; arguments = ($Json | ConvertFrom-Json) } }
)
foreach ($req in $reqs) {
    $p.StandardInput.WriteLine(($req | ConvertTo-Json -Compress -Depth 20))
    $p.StandardInput.Flush()
}
$p.StandardInput.Close()
$readTask = $p.StandardOutput.ReadToEndAsync()
if (-not $readTask.Wait($TimeoutSec * 1000)) {
    Write-Output "FAIL timeout ${TimeoutSec}s"
    try { $p.Kill() } catch {}
    exit 1
}
$stdout = $readTask.Result
try { $p.WaitForExit(5000) | Out-Null } catch {}
$stderr = $p.StandardError.ReadToEnd()

$resp = $null
foreach ($line in ($stdout -split "`r?`n")) {
    if ($line.Trim() -eq '') { continue }
    try { $o = $line | ConvertFrom-Json } catch { continue }
    if ([string]$o.id -eq '2') { $resp = $o }
}
if ($null -eq $resp) { Write-Output 'FAIL no tool response'; if ($stderr) { Write-Output "STDERR: $stderr" }; exit 1 }
if ($null -ne $resp.error) { Write-Output ('FAIL error: ' + ($resp.error | ConvertTo-Json -Compress)); exit 1 }
Write-Output $resp.result.content[0].text
if ($stderr.Trim() -ne '') { Write-Output ('STDERR: ' + $stderr.Trim()) }
exit 0
