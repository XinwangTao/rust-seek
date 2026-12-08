//! Rust Seek GUI 入口（Windows 子系统：双击不弹黑框，托盘常驻）。
//! MCP server 走 --mcp；命令行搜索请用同一程序目录下的 seek.exe。

use rust_seek::{app, cli, icon, index, integration, mcp, qos, telemetry, updater};

/// 写者侧状态旁路的输出目录（M2 · T2.2）。
///
/// 默认 %LOCALAPPDATA%\rust-seek；RUST_SEEK_STATE_DIR 可整体覆盖（隔离验收用）。
/// 取不到 LOCALAPPDATA 时退回系统本地数据目录；都取不到就放弃写状态（静默）。
fn state_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("RUST_SEEK_STATE_DIR") {
        let p = std::path::PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .or_else(dirs::data_local_dir)?;
    Some(base.join("rust-seek"))
}

/// 原子写一个小 JSON：先写同目录临时文件，再 rename 覆盖。
/// 读侧永远看到完整内容，不会被「写了一半」的 JSON 骗到（验收脚本可能随时在读）。
fn write_state_file(dir: &std::path::Path, name: &str, body: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp{}", std::process::id()));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)
}

/// 把写者侧状态落盘：qos.json（状态机 + 最近遥测 + 最近 8 条切换）与
/// stats.json（IndexStats，含 last_refresh_us / publish_count / publish_bytes /
/// full_scans / delta_* 等只有写者进程才非零的计数器）。
///
/// CLI 是只读进程，读不到写者的计数器；这份旁路就是给验收脚本/排障读的。
/// 任何失败都静默跳过：状态旁路绝不能反过来把维护拖死。
///
/// **落盘节流（稳态 ≤ 1 次/60 s）**：调用方 `qos-sampler` 线程每秒调一次，但这两个
/// 文件只是诊断旁路——内存里的档位/统计每轮都在更新，读侧（`qos::level()` /
/// `index::stats()`）走的也是内存，不需要 1 Hz 的文件新鲜度。现场实测（2026-12-01）
/// 这种 1 Hz 重写把 journal 写放大叠加到 374 MB/s，因此这里用
/// `telemetry::state_persist_due` 门控：没到间隔就**只更新内存、不落盘**。
fn publish_state_snapshot() {
    let Some(dir) = state_dir() else { return };
    // 距上次落盘不足 60 s：内存已是最新，跳过 qos.json / stats.json 的写入。
    if !telemetry::state_persist_due(telemetry::monotonic_ms()) {
        return;
    }
    let _ = write_state_file(&dir, "qos.json", &qos::snapshot_json());
    let _ = write_state_file(&dir, "stats.json", &index::stats().to_json());
}

fn main() -> eframe::Result {
    // CLI 搜索入口（--search / --grep / --drives / --help / --version）：不启动 GUI，
    // 必须在 --mcp、单实例判断与任何后台线程之前处理。
    if let Some(code) = cli::run_if_requested() {
        std::process::exit(code);
    }

    // `--mcp`：作为 MCP server 跑在 stdio 上，供 AI Agent 调用。
    // 必须放在单实例判断之前——Agent 会按需拉起多个进程，不能被互斥体挡住。
    if std::env::args().any(|a| a == "--mcp") {
        // 只读读者**不挂**目录监听：监听只服务写者（本分支写者是 GUI）。
        // 8 个 MCP 进程各挂一套 ReadDirectoryChangesW + 变更日志追加，
        // 纯属重复的磁盘/CPU 开销，而它们本来就不刷新索引，只读共享快照。
        if let Err(e) = mcp::run() {
            eprintln!("rust-seek mcp server error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    // 单实例：重复启动时唤醒已运行实例的搜索窗后直接退出
    if integration::notify_existing_or_claim() {
        return Ok(());
    }
    let start_hidden = std::env::args().any(|a| a == "--hidden");
    // 目录监听尽早挂上：Mac 上事件流要做「停机期间变更」回放，越早开始越好。
    index::start_watchers();
    // GUI 是索引的唯一写者：宣告身份并开始心跳，MCP 进程据此只读共享快照。
    index::set_gui_mode();
    integration::touch_gui_alive();
    // GUI 是写者：后台每 30 秒把「有变更就刷新 + 落盘」跑一遍。
    // 否则用户不搜的时候索引一直不更新，只读的 MCP 进程就会看到很旧的快照。
    //
    // 心跳必须在**开工前**打：一轮里可能先跑 20 秒目录巡再写 840MB 缓存，
    // 若只在家里活儿干完才打，两跳间隔 = 30s 睡眠 + 30~50s 干活 > 60s 判活阈值，
    // 8 个只读的 MCP 进程会集体认定「写者已死」，各自全量建一份索引 —— 数 GB 内存，
    // 那正是系统被拖到卡死的路径。
    let _ = std::thread::Builder::new()
        .name("index-keeper".into())
        .spawn(|| {
            // 维护线程降档：全盘巡 + 765MB 落盘都不许抢前台的磁盘
            // （Windows 上是最低 CPU + Very Low I/O，macOS 是后台 QoS + I/O throttle）。
            // 心跳由本线程每 10 秒跳一次——维护被降档后可能超过 60 秒，
            // 只读读者若误判写者已死，会各自全量建库，那正是把内存和磁盘一起打满的路径。
            struct Kick(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for Kick {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            // M2.3：维护节奏跟随自适应档位。轮次基数是 30 s，档位越安静跑得越少——
            // 但**绝不停止维护**（索引停更会让读者看到的快照越来越旧）：
            //   Turbo/Balanced → 每轮（30 s）
            //   Eco            → 每 2 轮（60 s）
            //   Freeze         → 每 4 轮（120 s）
            // 心跳仍每 10 s 一次（下面 while 循环里），读者不会误判写者已死。
            // T2.2 修正：**QoS 采样与维护节奏解耦**。
            //
            // 原来 `qos::tick()` 只在维护循环里跑，而维护轮是 30 s 一轮 —— 于是
            // 「高负载 3 s 内降档」「恢复后 10 s 内升档」根本不可能满足：
            // 现场实测降档要 **18.8 s**、恢复 20 s 内没升档，与 30 s 采样周期完全吻合。
            // 现在用一个独立的轻量线程每 2 s 采一次（tick ≈0.3 ms + 写几十字节状态文件），
            // 维护节奏仍由下方 30 s 轮次控制，两者互不影响。
            let _ = std::thread::Builder::new()
                .name("qos-sampler".into())
                .spawn(|| loop {
                    let _ = qos::tick();
                    publish_state_snapshot();
                    std::thread::sleep(std::time::Duration::from_secs(1));
                });
            let mut round: u64 = 0;
            // T1.1j：积压消化的突发计数（连轮次数），消化完/超上限后归零回到常规节奏
            let mut drain_burst: u64 = 0;
            loop {
                index::note_keeper_wake();
                integration::touch_gui_alive();
                // T2.2：每轮「收工后」采一次整机状态（约 0.3 ms），把档位与写者侧
                // 统计落盘，供验收脚本/GUI 诊断读取。采样不建线程、不阻塞维护。
                let level = qos::tick();
                publish_state_snapshot();
                let stride = match level {
                    rust_seek::telemetry::Level::Turbo | rust_seek::telemetry::Level::Balanced => 1,
                    rust_seek::telemetry::Level::Eco => 2,
                    rust_seek::telemetry::Level::Freeze => 4,
                };
                round = round.wrapping_add(1);
                if round % stride != 0 {
                    // 本轮跳过维护：只睡觉，心跳由 while 循环维持
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    continue;
                }
                // T1.1j：维护轮是唯一消化脏队列的通道。常规 30 s 一轮 × ≤几百个脏目录
                // 追不上持续 churn（现场积压涨到 1 万+ 个脏目录，最后全砸在用户回车那一轮里，
                // 实测 12.3 s 冻结）。有积压时改成 1 s 一轮连轮消化，突发上限由
                // drain_burst_rounds_now() 给（按积压/批大小估，最多 12 轮），
                // 消化完立刻回到 30 s，空闲 CPU 不受影响。
                let burst = index::drain_burst_rounds_now();
                let sleep_secs = if drain_burst < burst {
                    drain_burst += 1;
                    1
                } else {
                    drain_burst = 0;
                    30
                };
                std::thread::sleep(std::time::Duration::from_secs(sleep_secs));
                let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = done.clone();
                let worker = std::thread::Builder::new()
                    .name("index-maint".into())
                    .spawn(move || {
                        let _done = Kick(flag);
                        qos::set_background();
                        index::ensure_fresh(index::auto_refresh_secs());
                        index::persist_if_dirty();
                    });
                if worker.is_err() {
                    // 极端情况起不了线程：退回本线程（至少是礼貌档），别把维护饿死
                    qos::set_polite();
                    index::ensure_fresh(index::auto_refresh_secs());
                    index::persist_if_dirty();
                    continue;
                }
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    integration::touch_gui_alive();
                    std::thread::sleep(std::time::Duration::from_secs(10));
                }
                integration::touch_gui_alive();
            }
        });
    // 自动更新检查（仅 GUI 模式；--mcp 已在上面提前返回）
    updater::spawn();
    // 启动即在后台预热索引：否则「打开软件后第一次搜索」要等 17–22 秒的全盘
    // 目录 stat 巡（31.7 万目录，过滤驱动下每个 ~1ms）。程序是隐藏启动的，
    // 从点图标到真正开始搜索通常已经过去十几秒，正好用这段时间把巡跑完。
    // 放独立线程、先等 2 秒，避免和窗口首帧抢 I/O；最坏情况与改动前一致。
    let _ = std::thread::Builder::new()
        .name("index-warmup".into())
        .spawn(|| {
            qos::set_background();
            std::thread::sleep(std::time::Duration::from_secs(2));
            index::ensure_ready();
        });
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Rust Seek")
        .with_inner_size([900.0, 600.0])
        .with_min_inner_size([600.0, 400.0])
        .with_visible(!start_hidden);
    if let Some(icon) = icon::egui_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native("Rust Seek", options, Box::new(move |cc| {
        // Load Microsoft YaHei for CJK support
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\msyh.ttc") {
            fonts.font_data.insert(
                "msyh".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );
            // Add as fallback after the default proportional font
            fonts.families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push("msyh".to_owned());
            fonts.families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("msyh".to_owned());
        }
        cc.egui_ctx.set_fonts(fonts);
        Ok(Box::new(app::App::new(start_hidden)))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 端到端节流验收（真写文件，但不是睡眠一分钟）：
    /// 首次调用必须落盘，随后 59 次 1 Hz 级别的重复调用**只更新内存、不得重写文件**。
    /// 状态目录用 `RUST_SEEK_STATE_DIR` 指到隔离目录，不碰 `%LOCALAPPDATA%` 真实数据。
    #[test]
    fn publish_state_snapshot_is_throttled_to_once_per_minute() {
        let dir = std::path::PathBuf::from(r"C:\tmp\rust-seek-w3\state-persist");
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("RUST_SEEK_STATE_DIR", &dir);

        publish_state_snapshot();
        let qos_path = dir.join("qos.json");
        let stats_path = dir.join("stats.json");
        assert!(qos_path.is_file(), "首次调用必须落盘 qos.json");
        assert!(stats_path.is_file(), "首次调用必须落盘 stats.json");
        let first_qos = std::fs::read(&qos_path).expect("读 qos.json");
        let first_stats = std::fs::read(&stats_path).expect("读 stats.json");
        let qos_mtime = std::fs::metadata(&qos_path).unwrap().modified().unwrap();
        let stats_mtime = std::fs::metadata(&stats_path).unwrap().modified().unwrap();

        // 模拟 qos-sampler 线程：连来 59 次，60 s 窗口内必须全部被节流掉。
        for _ in 0..59 {
            publish_state_snapshot();
        }
        assert_eq!(
            std::fs::read(&qos_path).unwrap(),
            first_qos,
            "60 s 窗口内重复调用不得重写 qos.json"
        );
        assert_eq!(
            std::fs::read(&stats_path).unwrap(),
            first_stats,
            "60 s 窗口内重复调用不得重写 stats.json"
        );
        assert_eq!(
            std::fs::metadata(&qos_path).unwrap().modified().unwrap(),
            qos_mtime,
            "qos.json mtime 不得被重复调用刷新"
        );
        assert_eq!(
            std::fs::metadata(&stats_path).unwrap().modified().unwrap(),
            stats_mtime,
            "stats.json mtime 不得被重复调用刷新"
        );
        // 读侧（验收脚本/GUI 的 tooltip 之外）走内存，仍然是「最新值」
        let _ = index::stats();
        let _ = qos::level();
    }
}
