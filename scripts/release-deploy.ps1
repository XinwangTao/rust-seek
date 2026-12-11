#requires -Version 7.0
<#
.SYNOPSIS
    一条命令完成 rust-seek 发布：构建 → 备份 → 停旧实例 → 换 exe（Move+Copy，失败回滚）
    → 起计划任务 → 验证（含「新映像是否真的在跑」）→ 可选运行时 CPU 复核；
    任何一步失败都输出机器可读结果并给出回滚路径，绝不部署半成品。

.DESCRIPTION
    为什么需要它（2026-12-11 真实事故）：
    部署位跑的是 2026-12-01 构建的 v6.1.0，落后 master 十天，缺少 2026-12-08/09 的
    journal 入口过滤修复，4 小时烧 2,083–2,869 秒 CPU（单线程稳定 0.892 核），
    journal-v1.txt 涨到 2 MB / 17,344 行。那次部署是纯手工做的：
    `cargo build` → 手工 `Copy-Item` → 停进程 → 启计划任务 → 肉眼确认。
    任何一步漏掉就是十天漂移。本脚本把这五步固化成一条命令，并且把两个已知陷阱做成硬检查：
      陷阱 1：运行中的 exe 不能被 Copy-Item 覆盖（The process cannot access the file ...
               being used by another process），但可以 Move-Item 改名。所以替换顺序固定为
               a. Move-Item 部署位 -> rust-seek.exe.old-<yyyyMMdd-HHmmss>
               b. Copy-Item 新 exe -> 部署位
               c. 任一步失败：把 .old-<ts> 改回部署位（回滚），并尝试恢复旧版本服务。
      陷阱 2：verify-deployed-build.ps1 只比 sha256，旧映像继续在跑时它照样报 VERDICT=OK。
               所以本脚本在 verify 之后**额外**要求：存在 StartTime 晚于「替换完成时刻」的
               --hidden 实例；否则判 FAILED（旧映像仍在烧 CPU）。

    流程与步骤（每步固定一行 STEP=<name> RESULT=ok|failed|skipped）：
      build     cargo build --release --locked --bins；非 0 退出立即停，不部署半成品。
      backup    复制部署位 -> <exe>.bak-<旧版本>-<yyyyMMdd-HHmmss>；按 -BackupKeep 清理
                最旧的 .bak-*（只匹配 <exe>.bak-*，删前打印绝对路径并校验父目录 == 部署目录）。
      stop      只杀 ExecutablePath 在本部署目录下、命令行含 --hidden 的实例；
                不碰 --mcp 短命/长命进程，也不碰用户其它进程。等它们真正退出（15 s 超时）。
      swap      Move 部署位 -> .old-<ts>，再 Copy 新 exe -> 部署位，并比对新 exe 的 sha256；
                失败自动回滚（Move .old 回部署位），若已停过进程还会重新拉起旧版本恢复服务。
      restart   Start-ScheduledTask；轮询等待新 --hidden 实例出现且 StartTime > 替换完成时刻
                （默认 30 s 超时，-RestartTimeoutSec 可调）。任务状态卡在 Running 无进程时
                先 Stop-ScheduledTask 再 Start。
      verify    调 scripts\verify-deployed-build.ps1（复用其判定，不重复实现），
                VERDICT=OK 且（未 -SkipRestart 时）进程映像新鲜才算 ok。
      watch     仅 -WatchSec N（N>0）时做：重启后采样 N 秒该实例 CPU，
                打印 CORES=<核数> 与 RUNTIME=HEALTHY|SUSPECT|UNCLEAR
                （<= 0.10 核健康；>= 0.5 核可疑，故障态实测 0.89–0.92 核）。

    退出码（与 scripts\verify-deployed-build.ps1 / run-gate.ps1 的 0/1/2 约定一致）：
      0 = OK（部署完成且验证通过）
      1 = FAILED（任一步失败；已做能做的回滚，并打印 ROLLBACK_ANCHOR 与 NEXT）
      2 = UNKNOWN（没做完或测不了：-WhatIf 干跑、-SkipRestart 未刷新进程映像、verify 报 UNKNOWN）

    -WhatIf 干跑只打印将要执行的命令/将删除的路径，不改任何文件、不杀进程、不启任务；
    唯一会执行的是只读的 verify 脚本（它自己只读，只起一次 --version 短命探测）。
    -SkipRestart 会同时跳过 stop（否则会把用户的常驻实例停掉却不重启）。

    删除安全性（硬约束，本仓库有过「Remove-Item target -Recurse 在错目录执行」的事故，
    见 docs/optimization/FINAL-ACCEPTANCE.md §41.1）：
      · 本脚本只删 <exe>.bak-* 中超出 -BackupKeep 的最旧文件；
      · 每个路径在删除前都经过 Get-SafeDeployChildPath：解析为绝对路径、
        父目录必须逐字符等于部署目录、文件名必须匹配 <exe>.bak-*，任一不满足直接中止；
      · 不删除 .old-*（它是回滚锚点），也不删除部署位本身。

.PARAMETER RepoPath
    源码仓库根（含 .git 与 Cargo.toml）。默认 D:\Project\rust-seek。

.PARAMETER DeployedPath
    部署（正在运行）的 rust-seek.exe 绝对路径。
    默认 C:\Users\Administrator\rust-seek\target\release\rust-seek.exe。

.PARAMETER BuiltExePath
    构建产物路径（swap 的源）。默认 <RepoPath>\target\release\rust-seek.exe。

.PARAMETER TaskName
    启动常驻实例的计划任务名。默认 RustSeek。

.PARAMETER VerifyScriptPath
    只读验证脚本路径。默认 <RepoPath>\scripts\verify-deployed-build.ps1（复用，不重写判定）。

.PARAMETER BackupKeep
    保留多少个 <exe>.bak-* 备份（按 CreationTime 从新到旧）。默认 5。1 表示只留最新一个。

.PARAMETER RestartTimeoutSec
    重启后等待「新 --hidden 实例（StartTime > 替换时刻）」出现的超时秒数。默认 30。

.PARAMETER WatchSec
    重启后采样 CPU 的秒数。默认 0 = 跳过运行时复核；>0 才采样并给 CORES/RUNTIME。

.PARAMETER SkipBuild
    跳过 cargo build，直接用既有构建产物。此时不保证产物与当前 HEAD 一致（会打 NOTE 警告）。

.PARAMETER SkipRestart
    跳过 stop 与 restart（只做 build/backup/swap/verify）。进程仍跑旧映像，
    因此 DEPLOY_VERDICT 固定为 UNKNOWN（退出码 2）——不能声称部署完成。

.PARAMETER WhatIf
    干跑：只打印计划（WHATIF=...）与保留策略将删除的路径，不改文件、不杀进程、不启任务。

.EXAMPLE
    pwsh -NoProfile -File scripts\release-deploy.ps1 -WhatIf
    全流程干跑：看它会构建什么、备份成什么名字、要杀哪些 PID、会删哪些旧备份；不动任何文件。

.EXAMPLE
    pwsh -NoProfile -File scripts\release-deploy.ps1
    正式发布：构建当前 master → 备份 → 停 --hidden 实例 → 换 exe → 起计划任务 → 验证。

.EXAMPLE
    pwsh -NoProfile -File scripts\release-deploy.ps1 -SkipRestart -BackupKeep 20
    只做构建+备份+换 exe（不动用户 GUI/托盘），并把保留份数放宽到 20 以免清理历史备份。

.EXAMPLE
    pwsh -NoProfile -File scripts\release-deploy.ps1 -WatchSec 60
    发布后额外采样 60 秒 CPU，确认不再是 0.89 核空转（RUNTIME=HEALTHY 才算运行态正常）。

.NOTES
    写范围：仅部署目录下的 <exe> 本身、<exe>.bak-*、<exe>.old-*（临时改名锚点）。
    不改 src/、Cargo.*、verify-deployed-build.ps1、docs；不 git commit。
    与 docs/optimization/M6-deployed-staleness.md（事故根因 + 陷阱清单）配套阅读。
    回滚路径：swap 失败 → 自动把 .old-<ts> Move 回部署位并重启旧版本；
    重启后验证失败 → 输出 ROLLBACK_ANCHOR=<.old 路径>，按 NEXT 的三条命令手工回滚。
#>
[CmdletBinding()]
param(
    # 源码仓库根
    [string]$RepoPath = 'D:\Project\rust-seek',
    # 部署（正在运行）的 exe
    [string]$DeployedPath = 'C:\Users\Administrator\rust-seek\target\release\rust-seek.exe',
    # 构建产物（swap 源）
    [string]$BuiltExePath = '',
    # 计划任务名
    [string]$TaskName = 'RustSeek',
    # 只读验证脚本
    [string]$VerifyScriptPath = '',
    # 保留几个 .bak-* 备份
    [ValidateRange(1, [int]::MaxValue)][int]$BackupKeep = 5,
    # 重启等待超时（秒）
    [ValidateRange(1, 600)][int]$RestartTimeoutSec = 60,
    # 运行时 CPU 采样秒数（0 = 跳过）
    [ValidateRange(0, 3600)][int]$WatchSec = 0,
    # 跳过构建
    [switch]$SkipBuild,
    # 跳过 stop+restart
    [switch]$SkipRestart,
    # 干跑
    [switch]$WhatIf
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$LASTEXITCODE = 0

# ---------- 派生路径 ----------
$exeName = Split-Path -Leaf $DeployedPath
$deployDir = Split-Path -Parent $DeployedPath
if ([string]::IsNullOrWhiteSpace($exeName) -or [string]::IsNullOrWhiteSpace($deployDir)) {
    Write-Host 'PREFLIGHT=failed'
    Write-Host ("REASON=BAD_DEPLOYED_PATH: '{0}'" -f $DeployedPath)
    Write-Host 'DEPLOY_VERDICT=FAILED'
    exit 1
}
$deployDir = [System.IO.Path]::GetFullPath($deployDir)
$DeployedPath = [System.IO.Path]::GetFullPath($DeployedPath)
if ([string]::IsNullOrWhiteSpace($BuiltExePath)) { $BuiltExePath = Join-Path $RepoPath 'target\release\rust-seek.exe' }
$BuiltExePath = [System.IO.Path]::GetFullPath($BuiltExePath)
if ([string]::IsNullOrWhiteSpace($VerifyScriptPath)) { $VerifyScriptPath = Join-Path $RepoPath 'scripts\verify-deployed-build.ps1' }
$VerifyScriptPath = [System.IO.Path]::GetFullPath($VerifyScriptPath)

$deployedNamePattern = '^' + [regex]::Escape($exeName) + '$'
$backupNamePattern = '^' + [regex]::Escape($exeName) + '\.bak-.+$'
$oldNamePattern = '^' + [regex]::Escape($exeName) + '\.old-.+$'

$mode = if ($WhatIf) { 'dry-run' } else { 'deploy' }
$steps = [ordered]@{}
$failures = [System.Collections.Generic.List[string]]::new()
$notes = [System.Collections.Generic.List[string]]::new()

# 汇总用状态（Quit-Deploy 读取；StrictMode 下必须先初始化）
$repoHead = $null
$repoDirty = $null
$deployedShaBefore = $null
$deployedVersionBefore = 'unknown'
$builtSha = $null
$deployedShaAfter = $null
$backupPath = $null
$oldPath = $null
$swapCompletedAt = $null
$verifyVerdict = $null
$processFresh = $null
$stoppedPids = @()
$lastError = $null

# ---------- 辅助函数 ----------
function Write-Field {
    param([string]$Name, [AllowNull()][object]$Value)
    $text = if ($null -eq $Value) { '<null>' } elseif ($Value -is [string] -and [string]::IsNullOrWhiteSpace($Value)) { '<empty>' } else { [string]$Value }
    Write-Host ('{0,-28} {1}' -f $Name, $text)
}

function Write-StepResult {
    param([string]$Name, [string]$Result)
    $script:steps[$Name] = $Result
    Write-Host ('STEP={0} RESULT={1}' -f $Name, $Result)
}

function Write-Fail {
    param([string]$Code)
    $script:failures.Add($Code)
    Write-Host ('FAIL={0}' -f $Code)
}

# 删除/改名前的强制护栏：绝对路径 + 父目录必须是部署目录 + 文件名必须匹配预期模式
function Get-SafeDeployChildPath {
    param([string]$CandidatePath, [string]$NamePattern)
    $full = [System.IO.Path]::GetFullPath($CandidatePath)
    $parent = [System.IO.Path]::GetFullPath([System.IO.Path]::GetDirectoryName($full))
    $expected = [System.IO.Path]::GetFullPath($script:deployDir)
    $cmp = [System.StringComparison]::OrdinalIgnoreCase
    if (-not [string]::Equals($parent.TrimEnd([char[]]@('\', '/')), $expected.TrimEnd([char[]]@('\', '/')), $cmp)) {
        throw ("SAFETY_PARENT_MISMATCH: 目标 '{0}' 的父目录 '{1}' 不是部署目录 '{2}'" -f $full, $parent, $expected)
    }
    $leaf = [System.IO.Path]::GetFileName($full)
    if ($leaf -notmatch $NamePattern) {
        throw ("SAFETY_NAME_MISMATCH: '{0}' 不匹配 {1}" -f $leaf, $NamePattern)
    }
    return $full
}

# 只列出：可执行路径 == 部署位、且命令行含 --hidden 的实例（不碰 --mcp / 其它进程）
function Get-HiddenInstances {
    param([string]$ExeName, [string]$ExpectedExeFull)
    # 性能：**优先用 Get-Process，不用 Get-CimInstance**。
    # 2026-12-11 实测：本机 Win32_Process CIM 查询单次可达数十秒（WMI 争用），
    # 30 s 的轮询窗口里只跑到 1–2 次，把「其实已重启成功」误判成 RESTART_TIMEOUT。
    # Get-Process 走进程快照，毫秒级；PowerShell 7 的 Process 对象自带 Path / CommandLine。
    $procs = @()
    try {
        $procs = @(Get-Process -Name ([System.IO.Path]::GetFileNameWithoutExtension($ExeName)) -ErrorAction Stop)
    }
    catch {
        return @()
    }
    $result = foreach ($p in $procs) {
        $path = $null
        try { $path = [string]$p.Path } catch { $path = $null }
        if ([string]::IsNullOrWhiteSpace($path)) {
            # Path 拿不到（权限/竞态）才退回 CIM，且只查这一个 PID
            try { $path = [string](Get-CimInstance -ClassName Win32_Process -Filter ('ProcessId={0}' -f $p.Id) -ErrorAction Stop).ExecutablePath } catch { $path = $null }
        }
        if ([string]::IsNullOrWhiteSpace($path)) { continue }
        $full = $path
        try { $full = [System.IO.Path]::GetFullPath($path) } catch { }
        if (-not [string]::Equals($full.TrimEnd([char[]]@('\', '/')), $ExpectedExeFull.TrimEnd([char[]]@('\', '/')), [System.StringComparison]::OrdinalIgnoreCase)) { continue }
        $cmd = ''
        try { $cmd = [string]$p.CommandLine } catch { $cmd = '' }
        if ([string]::IsNullOrWhiteSpace($cmd)) {
            try { $cmd = [string](Get-CimInstance -ClassName Win32_Process -Filter ('ProcessId={0}' -f $p.Id) -ErrorAction Stop).CommandLine } catch { $cmd = '' }
        }
        if ($cmd -notmatch '(?i)(^|\s)--hidden(\s|$)') { continue }
        $start = [datetime]::MinValue
        try { $start = [datetime]$p.StartTime } catch { $start = [datetime]::MinValue }
        [pscustomobject]@{
            Id             = [int]$p.Id
            ExecutablePath = $full
            CommandLine    = $cmd
            StartTime      = $start
        }
    }
    return @($result)
}

# 备份保留策略：只处理 <exe>.bak-*，按 CreationTime（不是 mtime！Copy-Item 会带源 mtime）从新到旧。
function Invoke-BackupRetention {
    param([int]$Keep, [switch]$DryRun, [string]$ExeName)
    $pattern = '^' + [regex]::Escape($ExeName) + '\.bak-.+$'
    $candidates = @(Get-ChildItem -LiteralPath $script:deployDir -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match $pattern })
    $ordered = @($candidates | Sort-Object -Property CreationTime, LastWriteTime)
    $excess = $ordered.Count - $Keep
    if ($excess -le 0) {
        Write-Host ("BACKUP_RETENTION=keep-all existing={0} keep={1}" -f $ordered.Count, $Keep)
        return
    }
    Write-Host ("BACKUP_RETENTION=prune existing={0} keep={1} remove={2}" -f $ordered.Count, $Keep, $excess)
    for ($i = 0; $i -lt $excess; $i++) {
        $candidate = $ordered[$i]
        # 先过安全护栏（父目录 == 部署目录 + 名字匹配），再打印绝对路径，最后才删
        $safe = Get-SafeDeployChildPath -CandidatePath $candidate.FullName -NamePattern $pattern
        if ($DryRun) {
            Write-Host ("WOULD_DELETE={0} (parent-is-deploy-dir verified)" -f $safe)
            continue
        }
        Write-Host ("DELETE={0} (parent-is-deploy-dir verified)" -f $safe)
        Remove-Item -LiteralPath $safe -Force -ErrorAction Stop
    }
}

# 统一收尾：补齐未跑到的 STEP 行、打印汇总、给回滚提示、按约定退出码退出
function Quit-Deploy {
    param([ValidateSet('OK', 'FAILED', 'UNKNOWN')][string]$Verdict, [string]$Reason)
    foreach ($name in @('build', 'backup', 'stop', 'swap', 'restart', 'verify', 'watch')) {
        if (-not $script:steps.Contains($name)) {
            Write-Host ("STEP={0} RESULT=skipped" -f $name)
            $script:steps[$name] = 'skipped'
        }
    }
    Write-Host '--- 汇总 ---'
    Write-Field 'DEPLOYED_PATH' $script:DeployedPath
    Write-Field 'REPO_HEAD' $script:repoHead
    Write-Field 'DEPLOYED_SHA_BEFORE' $script:deployedShaBefore
    Write-Field 'BUILT_EXE_SHA' $script:builtSha
    Write-Field 'DEPLOYED_SHA_AFTER' $script:deployedShaAfter
    Write-Field 'SWAP_COMPLETED_AT' $(if ($null -ne $script:swapCompletedAt) { $script:swapCompletedAt.ToString('o') } else { $null })
    Write-Field 'ROTATED_BACKUP' $script:backupPath
    Write-Field 'ROLLBACK_ANCHOR' $script:oldPath
    Write-Field 'VERIFY_VERDICT' $script:verifyVerdict
    Write-Field 'RUNNING_PROCESS_FRESH' $(if ($null -eq $script:processFresh) { '<skipped>' } else { [string]$script:processFresh })
    foreach ($n in $script:notes) { Write-Host ("NOTE={0}" -f $n) }
    Write-Field 'REASON' $Reason
    Write-Host ("DEPLOY_VERDICT={0}" -f $Verdict)
    if ($Verdict -ne 'OK') {
        $anchor = $script:oldPath
        if (-not [string]::IsNullOrWhiteSpace($anchor) -and (Test-Path -LiteralPath $anchor -PathType Leaf)) {
            Write-Host ("NEXT=回滚三步: 1) Stop-Process 新实例 2) Move-Item '{0}' -> '{1}' 3) Start-ScheduledTask -TaskName {2}" -f $anchor, $script:DeployedPath, $script:TaskName)
            Write-Host ("NEXT=或直接从 ROTATED_BACKUP 恢复（.bak 是本次替换前的旧版本副本）")
        }
        else {
            Write-Host 'NEXT=按上面 FAIL= / STEP= 行定位；-SkipRestart 时进程仍跑旧映像属预期，去掉该开关重跑即完成部署'
        }
    }
    switch ($Verdict) {
        'OK' { exit 0 }
        'FAILED' { exit 1 }
        default { exit 2 }
    }
}

# =====================================================================
# PREFLIGHT：只读检查，任何一条不满足就 FAILED 退出，绝不进入构建/替换
# =====================================================================
Write-Host '=== rust-seek 一键发布（构建 → 备份 → 停旧 → 换 exe → 重启 → 验证）==='
Write-Field 'MODE' $mode
Write-Field 'REPO_PATH' $RepoPath
Write-Field 'DEPLOYED_PATH' $DeployedPath
Write-Field 'DEPLOY_DIR' $deployDir
Write-Field 'BUILT_EXE_PATH' $BuiltExePath
Write-Field 'VERIFY_SCRIPT' $VerifyScriptPath
Write-Field 'TASK_NAME' $TaskName
Write-Field 'BACKUP_KEEP' $BackupKeep
Write-Field 'RESTART_TIMEOUT_SEC' $RestartTimeoutSec
Write-Field 'SKIP_BUILD' ([bool]$SkipBuild)
Write-Field 'SKIP_RESTART' ([bool]$SkipRestart)
Write-Field 'WATCH_SEC' $WatchSec
Write-Field 'WHATIF' ([bool]$WhatIf)

# 仓库 HEAD（只读，记录「这次部署的是哪一版源码」）
try {
    $gitCmd = Get-Command git -ErrorAction SilentlyContinue
    if ($null -ne $gitCmd) {
        $headOut = @(& $gitCmd.Source -C $RepoPath rev-parse --short HEAD 2>$null)
        if ($LASTEXITCODE -eq 0 -and $headOut.Count -gt 0) { $repoHead = ([string]$headOut[0]).Trim() } else { $repoHead = $null }
        $dirtyOut = @(& $gitCmd.Source -C $RepoPath status --porcelain 2>$null)
        if ($LASTEXITCODE -eq 0) { $repoDirty = $dirtyOut.Count } else { $repoDirty = $null }
    }
}
catch {
    $repoHead = $null
    $repoDirty = $null
}
Write-Field 'REPO_HEAD' $repoHead
Write-Field 'REPO_DIRTY_FILES' $repoDirty
if ($null -ne $repoDirty -and $repoDirty -gt 0) { $notes.Add('REPO_DIRTY_BUILD_WILL_INCLUDE_UNCOMMITTED_CHANGES') }

# 部署位现状（只读）
$deployedItem = if (Test-Path -LiteralPath $DeployedPath -PathType Leaf) { Get-Item -LiteralPath $DeployedPath } else { $null }
Write-Field 'DEPLOYED_EXISTS' ($null -ne $deployedItem)
if ($null -ne $deployedItem) {
    $deployedShaBefore = (Get-FileHash -LiteralPath $DeployedPath -Algorithm SHA256).Hash
    Write-Field 'DEPLOYED_SHA_BEFORE' $deployedShaBefore
    Write-Field 'DEPLOYED_SIZE_BEFORE' $deployedItem.Length
    Write-Field 'DEPLOYED_MTIME_BEFORE' ([datetimeoffset]$deployedItem.LastWriteTime).ToString('o')
    Write-Field 'DEPLOYED_CTIME_BEFORE' ([datetimeoffset]$deployedItem.CreationTime).ToString('o')
    try {
        $fv = [string]$deployedItem.VersionInfo.FileVersion
        if (-not [string]::IsNullOrWhiteSpace($fv)) { $deployedVersionBefore = $fv }
    }
    catch { $deployedVersionBefore = 'unknown' }
}
Write-Field 'DEPLOYED_VERSION_BEFORE' $deployedVersionBefore

$expectedExeFull = [System.IO.Path]::GetFullPath($DeployedPath)
$preHidden = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull)
Write-Field 'HIDDEN_INSTANCES_BEFORE' (@($preHidden | ForEach-Object { 'PID={0} START={1}' -f $_.Id, $_.StartTime.ToString('o') }) -join '; ')
if ($preHidden.Count -eq 0) { $notes.Add('NO_RUNNING_HIDDEN_INSTANCE_BEFORE_DEPLOY') }

# 前置条件
$preflightProblems = [System.Collections.Generic.List[string]]::new()
if (-not (Test-Path -LiteralPath $RepoPath -PathType Container)) { $preflightProblems.Add('REPO_PATH_MISSING') }
if (-not (Test-Path -LiteralPath $deployDir -PathType Container)) { $preflightProblems.Add('DEPLOY_DIR_MISSING') }
if (-not (Test-Path -LiteralPath $VerifyScriptPath -PathType Leaf)) { $preflightProblems.Add('VERIFY_SCRIPT_MISSING') }
if ($SkipBuild -and -not (Test-Path -LiteralPath $BuiltExePath -PathType Leaf)) { $preflightProblems.Add('BUILT_EXE_MISSING_WITH_SKIP_BUILD') }
if (-not $SkipRestart) {
    $preTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($null -eq $preTask) { $preflightProblems.Add(('SCHEDULED_TASK_MISSING: {0}' -f $TaskName)) }
    else { Write-Field 'SCHEDULED_TASK_STATE_BEFORE' ([string]$preTask.State) }
}
if ($preflightProblems.Count -gt 0) {
    Write-Host 'PREFLIGHT=failed'
    Write-Field 'REASON' ($preflightProblems -join ',')
    Quit-Deploy -Verdict 'FAILED' -Reason ($preflightProblems -join ',')
}
Write-Host 'PREFLIGHT=ok'

# =====================================================================
# STEP build
# =====================================================================
if ($SkipBuild) {
    Write-StepResult 'build' 'skipped'
    Write-Host 'BUILD_NOTE=-SkipBuild：直接使用既有构建产物，不保证它与当前 HEAD 一致'
    $notes.Add('BUILD_SKIPPED_ARTIFACT_MAY_NOT_MATCH_HEAD')
}
elseif ($WhatIf) {
    Write-Host ('WHATIF=cargo build --release --locked --bins (workdir={0})' -f $RepoPath)
    Write-StepResult 'build' 'skipped'
}
else {
    $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -eq $cargoCmd) {
        Write-Fail 'CARGO_NOT_FOUND'
        Write-StepResult 'build' 'failed'
        Quit-Deploy -Verdict 'FAILED' -Reason 'CARGO_NOT_FOUND'
    }
    Write-Host ('RUN=cargo build --release --locked --bins (workdir={0})' -f $RepoPath)
    $buildExit = -1
    Push-Location -LiteralPath $RepoPath
    try { & $cargoCmd.Source build --release --locked --bins; $buildExit = $LASTEXITCODE }
    catch { $buildExit = -1; Write-Host ("BUILD_ERROR=" + $_.Exception.Message) }
    finally { Pop-Location }
    if ($buildExit -ne 0) {
        Write-Fail ('BUILD_FAILED: exit={0}（不部署半成品）' -f $buildExit)
        Write-StepResult 'build' 'failed'
        Quit-Deploy -Verdict 'FAILED' -Reason ('BUILD_FAILED_EXIT_{0}' -f $buildExit)
    }
    Write-StepResult 'build' 'ok'
}

# 构建产物检查（swap 的源必须存在，且记下它的 sha 供替换后核对）
$builtItem = if (Test-Path -LiteralPath $BuiltExePath -PathType Leaf) { Get-Item -LiteralPath $BuiltExePath } else { $null }
if ($null -ne $builtItem) {
    $builtSha = (Get-FileHash -LiteralPath $BuiltExePath -Algorithm SHA256).Hash
    Write-Field 'BUILT_EXE_SHA' $builtSha
    Write-Field 'BUILT_EXE_SIZE' $builtItem.Length
    Write-Field 'BUILT_EXE_MTIME' ([datetimeoffset]$builtItem.LastWriteTime).ToString('o')
}
elseif ($WhatIf) {
    Write-Host ('WHATIF_NOTE=构建产物尚不存在（构建后会生成）：{0}' -f $BuiltExePath)
    $notes.Add('WHATIF_BUILD_ARTIFACT_MISSING_NOW')
}
else {
    Write-Fail ('BUILT_EXE_MISSING: {0}' -f $BuiltExePath)
    Write-StepResult 'build' 'failed'
    Quit-Deploy -Verdict 'FAILED' -Reason 'BUILT_EXE_MISSING_AFTER_BUILD'
}

# =====================================================================
# STEP backup（部署位存在才需要备份；首次部署跳过）
# =====================================================================
if ($null -eq $deployedItem) {
    Write-StepResult 'backup' 'skipped'
    $notes.Add('FIRST_DEPLOY_NO_EXISTING_EXE_TO_BACKUP')
}
elseif ($WhatIf) {
    $planSafeVersion = ($deployedVersionBefore -replace '[^A-Za-z0-9.\-_]', '-')
    if ([string]::IsNullOrWhiteSpace($planSafeVersion)) { $planSafeVersion = 'unknown' }
    $planBackup = Join-Path $deployDir ('{0}.bak-{1}-{2}' -f $exeName, $planSafeVersion, (Get-Date -Format 'yyyyMMdd-HHmmss'))
    Write-Host ('WHATIF=Copy-Item {0} -> {1}' -f $DeployedPath, $planBackup)
    Write-Host ('WHATIF=备份保留策略：BackupKeep={0}（新增备份会自动成为最新一份，故按现有 {0}-1 份规划）' -f $BackupKeep)
    Invoke-BackupRetention -Keep ($BackupKeep - 1) -DryRun -ExeName $exeName
    Write-StepResult 'backup' 'skipped'
}
else {
    try {
        $safeVersion = ($deployedVersionBefore -replace '[^A-Za-z0-9.\-_]', '-')
        if ([string]::IsNullOrWhiteSpace($safeVersion)) { $safeVersion = 'unknown' }
        $backupPath = Join-Path $deployDir ('{0}.bak-{1}-{2}' -f $exeName, $safeVersion, (Get-Date -Format 'yyyyMMdd-HHmmss'))
        $backupPath = Get-SafeDeployChildPath -CandidatePath $backupPath -NamePattern $backupNamePattern
        Copy-Item -LiteralPath $DeployedPath -Destination $backupPath -ErrorAction Stop
        Write-Field 'ROTATED_BACKUP' $backupPath
        Write-StepResult 'backup' 'ok'
        Invoke-BackupRetention -Keep $BackupKeep -ExeName $exeName
    }
    catch {
        Write-Fail ('BACKUP_FAILED: ' + $_.Exception.Message)
        Write-StepResult 'backup' 'failed'
        Quit-Deploy -Verdict 'FAILED' -Reason ('BACKUP_FAILED: ' + $_.Exception.Message)
    }
}

# =====================================================================
# STEP stop（-SkipRestart 时必须一起跳过，否则会停掉用户的常驻实例却不重启）
# =====================================================================
if ($SkipRestart) {
    Write-StepResult 'stop' 'skipped'
    $notes.Add('SKIP_RESTART_IMPLIES_SKIP_STOP')
}
elseif ($WhatIf) {
    $planInstances = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull)
    if ($planInstances.Count -eq 0) {
        Write-Host 'WHATIF_NOTE=当前没有 --hidden 实例可停（任务可能未在跑）'
    }
    else {
        foreach ($i in $planInstances) {
            Write-Host ('WHATIF=Stop-Process -Id {0} -Force  (--hidden, exe 在部署目录, START={1})' -f $i.Id, $i.StartTime.ToString('o'))
        }
    }
    Write-StepResult 'stop' 'skipped'
}
else {
    try {
        $toStop = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull)
        if ($toStop.Count -eq 0) {
            Write-Host 'STOP_NOTE=没有正在跑的 --hidden 实例（任务可能未启动），继续'
            Write-StepResult 'stop' 'ok'
        }
        else {
            foreach ($i in $toStop) {
                Write-Host ('STOP_PROCESS PID={0} START={1} CMD={2}' -f $i.Id, $i.StartTime.ToString('o'), $i.CommandLine)
                Stop-Process -Id $i.Id -Force -ErrorAction Stop
                $script:stoppedPids += $i.Id
            }
            $deadline = [datetime]::Now.AddSeconds(15)
            $remaining = @($toStop)
            while ([datetime]::Now -lt $deadline) {
                $remaining = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull)
                if ($remaining.Count -eq 0) { break }
                Start-Sleep -Milliseconds 200
            }
            if ($remaining.Count -gt 0) {
                Write-Fail ('STOP_TIMEOUT: 仍有 {0} 个 --hidden 实例（PID={1}）' -f $remaining.Count, (@($remaining | ForEach-Object { $_.Id }) -join ','))
                Write-StepResult 'stop' 'failed'
                Quit-Deploy -Verdict 'FAILED' -Reason 'STOP_TIMEOUT'
            }
            Write-Field 'STOPPED_PIDS' ($script:stoppedPids -join ',')
            Write-StepResult 'stop' 'ok'
        }
    }
    catch {
        Write-Fail ('STOP_FAILED: ' + $_.Exception.Message)
        Write-StepResult 'stop' 'failed'
        Quit-Deploy -Verdict 'FAILED' -Reason ('STOP_FAILED: ' + $_.Exception.Message)
    }
}

# =====================================================================
# STEP swap（核心：先 Move 再 Copy；Copy 失败把 .old 改回部署位）
# =====================================================================
if ($WhatIf) {
    if ($null -ne $deployedItem) {
        $planOld = Join-Path $deployDir ('{0}.old-{1}' -f $exeName, (Get-Date -Format 'yyyyMMdd-HHmmss'))
        Write-Host ('WHATIF=Move-Item {0} -> {1}' -f $DeployedPath, $planOld)
    }
    Write-Host ('WHATIF=Copy-Item {0} -> {1} -Force' -f $BuiltExePath, $DeployedPath)
    Write-StepResult 'swap' 'skipped'
}
else {
    $rollback = 'not-needed'
    try {
        # a. 运行中的 exe 不能覆盖，但可以改名：先 Move 走
        if ($null -ne $deployedItem) {
            $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
            $planOld = Join-Path $deployDir ('{0}.old-{1}' -f $exeName, $stamp)
            if (Test-Path -LiteralPath $planOld) {
                $planOld = Join-Path $deployDir ('{0}.old-{1}-{2}' -f $exeName, $stamp, [guid]::NewGuid().ToString('N').Substring(0, 6))
            }
            $oldPath = Get-SafeDeployChildPath -CandidatePath $planOld -NamePattern $oldNamePattern
            Move-Item -LiteralPath $DeployedPath -Destination $oldPath -ErrorAction Stop
            Write-Field 'SWAP_MOVED_TO' $oldPath
        }
        # b. 新 exe 落位
        $safeDeployed = Get-SafeDeployChildPath -CandidatePath $DeployedPath -NamePattern $deployedNamePattern
        Copy-Item -LiteralPath $BuiltExePath -Destination $safeDeployed -Force -ErrorAction Stop
        # c. 落位后立即核对 sha：部署位必须等于刚构建的产物
        $deployedShaAfter = (Get-FileHash -LiteralPath $DeployedPath -Algorithm SHA256).Hash
        Write-Field 'DEPLOYED_SHA_AFTER' $deployedShaAfter
        if ($null -ne $builtSha -and $deployedShaAfter -ne $builtSha) {
            throw ('SWAP_SHA_MISMATCH: deployed={0} built={1}' -f $deployedShaAfter, $builtSha)
        }
        $swapCompletedAt = [datetime]::Now
        Write-Field 'SWAP_COMPLETED_AT' $swapCompletedAt.ToString('o')
        Write-Field 'DEPLOYED_CTIME_AFTER' ([datetimeoffset](Get-Item -LiteralPath $DeployedPath).CreationTime).ToString('o')
        Write-StepResult 'swap' 'ok'
    }
    catch {
        $msg = $_.Exception.Message
        Write-Fail ('SWAP_FAILED: ' + $msg)
        if ($null -ne $oldPath -and (Test-Path -LiteralPath $oldPath -PathType Leaf)) {
            try {
                if (Test-Path -LiteralPath $DeployedPath -PathType Leaf) {
                    $safePartial = Get-SafeDeployChildPath -CandidatePath $DeployedPath -NamePattern $deployedNamePattern
                    Write-Host ('ROLLBACK_REMOVE_PARTIAL={0}' -f $safePartial)
                    Remove-Item -LiteralPath $safePartial -Force -ErrorAction Stop
                }
                Move-Item -LiteralPath $oldPath -Destination $DeployedPath -ErrorAction Stop
                $rollback = 'restored-old-exe'
                Write-Field 'ROLLBACK' $rollback
            }
            catch {
                $rollback = 'failed'
                Write-Fail ('ROLLBACK_FAILED: ' + $_.Exception.Message + ' ; 手工恢复: Move-Item ''' + $oldPath + ''' -> ''' + $DeployedPath + '''')
            }
        }
        else {
            $rollback = 'nothing-to-restore(first-deploy)'
        }
        # 已经停过进程时必须把服务拉回来（用恢复后的旧 exe）
        if ($script:stoppedPids.Count -gt 0) {
            try {
                Start-ScheduledTask -TaskName $TaskName -ErrorAction Stop
                Write-Host 'SERVICE_RESTORE=Start-ScheduledTask issued (旧版本)'
            }
            catch {
                Write-Host ('SERVICE_RESTORE=failed: ' + $_.Exception.Message)
            }
        }
        Write-StepResult 'swap' 'failed'
        Quit-Deploy -Verdict 'FAILED' -Reason ('SWAP_FAILED;ROLLBACK=' + $rollback)
    }
}

# =====================================================================
# STEP restart（只启计划任务，等新映像的 --hidden 实例出现）
# =====================================================================
if ($SkipRestart) {
    Write-StepResult 'restart' 'skipped'
    $notes.Add('PROCESS_IMAGE_NOT_REFRESHED_BY_SKIP_RESTART')
}
elseif ($WhatIf) {
    Write-Host ('WHATIF=Start-ScheduledTask -TaskName {0}' -f $TaskName)
    Write-StepResult 'restart' 'skipped'
}
else {
    try {
        $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction Stop
        if ($null -eq $task) { throw ('TASK_NOT_FOUND: {0}' -f $TaskName) }
        Write-Field 'TASK_STATE' ([string]$task.State)
        # 任务状态卡在 Running 但没有活进程：先结束任务实例，否则 IgnoreNew 策略下 Start 不会生效
        if ([string]$task.State -eq 'Running') {
            $left = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull)
            if ($left.Count -eq 0) {
                Write-Host 'TASK_STATE_RUNNING_WITHOUT_PROCESS=stop-then-start'
                Stop-ScheduledTask -TaskName $TaskName -ErrorAction Stop
                $waitUntil = [datetime]::Now.AddSeconds(10)
                while ([datetime]::Now -lt $waitUntil) {
                    $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
                    if ($null -eq $task -or [string]$task.State -ne 'Running') { break }
                    Start-Sleep -Milliseconds 200
                }
            }
        }

        $deadline = [datetime]::Now.AddSeconds($RestartTimeoutSec)
        $startAttempts = 0
        $lastStartAt = [datetime]::MinValue
        $newHidden = @()
        $pollNo = 0
        $directLaunchTried = $false
        $lastDiagAt = [datetime]::MinValue
        while ([datetime]::Now -lt $deadline) {
            $pollNo++
            $newHidden = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull | Where-Object { $null -ne $script:swapCompletedAt -and $_.StartTime -gt $script:swapCompletedAt })
            if ($newHidden.Count -gt 0) { break }
            $curTask = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
            $state = if ($null -ne $curTask) { [string]$curTask.State } else { 'Unknown' }
            # 诊断行（每 ~5 s 一行）：超时时能直接看出「没进程」「进程在但 StartTime 不新」还是「任务状态卡住」。
            if (([datetime]::Now - $lastDiagAt).TotalSeconds -ge 5) {
                $anyPid = @(Get-CimInstance -ClassName Win32_Process -Filter ("Name='{0}'" -f $exeName) -ErrorAction SilentlyContinue |
                    ForEach-Object { 'PID={0} START={1}' -f $_.ProcessId, (([datetime]$_.CreationDate).ToString('o')) }) -join '; '
                Write-Host ('RESTART_WAIT poll={0} elapsed={1:N0}s task={2} fresh={3} all=[{4}]' -f `
                    $pollNo, ([datetime]::Now - ($deadline.AddSeconds(-$RestartTimeoutSec))).TotalSeconds, $state, $newHidden.Count, $anyPid)
                $lastDiagAt = [datetime]::Now
            }
            $shouldStart = ($startAttempts -lt 3) -and (($startAttempts -eq 0) -or (([datetime]::Now - $lastStartAt).TotalSeconds -gt 5))
            if ($state -ne 'Running' -and $shouldStart) {
                Write-Host ('START_SCHEDULED_TASK attempt={0} state={1}' -f ($startAttempts + 1), $state)
                Start-ScheduledTask -TaskName $TaskName -ErrorAction Stop
                $startAttempts++
                $lastStartAt = [datetime]::Now
            }
            # 兜底：计划任务连续 3 次都没拉起进程（或任务卡在 Running 但无进程）⇒ 直接起一次部署位的
            # --hidden 实例。这不是「绕过计划任务」，因为计划任务本身就是同一条命令行；先任务、后直起，
            # 只是为了不把「任务管理器状态滞后」误判成部署失败（2026-12-11 实测踩到一次假 FAILED）。
            if (-not $directLaunchTried -and $startAttempts -ge 3 -and ([datetime]::Now - $lastStartAt).TotalSeconds -gt 10) {
                Write-Host ('DIRECT_LAUNCH_FALLBACK exe={0} args=--hidden' -f $DeployedPath)
                Start-Process -FilePath $DeployedPath -ArgumentList '--hidden' -WindowStyle Hidden -ErrorAction SilentlyContinue | Out-Null
                $directLaunchTried = $true
            }
            Start-Sleep -Milliseconds 250
        }
        if ($newHidden.Count -eq 0) {
            throw ('RESTART_TIMEOUT: {0}s 内没有出现 StartTime > 替换完成时刻({1}) 的新 --hidden 实例（见上面 RESTART_WAIT 诊断行）' -f $RestartTimeoutSec, $script:swapCompletedAt.ToString('o'))
        }
        Write-Field 'NEW_PID' $newHidden[0].Id
        Write-Field 'NEW_PID_START' $newHidden[0].StartTime.ToString('o')
        Write-Field 'SWAP_COMPLETED_AT' $script:swapCompletedAt.ToString('o')
        Write-StepResult 'restart' 'ok'
    }
    catch {
        Write-Fail ('RESTART_FAILED: ' + $_.Exception.Message)
        Write-StepResult 'restart' 'failed'
    }
}

# =====================================================================
# STEP verify（复用 verify-deployed-build.ps1 + 本脚本自己的「进程映像新鲜」硬检查）
# =====================================================================
try {
    $pwshExe = Join-Path $PSHOME 'pwsh.exe'
    if (-not (Test-Path -LiteralPath $pwshExe -PathType Leaf)) { $pwshExe = (Get-Command pwsh -ErrorAction Stop).Source }
    Write-Host ('RUN=pwsh -NoProfile -File {0} -DeployedPath {1} -RepoPath {2}' -f $VerifyScriptPath, $DeployedPath, $RepoPath)
    $verifyOutput = @(& $pwshExe -NoProfile -File $VerifyScriptPath -DeployedPath $DeployedPath -RepoPath $RepoPath 2>&1)
    $verifyExit = $LASTEXITCODE
    foreach ($line in $verifyOutput) { Write-Host ([string]$line) }
    $verdictLines = @($verifyOutput | Where-Object { [string]$_ -match '^VERDICT=' })
    if ($verdictLines.Count -gt 0) {
        $verifyVerdict = (([string]$verdictLines[$verdictLines.Count - 1]) -replace '^VERDICT=', '').Trim()
    }
    else { $verifyVerdict = 'UNKNOWN' }
    Write-Field 'VERIFY_EXIT' $verifyExit
    Write-Field 'VERIFY_VERDICT' $verifyVerdict
    # 干跑没有替换动作，verify 只反映「当前状态」，不能算本次部署失败；正式部署才计入失败
    if ($verifyVerdict -ne 'OK' -and -not $WhatIf) { Write-Fail ('VERIFY_NOT_OK: ' + $verifyVerdict) }

    # 陷阱 2：verify 只比 sha；旧映像仍在跑时它也报 OK。这里补「进程 StartTime 晚于替换时刻」。
    if ($WhatIf) {
        Write-Field 'RUNNING_PROCESS_FRESH' '<skipped: -WhatIf>'
        $processFresh = $null
    }
    elseif ($SkipRestart) {
        Write-Field 'RUNNING_PROCESS_FRESH' '<skipped: -SkipRestart>'
        $processFresh = $null
    }
    elseif ($null -eq $swapCompletedAt) {
        $processFresh = $false
        Write-Field 'RUNNING_PROCESS_FRESH' 'False'
        Write-Fail 'STALE_PROCESS_IMAGE: 没有替换完成时刻，无法确认新映像在跑'
    }
    else {
        $freshNow = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull | Where-Object { $_.StartTime -gt $script:swapCompletedAt })
        $processFresh = ($freshNow.Count -gt 0)
        Write-Field 'RUNNING_PROCESS_FRESH' $processFresh
        if ($processFresh) {
            Write-Field 'RUNNING_PID' $freshNow[0].Id
            Write-Field 'RUNNING_PID_START' $freshNow[0].StartTime.ToString('o')
        }
        else {
            Write-Fail 'STALE_PROCESS_IMAGE: 新 exe 已落盘但无 StartTime > 替换时刻 的 --hidden 实例（旧映像仍在跑）'
        }
    }

    $verifyStepOk = ($verifyVerdict -eq 'OK') -and (($null -eq $processFresh) -or ($processFresh -eq $true))
    if ($verifyStepOk) { Write-StepResult 'verify' 'ok' } else { Write-StepResult 'verify' 'failed' }
}
catch {
    Write-Fail ('VERIFY_ERROR: ' + $_.Exception.Message)
    Write-StepResult 'verify' 'failed'
}

# =====================================================================
# STEP watch（可选：重启后采样 CPU，判运行时是否还在空转）
# =====================================================================
if ($WatchSec -le 0) {
    Write-StepResult 'watch' 'skipped'
    Write-Host 'WATCH_NOTE=默认跳过（-WatchSec 0）'
}
elseif ($WhatIf -or $SkipRestart -or $steps['restart'] -ne 'ok') {
    Write-StepResult 'watch' 'skipped'
    Write-Host 'WATCH_NOTE=需要重启成功后才有新实例可采样'
}
else {
    try {
        $watchTarget = @(Get-HiddenInstances -ExeName $exeName -ExpectedExeFull $expectedExeFull | Where-Object { $_.StartTime -gt $script:swapCompletedAt } | Select-Object -First 1)
        if ($watchTarget.Count -eq 0) { throw 'NO_FRESH_PROCESS_TO_WATCH' }
        $targetPid = $watchTarget[0].Id
        $targetProc = Get-Process -Id $targetPid -ErrorAction Stop
        $cpu0 = $targetProc.TotalProcessorTime.TotalSeconds
        $t0 = [datetime]::Now
        Write-Host ('WATCH sampling {0}s on PID={1}（健康 <= 0.10 核；可疑 >= 0.5 核）' -f $WatchSec, $targetPid)
        Start-Sleep -Seconds $WatchSec
        $targetProc.Refresh()
        $elapsed = ([datetime]::Now - $t0).TotalSeconds
        if ($elapsed -le 0) { throw 'WATCH_ELAPSED_ZERO' }
        $cores = ($targetProc.TotalProcessorTime.TotalSeconds - $cpu0) / $elapsed
        $runtime = if ($cores -le 0.10) { 'HEALTHY' } elseif ($cores -ge 0.5) { 'SUSPECT' } else { 'UNCLEAR' }
        Write-Field 'WATCH_PID' $targetPid
        Write-Field 'WATCH_SEC' $WatchSec
        Write-Field 'CORES' ([math]::Round($cores, 3))
        Write-Field 'RUNTIME' $runtime
        if ($runtime -eq 'SUSPECT') { Write-Host 'WARN=RUNTIME_SUSPECT_HIGH_CPU（对应故障态 0.89–0.92 核；查 journal/入口过滤是否真的生效）' }
        Write-StepResult 'watch' 'ok'
    }
    catch {
        Write-Fail ('WATCH_FAILED: ' + $_.Exception.Message)
        Write-StepResult 'watch' 'failed'
    }
}

# =====================================================================
# 最终判定
# =====================================================================
$reasons = [System.Collections.Generic.List[string]]::new()
foreach ($f in $failures) { $reasons.Add($f) }

if ($reasons.Count -gt 0) {
    if ($steps['verify'] -eq 'failed' -and $null -ne $oldPath) {
        $reasons.Add('RUNNING_PROCESS_MAY_STILL_BE_OLD_IMAGE')
    }
    Quit-Deploy -Verdict 'FAILED' -Reason ($reasons -join ',')
}
if ($WhatIf) {
    Quit-Deploy -Verdict 'UNKNOWN' -Reason 'WHATIF_PLAN_ONLY_NO_CHANGES（干跑未部署，不能声称 OK；去掉 -WhatIf 正式部署）'
}
if ($SkipRestart) {
    Quit-Deploy -Verdict 'UNKNOWN' -Reason 'RESTART_SKIPPED（exe 已替换但进程仍跑旧映像；去掉 -SkipRestart 重跑即完成部署）'
}
if ($steps['verify'] -eq 'ok' -and $steps['restart'] -eq 'ok' -and $steps['swap'] -eq 'ok') {
    Quit-Deploy -Verdict 'OK' -Reason 'DEPLOY_VERIFIED_OK（构建产物=部署位 sha，新 --hidden 实例 StartTime 晚于替换时刻）'
}
Quit-Deploy -Verdict 'UNKNOWN' -Reason 'VERIFY_INCOMPLETE（verify 或 restart 未达 ok，见上面 STEP= 行）'
