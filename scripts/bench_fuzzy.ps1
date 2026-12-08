#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek GUI 模糊匹配基准：一条命令跑 `src/fuzzy.rs` 里的确定性基准，并打印可对照的表格。

.DESCRIPTION
    背景：模糊模式（拼音首字母 / 全拼 / 路径段缩写 / 子序列）在 GUI 上是「每敲一个字符 = 全索引
    逐条 fuzzy_score」，但此前没有任何可复现的测量，既不知道真实手感，也无法判断优化是否有效。
    基准本体是 `src/fuzzy.rs` 的 `#[cfg(test)]` 测试 `fuzzy_bench_gui_scale`：固定种子合成语料
    （不读磁盘）、三种模式（单条 / top-K 选择 / 整集打分+排序取 K）、**只断言相对不变量**
    （绝对时间在 CI 上会 flaky），所以它本身就能进 CI：

        cargo test --release --lib fuzzy -- --nocapture

    本脚本只做三件事：跑它、把 `[fuzzy-bench]` 行解析成表格、把原始输出留档到
    `C:\tmp\rust-seek-fuzzy\`（绝不碰 `%LOCALAPPDATA%\rust-seek` 的用户索引）。

.PARAMETER Compare
    与一份历史留档对比（本脚本之前生成的 `bench-*.txt`），多一列「变化%」。

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1

.EXAMPLE
    pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1 -Compare C:\tmp\rust-seek-fuzzy\bench-20261209-0042.txt
#>
[CmdletBinding()]
param([string]$Compare)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$outDir = 'C:\tmp\rust-seek-fuzzy'
$pattern = '^\[fuzzy-bench\]\s+(?<label>.+?)\s+(?<value>-?\d+(?:\.\d+)?)\s*(?<unit>ns/条|ms/次|x.*)$'

Push-Location $root
try {
    Write-Host "[bench_fuzzy] running: cargo test --release --lib fuzzy -- --nocapture  (cwd=$root)"
    $raw = & cargo test --release --lib fuzzy -- --nocapture 2>&1 | Out-String
    $rc = $LASTEXITCODE
} finally {
    Pop-Location
}
if ($rc -ne 0) {
    Write-Host $raw
    Write-Host "[bench_fuzzy] cargo test 失败（exit $rc）：先看上面的测试输出，基准红就是真红。" -ForegroundColor Red
    exit $rc
}

$header = $null
$rows = @()
foreach ($line in ($raw -split "`r?`n")) {
    if ($line -match '\[fuzzy-bench\]\s+corpus=') { $header = ($line -replace '^\[fuzzy-bench\]\s+', '').Trim() }
    $m = [regex]::Match($line, $pattern)
    if ($m.Success) {
        $rows += [pscustomobject]@{
            Metric = $m.Groups['label'].Value.Trim()
            Value  = [double]($m.Groups['value'].Value)
            Unit   = $m.Groups['unit'].Value.Trim()
        }
    }
}
if ($rows.Count -eq 0) {
    Write-Host $raw
    throw '没有解析到任何 [fuzzy-bench] 行：基准没跑到，或输出格式变了（改 src/fuzzy.rs 的 println 要同步改本脚本的正则）。'
}

$old = @{}
if ($Compare) {
    if (-not (Test-Path -LiteralPath $Compare)) { throw "Compare 文件不存在：$Compare" }
    foreach ($line in (Get-Content -LiteralPath $Compare -Encoding utf8)) {
        $m = [regex]::Match($line, $pattern)
        if ($m.Success) { $old[$m.Groups['label'].Value.Trim()] = [double]($m.Groups['value'].Value) }
    }
}

Write-Host ''
Write-Host 'rust-seek GUI 模糊匹配基准（src/fuzzy.rs::tests::fuzzy_bench_gui_scale）' -ForegroundColor Cyan
if ($header) { Write-Host "  $header" }
Write-Host ''
if ($old.Count -gt 0) {
    '{0,-28} {1,10} {2,10} {3,9}  {4}' -f '指标', '实测', '上次', '变化%', '单位'
    '─' * 72
} else {
    '{0,-28} {1,10}  {2}' -f '指标', '实测', '单位'
    '─' * 54
}
foreach ($r in $rows) {
    if ($old.Count -gt 0) {
        if ($old.ContainsKey($r.Metric) -and $old[$r.Metric] -ne 0) {
            $delta = ($r.Value - $old[$r.Metric]) / $old[$r.Metric] * 100
            '{0,-28} {1,10:F2} {2,10:F2} {3,8:+0.0;-0.0;0.0}%  {4}' -f $r.Metric, $r.Value, $old[$r.Metric], $delta, $r.Unit
        } else {
            '{0,-28} {1,10:F2} {2,10} {3,9}  {4}' -f $r.Metric, $r.Value, '-', '(新增)', $r.Unit
        }
    } else {
        '{0,-28} {1,10:F2}  {2}' -f $r.Metric, $r.Value, $r.Unit
    }
}
Write-Host ''
Write-Host '断言（见 src/fuzzy.rs）：CJK/ASCII 单条 ≤20x、选K/全排序 ≤1.2x、端到端选K ≤全排序 1.2x。' -ForegroundColor DarkGray
Write-Host '绝对时间随机器/负载波动（min-of-5 已削峰），看趋势与比例；基线表见 docs/optimization/M5-fuzzy-bench.md。' -ForegroundColor DarkGray

if (-not (Test-Path -LiteralPath $outDir)) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$archive = Join-Path $outDir "bench-$stamp.txt"
$raw | Set-Content -LiteralPath $archive -Encoding utf8NoBOM
Copy-Item -LiteralPath $archive -Destination (Join-Path $outDir 'latest.txt') -Force
Write-Host ''
Write-Host "[bench_fuzzy] 原始输出留档：$archive" -ForegroundColor DarkGray
Write-Host "[bench_fuzzy] 与上次对比：pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/bench_fuzzy.ps1 -Compare $archive" -ForegroundColor DarkGray
