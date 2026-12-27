//! 命令行模式（从 main.rs 拆出的子模块）：无界面下载、页面解析、基准测试、扫描与查毒。

use super::*;

pub(super) fn headless() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let url = match args.get(2) {
        Some(u) => u.clone(),
        None => {
            println!("用法: DLKit.exe --headless <url> [openlist:/path] [-c 32] [-d 目录]");
            return 2;
        }
    };
    let mut conn = 32usize;
    let mut dir = engine::find_root().join("downloads");
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "-c" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    conn = v;
                }
                i += 2;
            }
            "-d" => {
                if let Some(v) = args.get(i + 1) {
                    dir = PathBuf::from(v);
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    let (kind, why, ol_path) = if let Some(rest) = url.strip_prefix("openlist:") {
        (engine::Kind::OpenList, "OpenList 路径", Some(rest.to_string()))
    } else {
        let (k, w) = engine::classify(&url);
        (k, w, None)
    };
    println!("[识别] {} -> {:?}（{}）", url, kind, why);
    let task = Task::new(url, kind, "解析中…".into());
    let shared: Shared = Arc::new(Mutex::new(task));
    engine::spawn(
        engine::find_root(),
        shared.clone(),
        dir,
        conn,
        "auto".into(),
        ol_path,
    );
    let mut last = String::new();
    let mut logged = 0usize;
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let snap = match snapshot(&shared) {
            Some(s) => s,
            None => break,
        };
        while logged < snap.log.len() {
            println!("  [日志] {}", snap.log[logged]);
            logged += 1;
        }
        let line = format!(
            "{:>6.2}%  {:>26}  {}",
            if snap.total > 0 {
                snap.done as f64 * 100.0 / snap.total as f64
            } else {
                0.0
            },
            io_text(snap.net_speed, snap.disk_speed),
            snap.message
        );
        if line != last {
            println!("{}", line);
            last = line;
        }
        if snap.status != Status::Running && snap.status != Status::Queued {
            println!("结果: {:?}  {}", snap.status, snap.message);
            return if snap.status == Status::Done { 0 } else { 1 };
        }
    }
    1
}

pub(super) fn headless_scan() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let url = match args.get(2) {
        Some(u) => u.clone(),
        None => {
            println!("用法: DLKit.exe --scan <下载页链接>");
            return 2;
        }
    };
    println!("[解析] {}", url);
    let st = scanner::start(url);
    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let (running, msg, error, candidates, recommended) = {
            let s = match st.lock() {
                Ok(s) => s,
                Err(_) => return 1,
            };
            (
                s.running,
                s.message.clone(),
                s.error.clone(),
                s.candidates.clone(),
                s.recommended,
            )
        };
        if msg != last {
            println!("  {}", msg);
            last = msg;
        }
        if running {
            continue;
        }
        if !error.is_empty() {
            println!("错误: {}", error);
            return 1;
        }
        if candidates.is_empty() {
            println!("没有找到可下载文件");
            return 1;
        }
        for (i, c) in candidates.iter().enumerate() {
            let size = if c.size > 0 {
                fmt_size(c.size)
            } else {
                "未知".to_string()
            };
            let note = if c.note.is_empty() {
                String::new()
            } else {
                format!("  [{}]", c.note)
            };
            let hash = if c.sha256.is_some() { "  [SHA256]" } else { "" };
            println!(
                "{:>3}. [{}] {:>9}  {}{}{}{}\n     {}",
                i + 1,
                c.type_label,
                size,
                c.title,
                if Some(i) == recommended { "  ★推荐" } else { "" },
                hash,
                note,
                c.url
            );
        }
        return 0;
    }
}

// ---------------- 基准测试（增强版） ----------------

/// `--bench <url>`：跑下载并输出可对比的指标（每个 run 一行 JSON）
#[cfg(feature = "enhanced")]
pub(super) fn bench() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let url = match args.get(2) {
        Some(u) => u.clone(),
        None => {
            println!("用法: DLKit.exe --bench <url> [-c 32] [--repeat 3] [-d 目录]");
            return 2;
        }
    };
    let mut conn = 32usize;
    let mut repeat = 1usize;
    let mut base = std::env::temp_dir().join("dlkit-bench");
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "-c" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    conn = v;
                }
                i += 2;
            }
            "--repeat" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    repeat = v;
                }
                i += 2;
            }
            "-d" => {
                if let Some(v) = args.get(i + 1) {
                    base = PathBuf::from(v);
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    for run in 0..repeat {
        match bench_once(&url, conn, &base, run) {
            Some(v) => println!("{}", v),
            None => println!("{{\"run\":{},\"error\":\"读不到任务状态\"}}", run),
        }
    }
    0
}

#[cfg(feature = "enhanced")]
fn bench_once(
    url: &str,
    conn: usize,
    base: &std::path::Path,
    run: usize,
) -> Option<serde_json::Value> {
    let dir = base.join(format!("c{}-r{}", conn, run));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    let (kind, _) = engine::classify(url);
    let task = Task::new(url.to_string(), kind, "解析中…".into());
    let shared: Shared = Arc::new(Mutex::new(task));
    let t0 = Instant::now();
    engine::spawn(
        engine::find_root(),
        shared.clone(),
        dir,
        conn,
        "auto".into(),
        None,
    );
    let mut peak = 0.0f64;
    let mut ttfb = 0u64;
    let mut tail_at: Option<Instant> = None;
    loop {
        // 50ms 轮询只用于读取任务状态；峰值/首字节/90% 时刻由引擎在下载线程内记录，
        // 不再依赖采样间隔，所以即使任务在几十毫秒内完成也不会出现 peak_mbps=0 / tail_ms=0
        std::thread::sleep(Duration::from_millis(50));
        let snap = snapshot(&shared)?;
        if snap.done > 0 && ttfb == 0 {
            ttfb = t0.elapsed().as_millis() as u64;
        }
        peak = peak.max(snap.net_speed.max(snap.speed)).max(snap.peak_speed);
        if snap.total > 0 && snap.done as f64 >= snap.total as f64 * 0.95 && tail_at.is_none() {
            tail_at = Some(Instant::now());
        }
        if snap.status != Status::Running && snap.status != Status::Queued {
            let elapsed = t0.elapsed();
            let secs = elapsed.as_secs_f64();
            let size = snap.total.max(snap.done);
            let avg = if secs > 0.0 {
                size as f64 / 1048576.0 / secs
            } else {
                0.0
            };
            // 尾段：引擎记录的「90% → 完成」耗时，以及最后 10% 字节的平均速度；
            // 旧引擎/未记录时退回到 bench 自己按 95% 采样的 tail_ms
            let (tail, tail_avg) = if snap.t90_ms > 0 && snap.finish_ms > snap.t90_ms {
                let tail_ms = snap.finish_ms - snap.t90_ms;
                let tail_bytes = size as f64 * 0.10;
                let mbps = tail_bytes / 1048576.0 / (tail_ms as f64 / 1000.0);
                (tail_ms, mbps)
            } else {
                (
                    tail_at.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0),
                    0.0,
                )
            };
            let ttfb_out = if snap.ttfb_ms > 0 { snap.ttfb_ms } else { ttfb };
            let mut hist = serde_json::Map::new();
            for (i, label) in engine::FLOW_BUCKET_LABELS.iter().enumerate() {
                let c = snap.flow_hist.get(i).copied().unwrap_or(0);
                if c > 0 {
                    hist.insert((*label).to_string(), serde_json::Value::from(c));
                }
            }
            return Some(serde_json::json!({
                "run": run,
                "conn": conn,
                "status": format!("{:?}", snap.status),
                "size_bytes": size,
                "time_ms": elapsed.as_millis() as u64,
                "avg_mbps": (avg * 100.0).round() / 100.0,
                "peak_mbps": (peak * 100.0).round() / 100.0,
                "ttfb_ms": ttfb_out,
                "tail_ms": tail,
                "tail_avg_mbps": (tail_avg * 100.0).round() / 100.0,
                "flow_samples": snap.flow_samples,
                "flow_hist": serde_json::Value::Object(hist),
                "message": snap.message,
            }));
        }
    }
}

/// `--bench-scan <页面>`：测解析耗时与候选数量
#[cfg(feature = "enhanced")]
pub(super) fn bench_scan() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let url = match args.get(2) {
        Some(u) => u.clone(),
        None => {
            println!("用法: DLKit.exe --bench-scan <页面> [--repeat 3]");
            return 2;
        }
    };
    let mut repeat = 1usize;
    if args.get(3).map(|s| s == "--repeat").unwrap_or(false) {
        repeat = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(1);
    }
    for run in 0..repeat {
        let t = Instant::now();
        let st = scanner::start(url.clone());
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let (running, error, n) = {
                let s = match st.lock() {
                    Ok(s) => s,
                    Err(_) => return 1,
                };
                (s.running, s.error.clone(), s.candidates.len())
            };
            if running {
                continue;
            }
            println!(
                "{}",
                serde_json::json!({
                    "run": run,
                    "ms": t.elapsed().as_millis() as u64,
                    "candidates": n,
                    "error": error,
                })
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    0
}

/// `--av-scan <文件>`：手动跑一次安全检查（排查误报时用）
#[cfg(feature = "enhanced")]
pub(super) fn av_scan_cmd() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let path = match args.get(2) {
        Some(p) => PathBuf::from(p),
        None => {
            println!("用法: DLKit.exe --av-scan <文件>");
            return 2;
        }
    };
    let rep = av::scan(&path, true, 4.0, &av::load_cloud(&engine::find_root()));
    match serde_json::to_string_pretty(&rep) {
        Ok(s) => println!("{}", s),
        Err(e) => println!("序列化失败：{}", e),
    }
    0
}
