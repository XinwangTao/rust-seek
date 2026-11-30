#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek 性能门禁：读 bench 产物 JSON，按阈值输出 PASS / FAIL / SKIP 表格。

.DESCRIPTION
    输入（默认 target\acceptance\ 下的基线产物）：
      -Mcp  bench_mcp.ps1 产出的 JSON
      -Cli  bench_cli.ps1 产出的 JSON
    门禁指标（默认值即 M1 出口条件）：
      hot-p95     MCP 命中查询 wall p95             <= 30  ms
      zero-p95    MCP 零命中查询 wall p95           <= 30  ms
      cli-cold    seek.exe 冷启动（json 变体 p50） <= 500 ms
      index-load  首次 search（索引加载代理指标）   <= 50  ms
    任一 FAIL -> exit 1；全部 PASS 或 SKIP -> exit 0。
    指标测不到（文件缺失 / 字段缺失 / 值为空）一律记 SKIP 并写明原因，禁止编数。

.PARAMETER Mcp
    bench_mcp.ps1 输出 JSON 路径。
.PARAMETER Cli
    bench_cli.ps1 输出 JSON 路径。
.PARAMETER LogFile
    可选：同时把表格写入该文本文件（证据留存）。
#>
[CmdletBinding()]
param(
    [string]$Mcp         = 'F:\projects\rust-seek\target\acceptance\baseline-mcp.json',
    [string]$Cli         = 'F:\projects\rust-seek\target\acceptance\baseline-cli.json',
    [double]$HitP95Ms    = 30,
    [double]$ZeroP95Ms   = 30,
    [double]$CliColdMs   = 500,
    [double]$IndexLoadMs = 50,
    [string]$Milestone   = 'M1',
    [string]$LogFile     = '',
    # T1.4 起索引载入有官方字段（index::stats 的 load_ms）。给了 seek.exe 就用它，
    # 否则退回 bench_mcp 的「首次 search」代理口径并显式标注。
    [string]$SeekExe     = '',
    [string]$StatsOut    = ''
)

$ErrorActionPreference = 'Stop'
$script:Log = [System.Collections.Generic.List[string]]::new()

function Write-Log {
    param([string]$Text = '')
    Write-Host $Text
    $script:Log.Add($Text)
}

function Get-Prop {
    param($Obj, [string]$Path)
    $cur = $Obj
    foreach ($seg in $Path.Split('.')) {
        if ($null -eq $cur) { return $null }
        if ($cur -is [System.Collections.IList]) {
            $idx = 0
            if (-not [int]::TryParse($seg, [ref]$idx)) { return $null }
            if ($idx -lt 0 -or $idx -ge $cur.Count) { return $null }
            $cur = $cur[$idx]
        } else {
            $prop = $cur.PSObject.Properties[$seg]
            if ($null -eq $prop) { return $null }
            $cur = $prop.Value
        }
    }
    return $cur
}

function Read-JsonFile {
    param([string]$Path, [string]$Name)
    if (-not (Test-Path -LiteralPath $Path)) {
        return [pscustomobject]@{ ok = $false; obj = $null; reason = "$Name 不存在：$Path" }
    }
    try {
        $obj = Get-Content -LiteralPath $Path -Raw -Encoding utf8 | ConvertFrom-Json
        [pscustomobject]@{ ok = $true; obj = $obj; reason = '' }
    } catch {
        [pscustomobject]@{ ok = $false; obj = $null; reason = "$Name 解析失败：$_" }
    }
}

# ---------------- 读取 ----------------
$mcpFile = Read-JsonFile -Path $Mcp -Name 'MCP 基线 JSON'
$cliFile = Read-JsonFile -Path $Cli -Name 'CLI 基线 JSON'

# 官方 load_ms（T1.4）：有 seek.exe 就跑一次 --stats --json（只读、不建库），
# 拿不到就退回代理口径并在结论里标出来。
$script:Stats = $null
if ($SeekExe -and (Test-Path -LiteralPath $SeekExe)) {
    try {
        $raw = & $SeekExe --stats --json 2>$null | Select-Object -Last 1
        if ($raw) {
            $script:Stats = $raw | ConvertFrom-Json
            if ($StatsOut) {
                Set-Content -LiteralPath $StatsOut -Value $raw -Encoding utf8NoBOM
            }
        }
    } catch {
        $script:Stats = $null
    }
}

Write-Log ("rust-seek 性能门禁（{0}）  时间 {1}" -f $Milestone, (Get-Date).ToString('o'))
Write-Log ("  MCP: {0}" -f $Mcp)
Write-Log ("  CLI: {0}" -f $Cli)
Write-Log ''

$metricDefs = @(
    [ordered]@{
        key       = 'hot-p95'
        label     = 'MCP 命中查询 P95'
        source    = 'mcp'
        path      = 'groups.hit.wall_ms.p95'
        threshold = $HitP95Ms
        unit      = 'ms'
    },
    [ordered]@{
        key       = 'zero-p95'
        label     = 'MCP 零命中查询 P95'
        source    = 'mcp'
        path      = 'groups.zero.wall_ms.p95'
        threshold = $ZeroP95Ms
        unit      = 'ms'
    },
    [ordered]@{
        key       = 'index-load'
        label     = if ($script:Stats) { '索引载入 load_ms（官方字段）' } else { '首次 search（索引加载代理）' }
        source    = if ($script:Stats) { 'stats' } else { 'mcp' }
        path      = if ($script:Stats) { 'load_ms' } else { 'first_search_ms' }
        threshold = $IndexLoadMs
        unit      = 'ms'
    },
    [ordered]@{
        key       = 'cli-cold'
        label     = 'seek.exe 冷启动 p50'
        source    = 'cli'
        path      = 'summary.cli_cold_ms'
        threshold = $CliColdMs
        unit      = 'ms'
    }
)

$rows = @()
foreach ($def in $metricDefs) {
    $value = $null
    $skipReason = ''
    if ($def.source -eq 'stats') {
        if ($null -eq $script:Stats) {
            $skipReason = '未提供 -SeekExe 或 --stats 执行失败'
        } else {
            $value = Get-Prop -Obj $script:Stats -Path $def.path
            if ($null -eq $value) { $skipReason = "字段缺失：$($def.path)" }
        }
    } else {
        $file = if ($def.source -eq 'mcp') { $mcpFile } else { $cliFile }
        if (-not $file.ok) {
            $skipReason = $file.reason
        } else {
            $value = Get-Prop -Obj $file.obj -Path $def.path
            if ($null -eq $value) {
                $skipReason = "字段缺失：$($def.path)"
            }
        }
    }

    if ($skipReason) {
        $verdict = 'SKIP'
        $valueText = '-'
    } else {
        $v = [double]$value
        $verdict = if ($v -le $def.threshold) { 'PASS' } else { 'FAIL' }
        $valueText = ('{0:N2}' -f $v)
    }

    $rows += [pscustomobject]@{
        Metric    = $def.key
        指标      = $def.label
        Value     = $valueText
        Unit      = $def.unit
        Threshold = ('<= {0}' -f $def.threshold)
        Verdict   = $verdict
        Note      = $skipReason
    }
}

$table = $rows | Format-Table -Property Metric, 指标, Value, Unit, Threshold, Verdict, Note -AutoSize | Out-String -Width 220
foreach ($line in ($table -split '\r?\n')) { if ($line.Trim()) { Write-Log $line } }

$fails = @($rows | Where-Object { $_.Verdict -eq 'FAIL' })
$skips = @($rows | Where-Object { $_.Verdict -eq 'SKIP' })
$passes = @($rows | Where-Object { $_.Verdict -eq 'PASS' })
Write-Log ("汇总：PASS {0} / FAIL {1} / SKIP {2}" -f $passes.Count, $fails.Count, $skips.Count)
foreach ($s in $skips) { Write-Log ("  SKIP {0}：{1}" -f $s.Metric, $s.Note) }

# ---------------- 参考信息（不参与判定） ----------------
Write-Log ''
Write-Log '参考信息（不参与门禁判定）：'
$infoRows = [System.Collections.Generic.List[object]]::new()
function Add-Info {
    param([string]$Name, $Value)
    $infoRows.Add([pscustomobject]@{ 项 = $Name; 值 = if ($null -eq $Value -or "$Value" -eq '') { '-' } else { "$Value" } })
}
if ($mcpFile.ok) {
    Add-Info 'MCP exe sha256'         (Get-Prop $mcpFile.obj 'exe.sha256')
    Add-Info 'MCP 采样时间'            (Get-Prop $mcpFile.obj 'timestamp')
    Add-Info 'MCP 命中 internal p50'   (Get-Prop $mcpFile.obj 'groups.hit.internal_elapsed_ms.p50')
    Add-Info 'MCP 命中 internal p95'   (Get-Prop $mcpFile.obj 'groups.hit.internal_elapsed_ms.p95')
    Add-Info 'MCP 零命中 internal p50' (Get-Prop $mcpFile.obj 'groups.zero.internal_elapsed_ms.p50')
    Add-Info 'MCP 零命中 internal p95' (Get-Prop $mcpFile.obj 'groups.zero.internal_elapsed_ms.p95')
    Add-Info 'MCP 命中 source'         ((Get-Prop $mcpFile.obj 'groups.hit.sources') -join ',')
    Add-Info 'MCP 零命中 source'       ((Get-Prop $mcpFile.obj 'groups.zero.sources') -join ',')
    Add-Info 'MCP 命中条数 max'        (Get-Prop $mcpFile.obj 'groups.hit.result_count.max')
    Add-Info 'MCP 零命中条数 max'      (Get-Prop $mcpFile.obj 'groups.zero.result_count.max')
    Add-Info 'MCP 子进程退出码'        (Get-Prop $mcpFile.obj 'process.exit_code')
    Add-Info 'MCP 子进程残留'          (Get-Prop $mcpFile.obj 'process.residual_after')
    Add-Info '索引条目数 item_count'   (Get-Prop $mcpFile.obj 'cache.after.item_count')
    Add-Info '索引目录数 dir_count'    (Get-Prop $mcpFile.obj 'cache.after.dir_count')
    Add-Info '缓存字节'                (Get-Prop $mcpFile.obj 'cache.after.bytes')
    Add-Info '缓存 mtime'              (Get-Prop $mcpFile.obj 'cache.after.mtime')
}
if ($cliFile.ok) {
    Add-Info 'CLI exe sha256'         (Get-Prop $cliFile.obj 'exe.sha256')
    Add-Info 'CLI 采样时间'            (Get-Prop $cliFile.obj 'timestamp')
    Add-Info 'CLI count p50'          (Get-Prop $cliFile.obj 'summary.count_p50')
    Add-Info 'CLI 命中数（json 变体）' (Get-Prop $cliFile.obj 'variants.0.details.0.count')
}
$infoTable = $infoRows | Format-Table -AutoSize | Out-String -Width 220
foreach ($line in ($infoTable -split '\r?\n')) { if ($line.Trim()) { Write-Log $line } }

if ($LogFile) {
    Set-Content -LiteralPath $LogFile -Value ($script:Log -join [Environment]::NewLine) -Encoding utf8NoBOM
    Write-Host ""
    Write-Host "表格已写入 $LogFile"
}

if ($fails.Count -gt 0) { exit 1 }
exit 0
