#requires -Version 7.0
<#
.SYNOPSIS
    部署版本漂移检测：一条命令判断「正在跑的 rust-seek.exe 是不是当前 master 构建的」，
    输出部署二进制的版本 / sha256 / mtime、仓库 HEAD 的 commit 与版本，并给出
    VERDICT=OK|STALE|UNKNOWN（退出码 0 / 1 / 2）。

.DESCRIPTION
    为什么需要它（2026-12-11 真实事故）：
    用户报「rust-seek 4 小时吃了 2083 秒 CPU」。根因不是新代码慢，而是**部署的二进制
    根本没跟上仓库**——机器上跑的是 v6.1.0（2026-12-01 构建），落后 master 十多天，
    因此没有 2026-12-08/09 那批修复：
      · 38ea36b 入口过滤（dir_key_is_pruned）：journal 不再为「永远不会被索引的目录」记账；
        实测 journal-v1.txt 17,344 行里 17,270 行是噪声目录，压缩后只剩 13 个唯一目录；
      · 38ea36b 内存去重缓冲（4096 条 / 500 ms）、相对阈值压缩、撞 cap 先压缩不早退；
      · f715953 journal 压缩改相对阈值（消除 O(n) 写放大）；
      · 596c721 假全屏误判修复 + usn PollBackoff；
      · a386d84 发布节奏 T2.3。
    当时**没有任何一条命令**能回答「部署的 exe 是哪一版」，于是这类漂移只能靠肉眼
    猜、靠事后翻日志倒推。本脚本就是那条命令。

    判定规则（机械判定，不靠肉眼）：
      1. 部署 exe 的 mtime 早于仓库 HEAD 的提交时间           => STALE（二进制老于源码）
      2. 部署 exe 的 mtime 距现在超过 -MaxAgeDays 天          => STALE（十天没重新部署）
      3. 部署 exe 的 --version 与仓库 Cargo.toml 版本不一致    => STALE（构建来源不同）
      4. 读不到版本 / 仓库不是 git 仓库 / HEAD 时间无法解析   => UNKNOWN（测不了 ≠ 通过）
      退出码：0 = OK（未发现漂移）、1 = STALE（发现漂移）、2 = UNKNOWN（测不了）。
      与 scripts\run-gate.ps1 的 0/1/2 约定一致，**不抛裸异常**。

    只读保证（硬约束）：
      · 绝不替换 / 移动 / 删除 / 重命名部署 exe；
      · 绝不启动常驻进程（不传 --hidden、不碰 GUI/托盘/热键），只做一次 `--version`
        短命探测：隔离环境变量 + 重定向 + 超时后强杀，探完即删临时目录；
      · 不写真实 %LOCALAPPDATA%：探测进程的 LOCALAPPDATA / RUST_SEEK_STATE_DIR 指向
        $env:TEMP 下的唯一临时目录，并设 RUST_SEEK_TEST_ISOLATED=1。
      · 不 git commit、不 git checkout、不改任何文件。

.PARAMETER DeployedPath
    正在部署（正在运行）的 rust-seek.exe 绝对路径。
    默认 C:\Users\Administrator\rust-seek\target\release\rust-seek.exe（本机部署位）。

.PARAMETER RepoPath
    源码仓库根（含 .git 与 Cargo.toml）。默认 D:\Project\rust-seek。

.PARAMETER MaxAgeDays
    部署 exe 的 mtime 距今天数上限；超过即判 STALE。默认 14。

.PARAMETER VersionProbeTimeoutSec
    单次 `--version` 探测的超时秒数，超时即杀进程并记 TIMEOUT。默认 20。

.EXAMPLE
    pwsh -NoProfile -File scripts\verify-deployed-build.ps1
    用默认路径检查本机部署位；漂移则 exit 1。

.EXAMPLE
    pwsh -NoProfile -File scripts\verify-deployed-build.ps1 -MaxAgeDays 7
    把「多久没重新部署」的容忍度收紧到 7 天。

.EXAMPLE
    pwsh -NoProfile -File scripts\verify-deployed-build.ps1 -DeployedPath D:\ci\drop\rust-seek.exe -RepoPath D:\src\rust-seek
    检查任意一份发布产物是否由该仓库当前 HEAD 构建。

.NOTES
    写范围：只读。临时目录只建在 $env:TEMP\rust-seek-verify-<guid>\ 并在 finally 里删除。
    不改 src/、Cargo.*、其它 scripts、docs。
    与 docs/optimization/M6-deployed-staleness.md（事故根因与检测手段）配套阅读。
    单次耗时：< 1 s（git 查询 + 文件哈希 + 一次 --version 探测）。
#>
[CmdletBinding()]
param(
    # 部署（正在运行）的 exe
    [string]$DeployedPath = 'C:\Users\Administrator\rust-seek\target\release\rust-seek.exe',
    # 源码仓库根
    [string]$RepoPath = 'D:\Project\rust-seek',
    # 部署 exe 的 mtime 允许的最大天数
    [int]$MaxAgeDays = 14,
    # --version 探测超时（秒）
    [int]$VersionProbeTimeoutSec = 20,
    # 仓库自己的构建产物（权威基准）：与部署 exe 逐字节比较。
    # 空 = <RepoPath>\target\release\rust-seek.exe；文件不存在则退化为「mtime vs HEAD」。
    [string]$BuildArtifactPath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Write-Field {
    param([string]$Name, [AllowNull()][object]$Value)
    $text = if ($null -eq $Value) { '<null>' } elseif ($Value -is [string] -and [string]::IsNullOrWhiteSpace($Value)) { '<empty>' } else { [string]$Value }
    '{0,-24} {1}' -f $Name, $text
}

function Invoke-Git {
    param([string]$GitExe, [string]$Repo, [string[]]$GitArgs)
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $GitExe
    foreach ($a in $GitArgs) { $psi.ArgumentList.Add($a) }
    $psi.WorkingDirectory = $Repo
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardInput = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit(15000)) {
        try { $proc.Kill($true) } catch { }
        return [pscustomobject]@{ ExitCode = -1; StdOut = ''; StdErr = 'git timeout' }
    }
    return [pscustomobject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outTask.GetAwaiter().GetResult().Trim()
        StdErr   = $errTask.GetAwaiter().GetResult().Trim()
    }
}

# 带一次重试的 git：本机安全软件（ztsmedr/ztsmrtp）会拖慢或偶发阻断**进程创建**，
# 单次 spawn 实测可达 15 s 甚至偶发失败；一次 git 失败就让整轮判定落到 UNKNOWN 过于脆弱
# （2026-12-11 实测：release-deploy 内嵌调用偶发 HEAD_TIME_UNREADABLE，standalone 重跑就 OK）。
function Invoke-GitRetry {
    param([string]$GitExe, [string]$Repo, [string[]]$GitArgs, [int]$Attempts = 2)
    $last = $null
    for ($i = 0; $i -lt $Attempts; $i++) {
        $last = Invoke-Git -GitExe $GitExe -Repo $Repo -GitArgs $GitArgs
        if ($last.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($last.StdOut)) { return $last }
    }
    return $last
}

# 结果先全部置空：任何一步失败都落到 UNKNOWN，而不是抛裸异常
$verdict = 'UNKNOWN'
$reasons = [System.Collections.Generic.List[string]]::new()
$fields = [ordered]@{}

try {
    # ---------- 1. 部署 exe 是否存在 ----------
    $deployedItem = $null
    if (Test-Path -LiteralPath $DeployedPath -PathType Leaf) {
        $deployedItem = Get-Item -LiteralPath $DeployedPath
    }
    else {
        $reasons.Add('DEPLOYED_EXE_MISSING')
    }

    # ---------- 2. 仓库 / HEAD ----------
    $gitExe = $null
    $gitCmd = Get-Command git -ErrorAction SilentlyContinue
    if ($null -ne $gitCmd) { $gitExe = $gitCmd.Source }

    $headShort = $null
    $headFull = $null
    $headCommitTime = $null
    $headDescribe = $null
    $dirtyCount = $null
    $repoVersion = $null
    $isGitRepo = $false

    if ($null -eq $gitExe) {
        $reasons.Add('GIT_NOT_FOUND')
    }
    elseif (-not (Test-Path -LiteralPath (Join-Path $RepoPath '.git'))) {
        $reasons.Add('REPO_NOT_GIT')
    }
    else {
        $r = Invoke-Git -GitExe $gitExe -Repo $RepoPath -GitArgs @('rev-parse', '--is-inside-work-tree')
        if ($r.ExitCode -ne 0 -or $r.StdOut -ne 'true') {
            $reasons.Add('REPO_NOT_GIT')
        }
        else {
            $isGitRepo = $true
            # 一次 git 调用取齐 HEAD 的短哈希 / 全哈希 / 提交时间（本机进程启动开销大，
            # 6 次 spawn 实测 100 s+；合并成一次后整轮从 ~120 s 降到 ~40 s）。
            $r = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('log', '-1', '--format=%h%n%H%n%cI')
            if ($r.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($r.StdOut)) {
                $parts = @($r.StdOut -split "`n" | ForEach-Object { $_.Trim() })
                if ($parts.Count -ge 1) { $headShort = $parts[0] }
                if ($parts.Count -ge 2) { $headFull = $parts[1] }
                if ($parts.Count -ge 3) {
                    $parsed = [datetimeoffset]::MinValue
                    if ([datetimeoffset]::TryParse($parts[2], [cultureinfo]::InvariantCulture, [System.Globalization.DateTimeStyles]::None, [ref]$parsed)) {
                        $headCommitTime = $parsed
                    }
                    else {
                        $reasons.Add('HEAD_TIME_UNPARSEABLE')
                    }
                }
                else {
                    $reasons.Add('HEAD_TIME_UNREADABLE')
                }
            }
            else {
                $reasons.Add('HEAD_TIME_UNREADABLE')
            }
            $r = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('describe', '--tags', '--long', 'HEAD')
            if ($r.ExitCode -eq 0) { $headDescribe = $r.StdOut }
            $r = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('status', '--porcelain')
            if ($r.ExitCode -eq 0) {
                $dirtyCount = if ([string]::IsNullOrWhiteSpace($r.StdOut)) { 0 } else { ($r.StdOut -split "`n").Count }
            }
            $cargoPath = Join-Path $RepoPath 'Cargo.toml'
            if (Test-Path -LiteralPath $cargoPath -PathType Leaf) {
                foreach ($line in (Get-Content -LiteralPath $cargoPath -TotalCount 80)) {
                    if ($line -match '^\s*version\s*=\s*"([^"]+)"') { $repoVersion = $Matches[1]; break }
                }
            }
            else {
                $reasons.Add('CARGO_TOML_MISSING')
            }
        }
    }

    # ---------- 3. 部署 exe 的 sha256 / mtime ----------
    $deployedSha = $null
    $deployedMtime = $null
    $deployedSize = $null
    if ($null -ne $deployedItem) {
        $deployedSize = $deployedItem.Length
        $deployedMtime = [datetimeoffset]$deployedItem.LastWriteTime
        $deployedSha = (Get-FileHash -LiteralPath $DeployedPath -Algorithm SHA256).Hash
    }

    # ---------- 3.5 与仓库自身构建产物逐字节比较（权威判据；必须在版本探测之前） ----------
    # 为什么要这一层：`mtime < HEAD 提交时间` 会把「只改了测试/文档的提交」误判成
    # 部署过期（`#[cfg(test)]` 根本不进 release 二进制）。反过来，仓库里的
    # `target\release\rust-seek.exe` 若是**按当前源码**构建出来的，它与部署 exe 的
    # sha256 相等就等价于「部署位就是这份源码的产物」——这比时间戳硬得多。
    # 放在版本探测之前是为了**懒探测**：sha 匹配时版本号已确定，没必要再起一次 exe。
    $artifactPath = if ([string]::IsNullOrWhiteSpace($BuildArtifactPath)) {
        Join-Path $RepoPath 'target\release\rust-seek.exe'
    }
    else { $BuildArtifactPath }
    $artifactItem = if (Test-Path -LiteralPath $artifactPath -PathType Leaf) { Get-Item -LiteralPath $artifactPath } else { $null }
    $artifactSha = $null
    $binaryMatchesRepoBuild = $null
    if ($null -ne $artifactItem) {
        $artifactSha = (Get-FileHash -LiteralPath $artifactPath -Algorithm SHA256).Hash
        if ($null -ne $deployedSha) {
            $binaryMatchesRepoBuild = ($artifactSha -eq $deployedSha)
        }
    }

    # ---------- 4. 版本探测（隔离 + 超时 + 强杀，绝不落真实 %LOCALAPPDATA%） ----------
    # **懒探测**：sha 已与仓库构建产物逐字节相等时，版本号是确定的，不必再起一次 exe。
    # 本机实测（2026-12-11）单次 `--version` 探测要 ~60 s（GUI 子系统 + 10 MB 被安全软件
    # 扫），占了整轮一半以上；而它在「sha 匹配」这条权威判据下不提供任何额外信息。
    $cliVersion = $null
    $probeState = 'skipped'
    $probeNeeded = ($null -ne $deployedItem) -and ($binaryMatchesRepoBuild -ne $true)
    $tempRoot = Join-Path $env:TEMP ('rust-seek-verify-' + [guid]::NewGuid().ToString('N').Substring(0, 12))
    if ($probeNeeded) {
        try {
            New-Item -ItemType Directory -Path $tempRoot -Force | Out-Null
            $psi = [System.Diagnostics.ProcessStartInfo]::new()
            $psi.FileName = $deployedItem.FullName
            $psi.ArgumentList.Add('--version')
            $psi.UseShellExecute = $false
            $psi.RedirectStandardOutput = $true
            $psi.RedirectStandardError = $true
            $psi.CreateNoWindow = $true
            $psi.WorkingDirectory = $tempRoot
            $psi.Environment['LOCALAPPDATA'] = Join-Path $tempRoot 'LocalAppData'
            $psi.Environment['RUST_SEEK_STATE_DIR'] = Join-Path $tempRoot 'state'
            $psi.Environment['RUST_SEEK_INSTANCE_SUFFIX'] = 'verify-probe'
            $psi.Environment['RUST_SEEK_TEST_ISOLATED'] = '1'
            $probe = [System.Diagnostics.Process]::Start($psi)
            $outTask = $probe.StandardOutput.ReadToEndAsync()
            $errTask = $probe.StandardError.ReadToEndAsync()
            $timeoutMs = [math]::Max(1000, $VersionProbeTimeoutSec * 1000)
            if ($probe.WaitForExit($timeoutMs)) {
                $stdout = $outTask.GetAwaiter().GetResult().Trim()
                $stderr = $errTask.GetAwaiter().GetResult().Trim()
                $probeState = "exit=$($probe.ExitCode)"
                if (-not [string]::IsNullOrWhiteSpace($stdout)) {
                    $m = [regex]::Match($stdout, 'rust-seek\s+(\S+)')
                    $cliVersion = if ($m.Success) { $m.Groups[1].Value } else { $stdout -split "`n" | Select-Object -First 1 }
                }
                elseif (-not [string]::IsNullOrWhiteSpace($stderr)) {
                    $probeState = "exit=$($probe.ExitCode) stderr=$stderr"
                }
                else {
                    $probeState = "exit=$($probe.ExitCode) no-output"
                }
            }
            else {
                $probeState = 'TIMEOUT'
                try { $probe.Kill($true) } catch { }
                $null = $probe.WaitForExit(5000)
            }
        }
        catch {
            $probeState = "ERROR $($_.Exception.Message)"
        }
        finally {
            Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    # 兜底：--version 拿不到时用 exe 内嵌的 Windows 资源版本（同样只读、不起进程）
    $fileVersion = $null
    if ($null -ne $deployedItem) {
        try { $fileVersion = $deployedItem.VersionInfo.FileVersion } catch { $fileVersion = $null }
    }

    # ---------- 5. 判定 ----------
    $deployedVersion = if (-not [string]::IsNullOrWhiteSpace($cliVersion)) { $cliVersion } else { $fileVersion }

    if ($null -eq $deployedItem) {
        $verdict = 'UNKNOWN'
    }
    elseif ([string]::IsNullOrWhiteSpace($deployedVersion)) {
        $reasons.Add('DEPLOYED_VERSION_UNREADABLE')
        $verdict = 'UNKNOWN'
    }
    elseif (-not $isGitRepo -or $null -eq $headCommitTime) {
        $verdict = 'UNKNOWN'
    }
    else {
        $verdict = 'OK'
        if ($null -ne $binaryMatchesRepoBuild) {
            # 权威判据：仓库构建产物存在 ⇒ 只认逐字节比较，不再看时间戳。
            if (-not $binaryMatchesRepoBuild) {
                $reasons.Add('BINARY_DIFFERS_FROM_REPO_BUILD')
                $verdict = 'STALE'
            }
        }
        elseif ($deployedMtime -lt $headCommitTime) {
            # 退化判据（仓库没有构建产物时）：mtime 早于 HEAD 提交 ⇒ 可疑。
            $reasons.Add('BINARY_OLDER_THAN_HEAD_COMMIT')
            $verdict = 'STALE'
        }
        $ageDays = ([datetimeoffset]::Now - $deployedMtime).TotalDays
        if ($ageDays -gt $MaxAgeDays) {
            $reasons.Add('BINARY_AGE_EXCEEDS_MAX_AGE_DAYS')
            $verdict = 'STALE'
        }
        if (-not [string]::IsNullOrWhiteSpace($repoVersion) -and $deployedVersion -ne $repoVersion) {
            $reasons.Add('VERSION_MISMATCH')
            $verdict = 'STALE'
        }
        if ($reasons.Count -eq 0) { $reasons.Add('NO_DRIFT_DETECTED') }
    }

    # ---------- 6. 输出 ----------
    Write-Host '=== rust-seek 部署版本漂移检测（只读）==='
    Write-Host (Write-Field 'DEPLOYED_PATH' $DeployedPath)
    Write-Host (Write-Field 'DEPLOYED_EXISTS' ($null -ne $deployedItem))
    Write-Host (Write-Field 'DEPLOYED_VERSION' $deployedVersion)
    Write-Host (Write-Field 'VERSION_SOURCE' $(if (-not [string]::IsNullOrWhiteSpace($cliVersion)) { '--version' } elseif (-not [string]::IsNullOrWhiteSpace($fileVersion)) { 'FileVersionInfo' } else { '<none>' }))
    Write-Host (Write-Field 'DEPLOYED_PROBE' $probeState)
    Write-Host (Write-Field 'DEPLOYED_SHA256' $deployedSha)
    Write-Host (Write-Field 'DEPLOYED_SIZE' $deployedSize)
    Write-Host (Write-Field 'DEPLOYED_MTIME' $(if ($null -ne $deployedMtime) { $deployedMtime.ToString('o') } else { $null }))
    Write-Host (Write-Field 'DEPLOYED_AGE_DAYS' $(if ($null -ne $deployedMtime) { [math]::Round(([datetimeoffset]::Now - $deployedMtime).TotalDays, 2) } else { $null }))
    Write-Host (Write-Field 'REPO_PATH' $RepoPath)
    Write-Host (Write-Field 'REPO_IS_GIT' $isGitRepo)
    Write-Host (Write-Field 'REPO_HEAD' $headShort)
    Write-Host (Write-Field 'REPO_HEAD_FULL' $headFull)
    Write-Host (Write-Field 'REPO_HEAD_COMMIT_TIME' $(if ($null -ne $headCommitTime) { $headCommitTime.ToString('o') } else { $null }))
    Write-Host (Write-Field 'REPO_HEAD_DESCRIBE' $headDescribe)
    Write-Host (Write-Field 'REPO_CARGO_VERSION' $repoVersion)
    Write-Host (Write-Field 'REPO_DIRTY_FILES' $dirtyCount)
    Write-Host (Write-Field 'REPO_BUILD_ARTIFACT' $artifactPath)
    Write-Host (Write-Field 'REPO_BUILD_SHA256' $artifactSha)
    Write-Host (Write-Field 'BINARY_MATCHES_REPO_BUILD' $binaryMatchesRepoBuild)
    Write-Host (Write-Field 'MAX_AGE_DAYS' $MaxAgeDays)
    Write-Host (Write-Field 'REASON' ($reasons -join ','))
    Write-Host "VERDICT=$verdict"
    if ($verdict -eq 'STALE') {
        Write-Host 'NEXT=部署二进制已漂移：重新构建并部署当前 master（本脚本只报告，不做任何替换）。'
    }
    elseif ($verdict -eq 'UNKNOWN') {
        Write-Host 'NEXT=测不了：先确认部署路径存在、git 可用、该目录是 rust-seek 仓库。'
    }
}
catch {
    # 任何未预期异常都不抛裸异常：降级成 UNKNOWN + exit 2
    Write-Host '=== rust-seek 部署版本漂移检测（只读）==='
    Write-Host (Write-Field 'DEPLOYED_PATH' $DeployedPath)
    Write-Host (Write-Field 'REPO_PATH' $RepoPath)
    Write-Host (Write-Field 'REASON' ("UNEXPECTED_ERROR: " + $_.Exception.Message))
    Write-Host 'VERDICT=UNKNOWN'
    exit 2
}

switch ($verdict) {
    'OK' { exit 0 }
    'STALE' { exit 1 }
    default { exit 2 }
}
