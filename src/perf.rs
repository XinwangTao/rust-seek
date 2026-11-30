//! 轻量帧计时（M4 / T4.1 验收基础设施）。
//!
//! 目的只有一个：让「隐藏态空闲 CPU」与「单帧 P95 ≤ 16 ms」两条验收可机测。
//! 默认完全关闭——只有设置 `RUST_SEEK_FRAME_LOG=<文件路径>` 时才每帧取 Instant，
//! 并每 2 秒（用 Instant 判断，不额外起线程）把 JSON 原子写（临时文件 + rename）到该路径。
//! 正常启动（未设该变量）零额外行为。
//!
//! 字段：`frames` / `hidden_frames` / `frame_p50_us` / `frame_p95_us` /
//! `frame_max_us` / `hidden_total_us` / `uptime_ms`。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 环形缓冲样本数：1024 帧 ≈ 17 秒 @60fps，足够算 P50/P95，内存固定 4 KB。
pub const SAMPLE_CAPACITY: usize = 1024;

/// 常规落盘间隔（隐藏态首帧与启动前几帧会额外立即落盘，见 `FrameStats::end_frame`）。
const LOG_INTERVAL: Duration = Duration::from_millis(2000);

/// 隐藏态判定（纯函数，便于单测）。
///
/// `hwnd == 0` 表示 App 首帧还没拿到主窗口句柄——此时按「可见」处理，
/// 否则启动瞬间就可能把帧循环判定成隐藏而冻结。
pub fn is_hidden(hwnd: isize, visible: bool) -> bool {
    hwnd != 0 && !visible
}

/// 最近邻（nearest-rank）分位数：`p` 先截断到 0..=100，空样本返回 0。
///
/// 口径与验收脚本一致：P95 = 升序后第 ⌈0.95·n⌉ 个样本（1-based）。
pub fn percentile(samples: &[u32], p: u32) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let p = p.min(100) as usize;
    // ⌈p·n/100⌉ - 1，再夹到合法下标（p=0 时取最小、p=100 时取最大）
    let rank = (p * sorted.len()).div_ceil(100).saturating_sub(1).min(sorted.len() - 1);
    sorted[rank]
}

/// 固定容量环形样本：只保留最近 `capacity` 帧。
pub struct SampleRing {
    buf: Vec<u32>,
    next: usize,
}

impl SampleRing {
    pub fn new(capacity: usize) -> Self {
        Self { buf: Vec::with_capacity(capacity), next: 0 }
    }

    /// 追加一帧耗时（微秒）；写满后覆盖最旧的样本。
    pub fn push(&mut self, us: u32) {
        let cap = self.buf.capacity();
        if cap == 0 {
            return;
        }
        if self.buf.len() < cap {
            self.buf.push(us);
        } else {
            self.buf[self.next] = us;
            self.next = (self.next + 1) % cap;
        }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// 当前窗口内的样本（顺序未定义，仅用于统计）。
    pub fn samples(&self) -> &[u32] {
        &self.buf
    }

    /// 当前窗口内的分位数（微秒）。
    pub fn percentile(&self, p: u32) -> u32 {
        percentile(&self.buf, p)
    }
}

/// 帧统计：累计帧数/耗时/最大值 + 最近 1024 帧的分位数，可选 JSON 落盘。
pub struct FrameStats {
    log_path: Option<PathBuf>,
    start: Instant,
    last_log: Instant,
    frames: u64,
    total_us: u64,
    max_us: u32,
    hidden_frames: u64,
    hidden_total_us: u64,
    prev_hidden: bool,
    ring: SampleRing,
}

impl FrameStats {
    /// 从环境变量 `RUST_SEEK_FRAME_LOG` 读取落盘路径；未设置时返回禁用实例。
    pub fn from_env() -> Self {
        let log_path = std::env::var_os("RUST_SEEK_FRAME_LOG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::new(log_path)
    }

    pub fn new(log_path: Option<PathBuf>) -> Self {
        let now = Instant::now();
        Self {
            log_path,
            start: now,
            last_log: now,
            frames: 0,
            total_us: 0,
            max_us: 0,
            hidden_frames: 0,
            hidden_total_us: 0,
            prev_hidden: false,
            ring: SampleRing::new(SAMPLE_CAPACITY),
        }
    }

    pub fn enabled(&self) -> bool {
        self.log_path.is_some()
    }

    /// 帧开始：未启用时返回 None（调用方原样传给 `end_frame` 即可，零额外行为）。
    pub fn begin_frame(&self) -> Option<Instant> {
        self.enabled().then(Instant::now)
    }

    /// 帧结束：累计统计，并按需落盘。
    ///
    /// 落盘时机：启动前 3 帧、首次进入隐藏态、以及常规每 2 秒。
    /// 「首次隐藏」立即写是为了保证：隐藏后帧循环真的停住时，磁盘上也留有一份
    /// 可读的最终快照（否则最后一次写入可能停留在隐藏之前，无法用「帧数不再增长」
    /// 证明抑制生效）。
    pub fn end_frame(&mut self, frame_start: Option<Instant>, hidden: bool) {
        let Some(t0) = frame_start else { return };
        let us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
        self.frames += 1;
        self.total_us += us as u64;
        self.max_us = self.max_us.max(us);
        if hidden {
            self.hidden_frames += 1;
            self.hidden_total_us += us as u64;
        }
        self.ring.push(us);

        let became_hidden = hidden && !self.prev_hidden;
        self.prev_hidden = hidden;
        if self.frames <= 3 || became_hidden || self.last_log.elapsed() >= LOG_INTERVAL {
            self.last_log = Instant::now();
            self.flush_log();
        }
    }

    /// 当前统计的 JSON 快照（字段与验收脚本约定一致）。
    pub fn snapshot_json(&self) -> String {
        let json = serde_json::json!({
            "frames": self.frames,
            "hidden_frames": self.hidden_frames,
            "frame_p50_us": self.ring.percentile(50),
            "frame_p95_us": self.ring.percentile(95),
            "frame_max_us": self.max_us,
            "hidden_total_us": self.hidden_total_us,
            "uptime_ms": self.start.elapsed().as_millis() as u64,
        });
        json.to_string()
    }

    /// 原子写 JSON：同目录临时文件写成功后 rename（Windows 上 rename 覆盖是原子的）。
    pub fn flush_log(&self) {
        let Some(path) = self.log_path.as_deref() else { return };
        let body = self.snapshot_json();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(dir);
            }
        }
        let tmp = tmp_path(path);
        if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 同目录临时文件名（带 PID，避免多实例互踩）。
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(format!(".tmp{}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_known_sequence() {
        let v: Vec<u32> = (1..=100).collect();
        assert_eq!(percentile(&v, 0), 1);
        assert_eq!(percentile(&v, 50), 50);
        assert_eq!(percentile(&v, 95), 95);
        assert_eq!(percentile(&v, 100), 100);
        // 越界分位钳到 100
        assert_eq!(percentile(&v, 250), 100);
    }

    #[test]
    fn percentile_empty_and_single() {
        assert_eq!(percentile(&[], 95), 0);
        assert_eq!(percentile(&[7], 0), 7);
        assert_eq!(percentile(&[7], 50), 7);
        assert_eq!(percentile(&[7], 100), 7);
        // 两个样本：P50 = 较小者（nearest-rank ⌈0.5·2⌉=1）
        assert_eq!(percentile(&[10, 20], 50), 10);
        assert_eq!(percentile(&[10, 20], 95), 20);
    }

    #[test]
    fn ring_keeps_latest_samples() {
        let mut ring = SampleRing::new(4);
        for i in 1..=4u32 {
            ring.push(i);
        }
        assert_eq!(ring.len(), 4);
        let mut got = ring.samples().to_vec();
        got.sort_unstable();
        assert_eq!(got, vec![1, 2, 3, 4]);

        // 覆盖：最终应只剩最近 4 个（3,4,5,6）
        ring.push(5);
        ring.push(6);
        assert_eq!(ring.len(), 4);
        let mut got = ring.samples().to_vec();
        got.sort_unstable();
        assert_eq!(got, vec![3, 4, 5, 6]);
    }

    #[test]
    fn ring_never_exceeds_capacity() {
        let mut ring = SampleRing::new(3);
        for i in 0..100u32 {
            ring.push(i);
        }
        assert_eq!(ring.len(), 3);
        let mut got = ring.samples().to_vec();
        got.sort_unstable();
        assert_eq!(got, vec![97, 98, 99]);
    }

    #[test]
    fn is_hidden_requires_ready_window() {
        // 首帧前（hwnd == 0）按可见处理：否则启动即冻结
        assert!(!is_hidden(0, false));
        assert!(!is_hidden(0, true));
        assert!(!is_hidden(42, true));
        assert!(is_hidden(42, false));
    }

    #[test]
    fn frame_stats_disabled_has_no_side_effects() {
        let mut stats = FrameStats::new(None);
        assert!(!stats.enabled());
        let t0 = stats.begin_frame();
        assert!(t0.is_none());
        stats.end_frame(t0, true);
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.hidden_frames, 0);
        assert_eq!(stats.snapshot_json().contains("\"frames\":0"), true);
    }

    #[test]
    fn frame_stats_logs_json() {
        let path = std::env::temp_dir().join(format!(
            "rust-seek-frames-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let mut stats = FrameStats::new(Some(path.clone()));
        assert!(stats.enabled());
        for i in 0..5 {
            let t0 = stats.begin_frame().expect("启用时应有帧起点");
            std::thread::sleep(Duration::from_micros(200));
            stats.end_frame(Some(t0), i >= 2); // 前 2 帧可见，后 3 帧隐藏
        }
        stats.flush_log();

        let text = std::fs::read_to_string(&path).expect("帧日志未写出");
        let v: serde_json::Value = serde_json::from_str(&text).expect("帧日志不是合法 JSON");
        assert_eq!(v["frames"].as_u64(), Some(5));
        assert_eq!(v["hidden_frames"].as_u64(), Some(3));
        let p50 = v["frame_p50_us"].as_u64().unwrap();
        let p95 = v["frame_p95_us"].as_u64().unwrap();
        let max = v["frame_max_us"].as_u64().unwrap();
        assert!(p50 >= 100, "P50 异常: {p50}");
        assert!(p95 >= p50, "P95 {p95} 应 >= P50 {p50}");
        assert!(max >= p95, "max {max} 应 >= P95 {p95}");
        assert!(v["hidden_total_us"].as_u64().unwrap() >= 300);
        assert!(v["uptime_ms"].as_u64().is_some());

        let _ = std::fs::remove_file(&path);
    }
}
