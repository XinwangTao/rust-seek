//! T4.2 · 搜索面板快速预览（右侧抽屉的内容读取器）。
//!
//! 设计要点：
//! 1. **UI 线程零文件 I/O**：所有读取/图片解码都在后台 worker 线程里做，UI 只通过
//!    mpsc try_recv 取结果（每帧一次、非阻塞）。
//! 2. **可测**：`read_preview(path)` 是普通函数，单测直接调用（不依赖 egui/窗口）；
//!    worker 只是它的线程壳。
//! 3. **有界**：文本最多读 64 KB / 显示 60 行；图片只解码 PNG、最长边压到 512 px、
//!    解码前先按像素数拒绝超大图；目录最多列 20 项。
//!
//! 渲染（纹理上传、等宽文本、目录列表）在 app.rs；本模块不依赖 egui。

use std::io::Read;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};

/// 文本预览最多读取的字节数（前缀）。
pub const MAX_PREVIEW_BYTES: usize = 64 * 1024;

/// 文本预览最多显示的行数。
pub const MAX_PREVIEW_LINES: usize = 60;

/// 图片缩略图最长边（解码后在 worker 里降采样，避免把 4K 图整张贴成纹理）。
pub const MAX_THUMB_EDGE: u32 = 512;

/// 解码前拒绝的像素上限（64 M 像素 ≈ 256 MB RGBA，超出直接提示不预览）。
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;

/// 目录预览最多列出的直接子项。
pub const MAX_DIR_ENTRIES: usize = 20;

/// 图片扩展名（只用区分「PNG 可预览」与「其它图片格式不支持」）。
const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "ico", "tif", "tiff", "svg", "heic", "avif",
];

/// 目录里的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 预览内容（已完全脱离文件句柄，可直接交给 UI 渲染）。
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewKind {
    /// 文本/代码：已按行切开，最多 MAX_PREVIEW_LINES 行。
    Text { lines: Vec<String>, truncated: bool },
    /// PNG 解码并降采样后的 RGBA 像素（最长边 <= MAX_THUMB_EDGE）。
    Png { rgba: Vec<u8>, width: u32, height: u32 },
    /// 目录直接子项（最多 MAX_DIR_ENTRIES 项，按名称排序）。
    Dir { entries: Vec<DirEntryInfo> },
    /// 二进制 / 不支持的格式：不可预览，但给出原因与元数据。
    Other { reason: String },
    /// 读取失败（不存在/无权限）。
    Error { message: String },
}

/// 一次预览的完整结果（内容 + 元数据）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewData {
    /// 统一成正斜杠的完整路径（与搜索结果口径一致）。
    pub path: String,
    pub kind: PreviewKind,
    pub size: u64,
    pub modified: Option<std::time::SystemTime>,
}

impl PreviewData {
    fn new(path: &Path, kind: PreviewKind, size: u64, modified: Option<std::time::SystemTime>) -> Self {
        Self {
            path: path.to_string_lossy().replace('\\', "/"),
            kind,
            size,
            modified,
        }
    }
}

/// 二进制判定：前 8 KB 出现 NUL 直接判二进制；否则用「替换字符 + 控制字符」占比 > 10%。
///
/// 截断在 64 KB 边界可能切在多字节 UTF-8 中间，损失最多 1 个字符，占比远低于阈值，
/// 不会把大文本文件误判成二进制。
pub fn is_probably_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return true;
    }
    let text = String::from_utf8_lossy(bytes);
    let total = text.chars().count().max(1);
    let bad = text
        .chars()
        .filter(|c| *c == '\u{FFFD}' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
        .count();
    bad * 10 > total
}

/// 按行切分并按上限截断；返回 (行, 是否还有更多行)。
pub fn text_lines(text: &str, max_lines: usize) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    for line in text.lines() {
        if lines.len() >= max_lines {
            return (lines, true);
        }
        lines.push(line.to_string());
    }
    (lines, false)
}

/// 读取一个路径的预览内容。**会做文件 I/O**，只能在后台 worker（或单测）里调用。
pub fn read_preview(path: &Path) -> PreviewData {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return PreviewData::new(
                path,
                PreviewKind::Error {
                    message: format!("无法读取: {e}"),
                },
                0,
                None,
            )
        }
    };
    let size = meta.len();
    let modified = meta.modified().ok();

    if meta.is_dir() {
        let entries = list_dir(path);
        return PreviewData::new(path, PreviewKind::Dir { entries }, size, modified);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ext == "png" {
        return match decode_png_thumb(path) {
            Ok((rgba, width, height)) => PreviewData::new(
                path,
                PreviewKind::Png { rgba, width, height },
                size,
                modified,
            ),
            Err(reason) => PreviewData::new(path, PreviewKind::Other { reason }, size, modified),
        };
    }
    if IMAGE_EXTS.contains(&ext.as_str()) {
        return PreviewData::new(
            path,
            PreviewKind::Other {
                reason: format!("仅支持 PNG 预览（.{ext} 需要通用图片解码依赖）"),
            },
            size,
            modified,
        );
    }

    // 普通文件：读前缀 -> 二进制判定 -> 文本
    let prefix = match read_prefix(path, MAX_PREVIEW_BYTES) {
        Ok(b) => b,
        Err(e) => {
            return PreviewData::new(
                path,
                PreviewKind::Error {
                    message: format!("读取失败: {e}"),
                },
                size,
                modified,
            )
        }
    };
    if is_probably_binary(&prefix) {
        return PreviewData::new(
            path,
            PreviewKind::Other {
                reason: "二进制文件（检测到 NUL 或不可控字节）".to_string(),
            },
            size,
            modified,
        );
    }
    // 复用搜索侧的完整解码链（BOM / UTF-16 / UTF-8 / GBK / windows-1252）。
    // 之前这里只做 `from_utf8_lossy`：**GBK 中文 txt 与 UTF-16LE 文本会显示成乱码甚至被判二进制**，
    // 而同一份文件在搜索结果里能正常匹配中文 —— 两处口径必须一致。
    let text = crate::searcher::decode_text(&prefix);
    let (lines, more_lines) = text_lines(&text, MAX_PREVIEW_LINES);
    let truncated = more_lines || size > prefix.len() as u64;
    PreviewData::new(path, PreviewKind::Text { lines, truncated }, size, modified)
}

fn read_prefix(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(limit.min(8192));
    file.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn list_dir(path: &Path) -> Vec<DirEntryInfo> {
    let mut entries: Vec<DirEntryInfo> = Vec::new();
    let Ok(rd) = std::fs::read_dir(path) else {
        return entries;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir();
        let size = if is_dir {
            0
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        entries.push(DirEntryInfo { name, is_dir, size });
    }
    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
    entries.truncate(MAX_DIR_ENTRIES);
    entries
}

/// 解码 PNG 并降采样到 MAX_THUMB_EDGE。返回 (rgba, w, h) 或不可预览原因。
///
/// 先读文件头拿尺寸、按像素数拒绝超大图，再申请解码缓冲；用 png 自带的
/// 64 MB 解码上限兜底。只接受 8-bit（normalize_to_color8 后）常见颜色类型。
fn decode_png_thumb(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("打开失败: {e}"))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| format!("PNG 解析失败: {e}"))?;
    let (w, h) = {
        let info = reader.info();
        (info.width, info.height)
    };
    if w == 0 || h == 0 {
        return Err("空图片（尺寸为 0）".to_string());
    }
    if w as u64 * h as u64 > MAX_IMAGE_PIXELS {
        return Err(format!(
            "图片过大（{w}x{h}），超过 {} 像素上限",
            MAX_IMAGE_PIXELS
        ));
    }
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("PNG 输出缓冲无法确定")?];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("PNG 解码失败: {e}"))?;
    let (ow, oh) = (info.width, info.height);
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((ow as usize) * (oh as usize) * 4);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((ow as usize) * (oh as usize) * 4);
            for &g in &buf {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((ow as usize) * (oh as usize) * 4);
            for px in buf.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => return Err(format!("PNG 像素格式不支持: {other:?}（仅 8-bit 灰度/RGB/RGBA）")),
    };
    if rgba.len() != (ow as usize) * (oh as usize) * 4 {
        return Err("PNG 解码缓冲长度异常".to_string());
    }
    Ok(crate::clipboard::downscale_rgba(&rgba, ow, oh, MAX_THUMB_EDGE))
}

enum Command {
    Read { path: String, generation: u64 },
}

struct Reply {
    generation: u64,
    data: PreviewData,
}

/// 后台读取线程 + 请求通道。UI 侧只做 request / try_recv，不碰文件。
pub struct Worker {
    cmd_tx: Sender<Command>,
    data_rx: Receiver<Reply>,
    generation: u64,
}

impl Worker {
    /// 启动后台线程（app 在首次打开预览时才创建，不开预览就零线程/零文件 I/O）。
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let (data_tx, data_rx) = mpsc::channel::<Reply>();
        let _ = std::thread::Builder::new()
            .name("preview-worker".into())
            .spawn(move || {
                while let Ok(Command::Read { path, generation }) = cmd_rx.recv() {
                    let data = read_preview(Path::new(&path));
                    if data_tx.send(Reply { generation, data }).is_err() {
                        break;
                    }
                }
            });
        Self {
            cmd_tx,
            data_rx,
            generation: 0,
        }
    }

    /// 发起一次读取（返回本次 generation；旧响应在 try_recv 里被丢弃）。
    pub fn request(&mut self, path: &str) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        let _ = self.cmd_tx.send(Command::Read {
            path: path.to_string(),
            generation: self.generation,
        });
        self.generation
    }

    /// 取最新一次请求的结果（跳过旧 generation 的迟到响应），非阻塞。
    pub fn try_recv(&mut self) -> Option<PreviewData> {
        while let Ok(reply) = self.data_rx.try_recv() {
            if reply.generation == self.generation {
                return Some(reply.data);
            }
        }
        None
    }
}

impl Default for Worker {
    fn default() -> Self {
        Self::new()
    }
}

/// 测试/文档用：读取路径并只保留文件名（不暴露内部结构）。
#[allow(dead_code)]
pub fn preview_file_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "rust-seek-t42-preview-{}-{}-{}",
                tag,
                std::process::id(),
                nanos
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn write_test_png(path: &Path, w: u32, h: u32) {
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let data: Vec<u8> = (0..(w as usize * h as usize))
            .flat_map(|i| [(i % 251) as u8, 10, 20, 255])
            .collect();
        writer.write_image_data(&data).unwrap();
    }

    #[test]
    fn text_lines_truncates_and_keeps_order() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(text_lines(text, 10), (vec!["a".into(), "b".into(), "c".into(), "d".into()], false));
        // 恰好等于上限：不算截断
        assert_eq!(text_lines(text, 4).1, false);
        // 超过上限：截断且只留前 N 行
        let (lines, truncated) = text_lines(text, 2);
        assert_eq!(lines, vec!["a", "b"]);
        assert!(truncated);
        // CRLF 行尾不把 \r 带进 UI
        assert_eq!(text_lines("x\r\ny\r\n", 5).0, vec!["x", "y"]);
        // 空文本
        assert_eq!(text_lines("", 5), (Vec::<String>::new(), false));
    }

    #[test]
    fn binary_detection_handles_nul_and_text() {
        assert!(is_probably_binary(b"abc\0def"));
        assert!(!is_probably_binary(b"hello world\n"));
        assert!(!is_probably_binary("中文文本，正常 UTF-8\n".as_bytes()));
        assert!(!is_probably_binary(b""));
        // 大量控制字符（非 \n\r\t）判二进制
        let ctrl: Vec<u8> = (0..64).map(|i| if i % 2 == 0 { 1 } else { b'a' }).collect();
        assert!(is_probably_binary(&ctrl));
    }

    #[test]
    fn read_preview_text_limits_lines_and_bytes() {
        let dir = TempDir::new("text");
        // 70 行短文本：只显示 60 行并标记截断
        let body: String = (0..70).map(|i| format!("line {i}\n")).collect();
        let p = write_file(dir.path(), "many.txt", body.as_bytes());
        match read_preview(&p).kind {
            PreviewKind::Text { lines, truncated } => {
                assert_eq!(lines.len(), MAX_PREVIEW_LINES);
                assert!(truncated);
                assert_eq!(lines[0], "line 0");
                assert_eq!(lines[59], "line 59");
            }
            other => panic!("应为文本预览: {other:?}"),
        }

        // 单行超长文本：按 64 KB 读取前缀，行数 1、truncated=true
        let long = "x".repeat(MAX_PREVIEW_BYTES + 1000);
        let p2 = write_file(dir.path(), "long.txt", long.as_bytes());
        match read_preview(&p2).kind {
            PreviewKind::Text { lines, truncated } => {
                assert_eq!(lines.len(), 1);
                assert!(lines[0].len() <= MAX_PREVIEW_BYTES);
                assert!(truncated);
            }
            other => panic!("应为文本预览: {other:?}"),
        }

        // 小文件不截断
        let p3 = write_file(dir.path(), "small.rs", b"fn main() {}\n");
        match read_preview(&p3).kind {
            PreviewKind::Text { lines, truncated } => {
                assert_eq!(lines, vec!["fn main() {}"]);
                assert!(!truncated);
            }
            other => panic!("应为文本预览: {other:?}"),
        }
    }

    #[test]
    fn read_preview_binary_is_other_with_reason() {
        let dir = TempDir::new("bin");
        let p = write_file(dir.path(), "blob.bin", &[0u8, 1, 2, 3, 0, 255]);
        let data = read_preview(&p);
        assert_eq!(data.size, 6);
        assert!(data.modified.is_some());
        match data.kind {
            PreviewKind::Other { reason } => assert!(!reason.is_empty(), "必须给出不可预览原因"),
            other => panic!("二进制应为 Other: {other:?}"),
        }
    }

    #[test]
    fn read_preview_directory_lists_children_limited() {
        let dir = TempDir::new("dir");
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        write_file(&root, "b.txt", b"bb");
        write_file(&root, "a.txt", b"a");
        let data = read_preview(&root);
        assert_eq!(data.size, 0);
        match data.kind {
            PreviewKind::Dir { entries } => {
                assert_eq!(entries.len(), 3);
                // 排序稳定：a.txt, b.txt, sub
                assert_eq!(entries[0].name, "a.txt");
                assert!(!entries[0].is_dir);
                assert_eq!(entries[1].name, "b.txt");
                assert_eq!(entries[2].name, "sub");
                assert!(entries[2].is_dir);
            }
            other => panic!("目录应为 Dir: {other:?}"),
        }

        // 25 个文件：只列前 20
        let many = dir.path().join("many");
        std::fs::create_dir_all(&many).unwrap();
        for i in 0..25 {
            write_file(&many, &format!("f{i:02}.txt"), b"x");
        }
        match read_preview(&many).kind {
            PreviewKind::Dir { entries } => assert_eq!(entries.len(), MAX_DIR_ENTRIES),
            other => panic!("目录应为 Dir: {other:?}"),
        }
    }

    #[test]
    fn read_preview_png_decodes_to_rgba() {
        let dir = TempDir::new("png");
        let p = dir.path().join("tiny.png");
        write_test_png(&p, 2, 2);
        match read_preview(&p).kind {
            PreviewKind::Png { rgba, width, height } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!(rgba.len(), 2 * 2 * 4);
                assert_eq!(rgba[3], 255, "RGBA alpha 应为 255");
            }
            other => panic!("PNG 应为 Png: {other:?}"),
        }
    }

    #[test]
    fn read_preview_png_downscales_big_image() {
        let dir = TempDir::new("pngbig");
        let p = dir.path().join("wide.png");
        write_test_png(&p, 1024, 8);
        match read_preview(&p).kind {
            PreviewKind::Png { rgba, width, height } => {
                assert!(width <= MAX_THUMB_EDGE && height <= MAX_THUMB_EDGE);
                assert_eq!(width, MAX_THUMB_EDGE);
                assert_eq!(height, 4);
                assert_eq!(rgba.len(), (width as usize) * (height as usize) * 4);
            }
            other => panic!("PNG 应为 Png: {other:?}"),
        }
    }

    #[test]
    fn read_preview_non_png_image_is_unsupported_but_not_error() {
        let dir = TempDir::new("jpg");
        let p = write_file(dir.path(), "photo.jpg", &[0xFF, 0xD8, 0xFF, 0xE0]);
        match read_preview(&p).kind {
            PreviewKind::Other { reason } => {
                assert!(reason.contains("PNG"), "原因应说明只支持 PNG: {reason}");
            }
            other => panic!("JPG 应为 Other: {other:?}"),
        }
    }

    #[test]
    fn read_preview_missing_path_is_error_not_panic() {
        let dir = TempDir::new("missing");
        let data = read_preview(&dir.path().join("nope.txt"));
        assert_eq!(data.size, 0);
        match data.kind {
            PreviewKind::Error { message } => assert!(!message.is_empty()),
            other => panic!("不存在路径应为 Error: {other:?}"),
        }
    }

    #[test]
    fn worker_round_trips_preview_through_channel() {
        let dir = TempDir::new("worker");
        let p = write_file(dir.path(), "hello.txt", b"hello preview\nsecond\n");
        let mut worker = Worker::new();
        worker.request(&p.to_string_lossy());
        let mut got = None;
        // 后台线程调度：最多等 5 秒（测试专用，正常 UI 是每帧 try_recv）
        for _ in 0..500 {
            if let Some(data) = worker.try_recv() {
                got = Some(data);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let data = got.expect("worker 应返回预览结果");
        match data.kind {
            PreviewKind::Text { lines, .. } => assert_eq!(lines[0], "hello preview"),
            other => panic!("应为文本预览: {other:?}"),
        }
    }

    #[test]
    fn worker_discards_stale_generation() {
        let dir = TempDir::new("stale");
        let p = write_file(dir.path(), "a.txt", b"a\n");
        let mut worker = Worker::new();
        worker.request(&p.to_string_lossy());
        // 立刻再请求一次：最终只应拿到第二个 generation 的结果（与路径相同，验证不会重复消费）
        let p2 = write_file(dir.path(), "b.txt", b"bee\n");
        let gen2 = worker.request(&p2.to_string_lossy());
        assert_eq!(gen2, 2);
        let mut got = None;
        for _ in 0..500 {
            if let Some(data) = worker.try_recv() {
                got = Some(data);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let data = got.expect("应拿到最新 generation 的结果");
        assert!(data.path.ends_with("b.txt"), "旧 generation 响应应被丢弃: {}", data.path);
    }
}
