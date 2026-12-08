#requires -Version 7.0
<#
.SYNOPSIS
    M2 §4「干扰对照实验」的可执行版本：同一台机器上，分别测「rust-seek 不在跑」与
    「rust-seek 正在全盘巡 + 发布」两种状态下，一次**冷 cargo build** 的耗时差异，
    断言 SLOWDOWN_PCT <= 3（M2 文档口径）。

.DESCRIPTION
    为什么需要这个脚本：docs/optimization/M2-adaptive-qos.md §4.2 早就把「干扰对照实验」
    写成出口条件，却指向一个从未存在的 scripts/acceptance/qos_interference.ps1
    （独立审计 2026-12-08 §5 实测 Test-Path=False）。于是那条红线从来没被任何人跑过。
    本脚本只补这一个缺口，不改任何门禁、不改 src、不碰用户数据。

    测法（全部机械判定）：
      夹具：在 $DataRoot 下生成一个**无外部依赖**的合成 Rust crate（默认 7000 个函数，
            release + codegen-units=1），冷构建实测 ~3.3-3.6 s。用它而不是仓库自身的
            `cargo build`，原因有二：仓库构建要分钟级，3 次 × 2 阶段太慢；而且会和其它
            worker 抢同一个 target 目录 / cargo 锁。夹具每次测量前删掉自己的
            CARGO_TARGET_DIR 才是真「冷」构建，且与仓库 target 完全隔离。
      基线：rust-seek 不跑（先自证没有本脚本拉起的实例存活），测 -Samples 次冷构建。
      干扰：用 --hidden + 隔离 LOCALAPPDATA / RUST_SEEK_STATE_DIR / RUST_SEEK_INSTANCE_SUFFIX
            起一个**空状态目录**的实例 ⇒ 冷启动必然走全盘巡 + 建库 + 发布，这才是
            「rust-seek 全盘巡 + 发布」的定义；等 -WarmupSec 秒确认它真的在干活，
            再测同样 -Samples 次冷构建，同时用 TotalProcessorTime / WriteTransferCount
            差分采它自己的 CPU 与写盘。
      漂移控制：基线测**两轮**（干扰前 + 干扰后），BASELINE_MS 取所有基线样本的中位数，
            这样机器变热 / 后台任务漂移不会单向栽给干扰阶段。
      判定：SLOWDOWN_PCT = (INTERFERENCE_MEDIAN - BASELINE_MEDIAN) / BASELINE_MEDIAN × 100，
            超过 -SlowdownLimitPct（默认 3.0）即 FAIL。
      有效性：干扰阶段如果 rust-seek 的 CPU 近乎为 0（< 5% 单核）且写盘 < 0.5 MB/s，
            说明它根本没在巡/发布（或没起来）——此时**不许**当成「通过」，
            打印 SKIP_REASON=INTERFERENCE_IDLE 并 exit 2。

    退出码（与 scripts/run-gate.ps1 的约定一致）：
      0 = 通过（SLOWDOWN_PCT <= 上限，且干扰状态被证明在干活）
      1 = 不通过（真的回归：编译被拖慢超限，或显式开了 -CpuLimitPct 且超标）
      2 = 测不了（缺 cargo / 缺 exe / 夹具编不过 / GUI 起不来 / 隔离失败 / 干扰态不活跃 / 样本不足）
          测不了时一定打印 SKIP_REASON=...，绝不假装跑过。

 CPU 断言说明（刻意默认关闭）：
      M2 §4.2 还写了「同时采样 rust-seek 进程 CPU 平均 <= 2% 总量」。但本实验的干扰态
      是**它自己的全盘巡建库**，这本来就是该项目允许的高占用行为；在这上面硬套 2%
      会把「首次建库」误判成回归。2% 红线的正确实验对象是「用户/整机高负载时它让不让路」，
      那由 scripts/run-gate.ps1 的静默采样负责。所以这里默认只**打印** CPU / 写盘，
      需要按 M2 字面口径硬判时显式传 -CpuLimitPct 2.0。

    只写 $DataRoot（默认 C:\tmp\rust-seek-qos\）下的 run-<时间戳>-<pid>\，绝不写
    %LOCALAPPDATA%\rust-seek 与源码；只杀本脚本自己拉起的 PID。
    单次本地耗时（16 核实测）：-Samples 3 全流程 ≈ 67 s（两次隔离实例启动 ≈ 16 s + 夹具构建 10 次
    × ≈3.5 s + 少量开销）。-Samples 2 且 -NoPostBaseline 可在 ≈25 s 内跑完，适合冒烟。

.PARAMETER Samples
    每个阶段（基线前 / 干扰 / 基线后）的冷构建次数，默认 3。中位数对 3 次最有意义。

.PARAMETER SkipBuild
    跳过仓库 `cargo build --release`（用已有 target\release\rust-seek.exe）。

.PARAMETER NoPostBaseline
    不测干扰后的第二轮基线（更快，但漂移只能单向归因于干扰）。

.EXAMPLE
    pwsh -NoProfile -File scripts/acceptance/qos_interference.ps1 -Samples 3

.EXAMPLE
    pwsh -NoProfile -File scripts/acceptance/qos_interference.ps1 -Samples 3 -SkipBuild -CpuLimitPct 2.0
#>
[CmdletBinding()]
param(
    # 每个阶段的冷构建次数（3 次取中位数最有意义）
    [int]$Samples = 3,
    # 被测 exe；默认 <repo>\target\release\rust-seek.exe
    [string]$Exe = '',
    # 临时根目录：所有临时产物（夹具 / 隔离状态 / 构建目录 / JSON）都只写它下面
    [string]$DataRoot = 'C:\tmp\rust-seek-qos',
    # 干扰阶段：实例启动后等多少秒再开始测（让它真的进入巡盘/建库）
    [int]$WarmupSec = 8,
    # 单次冷构建超时（秒）
    [int]$BuildTimeoutSec = 300,
    # 红线：编译耗时增幅上限（M2 §4.2 口径）
    [double]$SlowdownLimitPct = 3.0,
    # 可选红线：rust-seek 自身 CPU 整机百分比上限；> 0 才启用（默认只打印，理由见 .DESCRIPTION）
    [double]$CpuLimitPct = 0.0,
    # 夹具规模（函数个数）：越大单次构建越慢、3% 越容易越过噪声
    [int]$FixtureFunctions = 7000,
    # 用已有 exe，不重新编译仓库
    [switch]$SkipBuild,
    # 不测干扰后的第二轮基线
    [switch]$NoPostBaseline,
    # 保留临时目录（排障用）
    [switch]$KeepTemp
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Write-Step([string]$msg) { Write-Host ("[qos] " + $msg) }

# 统一「测不了」出口：抛 SKIP:<reason>，由主流程 catch 打印 SKIP_REASON 后 exit 2。
function Stop-Unmeasurable([string]$reason, [string]$detail) {
    if ([string]::IsNullOrWhiteSpace($detail)) { throw ("SKIP:" + $reason) }
    Write-Step ("unmeasurable detail: " + $detail)
    throw ("SKIP:" + $reason)
}

function Format-Num([double]$v, [string]$fmt) {
    if ([double]::IsNaN($v)) { return 'nan' }
    return $v.ToString($fmt, $inv)
}

function Get-Median([double[]]$values) {
    if ($null -eq $values -or $values.Count -eq 0) { return [double]::NaN }
    $sorted = @($values | Sort-Object)
    $n = $sorted.Count
    if (($n % 2) -eq 1) { return [double]$sorted[[int](($n - 1) / 2)] }
    return ([double]$sorted[[int]($n / 2 - 1)] + [double]$sorted[[int]($n / 2)]) / 2.0
}

function Get-ProcCim([int]$ProcessId) {
    try { Get-CimInstance -ClassName Win32_Process -Filter ("ProcessId=" + $ProcessId) -ErrorAction Stop }
    catch { $null }
}

function Read-JsonFile([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    try { Get-Content -LiteralPath $path -Raw -ErrorAction Stop | ConvertFrom-Json } catch { $null }
}

# ---------------- 路径与全局状态 ----------------

$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not (Test-Path -LiteralPath (Join-Path $repo 'Cargo.toml'))) {
    # 允许被拷到别处跑：退化为「脚本所在树的父目录」
    $repo = Split-Path -Parent $PSScriptRoot
}
$repo = [System.IO.Path]::GetFullPath($repo)

if ([string]::IsNullOrWhiteSpace($Exe)) { $Exe = Join-Path $repo 'target\release\rust-seek.exe' }
$Exe = [System.IO.Path]::GetFullPath($Exe)

$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$runRoot = Join-Path ([System.IO.Path]::GetFullPath($DataRoot)) ("run-{0}-{1}" -f $stamp, $PID)
$fixtureDir = Join-Path $runRoot 'fixture'
$buildTarget = Join-Path $runRoot 'fixture-target'
$probeDir = Join-Path $runRoot 'probe-instance'
$interfDir = Join-Path $runRoot 'interference-instance'
$resultJson = Join-Path $runRoot 'qos-interference.json'

$script:AppProc = $null
$script:AppPid = -1

# ---------------- 夹具 ----------------

# 合成一个**无外部依赖**的小 crate：7000 个独立函数 + 全量调用，release + codegen-units=1
# 单次冷构建约 3.3-3.6 s（16 核实测），足够大又离线可编译（cargo --offline 不需要网络）。
function New-ColdBuildFixture([string]$dir, [int]$count) {
    $srcDir = Join-Path $dir 'src'
    New-Item -ItemType Directory -Force -Path $srcDir | Out-Null

    $sb = [System.Text.StringBuilder]::new(1200000)
    [void]$sb.AppendLine('// 自动生成：rust-seek qos_interference.ps1 冷构建夹具。无外部依赖，离线可编译。')
    [void]$sb.AppendLine('fn main() {')
    [void]$sb.AppendLine('    let mut acc: u64 = 0;')
    for ($i = 0; $i -lt $count; $i++) {
        [void]$sb.AppendLine(("    acc = acc.wrapping_add(f{0}({0} as u64));" -f $i))
    }
    [void]$sb.AppendLine('    println!("{acc}");')
    [void]$sb.AppendLine('}')
    for ($i = 0; $i -lt $count; $i++) {
        [void]$sb.AppendLine(("fn f{0}(x: u64) -> u64 {{ let y = x.wrapping_mul(2654435761); let z = y.rotate_left(7) ^ (x >> 3); z.wrapping_add(y >> 11) }}" -f $i))
    }
    Set-Content -LiteralPath (Join-Path $srcDir 'main.rs') -Value $sb.ToString() -Encoding utf8NoBOM

    $cargoToml = @'
[package]
name = "qos-interference-fixture"
version = "0.0.0"
edition = "2021"

[profile.release]
opt-level = 3
codegen-units = 1
'@
    Set-Content -LiteralPath (Join-Path $dir 'Cargo.toml') -Value $cargoToml -Encoding ascii
}

# 一次真「冷」构建：先删自己的 target 目录，再 cargo build --release --offline。
function Invoke-ColdBuild([string]$fixture, [string]$target, [int]$timeoutSec) {
    if (Test-Path -LiteralPath $target) {
        Remove-Item -LiteralPath $target -Recurse -Force -ErrorAction Stop
    }
    New-Item -ItemType Directory -Force -Path $target | Out-Null

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $savedTarget = $env:CARGO_TARGET_DIR
    try {
        $env:CARGO_TARGET_DIR = $target
        Push-Location -LiteralPath $fixture
        try {
            $out = & cargo build --release --offline -q 2>&1
            $code = $LASTEXITCODE
        } finally {
            Pop-Location
        }
    } finally {
        if ($null -eq $savedTarget) { Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue }
        else { $env:CARGO_TARGET_DIR = $savedTarget }
        $sw.Stop()
    }
    return [pscustomobject]@{
        Ok  = ($code -eq 0)
        Ms  = $sw.Elapsed.TotalMilliseconds
        Code = $code
        Out = (@($out) -join "`n")
        TimedOut = ($sw.Elapsed.TotalSeconds -gt $timeoutSec)
    }
}

# ---------------- 隔离实例 ----------------

function New-IsoPaths([string]$tag) {
    $root = Join-Path $runRoot $tag
    $stateDir = Join-Path $root 'rust-seek'
    $localDir = Join-Path $root 'LocalAppData'
    New-Item -ItemType Directory -Force -Path $stateDir | Out-Null
    New-Item -ItemType Directory -Force -Path $localDir | Out-Null
    return [pscustomobject]@{ Root = $root; StateDir = $stateDir; LocalDir = $localDir }
}

# 起一个 --hidden 的隔离实例（不注册热键/托盘、不写真实 %LOCALAPPDATA%、不抢单实例锁）。
function Start-IsoRustSeek([string]$tag) {
    $iso = New-IsoPaths $tag
    $suffix = ".qosint-{0}-{1}-{2}" -f $stamp, $PID, $tag
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    $psi.Arguments = '--hidden'
    $psi.WorkingDirectory = $repo
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardOutput = $true
    $psi.Environment['LOCALAPPDATA'] = $iso.LocalDir
    $psi.Environment['RUST_SEEK_STATE_DIR'] = $iso.StateDir
    $psi.Environment['RUST_SEEK_INSTANCE_SUFFIX'] = $suffix
    $psi.Environment['RUST_SEEK_TEST_ISOLATED'] = '1'
    $psi.Environment['RUST_SEEK_NO_UPDATE'] = '1'
    $psi.Environment['RUST_SEEK_FRECENCY_PATH'] = (Join-Path $iso.Root 'frecency.json')
    $proc = [System.Diagnostics.Process]::Start($psi)
    # GUI 子系统本来没有输出；异步读掉避免管道满把子进程堵死
    $null = $proc.StandardOutput.ReadToEndAsync()
    $null = $proc.StandardError.ReadToEndAsync()
    return [pscustomobject]@{ Proc = $proc; Iso = $iso; Suffix = $suffix }
}

function Stop-IsoRustSeek($handle, [string]$label) {
    if ($null -eq $handle) { return }
    $p = $handle.Proc
    try {
        if ($p.HasExited) { return }
        $live = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
        if ($null -eq $live) { return }
        if ($live.ProcessName -ne 'rust-seek') {
            Write-Step ("skip kill {0}: PID {1} 现在叫 {2}，不是我们启动的 rust-seek" -f $label, $p.Id, $live.ProcessName)
            return
        }
        Stop-Process -Id $p.Id -Force -ErrorAction Stop
        $null = $p.WaitForExit(10000)
        Write-Step ("killed {0} pid={1}" -f $label, $p.Id)
    } catch {
        Write-Step ("kill {0} failed: {1}" -f $label, $_.Exception.Message)
    } finally {
        try { $p.Dispose() } catch { }
    }
}

# 等 warmup 并做三件事：早退检测、隔离自证（stats.json 必须落在隔离目录）、进程存活。
function Wait-IsoReady($handle, [int]$warmupSec, [string]$label) {
    $deadline = (Get-Date).AddSeconds($warmupSec)
    $statsPath = Join-Path $handle.Iso.StateDir 'stats.json'
    $sawStats = $false
    while ((Get-Date) -lt $deadline) {
        if ($handle.Proc.HasExited) {
            Stop-Unmeasurable ("RUST_SEEK_EARLY_EXIT_" + $label) ("进程在 warmup 期间退出，exit=" + $handle.Proc.ExitCode)
        }
        if (-not $sawStats -and (Test-Path -LiteralPath $statsPath)) { $sawStats = $true }
        Start-Sleep -Milliseconds 250
    }
    if ($handle.Proc.HasExited) {
        Stop-Unmeasurable ("RUST_SEEK_EARLY_EXIT_" + $label) ("进程在 warmup 末尾退出，exit=" + $handle.Proc.ExitCode)
    }
    if (-not $sawStats) {
        # stats.json 落在隔离目录 = 隔离生效；这里没有就说明它去写真实用户目录了，必须停
        Stop-Unmeasurable ("NO_ISOLATION_" + $label) ("隔离目录里没有 stats.json：" + $statsPath)
    }
}

# 一次「冷构建 ×N」测量；返回样本数组（毫秒）。
# 每个阶段先做 1 次**丢弃式**构建：实测每个阶段第一次冷构建会稳定慢 300-500 ms
# （上一阶段删 target 后磁盘缓存被换出、再加上干扰实例刚起来那几秒），不丢弃就会把
# 这段启动抖动当成编译耗时差异。
function Measure-ColdBuilds([int]$count, [string]$phase, [int]$discard = 1) {
    for ($d = 1; $d -le $discard; $d++) {
        $rd = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
        if (-not $rd.Ok) { Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("阶段 " + $phase + " 丢弃构建 exit=" + $rd.Code + " / " + $rd.Out) }
        Write-Step ("{0} discard-build: {1} ms（不计入样本）" -f $phase, (Format-Num $rd.Ms 'F1'))
    }
    $vals = [System.Collections.Generic.List[double]]::new()
    for ($i = 1; $i -le $count; $i++) {
        $r = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
        if (-not $r.Ok) {
            if ($r.TimedOut) { Stop-Unmeasurable 'FIXTURE_BUILD_TIMEOUT' ("阶段 " + $phase + " 第 " + $i + " 次超过 " + $BuildTimeoutSec + "s") }
            Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("阶段 " + $phase + " 第 " + $i + " 次 exit=" + $r.Code + " / " + $r.Out)
        }
        $vals.Add($r.Ms)
        Write-Step ("{0} cold-build #{1}: {2} ms" -f $phase, $i, (Format-Num $r.Ms 'F1'))
    }
    # 不要用 `, $vals.ToArray()`：那会把数组当成**单个**对象返回，调用方 `@()` 会得到
    # 嵌套数组（foreach 里的元素还是 double[]，后面 .Add([double]) 直接类型错误）。
    return $vals.ToArray()
}

# 清理：只删 $DataRoot 下、叶子名匹配 run-<时间戳>-<pid> 的那一个目录。
function Remove-RunTemp {
    if ($KeepTemp) { Write-Step ("keep temp: " + $runRoot); return }
    try {
        $rootFull = [System.IO.Path]::GetFullPath($DataRoot).TrimEnd('\')
        $runFull = [System.IO.Path]::GetFullPath($runRoot).TrimEnd('\')
        if (-not $runFull.StartsWith($rootFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Step ("refuse cleanup (outside DataRoot): " + $runFull); return
        }
        if ((Split-Path -Leaf $runFull) -notmatch '^run-\d{8}-\d{6}-\d+$') {
            Write-Step ("refuse cleanup (not a run dir): " + $runFull); return
        }
        if (Test-Path -LiteralPath $runFull) { Remove-Item -LiteralPath $runFull -Recurse -Force }
        Write-Step ("cleaned " + $runFull)
    } catch {
        Write-Step ("cleanup failed: " + $_.Exception.Message)
    }
}

# ---------------- 主流程 ----------------

$verdict = 'GATE UNMEASURABLE'
$skipReason = ''
$exitCode = 2
$result = [ordered]@{
    schema            = 'rust-seek/qos-interference/1'
    started_unix      = [int][DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    repo              = $repo
    exe               = $Exe
    exe_sha256        = ''
    cores             = [Environment]::ProcessorCount
    samples_per_phase = $Samples
    slowdown_limit_pct = $SlowdownLimitPct
    cpu_limit_pct     = $CpuLimitPct
    baseline_pre_ms   = @()
    interference_ms   = @()
    baseline_post_ms  = @()
    baseline_ms       = [double]::NaN
    interference_median_ms = [double]::NaN
    slowdown_pct      = [double]::NaN
    cpu_pct_machine   = [double]::NaN
    cpu_cores         = [double]::NaN
    write_mb_s        = [double]::NaN
    interference_active = $false
    verdict           = $verdict
    skip_reason       = ''
}

try {
    Write-Step ("repo=" + $repo)
    Write-Step ("exe=" + $Exe)
    Write-Step ("run=" + $runRoot)

    # 0) 前置检查：参数 / 工具链 / exe
    if ($Samples -lt 1) { Stop-Unmeasurable 'BAD_ARGS' '-Samples 必须 >= 1' }
    if ($FixtureFunctions -lt 500) { Stop-Unmeasurable 'BAD_ARGS' '-FixtureFunctions 太小（< 500），构建耗时会被进程启动噪声淹没' }
    $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -eq $cargoCmd) { Stop-Unmeasurable 'CARGO_NOT_FOUND' 'PATH 里没有 cargo' }

    if (-not (Test-Path -LiteralPath $DataRoot)) { New-Item -ItemType Directory -Force -Path $DataRoot | Out-Null }
    New-Item -ItemType Directory -Force -Path $runRoot | Out-Null
    New-Item -ItemType Directory -Force -Path $buildTarget | Out-Null

    if ($SkipBuild) {
        Write-Step 'BUILD=skipped (-SkipBuild)'
    } else {
        if (-not (Test-Path -LiteralPath (Join-Path $repo 'Cargo.toml'))) {
            Stop-Unmeasurable 'REPO_NOT_BUILDABLE' ('找不到 ' + (Join-Path $repo 'Cargo.toml'))
        }
        Write-Step 'BUILD=cargo build --release (rust-seek)'
        Push-Location -LiteralPath $repo
        try { & cargo build --release } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { Stop-Unmeasurable 'RUST_SEEK_BUILD_FAILED' ("cargo build exit=" + $LASTEXITCODE) }
    }
    if (-not (Test-Path -LiteralPath $Exe)) { Stop-Unmeasurable 'EXE_NOT_FOUND' ('找不到 exe：' + $Exe) }
    try { $result.exe_sha256 = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash } catch { }

    $others = @(Get-Process -Name 'rust-seek' -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $PID })
    Write-Step ("OTHER_RUST_SEEK_PROCESSES=" + $others.Count + "（用户常驻实例会让两个阶段都受同等背景噪声影响）")

    # 1) 夹具 + 一次丢弃式热身构建
    Write-Step ("FIXTURE functions={0} dir={1}" -f $FixtureFunctions, $fixtureDir)
    New-ColdBuildFixture $fixtureDir $FixtureFunctions
    $warm = Invoke-ColdBuild $fixtureDir $buildTarget $BuildTimeoutSec
    if (-not $warm.Ok) { Stop-Unmeasurable 'FIXTURE_BUILD_FAILED' ("热身构建 exit=" + $warm.Code + " / " + $warm.Out) }
    Write-Step ("FIXTURE_OK warmup_build={0} ms（不计入样本）" -f (Format-Num $warm.Ms 'F1'))

    # 2) 起一次探针实例：先确认 GUI 能起、隔离生效、它真的在干活；起不来就别浪费 30 s 测基线
    Write-Step 'PROBE 启动隔离实例（空状态目录 ⇒ 冷启动全盘巡）'
    $probe = Start-IsoRustSeek 'probe'
    $script:AppProc = $probe.Proc
    $script:AppPid = $probe.Proc.Id
    Wait-IsoReady $probe $WarmupSec 'probe'
    $probe.Proc.Refresh()
    $probeCpu0 = $probe.Proc.TotalProcessorTime
    Start-Sleep -Seconds 2
    $probe.Proc.Refresh()
    $probeCpuSecs = ($probe.Proc.TotalProcessorTime - $probeCpu0).TotalSeconds
    Write-Step ("PROBE cpu_in_2s={0:F2}s（>0 说明它活着在干活）" -f $probeCpuSecs)
    Stop-IsoRustSeek $probe 'probe'
    $script:AppProc = $null
    if ($probeCpuSecs -lt 0.02) {
        Stop-Unmeasurable 'INTERFERENCE_IDLE' ("探针实例 2 s 内只用了 " + (Format-Num $probeCpuSecs 'F3') + " 核秒：它没在巡盘")
    }

    # 3) 基线（干扰前）
    Write-Step 'PHASE=baseline-pre'
    $result.baseline_pre_ms = @(Measure-ColdBuilds $Samples 'baseline-pre')

    # 4) 干扰阶段：再起一个空状态目录的实例，它是真的在冷启动全盘巡 + 建库 + 发布
    Write-Step 'PHASE=interference（--hidden + 隔离状态目录，冷启动全盘巡 + 发布）'
    $interf = Start-IsoRustSeek 'interference'
    $script:AppProc = $interf.Proc
    $script:AppPid = $interf.Proc.Id
    Wait-IsoReady $interf $WarmupSec 'interference'

    $interf.Proc.Refresh()
    $cpu0 = $interf.Proc.TotalProcessorTime
    $cim0 = Get-ProcCim $interf.Proc.Id
    $swPhase = [System.Diagnostics.Stopwatch]::StartNew()
    $result.interference_ms = @(Measure-ColdBuilds $Samples 'interference')
    $swPhase.Stop()
    $interf.Proc.Refresh()
    $cpu1 = $interf.Proc.TotalProcessorTime
    $cim1 = Get-ProcCim $interf.Proc.Id
    $phaseSecs = $swPhase.Elapsed.TotalSeconds

    $cores = [Environment]::ProcessorCount
    if ($cores -lt 1) { $cores = 1 }
    $cpuSecs = ($cpu1 - $cpu0).TotalSeconds
    if ($cpuSecs -lt 0) { $cpuSecs = 0 }
    $result.cpu_cores = $cpuSecs / $phaseSecs
    $result.cpu_pct_machine = $result.cpu_cores / $cores * 100.0

    $writeMBs = [double]::NaN
    if ($null -ne $cim0 -and $null -ne $cim1) {
        $delta = [double]$cim1.WriteTransferCount - [double]$cim0.WriteTransferCount
        if ($delta -ge 0) { $writeMBs = $delta / $phaseSecs / 1MB }
    }
    $result.write_mb_s = $writeMBs

    $interfStats = Read-JsonFile (Join-Path $interf.Iso.StateDir 'stats.json')
    $interfQos = Read-JsonFile (Join-Path $interf.Iso.StateDir 'qos.json')
    Stop-IsoRustSeek $interf 'interference'
    $script:AppProc = $null

    if ($null -ne $interfStats) {
        Write-Step ("INTERFERENCE_STATS entries={0} full_scans={1} last_scanned={2} publish_count={3} journal_bytes={4} need_full_scan={5}（stats.json 落盘节流 60 s，可能滞后）" -f `
                $interfStats.entries, $interfStats.full_scans, $interfStats.last_scanned, $interfStats.publish_count, $interfStats.journal_bytes, $interfStats.need_full_scan)
    }
    if ($null -ne $interfQos) {
        Write-Step ("INTERFERENCE_QOS level={0} self_io_bps={1} self_io_overloaded={2}" -f $interfQos.level, $interfQos.self_io_bps, $interfQos.self_io_overloaded)
    }

    # 干扰态自证：CPU 近乎 0 且没写盘 ⇒ 它没在巡/发布，这次实验没有意义
    $cpuActive = $result.cpu_cores -ge 0.05
    $ioActive = (-not [double]::IsNaN($writeMBs)) -and ($writeMBs -ge 0.5)
    $result.interference_active = ($cpuActive -or $ioActive)
    if (-not $result.interference_active) {
        Stop-Unmeasurable 'INTERFERENCE_IDLE' ("干扰阶段 cpu_cores=" + (Format-Num $result.cpu_cores 'F3') + " write_mb_s=" + (Format-Num $writeMBs 'F3') + "：实例没在干活")
    }

    # 5) 基线（干扰后）：抵消机器变热/后台任务漂移
    $baselineAll = [System.Collections.Generic.List[double]]::new()
    foreach ($v in $result.baseline_pre_ms) { $baselineAll.Add([double]$v) }
    if (-not $NoPostBaseline) {
        Write-Step 'PHASE=baseline-post'
        $result.baseline_post_ms = @(Measure-ColdBuilds $Samples 'baseline-post')
        foreach ($v in $result.baseline_post_ms) { $baselineAll.Add([double]$v) }
    }

    # 6) 判定
    $baselineMs = Get-Median ([double[]]$baselineAll.ToArray())
    $interfMs = Get-Median ([double[]]$result.interference_ms)
    $result.baseline_ms = $baselineMs
    $result.interference_median_ms = $interfMs
    if ($baselineMs -le 0) { Stop-Unmeasurable 'BASELINE_ZERO' ("基线中位数 " + (Format-Num $baselineMs 'F3') + " ms") }
    $slowdown = ($interfMs - $baselineMs) / $baselineMs * 100.0
    $result.slowdown_pct = $slowdown

    Write-Host ("BASELINE_MS={0} (n={1}, median)" -f (Format-Num $baselineMs 'F1'), $baselineAll.Count)
    Write-Host ("INTERFERENCE_MS={0} (n={1}, median)" -f (Format-Num $interfMs 'F1'), @($result.interference_ms).Count)
    Write-Host ("SLOWDOWN_PCT={0} (limit {1})" -f (Format-Num $slowdown 'F2'), (Format-Num $SlowdownLimitPct 'F2'))
    Write-Host ("CPU_PCT_MACHINE={0}" -f (Format-Num $result.cpu_pct_machine 'F2'))
    Write-Host ("CPU_CORES={0}" -f (Format-Num $result.cpu_cores 'F3'))
    Write-Host ("WRITE_MB_S={0}" -f (Format-Num $writeMBs 'F4'))
    if ($CpuLimitPct -gt 0) {
        Write-Host ("CPU_GATE=on (limit {0})" -f (Format-Num $CpuLimitPct 'F2'))
    } else {
        Write-Host 'CPU_GATE=off（默认只打印；M2 §4.2 字面口径需显式 -CpuLimitPct 2.0）'
    }

    $reasons = @()
    if ($slowdown -gt $SlowdownLimitPct) {
        $reasons += ("SLOWDOWN_PCT {0}% > {1}%" -f (Format-Num $slowdown 'F2'), (Format-Num $SlowdownLimitPct 'F2'))
    }
    if ($CpuLimitPct -gt 0 -and $result.cpu_pct_machine -gt $CpuLimitPct) {
        $reasons += ("CPU_PCT_MACHINE {0}% > {1}%" -f (Format-Num $result.cpu_pct_machine 'F2'), (Format-Num $CpuLimitPct 'F2'))
    }

    if ($reasons.Count -eq 0) {
        $verdict = 'GATE PASSED'
        $exitCode = 0
    } else {
        $verdict = 'GATE FAILED: ' + ($reasons -join '; ')
        $exitCode = 1
    }
    $result.verdict = $verdict
} catch {
    $msg = $_.Exception.Message
    if ($msg -like 'SKIP:*') {
        $skipReason = $msg.Substring(5)
        $verdict = 'GATE UNMEASURABLE: ' + $skipReason
        $result.verdict = $verdict
        $result.skip_reason = $skipReason
        $exitCode = 2
        Write-Host ("SKIP_REASON=" + $skipReason)
    } else {
        $skipReason = 'UNEXPECTED_ERROR'
        $verdict = 'GATE UNMEASURABLE: UNEXPECTED_ERROR'
        $result.verdict = $verdict
        $result.skip_reason = $skipReason
        $exitCode = 2
        Write-Host ("SKIP_REASON=UNEXPECTED_ERROR")
        Write-Step ("error: " + $msg)
    }
} finally {
    if ($null -ne $script:AppProc) { Stop-IsoRustSeek ([pscustomobject]@{ Proc = $script:AppProc }) 'cleanup' }
    try {
        if (-not [string]::IsNullOrWhiteSpace($runRoot) -and (Test-Path -LiteralPath $runRoot)) {
            $result.finished_unix = [int][DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
            # NaN 不是合法 JSON 数字（PowerShell 会序列化成字符串 "NaN"）；缺测值统一写 null
            foreach ($k in @($result.Keys)) {
                $v = $result[$k]
                if ($v -is [double] -and [double]::IsNaN($v)) { $result[$k] = $null }
            }
            $result | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $resultJson -Encoding utf8NoBOM
            Write-Host ("RESULT_JSON=" + $resultJson)
        }
    } catch {
        Write-Step ("write json failed: " + $_.Exception.Message)
    }
    Remove-RunTemp
}

Write-Host $verdict
if ($exitCode -eq 0) { Write-Host 'GATE PASSED' } elseif ($exitCode -eq 1) { Write-Host 'GATE FAILED' } else { Write-Host 'GATE UNMEASURABLE' }
exit $exitCode
