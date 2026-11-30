#requires -Version 7.0
<#
.SYNOPSIS
    生成 rust-seek v7 索引缓存的合成索引（默认 600 万条目），供大规模查询基线（T1.5）使用。

.DESCRIPTION
    在 <OutDir>\rust-seek\index-v1.bin 生成一台合法缓存，供 rust-seek.exe 通过
    LOCALAPPDATA=<OutDir> 直接 mmap 载入（完全不碰真实缓存）。

    格式依据 src/index.rs：
      - MAGIC = b"RSKIDX\x07\x00"、HDR_V5 = 64、ITEM_BYTES = 32、DIR_BYTES = 16
        （index.rs:49、56-59、139-140、4280-4296）
      - 头 64B：magic[0..8] / built_unix[8..16] / blob_len[16..24] / count[24..32] /
        flags[32..40]（bit0=complete）/ dir_blob_len[40..48] / dir_count[48..56] / usn_count[56..64]
      - 载入路径：索引 4104-4155（blob -> pad8 -> items -> dir_blob -> pad8 -> dirs，末尾长度必须精确）
      - 条目布局：index.rs:169-204（path_off,path_len,name_off,name_len,size,mtime；目录 size 最高位 = ITEM_FLAG_DIR）
      - 缓存路径 = %LOCALAPPDATA%\rust-seek\index-v1.bin（index.rs:3929-3936）

    合成参数：
      - 路径形如 C:/syn/<d8>/<f8>.dat 与 D:/syn/<d8>/<f8>.dat，d8 = 8 位目录号，f8 = 8 位全局文件号；
      - 每个目录 1 条目录条目 + 约 FilesPerDir（默认 1000）条文件条目，两盘各占一半目录；
      - 目录条目路径是该目录文件路径的前缀短串，因此「目录条目先于其文件」且整体字符串升序；
      - 按升序直接顺序写出，不做任何排序（600 万条 Sort-Object 既慢又占内存）。

    生成后会读回做全量自洽校验：magic / 头字段 / 文件总长 / items 严格升序 / dirs 严格升序 /
    blob 全 ASCII（⇒ 合法 UTF-8）/ 条目形状与目录数一致。任何一条不符即失败退出。

    -Clean 只删除 <OutDir>\rust-seek 下本脚本产物（index-v1.bin 与 *.tmp），不动其它目录；
    默认保留数据供复跑。

.NOTES
    只写 -OutDir；禁止把 -OutDir 指向真实缓存目录（脚本自身会拒绝）。
    不做源码修改、不建库、不触碰运行中的 GUI。
#>
[CmdletBinding()]
param(
    [long]$Entries = 6000000,
    [string]$OutDir = 'F:\projects\rust-seek\target\synthetic',
    [int]$FilesPerDir = 1000,
    [long]$BuiltUnix = 0,
    [switch]$Clean
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$outFull   = [System.IO.Path]::GetFullPath($OutDir)
$cacheDir  = Join-Path $outFull 'rust-seek'
$cachePath = Join-Path $cacheDir 'index-v1.bin'

# ---- 安全护栏：绝不允许指向真实缓存（%LOCALAPPDATA%\rust-seek\index-v1.bin）----
$realLocal = [Environment]::GetEnvironmentVariable('LOCALAPPDATA')
$realCache = if ($realLocal) { [System.IO.Path]::GetFullPath((Join-Path $realLocal 'rust-seek\index-v1.bin')) } else { $null }
$realCacheDir = if ($realLocal) { [System.IO.Path]::GetFullPath((Join-Path $realLocal 'rust-seek')) } else { $null }
if ($realCache -and ($cachePath -eq $realCache)) {
    throw "拒绝执行：-OutDir 解析出的缓存路径就是真实缓存 $realCache（GUI 正在使用）"
}
if ($realCacheDir -and ($cacheDir -eq $realCacheDir)) {
    throw "拒绝执行：-OutDir 指向真实缓存目录 $realCacheDir"
}

function Get-FreeBytes([string]$path) {
    $root = [System.IO.Path]::GetPathRoot([System.IO.Path]::GetFullPath($path))
    $di = [System.IO.DriveInfo]::new($root)
    return [long]$di.AvailableFreeSpace
}
function Format-Bytes([long]$b) {
    if ($b -ge 1GB) { return ('{0:N2} GiB' -f ($b / 1GB)) }
    if ($b -ge 1MB) { return ('{0:N2} MiB' -f ($b / 1MB)) }
    return ('{0:N0} B' -f $b)
}

# ---- -Clean：只删 -OutDir\rust-seek 下本脚本产物 ----
if ($Clean) {
    Write-Host "[clean] 目标目录 = $cacheDir"
    if (-not (Test-Path -LiteralPath $cacheDir)) {
        Write-Host "[clean] 目录不存在，无需清理"
        Write-Host "[clean] OK"
        exit 0
    }
    $removed = 0L
    $items = Get-ChildItem -LiteralPath $cacheDir -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -eq 'index-v1.bin' -or $_.Name -like '*.tmp' }
    foreach ($f in $items) {
        $removed += $f.Length
        Write-Host ("[clean] remove {0}  {1}" -f (Format-Bytes $f.Length), $f.FullName)
        Remove-Item -LiteralPath $f.FullName -Force
    }
    if (-not $items) { Write-Host "[clean] 无可清理文件（仅忽略 index-v1.bin / *.tmp）" }
    Write-Host ("[clean] 释放 {0}；剩余空间 {1}" -f (Format-Bytes $removed), (Format-Bytes (Get-FreeBytes $outFull)))
    Write-Host "[clean] OK"
    exit 0
}

if ($Entries -lt 3) { throw "-Entries 必须 >= 3（当前 $Entries）" }
if ($FilesPerDir -lt 1) { throw "-FilesPerDir 必须 >= 1（当前 $FilesPerDir）" }
$per = [long]$FilesPerDir + 1
$nDirs = [long][math]::Ceiling([double]$Entries / [double]$per)
if ($nDirs -lt 2) { throw "-Entries 太小：目录数 $nDirs < 2（两盘各至少要 1 个目录，至少 2*(FilesPerDir+1) 条）" }
$files = [long]($Entries - $nDirs)
$blobLen = [long]($nDirs * 15 + $files * 28)
$itemsLen = [long]($Entries * 32)
$dirBlobLen = [long]($nDirs * 15)
$pad1 = [int](((8 - ((64 + $blobLen) % 8)) % 8))
$itemsStart = [long](64 + $blobLen + $pad1)
$dblobStart = [long]($itemsStart + $itemsLen)
$pad2 = [int](((8 - (($dblobStart + $dirBlobLen) % 8)) % 8))
$dirsStart = [long]($dblobStart + $dirBlobLen + $pad2)
$projTotal = [long]($dirsStart + $nDirs * 16)
$freeBefore = Get-FreeBytes $outFull
if ($projTotal -gt ($freeBefore - 200MB)) {
    throw ("磁盘空间不足：需要约 {0}，可用 {1}（保留 200 MiB 余量）" -f (Format-Bytes ([long]($projTotal * 1.05))), (Format-Bytes $freeBefore))
}
if ($BuiltUnix -le 0) { $BuiltUnix = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }

Write-Host "[make] OutDir      = $outFull"
Write-Host "[make] cache       = $cachePath"
Write-Host "[make] entries     = $Entries  (dirs=$nDirs, files=$files, files/dir≈$([math]::Round([double]$files / [double]$nDirs, 2)))"
Write-Host "[make] projected   = $(Format-Bytes $projTotal)  (blob=$(Format-Bytes $blobLen) items=$(Format-Bytes $itemsLen) dir_blob=$(Format-Bytes $dirBlobLen) pad1=$pad1 pad2=$pad2)"
Write-Host "[make] built_unix  = $BuiltUnix ($([DateTimeOffset]::FromUnixTimeSeconds($BuiltUnix).ToLocalTime().ToString('yyyy-MM-dd HH:mm:ss')))"
Write-Host "[make] disk free   = $(Format-Bytes $freeBefore)"

if (-not ('RustSeekSynthCache' -as [type])) {
    $csSource = @'

using System;
using System.IO;
using System.Text;

/// <summary>
/// 生成 rust-seek v7 索引缓存（RSKIDX 0x07 0x00）的合成索引，供大规模性能基准用。
/// 布局严格对齐 src/index.rs：64B 头 -> blob -> pad8 -> items(32B) -> dir_blob -> pad8 -> dirs(16B)。
/// 路径按字符串升序直接顺序写出（零填充定宽，不做排序）。
/// </summary>
public static class RustSeekSynthCache
{
    const int DIR_PATH_LEN = 15;   // "C:/syn/" + 8 位目录号
    const int FILE_PATH_LEN = 28;  // DIR_PATH_LEN + "/" + 8 位文件号 + ".dat"
    const ulong DIR_FLAG = 1UL << 63;

    static void PutDigits(byte[] b, int off, long v, int width)
    {
        for (int i = width - 1; i >= 0; i--) { b[off + i] = (byte)('0' + (int)(v % 10)); v /= 10; }
    }
    static void PutU32(byte[] b, int off, uint v)
    {
        b[off] = (byte)v; b[off + 1] = (byte)(v >> 8); b[off + 2] = (byte)(v >> 16); b[off + 3] = (byte)(v >> 24);
    }
    static void PutU64(byte[] b, int off, ulong v)
    {
        for (int i = 0; i < 8; i++) b[off + i] = (byte)(v >> (8 * i));
    }
    static uint GetU32(byte[] b, int off)
    {
        return (uint)(b[off] | (b[off + 1] << 8) | (b[off + 2] << 16) | (b[off + 3] << 24));
    }
    static ulong GetU64(byte[] b, int off)
    {
        ulong v = 0;
        for (int i = 7; i >= 0; i--) v = (v << 8) | b[off + i];
        return v;
    }
    static void PutDirPathBytes(byte[] b, int off, char drive, long dirIdx)
    {
        b[off] = (byte)drive; b[off + 1] = (byte)':'; b[off + 2] = (byte)'/';
        b[off + 3] = (byte)'s'; b[off + 4] = (byte)'y'; b[off + 5] = (byte)'n'; b[off + 6] = (byte)'/';
        PutDigits(b, off + 7, dirIdx, 8);
    }
    static void ReadExact(FileStream fs, byte[] buf, int len)
    {
        int got = 0;
        while (got < len)
        {
            int n = fs.Read(buf, got, len - got);
            if (n <= 0) throw new IOException("unexpected EOF: want " + len + " bytes, got " + got);
            got += n;
        }
    }

    /// <summary>写缓存。返回：0=总字节 1=目录数 2=文件条目数 3=blob 4=items 5=dir_blob 6=pad1 7=pad2 8=built_unix</summary>
    public static long[] Write(string path, long entries, int filesPerDirTarget, long builtUnix)
    {
        if (entries < 3) throw new ArgumentException("entries too small (min 3)");
        if (filesPerDirTarget < 1) throw new ArgumentException("filesPerDirTarget must be >= 1");
        long per = (long)filesPerDirTarget + 1L;
        long nDirs = (entries + per - 1) / per;
        if (nDirs < 2) throw new ArgumentException("dirs < 2: need at least 1 dir per drive (entries >= 2*(filesPerDir+1))");
        long files = entries - nDirs;
        long baseFiles = files / nDirs;
        long remFiles = files % nDirs;
        if (baseFiles < 0) throw new ArgumentException("bad entries/filesPerDir combination");

        long cDirs = nDirs / 2;
        long blobLen = nDirs * (long)DIR_PATH_LEN + files * (long)FILE_PATH_LEN;
        long itemsLen = entries * 32L;
        long dirBlobLen = nDirs * (long)DIR_PATH_LEN;
        int pad1 = (int)((8 - ((64 + blobLen) % 8)) % 8);
        long itemsStart = 64 + blobLen + pad1;
        long dblobStart = itemsStart + itemsLen;
        int pad2 = (int)((8 - ((dblobStart + dirBlobLen) % 8)) % 8);
        long dirsStart = dblobStart + dirBlobLen + pad2;
        long total = dirsStart + nDirs * 16L;

        string dir = Path.GetDirectoryName(Path.GetFullPath(path));
        if (!Directory.Exists(dir)) Directory.CreateDirectory(dir);

        using (FileStream fs = new FileStream(path, FileMode.Create, FileAccess.Write, FileShare.None, 1 << 20, FileOptions.SequentialScan))
        {
            byte[] h = new byte[64];
            h[0] = 0x52; h[1] = 0x53; h[2] = 0x4B; h[3] = 0x49; h[4] = 0x44; h[5] = 0x58; h[6] = 0x07; h[7] = 0x00;
            PutU64(h, 8, (ulong)builtUnix);
            PutU64(h, 16, (ulong)blobLen);
            PutU64(h, 24, (ulong)entries);
            PutU64(h, 32, 1UL);
            PutU64(h, 40, (ulong)dirBlobLen);
            PutU64(h, 48, (ulong)nDirs);
            PutU64(h, 56, 0UL);
            fs.Write(h, 0, 64);

            long gid = 0;
            for (long i = 0; i < nDirs; i++)
            {
                char drive = i < cDirs ? 'C' : 'D';
                long n = baseFiles + (i < remFiles ? 1 : 0);
                byte[] buf = new byte[(int)(DIR_PATH_LEN + n * FILE_PATH_LEN)];
                PutDirPathBytes(buf, 0, drive, i);
                int pos = DIR_PATH_LEN;
                for (long k = 0; k < n; k++, gid++)
                {
                    Buffer.BlockCopy(buf, 0, buf, pos, DIR_PATH_LEN);
                    buf[pos + DIR_PATH_LEN] = (byte)'/';
                    PutDigits(buf, pos + DIR_PATH_LEN + 1, gid, 8);
                    buf[pos + DIR_PATH_LEN + 9] = (byte)'.';
                    buf[pos + DIR_PATH_LEN + 10] = (byte)'d';
                    buf[pos + DIR_PATH_LEN + 11] = (byte)'a';
                    buf[pos + DIR_PATH_LEN + 12] = (byte)'t';
                    pos += FILE_PATH_LEN;
                }
                fs.Write(buf, 0, buf.Length);
            }
            for (int i = 0; i < pad1; i++) fs.WriteByte(0);

            long off = 0;
            gid = 0;
            for (long i = 0; i < nDirs; i++)
            {
                long n = baseFiles + (i < remFiles ? 1 : 0);
                byte[] buf = new byte[(int)(32 + n * 32)];
                int p = 0;
                PutU32(buf, p, (uint)off);
                PutU32(buf, p + 4, DIR_PATH_LEN);
                PutU32(buf, p + 8, (uint)(off + 7));
                PutU32(buf, p + 12, 8);
                PutU64(buf, p + 16, DIR_FLAG);
                PutU64(buf, p + 24, (ulong)builtUnix);
                p += 32;
                off += DIR_PATH_LEN;
                for (long k = 0; k < n; k++, gid++)
                {
                    PutU32(buf, p, (uint)off);
                    PutU32(buf, p + 4, FILE_PATH_LEN);
                    PutU32(buf, p + 8, (uint)(off + DIR_PATH_LEN + 1));
                    PutU32(buf, p + 12, 12);
                    PutU64(buf, p + 16, 1024UL);
                    PutU64(buf, p + 24, (ulong)builtUnix);
                    p += 32;
                    off += FILE_PATH_LEN;
                }
                fs.Write(buf, 0, buf.Length);
            }
            if (gid != files) throw new Exception("internal: gid " + gid + " != files " + files);

            byte[] dblob = new byte[(int)dirBlobLen];
            for (long i = 0; i < nDirs; i++)
            {
                char drive = i < cDirs ? 'C' : 'D';
                PutDirPathBytes(dblob, (int)(i * DIR_PATH_LEN), drive, i);
            }
            fs.Write(dblob, 0, dblob.Length);
            for (int i = 0; i < pad2; i++) fs.WriteByte(0);

            byte[] dirs = new byte[(int)(nDirs * 16L)];
            for (long i = 0; i < nDirs; i++)
            {
                int p = (int)(i * 16L);
                PutU32(dirs, p, (uint)(i * DIR_PATH_LEN));
                PutU32(dirs, p + 4, DIR_PATH_LEN);
                PutU64(dirs, p + 8, (ulong)builtUnix);
            }
            fs.Write(dirs, 0, dirs.Length);
            fs.Flush(true);
        }
        return new long[] { total, nDirs, files, blobLen, itemsLen, dirBlobLen, pad1, pad2, builtUnix };
    }

    static int Cmp(byte[] a, int ai, int alen, byte[] b, int bi, int blen)
    {
        int n = Math.Min(alen, blen);
        for (int i = 0; i < n; i++) { int d = a[ai + i] - b[bi + i]; if (d != 0) return d; }
        return alen - blen;
    }

    /// <summary>读回文件做完整自洽校验；任何不一致抛异常，否则返回可打印的检查行。</summary>
    public static string[] Verify(string path, long expectedEntries)
    {
        var lines = new System.Collections.Generic.List<string>();
        long len = new FileInfo(path).Length;
        using (FileStream fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 20, FileOptions.SequentialScan))
        {
            byte[] h = new byte[64];
            ReadExact(fs, h, 64);
            if (h[0] != 0x52 || h[1] != 0x53 || h[2] != 0x4B || h[3] != 0x49 || h[4] != 0x44 || h[5] != 0x58 || h[6] != 0x07 || h[7] != 0x00)
                throw new Exception("magic != RSKIDX 07 00");
            lines.Add("magic = 52 53 4B 49 44 58 07 00 (RSKIDX v7)  OK");
            long built = (long)GetU64(h, 8);
            long blobLen = (long)GetU64(h, 16);
            long count = (long)GetU64(h, 24);
            ulong flags = GetU64(h, 32);
            long dirBlobLen = (long)GetU64(h, 40);
            long dirCount = (long)GetU64(h, 48);
            long usnCount = (long)GetU64(h, 56);
            lines.Add("built_unix = " + built + " (" + DateTimeOffset.FromUnixTimeSeconds(built).ToLocalTime().ToString("yyyy-MM-dd HH:mm:ss") + ")");
            lines.Add("blob_len = " + blobLen + " / item_count = " + count + " / flags = " + flags + " (bit0 complete = " + ((flags & 1) == 1) + ")");
            lines.Add("dir_blob_len = " + dirBlobLen + " / dir_count = " + dirCount + " / usn_count = " + usnCount);
            if (expectedEntries > 0 && count != expectedEntries) throw new Exception("item_count " + count + " != expected " + expectedEntries);
            if ((flags & 1) != 1) throw new Exception("flags bit0 (complete) not set");
            if (usnCount != 0) throw new Exception("usn_count != 0");
            if (dirCount < 2) throw new Exception("dir_count < 2");
            if (count * 32L > int.MaxValue) throw new Exception("items block too large for this verifier");

            int pad1 = (int)((8 - ((64 + blobLen) % 8)) % 8);
            long itemsStart = 64 + blobLen + pad1;
            long dblobStart = itemsStart + count * 32L;
            int pad2 = (int)((8 - ((dblobStart + dirBlobLen) % 8)) % 8);
            long dirsStart = dblobStart + dirBlobLen + pad2;
            long dirsEnd = dirsStart + dirCount * 16L;
            lines.Add("layout: pad1 = " + pad1 + " / items_start = " + itemsStart + " / dir_blob_start = " + dblobStart + " / pad2 = " + pad2 + " / dirs_start = " + dirsStart + " / dirs_end = " + dirsEnd);
            if (dirsEnd != len) throw new Exception("file length " + len + " != dirs end " + dirsEnd);
            lines.Add("file length self-consistent = " + len + " B  OK");

            if (blobLen > int.MaxValue) throw new Exception("blob too large");
            byte[] blob = new byte[(int)blobLen];
            ReadExact(fs, blob, (int)blobLen);
            for (long i = 0; i < blobLen; i++)
                if (blob[i] >= 0x80) throw new Exception("blob byte " + i + " is not ASCII");

            if (pad1 > 0) { byte[] skip1 = new byte[pad1]; ReadExact(fs, skip1, pad1); }
            byte[] items = new byte[(int)(count * 32L)];
            ReadExact(fs, items, items.Length);
            byte[] prev = new byte[FILE_PATH_LEN + 8];
            int prevLen = 0;
            long dirItems = 0;
            long fileItems = 0;
            for (long i = 0; i < count; i++)
            {
                int o = (int)(i * 32L);
                long po = GetU32(items, o), pl = GetU32(items, o + 4);
                long no = GetU32(items, o + 8), nl = GetU32(items, o + 12);
                ulong sz = GetU64(items, o + 16);
                if (po + pl > blobLen) throw new Exception("item[" + i + "] path out of blob");
                if (no < po || no + nl > po + pl) throw new Exception("item[" + i + "] name out of path");
                if (blob[po + 1] != (byte)':' || blob[po + 2] != (byte)'/' || blob[po + 3] != (byte)'s' || blob[po + 4] != (byte)'y' || blob[po + 5] != (byte)'n' || blob[po + 6] != (byte)'/')
                    throw new Exception("item[" + i + "] path prefix is not <drive>:/syn/");
                for (long k = 0; k < nl; k++) if (blob[no + k] == (byte)'/') throw new Exception("item[" + i + "] name contains /");
                bool isDir = (sz & DIR_FLAG) != 0;
                if (isDir) { dirItems++; if (nl != 8 || pl != DIR_PATH_LEN) throw new Exception("item[" + i + "] bad dir-item shape"); }
                else { fileItems++; if (nl != 12 || pl != FILE_PATH_LEN) throw new Exception("item[" + i + "] bad file-item shape"); }
                if (prevLen > 0)
                {
                    int c = Cmp(blob, (int)po, (int)pl, prev, 0, prevLen);
                    if (c <= 0) throw new Exception("items not strictly ascending at item[" + i + "]");
                }
                Buffer.BlockCopy(blob, (int)po, prev, 0, (int)pl);
                prevLen = (int)pl;
            }
            if (dirItems != dirCount) throw new Exception("dir items " + dirItems + " != dir_count " + dirCount);
            if (dirItems + fileItems != count) throw new Exception("dir+file items != item_count");
            string firstPath = Encoding.ASCII.GetString(blob, 0, (int)GetU32(items, 4));
            int lastOff = (int)((count - 1) * 32L);
            string lastPath = Encoding.ASCII.GetString(blob, (int)GetU32(items, lastOff), (int)GetU32(items, lastOff + 4));
            lines.Add("blob ASCII-only (=> valid UTF-8)  OK");
            lines.Add("items strictly ascending  OK (" + count + " items: dirs " + dirItems + " + files " + fileItems + ")");
            lines.Add("first item = " + firstPath);
            lines.Add("last  item = " + lastPath);

            if (dirBlobLen > int.MaxValue) throw new Exception("dir_blob too large");
            byte[] dblob = new byte[(int)dirBlobLen];
            ReadExact(fs, dblob, (int)dirBlobLen);
            for (long i = 0; i < dirBlobLen; i++)
                if (dblob[i] >= 0x80) throw new Exception("dir_blob byte " + i + " is not ASCII");
            if (pad2 > 0) { byte[] skip2 = new byte[pad2]; ReadExact(fs, skip2, pad2); }
            byte[] dirs = new byte[(int)(dirCount * 16L)];
            ReadExact(fs, dirs, dirs.Length);
            int dprevOff = 0, dprevLen = 0;
            for (long i = 0; i < dirCount; i++)
            {
                int o = (int)(i * 16L);
                long po = GetU32(dirs, o), pl = GetU32(dirs, o + 4);
                if (po + pl > dirBlobLen) throw new Exception("dirs[" + i + "] out of dir_blob");
                if (dprevLen > 0 && Cmp(dblob, (int)po, (int)pl, dblob, dprevOff, dprevLen) <= 0)
                    throw new Exception("dirs not strictly ascending at dirs[" + i + "]");
                dprevOff = (int)po; dprevLen = (int)pl;
            }
            lines.Add("dirs strictly ascending  OK (" + dirCount + " dirs)");
            if (fs.Position != len) throw new Exception("trailing bytes after dirs");
        }
        return lines.ToArray();
    }
}

'@
    Write-Host "[make] 编译内嵌 C# 写入器（Add-Type）..."
    Add-Type -TypeDefinition $csSource -Language CSharp -ErrorAction Stop
}

$sw = [System.Diagnostics.Stopwatch]::StartNew()
$res = [RustSeekSynthCache]::Write($cachePath, [long]$Entries, [int]$FilesPerDir, [long]$BuiltUnix)
$sw.Stop()
$genMs = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)

if ($res[0] -ne $projTotal) { throw "写入器自报字节数 $($res[0]) 与投影 $projTotal 不一致" }

$fi = Get-Item -LiteralPath $cachePath
Write-Host "[make] wrote       = $($fi.Length) B ($(Format-Bytes $fi.Length)) in $genMs ms"

# ---- 读回全量校验 ----
Write-Host "[verify] 读回文件做自洽校验..."
$vsw = [System.Diagnostics.Stopwatch]::StartNew()
$lines = [RustSeekSynthCache]::Verify($cachePath, [long]$Entries)
$vsw.Stop()
foreach ($l in $lines) { Write-Host "[verify] $l" }
Write-Host ("[verify] 校验耗时 {0} ms" -f [math]::Round($vsw.Elapsed.TotalMilliseconds, 1))
Write-Host "[verify] ALL CHECKS OK"

$sha = (Get-FileHash -LiteralPath $cachePath -Algorithm SHA256).Hash
$freeAfter = Get-FreeBytes $outFull
Write-Host "[make] sha256      = $sha"
Write-Host "[make] disk free   = $(Format-Bytes $freeAfter)（消耗 $(Format-Bytes ($freeBefore - $freeAfter))）"
Write-Host "[make] 用法：设置子进程 LOCALAPPDATA=$outFull 即可让它读到这份合成缓存"
Write-Host "[make] OK"
exit 0
