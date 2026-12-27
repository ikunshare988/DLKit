//! DLKit 桌面界面（Rust + egui）。
//! 视觉语言对齐 Sakura：天蓝主色、樱花粉点缀、浅色面板、大圆角、柔和描边与过渡。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// 轻量版只保留：高速下载引擎、页面解析、基础设置。
// 其余模块仅在增强版编译，让轻量版里没有对应代码。
#[cfg(feature = "enhanced")]
mod accounts;
#[cfg(feature = "enhanced")]
mod av;
#[cfg(feature = "enhanced")]
mod deps;
#[cfg(feature = "enhanced")]
mod diag;
mod bridge;
mod clinic;
mod cli;
mod engine;
#[cfg(feature = "enhanced")]
mod mcp;
mod platform;
#[cfg(feature = "enhanced")]
mod policy;
mod scanner;
mod setup;
#[cfg(feature = "enhanced")]
mod tray;
mod ui;
#[cfg(feature = "enhanced")]
mod update;
#[cfg(feature = "enhanced")]
mod watch;

use engine::{Shared, Status, Task};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Color32, CornerRadius, Margin, RichText, Shadow, Stroke};

// ---------------- Sakura 设计令牌 ----------------
mod theme {
    use eframe::egui::Color32;

    pub const PRIMARY: Color32 = Color32::from_rgb(0x4b, 0x9a, 0xc4);
    pub const PRIMARY_HOVER: Color32 = Color32::from_rgb(0x3b, 0x83, 0xaa);
    pub const ACCENT: Color32 = Color32::from_rgb(0xe3, 0x6c, 0x96);
    pub const TEXT: Color32 = Color32::from_rgb(0x27, 0x44, 0x5a);
    pub const SECONDARY: Color32 = Color32::from_rgb(0x54, 0x76, 0x8b);
    pub const MUTED: Color32 = Color32::from_rgb(0x7d, 0x99, 0xa9);
    pub const PAGE: Color32 = Color32::from_rgb(0xf8, 0xfc, 0xfe);
    pub const PANEL: Color32 = Color32::from_rgb(0xea, 0xf5, 0xfa);
    pub const INPUT: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
    pub const BUBBLE: Color32 = Color32::from_rgb(0xe3, 0xf1, 0xf7);
    pub const BORDER: Color32 = Color32::from_rgb(0xac, 0xcf, 0xde);
    pub const TRACK: Color32 = Color32::from_rgb(0xdc, 0xeb, 0xf3);
    pub const SUCCESS: Color32 = Color32::from_rgb(0x2e, 0x9e, 0x68);
    pub const SUCCESS_BG: Color32 = Color32::from_rgb(0xe8, 0xf7, 0xee);
    pub const DANGER: Color32 = Color32::from_rgb(0xd9, 0x53, 0x6f);
    pub const DANGER_BG: Color32 = Color32::from_rgb(0xfd, 0xec, 0xef);

    pub fn tint(c: Color32, a: u8) -> Color32 {
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
    }
}

use theme::*;

fn soft_shadow() -> Shadow {
    Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_rgba_unmultiplied(54, 24, 43, 14),
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, tint(BORDER, 150)))
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::same(14))
        .shadow(soft_shadow())
}

struct Config {
    dir: PathBuf,
    conn: usize,
    engine: String,
    /// 全局限速（MB/s），0 表示不限
    limit: f64,
    /// 浏览器接管（右键下载 / 接管浏览器下载）
    browser: bool,
    /// 是否已经看过新手引导
    seen_guide: bool,
    /// 增强版：下载完成后自动做安全检查
    #[cfg(feature = "enhanced")]
    av_auto: bool,
    /// 增强版：调用 Windows Defender 单文件扫描
    #[cfg(feature = "enhanced")]
    av_defender: bool,
    /// 增强版：超过这个大小跳过 Defender
    #[cfg(feature = "enhanced")]
    av_max_gb: f64,
    /// 增强版：先下到沙箱，检查通过后再放行
    #[cfg(feature = "enhanced")]
    av_sandbox: bool,
}

/// 增强版编译特性：安全扫描、策略配置只在增强版生效
pub const ENHANCED: bool = cfg!(feature = "enhanced");

impl Default for Config {
    fn default() -> Self {
        Config {
            dir: setup::default_download_dir(&engine::find_root()),
            conn: 32,
            engine: "auto".into(),
            limit: 0.0,
            browser: true,
            seen_guide: false,
            #[cfg(feature = "enhanced")]
            av_auto: true,
            #[cfg(feature = "enhanced")]
            av_defender: true,
            #[cfg(feature = "enhanced")]
            av_max_gb: 4.0,
            #[cfg(feature = "enhanced")]
            av_sandbox: true,
        }
    }
}

fn config_path() -> PathBuf {
    engine::find_root().join("config").join("ui.json")
}

fn load_config() -> Config {
    #[derive(serde::Deserialize)]
    struct Raw {
        dir: Option<String>,
        conn: Option<usize>,
        engine: Option<String>,
        limit: Option<f64>,
        browser: Option<bool>,
        seen_guide: Option<bool>,
        #[cfg(feature = "enhanced")]
        av_auto: Option<bool>,
        #[cfg(feature = "enhanced")]
        av_defender: Option<bool>,
        #[cfg(feature = "enhanced")]
        av_max_gb: Option<f64>,
        #[cfg(feature = "enhanced")]
        av_sandbox: Option<bool>,
    }
    let mut cfg = Config::default();
    if let Ok(text) = std::fs::read_to_string(config_path()) {
        if let Ok(raw) = serde_json::from_str::<Raw>(&text) {
            if let Some(d) = raw.dir {
                cfg.dir = PathBuf::from(d);
            }
            if let Some(c) = raw.conn {
                cfg.conn = c.clamp(1, 128);
            }
            if let Some(e) = raw.engine {
                cfg.engine = e;
            }
            if let Some(l) = raw.limit {
                cfg.limit = l.clamp(0.0, 100.0);
            }
            if let Some(v) = raw.browser {
                cfg.browser = v;
            }
            if let Some(v) = raw.seen_guide {
                cfg.seen_guide = v;
            }
            #[cfg(feature = "enhanced")]
            {
                if let Some(v) = raw.av_auto {
                    cfg.av_auto = v;
                }
                if let Some(v) = raw.av_defender {
                    cfg.av_defender = v;
                }
                if let Some(v) = raw.av_max_gb {
                    cfg.av_max_gb = v.clamp(0.1, 100.0);
                }
                if let Some(v) = raw.av_sandbox {
                    cfg.av_sandbox = v;
                }
            }
        }
    }
    cfg
}

fn save_config(cfg: &Config) {
    #[allow(unused_mut)]
    let mut v = serde_json::json!({
        "dir": cfg.dir.to_string_lossy(),
        "conn": cfg.conn,
        "engine": cfg.engine,
        "limit": cfg.limit,
        "browser": cfg.browser,
        "seen_guide": cfg.seen_guide




    });
    #[cfg(feature = "enhanced")]
    {
        v["av_auto"] = cfg.av_auto.into();
        v["av_defender"] = cfg.av_defender.into();
        v["av_max_gb"] = cfg.av_max_gb.into();
        v["av_sandbox"] = cfg.av_sandbox.into();
    }
    let _ = std::fs::write(config_path(), v.to_string());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Download,
    #[cfg(feature = "enhanced")]
    Watch,
    #[cfg(feature = "enhanced")]
    Accounts,
    Settings,
}

/// 任务卡片里点了动作后要做的事：先记下来，等遍历结束再改 self，
/// 避免和 `self.tasks.iter()` 的借用冲突。
enum CardAction {
    /// 任务、重试方式
    Retry(Shared, clinic::Retry),
    /// 用默认浏览器打开链接
    OpenUrl(String),
    Settings,
    /// 诊所报告正文
    CopyReport(String),
    #[cfg(feature = "enhanced")]
    StartService,
    #[cfg(feature = "enhanced")]
    Quarantine(PathBuf),
    #[cfg(feature = "enhanced")]
    AcceptAv(PathBuf),
    #[cfg(feature = "enhanced")]
    Release(PathBuf),
    Notice(String),
}

struct App {
    url: String,
    #[cfg(feature = "enhanced")]
    ol_path: String,
    dir_text: String,
    cfg: Config,
    tasks: Vec<Shared>,
    selected: usize,
    toast: String,
    toast_at: Instant,
    root: PathBuf,
    #[cfg(feature = "enhanced")]
    svc_online: bool,
    #[cfg(feature = "enhanced")]
    svc_checked: Instant,
    scan: Option<scanner::ScanShared>,
    page: Page,
    #[cfg(feature = "enhanced")]
    deps: deps::Installer,
    #[cfg(feature = "enhanced")]
    acc: accounts::Accounts,
    /// 账号页的保存/测试结果
    #[cfg(feature = "enhanced")]
    acc_msg: String,
    /// 用户点过「自己选」后，收起平台推荐横幅
    scan_hint_hidden: bool,
    /// 上一次看到的剪贴板内容，用来判断是否是新复制的链接
    clip_last: String,
    clip_at: Instant,
    /// 托盘图标（创建失败时为 None，此时关窗即退出）
    #[cfg(feature = "enhanced")]
    tray: Option<tray::Tray>,
    /// 关闭窗口 = 退出程序（托盘「退出」或更新重启时置位）
    #[cfg(feature = "enhanced")]
    allow_close: bool,
    #[cfg(feature = "enhanced")]
    close_sent: bool,
    #[cfg(feature = "enhanced")]
    tip_at: Instant,
    #[cfg(feature = "enhanced")]
    updater: update::Updater,
    /// 上一次看到的更新提示，避免同一个提示反复弹
    #[cfg(feature = "enhanced")]
    upd_msg: String,
    /// 链接跟踪（后台线程定时检查直链是否更新）
    #[cfg(feature = "enhanced")]
    watch: watch::Watcher,
    /// 首次运行检查结果（目录是否可写、是否自动生成了配置）
    layout: setup::Layout,
    /// 待安装的依赖 key（首次引导的「一键补齐」按顺序安装）
    #[cfg(feature = "enhanced")]
    install_queue: Vec<&'static str>,
    /// aria2 装好后是否要顺手启动服务（添加磁力时触发）
    #[cfg(feature = "enhanced")]
    want_services: bool,
    /// 环境检查的后台结果
    #[cfg(feature = "enhanced")]
    diag_rx: Option<std::sync::mpsc::Receiver<Vec<diag::Check>>>,
    #[cfg(feature = "enhanced")]
    diag_checks: Option<Vec<diag::Check>>,
    /// 上次异常退出的日志，提示过一次后清空
    #[cfg(feature = "enhanced")]
    crash_log: Option<PathBuf>,
    /// 程序启动以来的日志（启动、初始化、运行时事件）
    boot_at: Instant,
    app_log: Vec<String>,
    log_tab: LogTab,
    /// 浏览器接管：本地桥的消息
    bridge_rx: std::sync::mpsc::Receiver<bridge::Msg>,
    bridge: Option<bridge::Bridge>,
    /// 设置页显示的注册状态（避免每帧都查注册表）
    bridge_status: String,
    /// 扩展最近一次握手（持久化，用于显示"上次连接"）
    ext_seen: Option<u64>,
    /// 本次运行中扩展是否已经握手
    ext_live: bool,
    /// 新手引导
    show_guide: bool,
    guide_page: usize,
    /// 一键启用后的两步说明
    show_browser_help: bool,
    /// 自检快照（只在面板展开或点刷新时更新，避免每帧查注册表）
    bridge_diag: Option<bridge::Diagnostics>,
    bridge_diag_at: Instant,
    /// 帮助窗口里的“浏览器是否调用过”状态（1 秒节流）
    help_at: Instant,
    help_called: bool,
    help_tail: Vec<String>,
    help_ext_ok: bool,
    /// 待确认「关掉浏览器并自动装载扩展」的浏览器名（None = 没在确认）
    pending_kill: Option<&'static str>,
    /// 已经安排过安全检查的文件（按路径去重）
    #[cfg(feature = "enhanced")]
    av_scanned: std::collections::HashSet<PathBuf>,
    /// 云端信誉配置（VirusTotal，可选）
    #[cfg(feature = "enhanced")]
    cloud: av::CloudCfg,
    /// 增强版策略：按站点覆盖参数、全局预算、时段限速
    #[cfg(feature = "enhanced")]
    policy: policy::Policy,
    /// 已经应用过的限速值（用于判断时段切换）
    #[cfg(feature = "enhanced")]
    sched_applied: Option<f64>,
    #[cfg(feature = "enhanced")]
    sched_at: Instant,
    /// 因资源预算而排队的任务（增强版）
    #[cfg(feature = "enhanced")]
    pending: Vec<(Shared, engine::SpawnArgs, i32)>,
}

/// 左侧导航项
fn nav_item(ui: &mut egui::Ui, label: &str, page: Page, cur: &mut Page) {
    let selected = *cur == page;
    let text = RichText::new(label)
        .size(13.5)
        .color(if selected { PRIMARY } else { SECONDARY });
    let btn = egui::Button::new(text)
        .fill(if selected {
            tint(PRIMARY, 34)
        } else {
            Color32::TRANSPARENT
        })
        .stroke(if selected {
            Stroke::new(1.0, tint(PRIMARY, 90))
        } else {
            Stroke::new(0.0, Color32::TRANSPARENT)
        })
        .corner_radius(CornerRadius::same(12))
        .min_size(egui::vec2(ui.available_width(), 32.0));
    if ui.add(btn).clicked() {
        *cur = page;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogTab {
    Program,
    Task,
}

fn kind_key(kind: engine::Kind) -> &'static str {
    match kind {
        engine::Kind::Http => "http",
        engine::Kind::Torrent => "torrent",
        engine::Kind::Media => "media",
        engine::Kind::Netdisk => "netdisk",
        engine::Kind::OpenList => "openlist",
    }
}

fn boot_line(t0: Instant, msg: impl AsRef<str>) -> String {
    format!("[{:>6.2}s] {}", t0.elapsed().as_secs_f32(), msg.as_ref())
}

#[cfg(feature = "enhanced")]
fn tcp_open(port: u16) -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

/// 读取 Windows 剪贴板里的文本
#[cfg(windows)]
fn clipboard_text() -> Option<String> {
    extern "system" {
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn OpenClipboard(hwnd: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> isize;
        fn GlobalLock(mem: isize) -> *const u16;
        fn GlobalUnlock(mem: isize) -> i32;
        fn lstrlenW(s: *const u16) -> i32;
    }
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        if OpenClipboard(0) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle == 0 {
            CloseClipboard();
            return None;
        }
        let p = GlobalLock(handle);
        let text = if p.is_null() {
            None
        } else {
            let n = lstrlenW(p);
            let slice = std::slice::from_raw_parts(p, n.max(0) as usize);
            let s = String::from_utf16_lossy(slice);
            GlobalUnlock(handle);
            Some(s)
        };
        CloseClipboard();
        text
    }
}

#[cfg(not(windows))]
fn clipboard_text() -> Option<String> {
    None
}

/// 写入 Windows 剪贴板（用于「复制报告」「复制错误」）
#[cfg(windows)]
fn clipboard_set(text: &str) {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn OpenClipboard(hwnd: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, mem: isize) -> isize;
        fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
        fn GlobalLock(mem: isize) -> *const u16;
        fn GlobalUnlock(mem: isize) -> i32;
    }
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    let wide: Vec<u16> = std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if OpenClipboard(0) == 0 {
            return;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        if h != 0 {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                GlobalUnlock(h);
                SetClipboardData(CF_UNICODETEXT, h);
            }
        }
        CloseClipboard();
    }
}

#[cfg(not(windows))]
fn clipboard_set(_text: &str) {}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\Deng.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("cjk".to_owned(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    let mut style = (*ctx.global_style()).clone();
    style.animation_time = 0.18;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 5.0);

    style.text_styles = [
        (egui::TextStyle::Heading, egui::FontId::proportional(20.0)),
        (egui::TextStyle::Body, egui::FontId::proportional(14.5)),
        (egui::TextStyle::Button, egui::FontId::proportional(14.0)),
        (egui::TextStyle::Small, egui::FontId::proportional(12.0)),
        (egui::TextStyle::Monospace, egui::FontId::monospace(12.0)),
    ]
    .into();

    let mut v = egui::Visuals::light();
    v.panel_fill = PAGE;
    v.window_fill = PAGE;
    v.extreme_bg_color = INPUT;
    v.faint_bg_color = PANEL;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = tint(PRIMARY, 46);
    v.selection.stroke = Stroke::new(1.0, PRIMARY);
    v.hyperlink_color = PRIMARY;
    v.window_shadow = soft_shadow();
    v.popup_shadow = soft_shadow();

    let rounded = CornerRadius::same(14);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = rounded;
    }
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.corner_radius = CornerRadius::same(10);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, tint(BORDER, 120));

    v.widgets.inactive.bg_fill = Color32::from_rgb(0xf2, 0xf9, 0xfd);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0xf2, 0xf9, 0xfd);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, tint(BORDER, 150));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);

    v.widgets.hovered.bg_fill = tint(PRIMARY, 30);
    v.widgets.hovered.weak_bg_fill = tint(PRIMARY, 26);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, tint(PRIMARY, 170));
    v.widgets.hovered.fg_stroke = Stroke::new(1.2, PRIMARY_HOVER);

    v.widgets.active.bg_fill = tint(PRIMARY, 46);
    v.widgets.active.weak_bg_fill = tint(PRIMARY, 40);
    v.widgets.active.bg_stroke = Stroke::new(1.0, PRIMARY);
    v.widgets.active.fg_stroke = Stroke::new(1.4, PRIMARY_HOVER);

    style.visuals = v;
    ctx.set_style_of(egui::Theme::Light, style);
}

fn fmt_size(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.2} {}", v, U[i])
    }
}

fn fmt_speed(mbps: f64) -> String {
    if mbps <= 0.0 {
        "--".into()
    } else {
        format!("{:.2} MB/s", mbps)
    }
}

fn fmt_eta(done: u64, total: u64, mbps: f64) -> String {
    if total == 0 || mbps <= 0.01 || done >= total {
        return "--".into();
    }
    let sec = ((total - done) as f64 / 1048576.0 / mbps) as u64;
    if sec < 60 {
        format!("{}s", sec)
    } else if sec < 3600 {
        format!("{}m{:02}s", sec / 60, sec % 60)
    } else {
        format!("{}h{:02}m", sec / 3600, (sec % 3600) / 60)
    }
}

// 轻量版没有 --bench（cli.rs 的 bench_once 仅在增强版编译），基准统计字段在轻量版无人读取
#[cfg_attr(not(feature = "enhanced"), allow(dead_code))]
struct Snap {
    name: String,
    url: String,
    kind: engine::Kind,
    conn: usize,
    attempts: u32,
    has_referer: bool,
    elapsed: f32,
    status: Status,
    message: String,
    done: u64,
    total: u64,
    speed: f64,
    net_speed: f64,
    disk_speed: f64,
    peak_speed: f64,
    ttfb_ms: u64,
    t90_ms: u64,
    finish_ms: u64,
    flow_hist: [u32; engine::FLOW_BUCKETS],
    flow_samples: u32,
    log: Vec<String>,
    output: Option<PathBuf>,
    #[cfg(feature = "enhanced")]
    av: Option<av::Report>,
}

fn ago_label(at: u64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let d = now.saturating_sub(at);
    if d < 120 {
        "刚刚".into()
    } else if d < 3600 {
        format!("{} 分钟前", d / 60)
    } else if d < 86_400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86_400)
    }
}

/// 诊所「补来源页重试」：已有 Referer 就沿用，没有就用链接所在站点首页。
fn referer_extra(task: &Shared) -> Option<BTreeMap<String, String>> {
    let t = task.lock().ok()?;
    let mut h = t
        .spawn
        .as_ref()
        .map(|s| s.extra.clone())
        .unwrap_or_default();
    if !h.contains_key("Referer") {
        if let Some(origin) = url_origin(&t.url) {
            h.insert("Referer".into(), origin);
        }
    }
    Some(h)
}

fn url_origin(url: &str) -> Option<String> {
    let i = url.find("://")?;
    let rest = &url[i + 3..];
    let end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(format!("{}{}/", &url[..i + 3], &rest[..end]))
}

fn snapshot(task: &Shared) -> Option<Snap> {
    let t = task.lock().ok()?;
    let (conn, has_referer) = t
        .spawn
        .as_ref()
        .map(|s| (s.conn, s.extra.contains_key("Referer")))
        .unwrap_or((0, false));
    Some(Snap {
        name: t.name.clone(),
        url: t.url.clone(),
        kind: t.kind,
        conn,
        attempts: t.attempts,
        has_referer,
        elapsed: t.started.elapsed().as_secs_f32(),
        status: t.status,
        message: t.message.clone(),
        done: t.done,
        total: t.total,
        speed: t.speed,
        net_speed: t.net_speed,
        disk_speed: t.disk_speed,
        peak_speed: t.peak_speed,
        ttfb_ms: t.ttfb_ms,
        t90_ms: t.t90_ms,
        finish_ms: t.finish_ms,
        flow_hist: t.flow_hist,
        flow_samples: t.flow_samples,
        log: t.log.clone(),
        output: t.output.clone(),
        #[cfg(feature = "enhanced")]
        av: t.av.clone(),
    })
}

/// 网络 / 磁盘速度文案（磁盘为 0 表示该引擎无法拆分阶段）
fn io_text(net: f64, disk: f64) -> String {
    if disk > 0.0 {
        format!("网络 {} · 磁盘 {}", fmt_speed(net), fmt_speed(disk))
    } else {
        format!("网络 {}", fmt_speed(net))
    }
}

/// Sakura 风格的胶囊标签
fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).color(fg));
        });
}

/// 自检面板的一行：正常 / 异常 + 说明
fn diag_line(ui: &mut egui::Ui, label: &str, ok: bool, text: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).size(10.5).color(MUTED));
        ui.label(
            RichText::new(if ok { "正常" } else { "异常" })
                .size(10.5)
                .color(if ok { SUCCESS } else { DANGER }),
        );
        ui.label(RichText::new(text).size(10.5).color(TEXT));
    });
}

/// 圆角进度条（自绘，贴合 Sakura 的柔和风格）
fn progress_bar(ui: &mut egui::Ui, frac: f32) -> egui::Response {
    let height = 10.0;
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let radius = CornerRadius::same(5);
    ui.painter().rect_filled(rect, radius, TRACK);
    let frac = frac.clamp(0.0, 1.0);
    if frac > 0.0 {
        let w = (rect.width() * frac).max(height);
        let fill = egui::Rect::from_min_size(rect.min, egui::vec2(w, height));
        ui.painter().rect_filled(fill, radius, PRIMARY);
        // 顶部高光，营造轻微玻璃感
        let gloss = egui::Rect::from_min_size(
            egui::pos2(fill.left(), fill.top()),
            egui::vec2(fill.width(), height * 0.42),
        );
        ui.painter()
            .rect_filled(gloss, CornerRadius::same(5), tint(Color32::WHITE, 42));
    }
    resp
}

/// 圆形主按钮（Sakura 的发送键样式）
fn circle_button(ui: &mut egui::Ui, glyph: &str) -> egui::Response {
    let size = egui::vec2(34.0, 34.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let bg = if resp.clicked() {
        tint(PRIMARY, 66)
    } else if resp.hovered() {
        tint(PRIMARY, 48)
    } else {
        tint(PRIMARY, 26)
    };
    ui.painter().circle_filled(rect.center(), size.x * 0.5, bg);
    if resp.hovered() {
        ui.painter().circle_stroke(
            rect.center(),
            size.x * 0.5 - 0.5,
            Stroke::new(1.0, tint(ACCENT, 150)),
        );
    }
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(19.0),
        PRIMARY,
    );
    resp
}

/// 胶囊次按钮（浅色描边，用于「解析页面」等次要动作）
fn pill_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(12.0).color(PRIMARY))
            .fill(tint(PRIMARY, 16))
            .stroke(Stroke::new(1.0, tint(PRIMARY, 95)))
            .corner_radius(CornerRadius::same(14))
            .min_size(egui::vec2(60.0, 27.0)),
    )
}

/// 用系统外壳打开文件/目录。
/// 不用 `Command::new("explorer")`：程序以管理员身份运行时，explorer 的 DDE 请求
/// 会被已有的资源管理器实例忽略，表现为「点了没反应」。ShellExecuteW 交给外壳处理，
/// 两种情况都能正常打开，失败时还能拿到错误码。
#[cfg(windows)]
fn shell_exec(path: &std::path::Path, params: Option<&str>) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            op: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> isize;
    }
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    };
    let file = wide(path.as_os_str());
    let op = wide(std::ffi::OsStr::new("open"));
    let par = params.map(|p| wide(std::ffi::OsStr::new(p)));
    let rc = unsafe {
        ShellExecuteW(
            0,
            op.as_ptr(),
            file.as_ptr(),
            par.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null()),
            std::ptr::null(),
            1,
        )
    };
    if rc > 32 {
        Ok(())
    } else {
        Err(format!("系统无法打开：{}（错误码 {}）", path.display(), rc))
    }
}

#[cfg(not(windows))]
fn shell_exec(path: &std::path::Path, _params: Option<&str>) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub(crate) fn open_path(path: &std::path::Path) -> Result<(), String> {
    shell_exec(path, None)
}

fn main() -> eframe::Result {
    setup::install_panic_hook();
    // Chrome / Edge 拉起 native messaging host 时只传一个扩展来源，不带 --native-host，
    // 所以两种形式都要识别，并且只走 stdio、不开窗口。
    let first_arg = std::env::args().nth(1).unwrap_or_default();
    if first_arg == "--native-host"
        || first_arg.starts_with("chrome-extension://")
        || first_arg.starts_with("edge-extension://")
    {
        std::process::exit(bridge::native_host_main());
    }
    if std::env::args().nth(1).as_deref() == Some("--open") {
        let p = std::env::args().nth(2).unwrap_or_default();
        match open_path(std::path::Path::new(&p)) {
            Ok(_) => {
                println!("ok");
                std::process::exit(0);
            }
            Err(e) => {
                println!("{}", e);
                std::process::exit(1);
            }
        }
    }
    #[cfg(feature = "enhanced")]
    if std::env::args().nth(1).as_deref() == Some("--av-scan") {
        std::process::exit(cli::av_scan_cmd());
    }
    #[cfg(feature = "enhanced")]
    if std::env::args().nth(1).as_deref() == Some("--bench") {
        std::process::exit(cli::bench());
    }
    #[cfg(feature = "enhanced")]
    if std::env::args().nth(1).as_deref() == Some("--bench-scan") {
        std::process::exit(cli::bench_scan());
    }
    if std::env::args().nth(1).as_deref() == Some("--headless") {
        std::process::exit(cli::headless());
    }
    if std::env::args().nth(1).as_deref() == Some("--scan") {
        std::process::exit(cli::headless_scan());
    }
    #[cfg(feature = "enhanced")]
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        std::process::exit(mcp::run());
    }
    // 单实例：已有窗口在运行时，把它叫到前台，本次直接退出
    if bridge::notify_existing() {
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([980.0, 620.0])
            .with_min_inner_size([800.0, 540.0])
            .with_title("DLKit"),
        ..Default::default()
    };
    eframe::run_native(
        "DLKit",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            setup_style(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}

