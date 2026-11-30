#requires -Version 7.0
<#
.SYNOPSIS
    rust-seek M4 · T4.8 验收：可见态「带结果」帧耗时 + 纯键盘链路静态断言。

.DESCRIPTION
    两条验收（M4 出口条件）：
      1) 可见窗口 + 结果列表已填充时，单帧 P95 <= 16 ms（60 fps）。帧数据来自
         src/perf.rs 的 RUST_SEEK_FRAME_LOG（每 2 s 原子写 JSON）。
      2) 纯键盘链路（Space 预览 / Esc 优先关预览 / Ctrl+K 动作面板 / 上下选择 /
         Enter 打开）在 src/app.rs 里有对应 key_pressed 处理（源码级 + 行号证据）。

    驱动「带结果」的路径（按任务卡要求逐条试，脚本把每一步都打成表行）：
      P1 预置 prefs 自动搜索：本代码库不支持（Prefs 无 pattern 字段，
         pattern 初值恒为 String::new()，app.rs:1124）—— 如实报告，不做假动作。
      P2 --search 预置 GUI：不支持（main.rs 里 cli::run_if_requested() 在
         eframe::run_native 之前就 exit，属于无 GUI 的 CLI 通道）。
      P3 替身（明确标注）：GUI 侧用「投递窗口消息」把关键词打进已聚焦的搜索框
         （WM_KEYDOWN + WM_CHAR + WM_KEYUP 直接投递给隔离实例自己的 HWND；
         不用全局 SendInput、不抢焦点、不经过中文 IME 组合链），同时用
         seek.exe --search --roots --count 做一次「直接调用查询」的交叉计数。
         是否真的出结果由窗口截图的结果区亮像素占比 + CLI 计数双证。

    隔离与安全：
      - RUST_SEEK_TEST_ISOLATED=1 + 唯一 RUST_SEEK_INSTANCE_SUFFIX + 独立
        RUST_SEEK_STATE_DIR / LOCALAPPDATA，绝不读写真实 prefs / 索引缓存；
      - 只按自己的 PID 杀实例；启动前已有 rust-seek 进程 ID 全部记录，结束时
        逐个复核仍存活（用户实例绝不被碰）；
      - 对比真实 %LOCALAPPDATA%\rust-seek\prefs.json 的 mtime/大小，确认没被写。

    启动方式说明（偏离处已写明）：本实例以「直接可见」启动（不带 --hidden），
    随后仍执行 ShowWindow(SW_SHOW) + SWP_SHOWWINDOW + SetForegroundWindow。
    原因（实测）：--hidden 启动后 App 用 ViewportCommand::Visible(false) 自隐，
    此后投递给该 HWND 的 WM_* 消息不再被处理（帧计数冻结、连 WM_SYSCOMMAND
    最小化都不生效）；改为直接可见启动后同一套投递稳定生效。
    帧计时口径：eframe/egui 事件驱动，静止不重绘——测量期持续投递 WM_MOUSEMOVE
    （只移动指针，不点击）把帧逼出来，与既有 T4.1/T4.2 口径一致。

.PARAMETER ExePath
    rust-seek.exe 路径。省略时自动取 target 下最新的 release 构建，并做
    「是否比最后一次 src 提交新」的新鲜度检查。

.EXAMPLE
    pwsh scripts/acceptance/test_ui_frames.ps1
    pwsh scripts/acceptance/test_ui_frames.ps1 -ExePath F:/projects/rust-seek/target/lead-r14/release/rust-seek.exe

.NOTES
    退出码：0 = 无 FAIL；1 = 有 FAIL。产物默认在 target/verify-t48。
#>
[CmdletBinding()]
param(
    [string]$ExePath = '',
    [string]$RepoRoot = 'F:/projects/rust-seek',
    [string]$SearchRoot = 'F:/projects/rust-seek',
    [string]$Pattern = 'rs',
    [string]$Suffix = '',
    [int]$P95LimitUs = 16000,
    [int]$StableSec = 5,
    [int]$MeasureSec = 6,
    [int]$MinFrames = 200,
    [double]$MinResultRatio = 0.012,   # 空结果页实测 0.2% 左右；带结果 >=1.2% 即视为已填充
    [string]$WorkDir = '',
    [switch]$NoDrive,
    [switch]$SkipBuildFreshness
)

$ErrorActionPreference = 'Stop'
$script:Rows = [System.Collections.Generic.List[object]]::new()
$script:Warn = [System.Collections.Generic.List[string]]::new()

function Add-Row {
    param([string]$Status, [string]$Check, [string]$Detail = '')
    $script:Rows.Add([pscustomobject]@{ Status = $Status; Check = $Check; Detail = $Detail })
}
function Add-Warn { param([string]$Text) $script:Warn.Add($Text) }

function Get-Lines([string]$path) {
    if (-not (Test-Path $path)) { return @() }
    return [System.IO.File]::ReadAllLines($path)
}
# 在源码行里找第一条匹配（返回 1-based 行号 + 该行文本），找不到返回 $null
function Find-Src([string[]]$lines, [string]$regex) {
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match $regex) { return [pscustomobject]@{ Line = $i + 1; Text = $lines[$i].Trim() } }
    }
    return $null
}
function Format-Loc($m) { if ($null -eq $m) { return '' } else { return "app.rs:{0}| {1}" -f $m.Line, $m.Text } }

# ============================================================================
# 0. 路径解析 / 构建新鲜度
# ============================================================================
$appRs = Join-Path $RepoRoot 'src/app.rs'
$mainRs = Join-Path $RepoRoot 'src/main.rs'
$cliRs = Join-Path $RepoRoot 'src/cli.rs'
foreach ($f in @($appRs, $mainRs, $cliRs)) {
    if (-not (Test-Path $f)) { throw "缺少源码文件：$f（用 -RepoRoot 指定仓库根）" }
}
if ($Pattern.Length -lt 1 -or $Pattern.Length -gt 12 -or $Pattern -notmatch '^[a-zA-Z0-9]+$') {
    throw "Pattern 只支持 1-12 个 ASCII 字母/数字（本脚本用窗口消息注入，不做键盘布局翻译）：$Pattern"
}

if (-not $ExePath) {
    # 解析顺序：本脚本专属构建目录 → canonical target/release → target 下最新的 release 构建
    $preferred = @(
        (Join-Path $RepoRoot 'target/verify-t48/release/rust-seek.exe'),
        (Join-Path $RepoRoot 'target/release/rust-seek.exe')
    )
    $picked = $preferred | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $picked) {
        $newest = @(Get-ChildItem -Path (Join-Path $RepoRoot 'target') -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName 'release/rust-seek.exe' } |
            Where-Object { Test-Path $_ } |
            ForEach-Object { Get-Item $_ } |
            Sort-Object LastWriteTimeUtc -Descending)
        if ($newest.Count -eq 0) { throw "target 下找不到任何 release/rust-seek.exe，请用 -ExePath 指定（或先 cargo build --release --bins）" }
        $picked = $newest[0].FullName
        Add-Warn ("未指定 -ExePath，自动取 target 下最新构建：{0}（多切片并行构建时结果可能指向别的 target 目录；验收复跑建议显式传 -ExePath）" -f $picked)
    }
    $ExePath = $picked
}
if (-not (Test-Path $ExePath)) { throw "ExePath 不存在：$ExePath" }
$exeItem = Get-Item $ExePath
$exeSha = (Get-FileHash -Path $ExePath -Algorithm SHA256).Hash
$seekExe = Join-Path (Split-Path $ExePath -Parent) 'seek.exe'
$head = (& git -C $RepoRoot rev-parse --short HEAD 2>$null | Select-Object -First 1)
$srcCommitUnix = [int64](& git -C $RepoRoot log -1 --format=%ct -- src 2>$null | Select-Object -First 1)
$epochUtc = [datetime]::new(1970, 1, 1, 0, 0, 0, [System.DateTimeKind]::Utc)
$exeUnix = [int64](($exeItem.LastWriteTimeUtc - $epochUtc).TotalSeconds)
$srcCommitUtc = if ($srcCommitUnix -gt 0) { $epochUtc.AddSeconds($srcCommitUnix).ToString('u') } else { '?' }
# 构建新鲜度：exe 必须不早于最后一次 src 提交。
# 但要容忍「提交紧接着构建」这种正常顺序——commit 的 %ct 是提交时刻，
# 而构建可能在此前几秒就完成（Lead 常先 build 后 commit），差 1-2 秒不是过期。
# 容忍 120 s：超出才判过期（真正过期的产物通常差几分钟到几小时）。
$FRESH_SLACK_SECS = 120
$fresh = ($srcCommitUnix -le 0) -or ($exeUnix -ge ($srcCommitUnix - $FRESH_SLACK_SECS))
if ($SkipBuildFreshness) { Add-Row 'SKIP' '构建新鲜度（-SkipBuildFreshness）' "exe=$($exeItem.LastWriteTimeUtc) git=$head" }
elseif ($fresh) { Add-Row 'PASS' '构建新鲜度：exe 不早于最后一次 src 提交' "exe_mtime=$($exeItem.LastWriteTimeUtc.ToString('u')) >= src_commit=$head @ $srcCommitUtc" }
else { Add-Row 'FAIL' '构建新鲜度：exe 早于最后一次 src 提交（产物过期）' "exe_mtime=$($exeItem.LastWriteTimeUtc.ToString('u')) < src_commit=$head @ $srcCommitUtc；用 -ExePath 指向新构建" }

if (-not $WorkDir) { $WorkDir = Join-Path $RepoRoot 'target/verify-t48' }
if (-not $Suffix) { $Suffix = 't48-' + ([guid]::NewGuid().ToString('N').Substring(0, 8)) }
$stateDir = Join-Path $WorkDir 'state'
$lapDir = Join-Path $WorkDir 'lappdata'
$shotDir = Join-Path $WorkDir 'shots'
$frameLog = Join-Path $WorkDir 'frames.json'
foreach ($d in @($WorkDir, $stateDir, $lapDir, $shotDir)) {
    New-Item -ItemType Directory -Path $d -Force | Out-Null
}
# 幂等：清掉上一轮产物（只清本脚本自己的文件名）
foreach ($f in @($frameLog, (Join-Path $stateDir 'prefs.json'), (Join-Path $stateDir 'qos.json'), (Join-Path $stateDir 'stats.json'))) {
    if (Test-Path $f) { Remove-Item $f -Force }
}

# ============================================================================
# 1. 静态断言：为什么「预置 prefs 自动出结果」不可行（P1/P2 的源码证据）
# ============================================================================
$appLines = Get-Lines $appRs
$mainLines = Get-Lines $mainRs
$cliLines = Get-Lines $cliRs

$prefsStart = Find-Src $appLines '^\s*struct Prefs\s*\{'
$patternInit = Find-Src $appLines '^\s*pattern: String::new\(\)'
$prefsHasPattern = $false
$prefsFieldCount = 0
if ($prefsStart) {
    $i = $prefsStart.Line
    while ($i -lt $appLines.Count) {
        $t = $appLines[$i].Trim()
        if ($t -eq '}') { break }
        if ($t -match '^\s*pattern\s*:') { $prefsHasPattern = $true }
        if ($t -match '^\s*[A-Za-z_][A-Za-z0-9_]*\s*:') { $prefsFieldCount++ }
        $i++
    }
}
if ($prefsStart -and -not $prefsHasPattern -and $patternInit) {
    Add-Row 'PASS' 'P1 预置 prefs 无法自动搜索（如实报告）' ("Prefs 结构 app.rs:{0} 共 {1} 个字段、无 pattern 字段；pattern 初值 app.rs:{2} 恒为空串 ⇒ 预置 prefs 只能恢复范围/模式，无法让面板打开即带查询" -f $prefsStart.Line, $prefsFieldCount, $patternInit.Line)
} else {
    Add-Row 'FAIL' 'P1 预置 prefs 结论与源码不符' 'Prefs 里出现了 pattern 字段或 pattern 初值变了，请复核本脚本前提'
}
$cliReq = Find-Src $mainLines 'cli::run_if_requested\(\)'
$runNative = Find-Src $mainLines 'eframe::run_native\('
$searchFlag = Find-Src $cliLines '"--search" \| "--grep"'
if ($cliReq -and $runNative -and $cliReq.Line -lt $runNative.Line) {
    $sf = if ($searchFlag) { $searchFlag.Line } else { 0 }
    Add-Row 'PASS' 'P2 --search 是 CLI 前置通道，不能预置 GUI 查询' ("main.rs:{0} 在 main.rs:{1} eframe::run_native 之前 std::process::exit；--search 由 cli.rs:{2} 处理且不建窗口" -f $cliReq.Line, $runNative.Line, $sf)
} else {
    Add-Row 'FAIL' 'P2 --search 前置退出结论与源码不符' '请复核 main.rs 的 cli::run_if_requested 位置'
}

# ============================================================================
# 2. 静态断言：纯键盘链路（key_pressed 处理 + 行号证据）
# ============================================================================
$spaceM = Find-Src $appLines 'key_pressed\(egui::Key::Space\)'
$escM = Find-Src $appLines 'key_pressed\(egui::Key::Escape\)'
$escPreviewM = Find-Src $appLines 'esc_pressed && self\.preview\.open'
$escPreviewCloseM = Find-Src $appLines 'self\.preview\.close\(\)'
$escHideM = Find-Src $appLines 'esc_pressed && self\.prefs\.dock_bottom'
$ctrlKM = Find-Src $appLines 'Key::K\) && \(i\.modifiers\.ctrl'
$upM = Find-Src $appLines 'key_pressed\(egui::Key::ArrowUp\)'
$downM = Find-Src $appLines 'key_pressed\(egui::Key::ArrowDown\)'
$enterM = Find-Src $appLines 'key_pressed\(egui::Key::Enter\)'
$openM = Find-Src $appLines 'open::that\(&win\)'
$togglePreviewM = Find-Src $appLines 'fn toggle_preview\(&mut self\)'
$focusM = Find-Src $appLines 'pat_resp\.request_focus\(\)'

if ($spaceM -and $togglePreviewM) { Add-Row 'PASS' 'Space → 预览切换（key_pressed + toggle_preview）' ("app.rs:{0}；toggle_preview app.rs:{1}" -f $spaceM.Line, $togglePreviewM.Line) }
else { Add-Row 'FAIL' 'Space 预览切换处理缺失' (Format-Loc $spaceM) }
if ($escM) { Add-Row 'PASS' 'Esc → 关闭链路（key_pressed）' ("app.rs:{0}| {1}" -f $escM.Line, $escM.Text) }
else { Add-Row 'FAIL' 'Esc 处理缺失' '' }
if ($escPreviewM -and $escPreviewCloseM -and $escHideM -and $escPreviewCloseM.Line -lt $escHideM.Line) {
    Add-Row 'PASS' 'Esc 优先关预览（不是先收窗口）' ("预览分支 app.rs:{0} / preview.close app.rs:{1} 早于 收起窗口 app.rs:{2}" -f $escPreviewM.Line, $escPreviewCloseM.Line, $escHideM.Line)
} else {
    Add-Row 'FAIL' 'Esc 优先关预览的证据链不成立' ("preview.open={0} preview.close={1} hide={2}" -f $escPreviewM.Line, $escPreviewCloseM.Line, $escHideM.Line)
}
if ($ctrlKM) { Add-Row 'PASS' 'Ctrl+K → 动作面板（key_pressed + ctrl）' ("app.rs:{0}| {1}" -f $ctrlKM.Line, $ctrlKM.Text) }
else { Add-Row 'FAIL' 'Ctrl+K 动作面板处理缺失' '' }
if ($upM -and $downM) { Add-Row 'PASS' '↑/↓ → 结果选择' ("ArrowUp app.rs:{0} / ArrowDown app.rs:{1}" -f $upM.Line, $downM.Line) }
else { Add-Row 'FAIL' '↑/↓ 选择处理缺失' ("up={0} down={1}" -f $upM.Line, $downM.Line) }
if ($enterM -and $openM) { Add-Row 'PASS' 'Enter → 打开选中项（open::that）' ("Enter app.rs:{0} / open::that app.rs:{1}" -f $enterM.Line, $openM.Line) }
else { Add-Row 'FAIL' 'Enter 打开链路缺失' ("enter={0} open={1}" -f $enterM.Line, $openM.Line) }
if ($focusM) { Add-Row 'PASS' '搜索框首帧自动聚焦（注入文本的前提）' ("app.rs:{0}| {1}" -f $focusM.Line, $focusM.Text) }
else { Add-Row 'FAIL' '搜索框自动聚焦缺失，文本注入无法生效' '' }

# ============================================================================
# 3. Win32 互操作（C# 只做 P/Invoke + 原始像素统计；System.Drawing 只在 PS 侧用）
# ============================================================================
if (-not ('RsT48Ui' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class RsT48Ui
{
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);

    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }

    public static IntPtr FindMainWindow(int pid)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate(IntPtr h, IntPtr l) {
            uint p;
            GetWindowThreadProcessId(h, out p);
            if (p == (uint)pid) {
                StringBuilder sb = new StringBuilder(256);
                GetWindowTextW(h, sb, 256);
                if (sb.ToString().Contains("Rust Seek")) { found = h; return false; }
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    // 结果区亮像素占比：Format32bppArgb 原始缓冲，按相对区域 (x0,y0)-(x1,y1) 采样，
    // 亮度 > 110 的像素比例。空结果页只有居中一行提示，占比极低；带结果时整屏文字行。
    public static double BrightRatio32(byte[] bgra, int w, int h, int stride, int step,
        double x0p, double y0p, double x1p, double y1p)
    {
        int x0 = (int)(w * x0p), x1 = (int)(w * x1p);
        int y0 = (int)(h * y0p), y1 = (int)(h * y1p);
        long bright = 0, total = 0;
        for (int y = y0; y < y1; y += step)
        {
            int rowOff = y * stride;
            for (int x = x0; x < x1; x += step)
            {
                int o = rowOff + x * 4;
                int b = bgra[o], g = bgra[o + 1], r = bgra[o + 2];
                int lum = (r * 299 + g * 587 + b * 114) / 1000;
                if (lum > 110) bright++;
                total++;
            }
        }
        return total == 0 ? 0.0 : (double)bright / total;
    }
}
'@
}
try {
    Add-Type -AssemblyName System.Drawing.Common -ErrorAction Stop
} catch {
    throw ("PowerShell 7 需要 System.Drawing.Common 才能截图：{0}" -f $_.Exception.Message)
}

$WM_MOUSEMOVE = 0x0200
$WM_KEYDOWN = 0x0100
$WM_KEYUP = 0x0101
$WM_CHAR = 0x0102
$SW_SHOW = 5
$SWP_SHOWWINDOW = 0x0040
$SWP_NOMOVE = 0x0002
$SWP_NOSIZE = 0x0001

# ASCII 字母/数字 → (VK, scancode)；只覆盖本脚本允许的 Pattern 字符集
$script:KeyMap = @{
    'q' = @(0x51, 0x10); 'w' = @(0x57, 0x11); 'e' = @(0x45, 0x12); 'r' = @(0x52, 0x13)
    't' = @(0x54, 0x14); 'y' = @(0x59, 0x15); 'u' = @(0x55, 0x16); 'i' = @(0x49, 0x17)
    'o' = @(0x4F, 0x18); 'p' = @(0x50, 0x19); 'a' = @(0x41, 0x1E); 's' = @(0x53, 0x1F)
    'd' = @(0x44, 0x20); 'f' = @(0x46, 0x21); 'g' = @(0x47, 0x22); 'h' = @(0x48, 0x23)
    'j' = @(0x4A, 0x24); 'k' = @(0x4B, 0x25); 'l' = @(0x4C, 0x26); 'z' = @(0x5A, 0x2C)
    'x' = @(0x58, 0x2D); 'c' = @(0x43, 0x2E); 'v' = @(0x56, 0x2F); 'b' = @(0x42, 0x30)
    'n' = @(0x4E, 0x31); 'm' = @(0x4D, 0x32); '0' = @(0x30, 0x0B); '1' = @(0x31, 0x02)
    '2' = @(0x32, 0x03); '3' = @(0x33, 0x04); '4' = @(0x34, 0x05); '5' = @(0x35, 0x06)
    '6' = @(0x36, 0x07); '7' = @(0x37, 0x08); '8' = @(0x38, 0x09); '9' = @(0x39, 0x0A)
}

function Post-Msg([IntPtr]$hwnd, [uint32]$msg, [int]$wp, [int]$lp) {
    [void][RsT48Ui]::PostMessageW($hwnd, $msg, [IntPtr]$wp, [IntPtr]$lp)
}
# 投递一个字符：WM_KEYDOWN → WM_CHAR → WM_KEYUP（三条必须相邻入队，
# winit 的 KeyEventBuilder 靠 PeekMessage 把 WM_CHAR 并进前一条 KEYDOWN）
function Send-CharToWindow([IntPtr]$hwnd, [char]$ch) {
    $k = $script:KeyMap[[string]$ch]
    if (-not $k) { throw "KeyMap 缺少字符映射：$ch" }
    $vk = [int]$k[0]; $scan = [int]$k[1]
    $lpDown = 1 -bor ($scan -shl 16)
    $lpChar = $lpDown -bor (1 -shl 30)
    $lpUp = $lpChar -bor (1 -shl 31)
    Post-Msg $hwnd $WM_KEYDOWN $vk $lpDown
    Post-Msg $hwnd $WM_CHAR ([int][char]$ch) $lpChar
    Post-Msg $hwnd $WM_KEYUP $vk $lpUp
    Start-Sleep -Milliseconds 120
}
function Move-Pointer([IntPtr]$hwnd, [int]$x, [int]$y) {
    Post-Msg $hwnd $WM_MOUSEMOVE 0 ($x -bor ($y -shl 16))
}

function Read-Frames {
    if (-not (Test-Path $frameLog)) { return $null }
    try { return (Get-Content $frameLog -Raw | ConvertFrom-Json) } catch { return $null }
}
# 截窗口 + 存 PNG + 直接对内存位图算「结果区亮像素占比」（一次到位，免去读回文件）
function Save-ShotAndRatio {
    param([IntPtr]$hwnd, [string]$path, [int]$step = 2)
    $rect = New-Object RsT48Ui+RECT
    if (-not [RsT48Ui]::GetWindowRect($hwnd, [ref]$rect)) { return $null }
    $w = $rect.Right - $rect.Left
    $h = $rect.Bottom - $rect.Top
    if ($w -le 0 -or $h -le 0) { return $null }
    $pf = [System.Drawing.Imaging.PixelFormat]::Format32bppArgb
    $bmp = [System.Drawing.Bitmap]::new($w, $h, $pf)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [RsT48Ui]::PrintWindow($hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    $g.Dispose()
    if (-not $ok) { $bmp.Dispose(); return $null }
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $ratio = -1.0
    $locked = $null
    try {
        $r = [System.Drawing.Rectangle]::new(0, 0, $w, $h)
        $locked = $bmp.LockBits($r, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, $pf)
        $bytes = [byte[]]::new($locked.Stride * $h)
        [System.Runtime.InteropServices.Marshal]::Copy($locked.Scan0, $bytes, 0, $bytes.Length)
        $ratio = [RsT48Ui]::BrightRatio32($bytes, $w, $h, $locked.Stride, $step, 0.02, 0.22, 0.98, 0.90)
    } finally {
        if ($locked) { $bmp.UnlockBits($locked) }
        $bmp.Dispose()
    }
    return [pscustomobject]@{ Ratio = $ratio; W = $w; H = $h; Path = $path }
}

# ============================================================================
# 4. 起隔离实例（可见启动），ShowWindow + SetForegroundWindow
# ============================================================================
$origEnv = @{}
foreach ($n in @('RUST_SEEK_INSTANCE_SUFFIX', 'RUST_SEEK_TEST_ISOLATED', 'RUST_SEEK_READONLY', 'RUST_SEEK_NO_UPDATE',
    'RUST_SEEK_STATE_DIR', 'RUST_SEEK_FRAME_LOG', 'RUST_SEEK_FRECENCY_PATH', 'LOCALAPPDATA')) {
    $origEnv[$n] = [Environment]::GetEnvironmentVariable($n, 'Process')
}
# 用户实例/真实数据基线（用于「没碰用户实例 / 没写真实 prefs」的复核）
$realLocalAppData = $origEnv['LOCALAPPDATA']
if (-not $realLocalAppData) { $realLocalAppData = $env:LOCALAPPDATA }
$realPrefs = Join-Path $realLocalAppData 'rust-seek/prefs.json'
$realPrefsBefore = $null
if (Test-Path $realPrefs) {
    $it = Get-Item $realPrefs
    $realPrefsBefore = [pscustomobject]@{ Mtime = $it.LastWriteTimeUtc; Len = $it.Length }
}
$preexistingPids = @(Get-Process -Name 'rust-seek' -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)

# 预置 prefs：隔离 state dir 下的 prefs.json（dock_bottom=false 避免「失焦 300ms 自动收起」；
# onboarding_version=1 关掉引导条）。注意：这里不能预置查询词（见 P1）。
$prefsJson = [ordered]@{
    path_history       = @()
    pattern_history    = @()
    last_path          = $SearchRoot
    last_mode          = 'Filename'
    dock_bottom        = $false
    scope              = 'Folder'
    sort_key           = 'Path'
    ext_filter         = ''
    file_kind          = 'All'
    frecency_enabled   = $true
    fuzzy_enabled      = $true
    onboarding_version = 1
} | ConvertTo-Json -Compress
[System.IO.File]::WriteAllText((Join-Path $stateDir 'prefs.json'), $prefsJson, [System.Text.UTF8Encoding]::new($false))

$env:RUST_SEEK_INSTANCE_SUFFIX = $Suffix
$env:RUST_SEEK_TEST_ISOLATED = '1'
$env:RUST_SEEK_READONLY = '1'
$env:RUST_SEEK_NO_UPDATE = '1'
$env:RUST_SEEK_STATE_DIR = $stateDir
$env:RUST_SEEK_FRAME_LOG = $frameLog
$env:RUST_SEEK_FRECENCY_PATH = (Join-Path $WorkDir 'frecency.json')
$env:LOCALAPPDATA = $lapDir

$proc = $null
$hwnd = [IntPtr]::Zero
$ratioEmpty = -1.0
$ratioResult = -1.0
$driveAttempts = 0
$cliCount = -1
$p50 = 0; $p95 = 0; $maxUs = 0; $framesDelta = 0; $hiddenDelta = 0

try {
    # 可见启动（不带 --hidden；原因见 .DESCRIPTION），随后仍按任务卡 ShowWindow/SetForegroundWindow
    $proc = Start-Process -FilePath $ExePath -PassThru
    Add-Row 'PASS' '隔离实例已启动（可见启动 + 唯一 suffix）' ("pid={0} suffix={1} exe_sha={2}" -f $proc.Id, $Suffix, $exeSha.Substring(0, 16))

    $deadline = (Get-Date).AddSeconds(25)
    while ((Get-Date) -lt $deadline -and $hwnd -eq [IntPtr]::Zero) {
        $hwnd = [RsT48Ui]::FindMainWindow($proc.Id)
        if ($hwnd -eq [IntPtr]::Zero) { Start-Sleep -Milliseconds 300 }
    }
    if ($hwnd -eq [IntPtr]::Zero) { throw "25 s 内没找到主窗口（pid=$($proc.Id)）" }

    [void][RsT48Ui]::ShowWindow($hwnd, $SW_SHOW)
    $posOk = [RsT48Ui]::SetWindowPos($hwnd, [IntPtr]::Zero, 0, 0, 0, 0, ($SWP_SHOWWINDOW -bor $SWP_NOMOVE -bor $SWP_NOSIZE))
    $fgOk = [RsT48Ui]::SetForegroundWindow($hwnd)
    Start-Sleep -Milliseconds 800
    $visible = [RsT48Ui]::IsWindowVisible($hwnd)
    $fgNow = ([RsT48Ui]::GetForegroundWindow() -eq $hwnd)
    $rect = New-Object RsT48Ui+RECT
    [void][RsT48Ui]::GetWindowRect($hwnd, [ref]$rect)
    $crect = New-Object RsT48Ui+RECT
    [void][RsT48Ui]::GetClientRect($hwnd, [ref]$crect)
    $winW = $rect.Right - $rect.Left; $winH = $rect.Bottom - $rect.Top
    $cliW = $crect.Right - $crect.Left; $cliH = $crect.Bottom - $crect.Top
    if ($visible) {
        Add-Row 'PASS' '窗口可见（ShowWindow SW_SHOW + SWP_SHOWWINDOW）' ("hwnd=0x{0:X} pos_ok={1} fg_ok={2} fg_now={3} window={4}x{5} client={6}x{7}" -f $hwnd.ToInt64(), $posOk, $fgOk, $fgNow, $winW, $winH, $cliW, $cliH)
    } else {
        throw ("ShowWindow 后窗口仍不可见（hwnd=0x{0:X}）" -f $hwnd.ToInt64())
    }
    if (-not $fgNow) { Add-Warn 'SetForegroundWindow 未生效（前台锁/非交互会话），已用 prefs.dock_bottom=false 规避失焦自动收起；帧测量不受影响' }

    # 等帧日志出现 + 稳定期
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline -and -not (Test-Path $frameLog)) { Start-Sleep -Milliseconds 300 }
    if (-not (Test-Path $frameLog)) { throw "帧日志未生成：$frameLog（RUST_SEEK_FRAME_LOG 未生效？）" }
    Start-Sleep -Seconds $StableSec
    $f0 = Read-Frames
    if ($null -eq $f0) { throw "帧日志不是合法 JSON：$frameLog" }
    Add-Row 'PASS' '帧日志已建立（稳定期结束）' ("frames={0} hidden={1} uptime_ms={2} p50={3}us p95={4}us" -f $f0.frames, $f0.hidden_frames, $f0.uptime_ms, $f0.frame_p50_us, $f0.frame_p95_us)

    # 空结果基线截图（用于结果区亮像素占比对照）
    $shotEmpty = Join-Path $shotDir 'results-empty.png'
    $shotEmptyRes = Save-ShotAndRatio -hwnd $hwnd -path $shotEmpty
    if ($shotEmptyRes) {
        $ratioEmpty = $shotEmptyRes.Ratio
        Add-Row 'PASS' '空结果基线截图（PrintWindow）' ("{0}；结果区亮像素占比={1:P2}" -f $shotEmpty, $ratioEmpty)
    } else {
        Add-Row 'FAIL' '窗口截图失败（PrintWindow）' $shotEmpty
    }

    # ------------------------------------------------------------------
    # 5. 驱动「带结果」（P3 替身）：窗口消息注入关键词 + Enter 兜底
    # ------------------------------------------------------------------
    if ($NoDrive) {
        Add-Row 'SKIP' 'P3 结果驱动（-NoDrive）' '未注入关键词，本轮只测可见空结果帧'
    } else {
        $driveAttempts = 1
        # 只注入一次关键词：不要重打/补发 Enter（Enter 在结果已存在时会打开文件，拉默认程序/OpenWith
        # 对话框并卡住 PrintWindow；实测踩过）。文件夹范围已开 live search（输入即搜），
        # 但首次搜索要遍历整个目录 + 容错打分，给足 24 × 1.5 s = 36 s。
        Move-Pointer $hwnd 160 14
        Start-Sleep -Milliseconds 150
        foreach ($ch in $Pattern.ToCharArray()) { Send-CharToWindow $hwnd $ch }
        Start-Sleep -Milliseconds 800
        for ($poll = 0; $poll -lt 24; $poll++) {
            Start-Sleep -Milliseconds 1500
            Move-Pointer $hwnd (200 + $poll * 13) (160 + $poll * 7)
            $shotTry = Join-Path $shotDir 'results-during.png'
            $tryRes = Save-ShotAndRatio -hwnd $hwnd -path $shotTry
            if ($tryRes) {
                $ratioResult = $tryRes.Ratio
                $need = [Math]::Max($MinResultRatio, $ratioEmpty * 4)
                if ($ratioResult -gt 0 -and $ratioResult -ge $need) { break }
            }
        }
        $need = [Math]::Max($MinResultRatio, $ratioEmpty * 4)
        if ($ratioResult -gt 0 -and $ratioResult -ge $need) {
            $shotFinal = Join-Path $shotDir 'results-ok.png'
            [void](Save-ShotAndRatio -hwnd $hwnd -path $shotFinal)
            Add-Row 'PASS' 'P3 结果列表已填充（窗口消息注入，替身路径）' ("pattern='{0}' 尝试={1} 次；结果区亮像素占比 {2:P2} → {3:P2}；截图 {4}" -f $Pattern, $driveAttempts, $ratioEmpty, $ratioResult, $shotFinal)
        } else {
            $shotFail = Join-Path $shotDir 'results-fail.png'
            [void](Save-ShotAndRatio -hwnd $hwnd -path $shotFail)
            Add-Warn ("结果区亮像素占比未越过阈值（empty={0:P2} now={1:P2}），带结果的 P95 未成立，见截图 {2}" -f $ratioEmpty, $ratioResult, $shotFail)
            Add-Row 'FAIL' 'P3 结果列表未填充（注入未生效）' ("尝试={0} 次 empty_ratio={1:P3} got_ratio={2:P3} 截图={3}" -f $driveAttempts, $ratioEmpty, $ratioResult, $shotFail)
        }
    }

    # ------------------------------------------------------------------
    # 6. 帧测量：可见态下持续投递鼠标移动驱动重绘（egui 静止不重绘）
    # ------------------------------------------------------------------
    $fPre = Read-Frames
    $framesPre = [int64]$fPre.frames
    $hiddenPre = [int64]$fPre.hidden_frames
    $measureDeadline = (Get-Date).AddSeconds($MeasureSec)
    $i = 0
    while ((Get-Date) -lt $measureDeadline) {
        $x = 120 + (($i * 37) % 640)
        $y = 130 + (($i * 23) % 360)
        Move-Pointer $hwnd $x $y
        $i++
        Start-Sleep -Milliseconds 40
    }
    # 强制刷新帧日志：等过一个 2 s 落盘周期后补两帧
    Start-Sleep -Milliseconds 2200
    Move-Pointer $hwnd 300 300
    Start-Sleep -Milliseconds 150
    Move-Pointer $hwnd 320 320
    Start-Sleep -Milliseconds 500
    $f1 = Read-Frames
    if ($null -eq $f1) { throw "测量期间帧日志不可读：$frameLog" }
    $framesDelta = [int64]$f1.frames - $framesPre
    $hiddenDelta = [int64]$f1.hidden_frames - $hiddenPre
    $p50 = [int]$f1.frame_p50_us; $p95 = [int]$f1.frame_p95_us; $maxUs = [int]$f1.frame_max_us
    $rowPx = 22.0 * ($winW / 900.0)
    $areaPx = $winH * (0.90 - 0.22)
    $estRows = [Math]::Floor($areaPx / [Math]::Max($rowPx, 1.0))
    Add-Row 'INFO' '帧样本' ("测量窗口 {0}s（鼠标移动驱动 {1} 次）frames={2} → {3}（Δ{4}）hiddenΔ={5} uptime={6}ms" -f $MeasureSec, $i, $framesPre, $f1.frames, $framesDelta, $hiddenDelta, $f1.uptime_ms)
    Add-Row 'INFO' 'P50 / P95 / max' ("p50={0}us ({1:N2}ms) p95={2}us ({3:N2}ms) max={4}us ({5:N2}ms)" -f $p50, ($p50 / 1000.0), $p95, ($p95 / 1000.0), $maxUs, ($maxUs / 1000.0))
    Add-Row 'INFO' '可见行数估计' ("约 {0} 行（窗口高 {1}px、行高 22pt×scale={2:N1}px、结果区 {3:N0}px）" -f $estRows, $winH, $rowPx, $areaPx)

    if ($framesDelta -ge $MinFrames) { Add-Row 'PASS' ("帧样本量 >= {0}" -f $MinFrames) "Δframes=$framesDelta" }
    else { Add-Row 'FAIL' ("帧样本量不足（< {0}），P95 不可信" -f $MinFrames) "Δframes=$framesDelta；检查窗口是否被遮挡/失焦收起" }
    if ($p95 -gt 0 -and $p95 -le $P95LimitUs) { Add-Row 'PASS' ("可见态单帧 P95 <= {0} us (16 ms)" -f $P95LimitUs) ("p95={0}us" -f $p95) }
    elseif ($p95 -le 0) { Add-Row 'FAIL' '可见态单帧 P95 不可用（样本为 0）' ("p95={0}" -f $p95) }
    else { Add-Row 'FAIL' ("可见态单帧 P95 超过 {0} us (16 ms)" -f $P95LimitUs) ("p95={0}us ({1:N2}ms)；瓶颈线索见 docs/optimization/M4-progress.md 的 T4.8 小节" -f $p95, ($p95 / 1000.0)) }
    if ($hiddenDelta -eq 0) { Add-Row 'PASS' '测量期间窗口全程可见（hidden_frames 未增长）' "hiddenΔ=$hiddenDelta" }
    else { Add-Row 'FAIL' '测量期间窗口进入过隐藏态，测量口径失效' "hiddenΔ=$hiddenDelta（失焦自动收起？）" }
    if (-not [RsT48Ui]::IsWindowVisible($hwnd)) { Add-Row 'FAIL' '测量结束时窗口已不可见' '' }

    # ------------------------------------------------------------------
    # 7. 直接调用查询（CLI）交叉计数：证明「带结果」的数据面成立
    # ------------------------------------------------------------------
    if (Test-Path $seekExe) {
        try {
            $cliOut = & $seekExe --search $Pattern --roots $SearchRoot --count --budget 8000 2>$null
            $cliExit = $LASTEXITCODE
            $cliText = ($cliOut | Out-String).Trim()
            if ($cliText -match '(\d+)') { $cliCount = [int]$Matches[1] }
            if ($cliExit -eq 0 -and $cliCount -gt 0) {
                Add-Row 'PASS' 'CLI 交叉计数：同一 pattern/root 命中 > 0' ("seek --search {0} --roots {1} --count → {2}（exit={3}）" -f $Pattern, $SearchRoot, $cliCount, $cliExit)
            } else {
                Add-Row 'FAIL' 'CLI 交叉计数为 0 / 失败' ("output='{0}' exit={1}" -f $cliText, $cliExit)
            }
        } catch {
            Add-Row 'FAIL' 'CLI 交叉计数执行异常' $_.Exception.Message
        }
    } else {
        Add-Row 'SKIP' 'CLI 交叉计数（同目录无 seek.exe）' $seekExe
    }
}
catch {
    Add-Row 'FAIL' '运行时异常' $_.Exception.Message
}
finally {
    # 只杀自己的 PID
    if ($proc -and -not $proc.HasExited) {
        try { Stop-Process -Id $proc.Id -Force -ErrorAction Stop; Start-Sleep -Milliseconds 600 } catch { Add-Warn ("停止自建实例失败：{0}" -f $_.Exception.Message) }
        $proc.Refresh()
        if (-not $proc.HasExited) { Add-Warn ("自建实例 pid={0} 未确认退出" -f $proc.Id) }
    }
    # 还原环境变量
    foreach ($n in $origEnv.Keys) {
        if ($null -eq $origEnv[$n]) { Remove-Item "Env:$n" -ErrorAction SilentlyContinue }
        else { [Environment]::SetEnvironmentVariable($n, $origEnv[$n], 'Process') }
    }

    # 安全复核：用户实例仍在 + 真实 prefs 没被动
    if ($preexistingPids.Count -gt 0) {
        $alive = @($preexistingPids | Where-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue })
        if ($alive.Count -eq $preexistingPids.Count) {
            Add-Row 'PASS' '启动前已存在的 rust-seek 实例全部仍在（未误杀用户实例）' ("pids={0}" -f ($preexistingPids -join ','))
        } else {
            Add-Warn ("启动前存在的实例有 {0} 个已消失（可能用户自己退出）：{1}" -f ($preexistingPids.Count - $alive.Count), (($preexistingPids | Where-Object { $_ -notin $alive }) -join ','))
            Add-Row 'WARN' '启动前已存在的 rust-seek 实例有消失（非本脚本所杀）' ''
        }
    } else {
        Add-Row 'SKIP' '启动前无 rust-seek 实例（无用户实例可复核）' ''
    }
    $prefsTouched = $false
    if (Test-Path $realPrefs) {
        $after = Get-Item $realPrefs
        if ($realPrefsBefore) {
            if ($after.LastWriteTimeUtc -ne $realPrefsBefore.Mtime -or $after.Length -ne $realPrefsBefore.Len) { $prefsTouched = $true }
        } else { $prefsTouched = $true }
    }
    if ($prefsTouched) { Add-Row 'FAIL' '真实用户 prefs.json 被改动' $realPrefs }
    else { Add-Row 'PASS' '真实用户 prefs.json 未被写（隔离 LOCALAPPDATA/STATE_DIR）' ("{0} 未变（不存在也算未写）" -f $realPrefs) }

    # 诊断：失败时打印帧日志 + 进程状态
    $failsD = @($script:Rows | Where-Object { $_.Status -eq 'FAIL' })
    if ($failsD.Count -gt 0) {
        Write-Host ''
        Write-Host '=== 诊断 ===' -ForegroundColor Yellow
        Write-Host ("frame_log={0}" -f $frameLog)
        if (Test-Path $frameLog) { Write-Host ('frames.json: ' + ((Get-Content $frameLog -Raw).Trim())) }
        if ($proc) { Write-Host ("instance: pid={0} exited={1}" -f $proc.Id, $proc.HasExited) }
        if ($hwnd -ne [IntPtr]::Zero) { Write-Host ("window: hwnd=0x{0:X} visible={1}" -f $hwnd.ToInt64(), [RsT48Ui]::IsWindowVisible($hwnd)) }
        Write-Host ("state_dir={0}" -f $stateDir)
        Write-Host ("shots={0}" -f $shotDir)
        foreach ($w in $script:Warn) { Write-Host ("WARN: " + $w) -ForegroundColor Yellow }
    }
}

# ============================================================================
# 8. 输出 PASS/FAIL 表 + 复跑命令
# ============================================================================
Write-Host ''
Write-Host '=== rust-seek M4 · T4.8 验收（可见态带结果帧耗时 + 键盘链路） ===' -ForegroundColor Cyan
Write-Host ("exe   : {0}  (sha256={1}, mtime={2})" -f $ExePath, $exeSha.Substring(0, 16), $exeItem.LastWriteTimeUtc.ToString('u'))
Write-Host ("git   : {0}   workdir: {1}" -f $head, $WorkDir)
Write-Host ("env   : suffix={0} TEST_ISOLATED=1 READONLY=1 NO_UPDATE=1" -f $Suffix)
Write-Host ''
$script:Rows |
    Select-Object @{ n = 'STATUS'; e = { $_.Status } }, @{ n = 'CHECK'; e = { $_.Check } }, @{ n = 'DETAIL'; e = { $_.Detail } } |
    Format-Table -AutoSize -Wrap | Out-String -Width 220 | Write-Host
$fails = @($script:Rows | Where-Object { $_.Status -eq 'FAIL' })
$passes = @($script:Rows | Where-Object { $_.Status -eq 'PASS' })
$skips = @($script:Rows | Where-Object { $_.Status -eq 'SKIP' })
$color = if ($fails.Count -eq 0) { 'Green' } else { 'Red' }
Write-Host ("合计: PASS={0} FAIL={1} SKIP={2} WARN={3}" -f $passes.Count, $fails.Count, $skips.Count, $script:Warn.Count) -ForegroundColor $color
Write-Host ("产物: frames={0}  shots={1}  state={2}" -f $frameLog, $shotDir, $stateDir)
Write-Host ("复跑: pwsh {0}" -f $MyInvocation.MyCommand.Path)
if ($fails.Count -gt 0) {
    Write-Host ("RESULT: FAIL ({0} 项)" -f $fails.Count) -ForegroundColor Red
    exit 1
}
Write-Host 'RESULT: PASS' -ForegroundColor Green
exit 0
