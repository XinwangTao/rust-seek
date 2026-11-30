//! T4.3 · Frecency（常用度）排序与置顶。
//!
//! 这是一个 GUI 私有的小状态文件，与索引缓存无关：只记录用户主动打开过的路径，
//! 用来给结果列表提供「常用」排序和「置顶」能力。不参与搜索命中集合，也不写
//! 任何索引/缓存目录。
//!
//! 计分（纯函数，可注入 clock，便于单测）：
//!
//!   score = OPENS_WEIGHT * min(opens, 20) + RECENCY_WEIGHT * decay(now - last_open)
//!   decay: <=1h 100 / <=1d 60 / <=7d 30 / <=30d 10 / 其它 0
//!
//! 持久化：%LOCALAPPDATA%/rust-seek/frecency.json，结构
//! {version, entries:[{path, opens, last_open_unix, pinned}]}；
//! 临时文件 + rename 原子写；损坏的 JSON 一律按空表处理（绝不 panic）。
//! RUST_SEEK_FRECENCY_PATH 可覆盖路径（单测/隔离验收用，避免碰真实用户目录）。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 存储版本号；结构不兼容时用于将来迁移（当前只写不校验）。
pub const STORE_VERSION: u32 = 1;

/// 容量上限：超出后按「最久未打开」淘汰，pinned 项永不淘汰。
pub const CAPACITY: usize = 2000;

/// 计分时 opens 的封顶值：打开 20 次与 200 次同权，避免历史记录无限支配排序。
pub const MAX_OPENS_FOR_SCORE: u32 = 20;

/// 打开次数的权重（每次打开折算的分数）。
pub const OPENS_WEIGHT: f64 = 2.0;

/// 最近打开时间的权重（decay 满分 100 折算的分数）。
pub const RECENCY_WEIGHT: f64 = 1.0;

pub const HOUR_SECS: i64 = 3_600;
pub const DAY_SECS: i64 = 86_400;
pub const WEEK_SECS: i64 = 604_800;
pub const MONTH_SECS: i64 = 2_592_000;

/// 当前 Unix 秒（系统时间早于 1970 时返回 0，不 panic）。
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 时间衰减分段：越近打开分越高；超过 30 天归零。
///
/// 边界按闭区间处理：恰好 1h 仍算 100，1h+1s 落到 60，依此类推。
/// 负 age（时钟回拨/未来时间戳）按 100 处理，避免把「刚打开」误判成陈旧。
pub fn decay(age_secs: i64) -> f64 {
    if age_secs <= HOUR_SECS {
        100.0
    } else if age_secs <= DAY_SECS {
        60.0
    } else if age_secs <= WEEK_SECS {
        30.0
    } else if age_secs <= MONTH_SECS {
        10.0
    } else {
        0.0
    }
}

/// 纯计分函数（不查表）：给单测与「无记录路径」兜底用。
pub fn score_parts(opens: u32, last_open_unix: i64, now_unix: i64) -> f64 {
    let age = (now_unix - last_open_unix).max(0);
    OPENS_WEIGHT * opens.min(MAX_OPENS_FOR_SCORE) as f64 + RECENCY_WEIGHT * decay(age)
}

/// 一条常用记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub path: String,
    pub opens: u32,
    pub last_open_unix: i64,
    #[serde(default)]
    pub pinned: bool,
}

/// 持久化结构；version 写在文件里，entries 是全部记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Store {
    pub version: u32,
    pub entries: Vec<Entry>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            entries: Vec::new(),
        }
    }
}

impl Store {
    /// 从 JSON 文本解析；任何解析失败都退化为空表（隐私/稳定性优先，不 panic）。
    pub fn from_json(text: &str) -> Self {
        match serde_json::from_str::<Store>(text) {
            Ok(mut store) => {
                if store.version == 0 {
                    store.version = STORE_VERSION;
                }
                store
            }
            Err(_) => Self::default(),
        }
    }

    /// 从磁盘读取；文件不存在/无权限/损坏都按空表处理。
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_json(&text),
            Err(_) => Self::default(),
        }
    }

    /// 从默认位置读取（环境变量覆盖见 store_path）。
    pub fn load() -> Self {
        match store_path() {
            Some(p) => Self::load_from(&p),
            None => Self::default(),
        }
    }

    /// 原子写：先写同目录临时文件，成功后再 rename 覆盖。
    ///
    /// 读侧永远看不到「写了一半」的 JSON；父目录不存在时自动创建。
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let body = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let tmp = tmp_path(path);
        std::fs::write(&tmp, body)?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, path: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.path == path)
    }

    pub fn is_pinned(&self, path: &str) -> bool {
        self.entry(path).map(|e| e.pinned).unwrap_or(false)
    }

    /// 单条路径的分数；无记录返回 0（不参与加权，但仍可按路径排序）。
    pub fn score(&self, path: &str, now_unix: i64) -> f64 {
        match self.entry(path) {
            Some(e) => score_parts(e.opens, e.last_open_unix, now_unix),
            None => 0.0,
        }
    }

    /// 排序键：pinned 排最前（true > false），同组内按分数降序。
    ///
    /// 返回 (pinned, score)，UI 排序时先比 pinned 再比 score，最后用路径兜底，
    /// 保证结果确定（不依赖 sort_unstable_by 对相等元素的处理）。
    pub fn rank_key(&self, path: &str, now_unix: i64) -> (bool, f64) {
        match self.entry(path) {
            Some(e) => (e.pinned, score_parts(e.opens, e.last_open_unix, now_unix)),
            None => (false, 0.0),
        }
    }

    /// 记录一次打开；返回 true 表示记录有变化（调用方可据此触发延迟落盘）。
    ///
    /// 已存在则 opens += 1、刷新时间并保留 pinned；不存在则新建。
    /// 记录后若超过容量，淘汰「最久未打开的非 pinned 条目」；若全部 pinned，
    /// 则宁可超容量也不淘汰用户显式置顶的条目。
    pub fn record_open(&mut self, path: &str, now_unix: i64) -> bool {
        if path.is_empty() {
            return false;
        }
        match self.entries.iter_mut().find(|e| e.path == path) {
            Some(e) => {
                e.opens = e.opens.saturating_add(1);
                e.last_open_unix = now_unix;
            }
            None => self.entries.push(Entry {
                path: path.to_string(),
                opens: 1,
                last_open_unix: now_unix,
                pinned: false,
            }),
        }
        self.evict_over_capacity();
        true
    }

    /// 切换置顶；不存在时创建一条（opens=0、last=0）——用户显式置顶不要求先打开过。
    /// 返回切换后的 pinned 状态。
    pub fn toggle_pinned(&mut self, path: &str, now_unix: i64) -> bool {
        if let Some(e) = self.entries.iter_mut().find(|e| e.path == path) {
            e.pinned = !e.pinned;
            return e.pinned;
        }
        self.entries.push(Entry {
            path: path.to_string(),
            opens: 0,
            last_open_unix: now_unix,
            pinned: true,
        });
        self.evict_over_capacity();
        true
    }

    /// 清空所有记录（隐私入口）；文件删除由调用方负责。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 超出容量时按「最久未打开」淘汰非 pinned 条目（同样久则路径字典序靠后的先淘汰，
    /// 保证行为确定）。
    fn evict_over_capacity(&mut self) {
        while self.entries.len() > CAPACITY {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.pinned)
                .min_by(|(_, a), (_, b)| {
                    a.last_open_unix
                        .cmp(&b.last_open_unix)
                        .then_with(|| b.path.cmp(&a.path))
                })
                .map(|(i, _)| i);
            match victim {
                Some(i) => {
                    self.entries.remove(i);
                }
                // 只剩 pinned：不再淘汰（用户显式置顶优先于容量上限）
                None => break,
            }
        }
    }
}

/// 默认存储路径：RUST_SEEK_FRECENCY_PATH > 隔离测试临时目录 > %LOCALAPPDATA%/rust-seek。
///
/// 隔离验收实例（RUST_SEEK_TEST_ISOLATED=1）默认写到进程级临时目录，
/// 避免验收读写真实用户记录——与「不能写真实缓存目录」的硬约束一致。
pub fn store_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RUST_SEEK_FRECENCY_PATH") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    if std::env::var_os("RUST_SEEK_TEST_ISOLATED").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        let dir = std::env::temp_dir().join(format!(
            "rust-seek-frecency-test-{}",
            std::process::id()
        ));
        return Some(dir.join("frecency.json"));
    }
    Some(dirs::data_local_dir()?.join("rust-seek").join("frecency.json"))
}

/// 同目录临时文件名（带 PID，避免多进程互踩）。
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(format!(".tmp{}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "rust-seek-t42-frecency-{}-{}-{}",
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

    #[test]
    fn decay_segment_boundaries() {
        // <=1h = 100
        assert_eq!(decay(0), 100.0);
        assert_eq!(decay(HOUR_SECS), 100.0);
        // 1h+1s ~ 1d = 60
        assert_eq!(decay(HOUR_SECS + 1), 60.0);
        assert_eq!(decay(DAY_SECS), 60.0);
        // 1d+1s ~ 7d = 30
        assert_eq!(decay(DAY_SECS + 1), 30.0);
        assert_eq!(decay(WEEK_SECS), 30.0);
        // 7d+1s ~ 30d = 10
        assert_eq!(decay(WEEK_SECS + 1), 10.0);
        assert_eq!(decay(MONTH_SECS), 10.0);
        // >30d = 0
        assert_eq!(decay(MONTH_SECS + 1), 0.0);
        assert_eq!(decay(MONTH_SECS * 12), 0.0);
        // 时钟回拨（负 age）按满分处理
        assert_eq!(decay(-5), 100.0);
    }

    #[test]
    fn score_weights_and_opens_cap() {
        let now = 1_000_000_000;
        // opens 权重：1 次 = 2.0，20 次 = 40.0；21/100 次仍封顶 40.0
        assert_eq!(score_parts(1, now, now), OPENS_WEIGHT + 100.0);
        assert_eq!(score_parts(MAX_OPENS_FOR_SCORE, now - 10, now), 40.0 + 100.0);
        assert_eq!(score_parts(100, now - 10, now), 40.0 + 100.0);
        // 分段衰减参与加分
        assert_eq!(score_parts(3, now - HOUR_SECS - 1, now), 6.0 + 60.0);
        assert_eq!(score_parts(3, now - MONTH_SECS - 1, now), 6.0);
        // 未来时间戳不产生超过 100 的 recency 分
        assert_eq!(score_parts(0, now + 5000, now), 100.0);
        // 完全相同的打开次数/时间：分数一致
        assert_eq!(
            score_parts(5, now - 100, now),
            score_parts(5, now - 100, now)
        );
    }

    #[test]
    fn record_open_counts_updates_and_scores() {
        let now = 1_700_000_000;
        let mut store = Store::default();
        assert_eq!(store.score("/a", now), 0.0);
        assert!(store.record_open("/a", now - 10));
        assert!(store.record_open("/a", now - 5));
        let e = store.entry("/a").expect("记录应存在");
        assert_eq!(e.opens, 2);
        assert_eq!(e.last_open_unix, now - 5);
        assert_eq!(store.score("/a", now), 2.0 * 2.0 + 100.0);
        // 空路径不记录
        assert!(!store.record_open("", now));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn pinned_ranks_before_unpinned() {
        let now = 1_700_000_000;
        let mut store = Store::default();
        store.record_open("/frequent", now - 60);
        for _ in 0..10 {
            store.record_open("/frequent", now - 60);
        }
        store.record_open("/pinned", now - MONTH_SECS * 2); // 分数明显更低
        let pinned = store.toggle_pinned("/pinned", now);
        assert!(pinned);
        assert!(store.is_pinned("/pinned"));
        let (pa, sa) = store.rank_key("/pinned", now);
        let (pb, sb) = store.rank_key("/frequent", now);
        assert!(pa && !pb, "pinned 应标记为 true");
        assert!(sa < sb, "pinned 本身分数应低于常用项");
        // 排序语义：先比 pinned，再比 score —— pinned 永远在前
        let better = pa.cmp(&pb).then_with(|| sb.partial_cmp(&sa).unwrap());
        assert_eq!(better, std::cmp::Ordering::Greater);
        // 再切换取消置顶
        assert!(!store.toggle_pinned("/pinned", now));
        assert!(!store.is_pinned("/pinned"));
    }

    #[test]
    fn toggle_pinned_creates_entry_and_keeps_pin() {
        let now = 1_700_000_000;
        let mut store = Store::default();
        assert!(store.toggle_pinned("/never-opened", now));
        let e = store.entry("/never-opened").unwrap();
        assert_eq!(e.opens, 0);
        assert!(e.pinned);
        // 置顶后打开：保留 pinned、累加 opens
        store.record_open("/never-opened", now);
        let e = store.entry("/never-opened").unwrap();
        assert!(e.pinned);
        assert_eq!(e.opens, 1);
        // 不存在路径的 rank_key 兜底
        assert_eq!(store.rank_key("/missing", now), (false, 0.0));
    }

    #[test]
    fn capacity_evicts_oldest_unpinned_but_keeps_pinned() {
        let now = 1_700_000_000;
        let mut store = Store::default();
        // 先塞一条最老的 pinned，它是最该被淘汰的时间，但绝不能删
        store.toggle_pinned("/oldest-pinned", 1);
        for i in 0..(CAPACITY + 5) {
            store.record_open(&format!("/f/{i}"), 1000 + i as i64);
        }
        assert_eq!(store.len(), CAPACITY, "超出容量应被淘汰回上限");
        assert!(store.is_pinned("/oldest-pinned"), "pinned 永不淘汰");
        assert!(store.entry("/f/0").is_none(), "最久未打开的非 pinned 应被淘汰");
        assert!(store.entry(&format!("/f/{}", CAPACITY + 4)).is_some());
        assert_eq!(store.len(), CAPACITY);
    }

    #[test]
    fn corrupt_json_falls_back_to_empty_store() {
        for bad in ["{not json", "", "null", "{\"version\":1,\"entries\":\"nope\"}", "[1,2,3]"] {
            let store = Store::from_json(bad);
            assert!(store.is_empty(), "损坏 JSON 应按空表处理: {bad:?}");
            assert_eq!(store.version, STORE_VERSION);
        }
        // 合法但缺 pinned 字段（老格式）：serde default 补齐
        let store = Store::from_json(r#"{"version":1,"entries":[{"path":"/a","opens":2,"last_open_unix":5}]}"#);
        assert_eq!(store.len(), 1);
        assert!(!store.is_pinned("/a"));
        // 不存在的文件同样按空表
        let dir = TempDir::new("missing");
        let missing = dir.path().join("nope.json");
        assert!(Store::load_from(&missing).is_empty());
    }

    #[test]
    fn atomic_save_round_trips_and_leaves_no_tmp() {
        let dir = TempDir::new("save");
        let file = dir.path().join("nested").join("frecency.json");
        let now = 1_700_000_000;
        let mut store = Store::default();
        store.record_open("/a.txt", now);
        store.record_open("/a.txt", now);
        store.toggle_pinned("/b.txt", now);
        store.save_to(&file).expect("原子写应成功");

        // 读回来必须与内存一致（opens/pinned/时间）
        let back = Store::load_from(&file);
        assert_eq!(back.len(), 2);
        assert_eq!(back.entry("/a.txt").unwrap().opens, 2);
        assert!(back.is_pinned("/b.txt"));

        // 目录里不允许残留临时文件（rename 后 tmp 必须消失）
        let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "原子写不应残留临时文件");

        // 覆盖写：第二次保存同样成功且内容为最新
        store.record_open("/a.txt", now + 10);
        store.save_to(&file).unwrap();
        let back2 = Store::load_from(&file);
        assert_eq!(back2.entry("/a.txt").unwrap().opens, 3);
        assert_eq!(back2.entry("/a.txt").unwrap().last_open_unix, now + 10);
    }

    #[test]
    fn clear_removes_all_entries() {
        let now = 1_700_000_000;
        let mut store = Store::default();
        store.record_open("/a", now);
        store.toggle_pinned("/b", now);
        assert_eq!(store.len(), 2);
        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.score("/a", now), 0.0);
    }
}
