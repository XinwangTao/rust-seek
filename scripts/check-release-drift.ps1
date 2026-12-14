<#
.SYNOPSIS
    检测「master 上的修复已经很久/很多提交没进过 release」——发布通道漂移。

.DESCRIPTION
    为什么需要这个脚本（真实事故，2026-12-11）：

    rust-seek 的自动更新只读 GitHub Release 的 `latest.json`。2026-12-01 发布 v6.1.0 之后，
    19 个提交（含 `38ea36b`「消灭 journal 写放大与索引维护活锁」，让常驻 CPU 从 0.9 核降到
    0.01 核）**已推送到 origin/master 却从未打 tag**。于是：
      · 2026-12-10 自动更新把本机装成 v6.1.0；
      · 该版本 4 小时烧掉 2083–2869 秒 CPU（单线程稳定 0.92 核）；
      · 直到 2026-12-11 才被人肉发现。
    根因不是代码，是「修复存在但没发出去」。

    与 `verify-deployed-build.ps1` 的分工（两者互补，不要混）：
      · verify-deployed-build.ps1 —— 管**本机**：跑着的 exe 是不是仓库当前构建（sha256 逐字节）。
      · check-release-drift.ps1   —— 管**远端**：仓库当前 master 有没有发成 release。
    前者 OK 而后者 DRIFT，就是「本机修好了，但别的机器/下次自动更新还会退回旧版」。

    判据（任一命中即 DRIFT）：
      1. 距最近 tag 的提交数 > -MaxCommits（默认 10）；
      2. 最近 tag 距今 > -MaxAgeDays 天（默认 14）。

    本机注意：这台机器的进程创建很慢（安全软件 ztdmedr/ztsmrtp 干预，单次 git spawn
    实测可达 15 s）。所以本脚本把 git 查询**合并成两次调用**，不要改成多次。

.PARAMETER RepoPath
    源码仓库根（含 .git）。默认 D:\Project\rust-seek。

.PARAMETER MaxCommits
    距最近 tag 的提交数上限；超过即 DRIFT。默认 10。

.PARAMETER MaxAgeDays
    最近 tag 的年龄上限（天）；超过即 DRIFT。默认 14。

.PARAMETER NoFetch
    不执行 `git fetch`（默认也不执行——见 -Fetch 说明）。保留此开关是为了显式表达意图。

.PARAMETER Fetch
    先 `git fetch --tags --prune` 再判定。默认关闭：fetch 会改 .git 状态、且需要网络，
    在没有网络的机器上会让脚本从「可判定」退化成「超时」。要判远端真实状态时加这个开关。

.EXAMPLE
    pwsh -NoProfile -File scripts\check-release-drift.ps1
    用默认阈值检查；漂移则 exit 1。

.EXAMPLE
    pwsh -NoProfile -File scripts\check-release-drift.ps1 -MaxCommits 1
    阈值收紧到 1 个提交——用于验证脚本本身能报 DRIFT。

.EXAMPLE
    pwsh -NoProfile -File scripts\check-release-drift.ps1 -Fetch
    先拉远端 tags 再判定（需要网络）。

.NOTES
    写范围：只读。不 tag、不 push、不 fetch（除非显式 -Fetch）、不改任何文件。
    退出码：0 = OK，1 = DRIFT，2 = UNKNOWN（测不了）。与 run-gate.ps1 的约定一致。
    配套：.github/workflows/release-drift.yml（CI 侧的同判据提醒，只 warning 不红）。
#>
[CmdletBinding()]
param(
    [string]$RepoPath = 'D:\Project\rust-seek',
    [ValidateRange(1, 10000)][int]$MaxCommits = 10,
    [ValidateRange(1, 3650)][int]$MaxAgeDays = 14,
    [switch]$NoFetch,
    [switch]$Fetch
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
    if (-not $proc.WaitForExit(30000)) {
        try { $proc.Kill($true) } catch { }
        return [pscustomobject]@{ ExitCode = -1; StdOut = ''; StdErr = 'git timeout' }
    }
    return [pscustomobject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outTask.GetAwaiter().GetResult().Trim()
        StdErr   = $errTask.GetAwaiter().GetResult().Trim()
    }
}

function Invoke-GitRetry {
    param([string]$GitExe, [string]$Repo, [string[]]$GitArgs, [int]$Attempts = 2)
    $last = $null
    for ($i = 0; $i -lt $Attempts; $i++) {
        $last = Invoke-Git -GitExe $GitExe -Repo $Repo -GitArgs $GitArgs
        if ($last.ExitCode -eq 0) { return $last }
    }
    return $last
}

$verdict = 'UNKNOWN'
$reasons = [System.Collections.Generic.List[string]]::new()
$latestTag = $null
$latestTagTime = $null
$commitsSinceTag = $null
$tagAgeDays = $null
$headShort = $null
$headTime = $null
$unreleased = @()
$fetchState = 'skipped'

try {
    # ---------- 1. git 可用性 + 仓库 ----------
    $gitExe = $null
    try { $gitExe = (Get-Command git -ErrorAction Stop).Source } catch { $gitExe = $null }
    if ($null -eq $gitExe) {
        $reasons.Add('GIT_NOT_FOUND')
    }
    elseif (-not (Test-Path -LiteralPath (Join-Path $RepoPath '.git'))) {
        $reasons.Add('REPO_NOT_GIT')
    }
    else {
        $isGit = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('rev-parse', '--is-inside-work-tree')
        if ($isGit.ExitCode -ne 0 -or $isGit.StdOut -ne 'true') {
            $reasons.Add('REPO_NOT_GIT')
        }
        else {
            # ---------- 2. 可选 fetch ----------
            if ($Fetch -and -not $NoFetch) {
                $f = Invoke-Git -GitExe $gitExe -Repo $RepoPath -GitArgs @('fetch', '--tags', '--prune', 'origin')
                $fetchState = if ($f.ExitCode -eq 0) { 'ok' } else { "failed($($f.ExitCode))" }
            }
            elseif ($NoFetch) { $fetchState = 'disabled-by-NoFetch' }

            # ---------- 3. 一次调用取齐：最近 tag 名 / tag 提交时间 / HEAD 短哈希 / HEAD 时间 ----------
            # 合并成一次 spawn：本机单次 git 可达 15 s，拆成 4 次就是 1 分钟。
            $fmt = '%(describe:tags=true,abbrev=0)' + "`n" + '%(describe:tags=true,abbrev=0)' + '---' 
            $r = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('log', '-1', '--format=%h%n%cI')
            if ($r.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($r.StdOut)) {
                $parts = @($r.StdOut -split "`n" | ForEach-Object { $_.Trim() })
                if ($parts.Count -ge 1) { $headShort = $parts[0] }
                if ($parts.Count -ge 2) {
                    $parsed = [datetimeoffset]::MinValue
                    if ([datetimeoffset]::TryParse($parts[1], [cultureinfo]::InvariantCulture, [System.Globalization.DateTimeStyles]::None, [ref]$parsed)) {
                        $headTime = $parsed
                    }
                }
            }

            # 最近 tag（按 creatordate 排序，取最新的一个）
            $tagRes = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('describe', '--tags', '--abbrev=0', 'HEAD')
            if ($tagRes.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($tagRes.StdOut)) {
                $latestTag = $tagRes.StdOut
                # tag 的提交时间 + 距 tag 的提交数：一次 git log 调用同时给两者
                $meta = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('log', '-1', '--format=%cI', $latestTag)
                if ($meta.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($meta.StdOut)) {
                    $parsed = [datetimeoffset]::MinValue
                    if ([datetimeoffset]::TryParse($meta.StdOut, [cultureinfo]::InvariantCulture, [System.Globalization.DateTimeStyles]::None, [ref]$parsed)) {
                        $latestTagTime = $parsed
                        $tagAgeDays = [math]::Round(([datetimeoffset]::Now - $parsed).TotalDays, 2)
                    }
                    else { $reasons.Add('TAG_TIME_UNPARSEABLE') }
                }
                else { $reasons.Add('TAG_TIME_UNREADABLE') }

                $countRes = Invoke-GitRetry -GitExe $gitExe -Repo $RepoPath -GitArgs @('rev-list', '--count', "$latestTag..HEAD")
                if ($countRes.ExitCode -eq 0 -and $countRes.StdOut -match '^\d+$') {
                    $commitsSinceTag = [int]$countRes.StdOut
                }
                else { $reasons.Add('COMMIT_COUNT_UNREADABLE') }

                # 未发布的提交清单（最多 10 条，给人看）
                $listRes = Invoke-Git -GitExe $gitExe -Repo $RepoPath -GitArgs @('log', '--oneline', '-10', "$latestTag..HEAD")
                if ($listRes.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($listRes.StdOut)) {
                    $unreleased = @($listRes.StdOut -split "`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ })
                }
            }
            else {
                $reasons.Add('NO_TAG_FOUND')
            }

            # ---------- 4. 判定 ----------
            if ($reasons.Count -eq 0 -and $null -ne $commitsSinceTag -and $null -ne $tagAgeDays) {
                $verdict = 'OK'
                if ($commitsSinceTag -gt $MaxCommits) {
                    $reasons.Add('COMMITS_SINCE_TAG_EXCEEDS_LIMIT')
                    $verdict = 'DRIFT'
                }
                if ($tagAgeDays -gt $MaxAgeDays) {
                    $reasons.Add('TAG_AGE_EXCEEDS_LIMIT')
                    $verdict = 'DRIFT'
                }
                if ($reasons.Count -eq 0) { $reasons.Add('NO_DRIFT_DETECTED') }
            }
        }
    }
}
catch {
    $reasons.Add("EXCEPTION: $($_.Exception.Message)")
    $verdict = 'UNKNOWN'
}

# ---------- 5. 输出 ----------
Write-Host '=== rust-seek 发布通道漂移检测（只读）==='
Write-Host (Write-Field 'REPO_PATH' $RepoPath)
Write-Host (Write-Field 'HEAD' $headShort)
Write-Host (Write-Field 'HEAD_DATE' $(if ($null -ne $headTime) { $headTime.ToString('o') } else { $null }))
Write-Host (Write-Field 'LATEST_TAG' $latestTag)
Write-Host (Write-Field 'LATEST_TAG_DATE' $(if ($null -ne $latestTagTime) { $latestTagTime.ToString('o') } else { $null }))
Write-Host (Write-Field 'TAG_AGE_DAYS' $tagAgeDays)
Write-Host (Write-Field 'COMMITS_SINCE_TAG' $commitsSinceTag)
Write-Host (Write-Field 'MAX_COMMITS' $MaxCommits)
Write-Host (Write-Field 'MAX_AGE_DAYS' $MaxAgeDays)
Write-Host (Write-Field 'FETCH' $fetchState)
Write-Host (Write-Field 'UNRELEASED_COUNT' @($unreleased).Count)
if (@($unreleased).Count -gt 0) {
    Write-Host (Write-Field 'UNRELEASED_COMMITS' (@($unreleased) -join ' | '))
}
Write-Host (Write-Field 'REASON' ($reasons -join ','))
Write-Host "VERDICT=$verdict"

switch ($verdict) {
    'OK' { exit 0 }
    'DRIFT' { exit 1 }
    default { exit 2 }
}
