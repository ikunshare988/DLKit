//! 连接池版直连下载：探测与首段合并、段内动态切分、备用连接接管、空闲/低速兜底、
//! If-Range 续传校验、最终跳转地址缓存与 DNS 固定（从 engine.rs 拆出的子模块）。

use super::*;

// ---------------- 常驻连接池下载器 ----------------
//
// 与 run_fast 的区别：所有连接共用一个 reqwest 客户端（keep-alive / HTTP/2），
// 不再「每个分块起一个 curl 进程」。带来三点：
//   1. 没有重复握手，起步快、吞吐稳；
//   2. 段内可按字节切分：慢连接只交出「还没下的那半段」，已写字节不重下；
//   3. 预留 1.25× 的连接，速度掉下来时备用连接立即接手（不用等握手）。

const POOL_BOOT: u64 = 1 << 20;
const POOL_MIN_SEG: u64 = 1 << 20;
const POOL_MAX_SEG: u64 = 32 << 20;
const POOL_UNIT_LIMIT: u64 = 262_144;
/// 尾段细分块：最后一段全部按 512KB 切，收尾时每条连接只领一小块，
/// 不会出现「最后一个大段被一条慢连接磨完」。
const POOL_TAIL_BLOCK: u64 = 512 << 10;
const POOL_TAIL_MIN: u64 = 8 << 20;
/// 动态并发上限：各流速度均匀且仍有排队分块时逐步加连接，最多到这里
const POOL_ADAPT_MAX: usize = 128;
/// 尾段/小文件细分下限：空闲连接多或总剩余不足每路 512KB 时，允许把在途段一直对半切到 64KB。
/// 高速链路不会因此多开请求——`try_steal` 的 ETA 门槛（剩余不足 250ms 不切）会先拦住。
const POOL_FINE_FLOOR: u64 = 32 << 10;
/// 评估「剩余数据还能喂饱多少连接」的最小粒度（250ms 内最慢流能传的字节数，至少这么多）
const POOL_FINE_UNIT: u64 = 64 << 10;
/// 还没测出速率的槽位按 4MB/s 兜底：不值当为一个 250ms 内能下完的段再切请求
const POOL_UNKNOWN_KBPS: u64 = 4 << 10;
/// 空闲/卡流超时：等待响应头与每次读操作的上限（每次读到新数据后重新计时，不是整个请求的总时限）。
/// 连续这么久没有收到任何新字节就中断这条连接，由 fetch_range 从已写偏移重试并冷却原线路。
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// 卡流源冷却时长：期间 pick 优先避开它、让其它就绪源接手；没有别的源时仍会回退到它重连
const POOL_STALL_COOLDOWN: Duration = Duration::from_secs(10);
/// 低速/滴流兜底：连续一个窗口内收到的字节低于阈值就按「卡流」处理。
/// 为什么需要它：空闲超时只能发现「完全不来数据」；服务器每几秒挤 1 字节时，
/// 每次读都会重置空闲计时，连接会永远占着 worker（单连接下载则永远卡住）。
/// 默认 30s 内至少收到 64KB（约 2.1 KB/s）；正常限速站点单流通常远高于此，不会误杀。
const POOL_MIN_RATE_WINDOW: Duration = Duration::from_secs(30);
const POOL_MIN_RATE_BYTES: u64 = 64 << 10;

#[derive(Clone, Copy)]
struct LowRateCfg {
    window: Duration,
    min_bytes: u64,
}

/// 读取低速兜底配置：可用环境变量覆盖，便于按网络环境调整或测试
///   DLKIT_MIN_RATE_WINDOW  窗口秒数（可带小数；0 = 关闭低速兜底），默认 30
///   DLKIT_MIN_RATE_BYTES   窗口内最少收到多少字节，默认 65536
fn low_rate_cfg() -> LowRateCfg {
    static CFG: OnceLock<LowRateCfg> = OnceLock::new();
    *CFG.get_or_init(|| {
        let window = std::env::var("DLKIT_MIN_RATE_WINDOW")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(Duration::from_secs_f64)
            .unwrap_or(POOL_MIN_RATE_WINDOW);
        let min_bytes = std::env::var("DLKIT_MIN_RATE_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(POOL_MIN_RATE_BYTES);
        LowRateCfg { window, min_bytes }
    })
}

/// 滴流检测器：按窗口统计收到的字节；窗口到期时若增量低于阈值，返回 Some(该窗口字节数)
struct TrickleGuard {
    window: Duration,
    min_bytes: u64,
    win_start: Instant,
    win_bytes: u64,
}

impl TrickleGuard {
    fn new() -> Self {
        let cfg = low_rate_cfg();
        TrickleGuard {
            window: cfg.window,
            min_bytes: cfg.min_bytes,
            win_start: Instant::now(),
            win_bytes: 0,
        }
    }
    fn add(&mut self, n: u64) {
        self.win_bytes = self.win_bytes.saturating_add(n);
    }
    /// 每收到数据后调用；窗口到期且字节不足阈值时返回该窗口的实际字节数
    fn tripped(&mut self) -> Option<u64> {
        if self.window.is_zero() {
            return None;
        }
        if self.win_start.elapsed() >= self.window {
            let got = self.win_bytes;
            self.win_start = Instant::now();
            self.win_bytes = 0;
            if got < self.min_bytes {
                return Some(got);
            }
        }
        None
    }
}

fn pool_seg(size: u64, conns: usize) -> u64 {
    // 每条连接先分 1 个大块：大块能减少请求/慢启动次数
    // （实测 32 连接 × 1MB 块只有 14MB/s，4.7MB 块可达 45MB/s）。
    // 队列深度不再靠“多切几块”保证，而是由完工连接主动窃取慢连接的后半段，
    // 所以这里可以让块更大，把请求开销降下来。
    let lanes = conns.max(1) as u64;
    (size / lanes)
        .clamp(POOL_MIN_SEG, POOL_MAX_SEG)
        .min(size.max(1))
}

/// 尾段长度：至少 8MB、通常是 2 个 seg，但不超过文件一半（避免小文件全是碎块）
fn pool_tail(size: u64, seg: u64) -> u64 {
    let want = (seg * 2).max(POOL_TAIL_MIN);
    want.min(size / 2)
}

/// 续传粒度：1MB 起，超大文件自动放大，避免出现几十万个单元
fn pool_unit(size: u64) -> u64 {
    let mut unit = POOL_MIN_SEG;
    while size / unit > POOL_UNIT_LIMIT {
        unit <<= 1;
    }
    unit.min(size.max(1))
}

fn pool_bucket(conns: usize) -> usize {
    conns.max(1).next_power_of_two().clamp(16, 256)
}

/// 统一的连接池 Client 构造参数（全局共享客户端与 DNS 固定客户端共用一套配置）
fn pool_client_builder(bucket: usize) -> reqwest::blocking::ClientBuilder {
    // Windows 没有 tcp_user_timeout 分支，builder 不需要 mut；Linux/Android 下才重赋值
    #[allow(unused_mut)]
    let mut builder = reqwest::blocking::Client::builder()
        // 批量下载靠「多条独立 TCP」叠加带宽；HTTP/2 会把几十条流塞进一条连接，
        // 在高速链路上反而受单连接拥塞窗口限制，所以这里固定用 HTTP/1.1
        .http1_only()
        .pool_max_idle_per_host(bucket + 8)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .connect_timeout(POOL_IDLE_TIMEOUT)
        // 关键：阻塞版 ClientBuilder::timeout 只会设到阻塞层（等待响应头 + Response::read 的
        // 每一次读，读到数据后重新计时），不会写进异步内核的「整请求总时限」；
        // 所以它正好等价于应用层空闲超时：连续 10s 没收到新字节就中断换路，而慢但持续
        // 有进展的连接（0.32MB/s 的 8MB 段要 25s）不会被误杀。
        // 注意 pool_request 不能再给单请求加 .timeout()：请求级 timeout 会同时成为总时限，
        // 并覆盖掉这里的读空闲超时。
        .timeout(POOL_IDLE_TIMEOUT)
        // TCP 层兜底：空闲连接由内核 keepalive 探活；Windows 不支持 TCP_USER_TIMEOUT /
        // keepalive retries（socket2 上为 no-op），由应用层空闲超时兜底；Linux/Android 额外设
        // user timeout（已发出数据长期未被确认时强制断开）。
        .tcp_keepalive(Duration::from_secs(15))
        .tcp_keepalive_interval(Duration::from_secs(5))
        .tcp_keepalive_retries(3)
        .user_agent(DEFAULT_UA);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        builder = builder.tcp_user_timeout(POOL_IDLE_TIMEOUT);
    }
    builder
}

fn pool_client(conns: usize) -> Result<reqwest::blocking::Client, EngErr> {
    // 全局共享：按并发档位分桶缓存 Client。多任务复用同一套连接池，
    // 第二个任务不用重新付 DNS + TCP + TLS 握手。
    static CACHE: OnceLock<Mutex<BTreeMap<usize, reqwest::blocking::Client>>> = OnceLock::new();
    let bucket = pool_bucket(conns);
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(c) = cache.lock().ok().and_then(|m| m.get(&bucket).cloned()) {
        return Ok(c);
    }
    let client = pool_client_builder(bucket)
        .build()
        .map_err(|e| EngErr::Fatal(format!("初始化 HTTP 连接池失败：{}", e)))?;
    if let Ok(mut m) = cache.lock() {
        m.insert(bucket, client.clone());
    }
    Ok(client)
}

/// 解析主机名到单个地址（优先 IPv4）：探测阶段系统已解析过一次，
/// 这里命中系统缓存，后续几十条连接直接复用同一个 IP，不再各自查 DNS。
fn pinned_addr(host: &str, port: u16) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let addrs: Vec<std::net::SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()).copied()
}

/// 取一个把 `host` 固定到解析地址的连接池客户端（按 并发档位+主机+端口+地址 缓存，5 分钟过期）。
/// 和全局 Client 一样会复用连接：同一站点的后续任务直接复用已建好的连接与解析结果。
/// 返回 (Client, 说明文字)；解析失败或 IP 字面量时退回全局共享 Client。
fn pool_client_pinned(
    conns: usize,
    url: &str,
) -> Result<(reqwest::blocking::Client, String), EngErr> {
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return Ok((pool_client(conns)?, String::new())),
    };
    let Some(host) = parsed.host_str().map(|s| s.to_string()) else {
        return Ok((pool_client(conns)?, String::new()));
    };
    // IP 字面量不需要 DNS 固定
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Ok((pool_client(conns)?, String::new()));
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let Some(addr) = pinned_addr(&host, port) else {
        // 解析失败：交给共享客户端自己重试/报错
        return Ok((pool_client(conns)?, String::new()));
    };
    let bucket = pool_bucket(conns);
    let key = format!("{}|{}|{}|{}", bucket, host, port, addr);
    static PINNED: OnceLock<Mutex<BTreeMap<String, (Instant, reqwest::blocking::Client)>>> =
        OnceLock::new();
    let cache = PINNED.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(m) = cache.lock() {
        if let Some((at, c)) = m.get(&key) {
            if at.elapsed() < Duration::from_secs(300) {
                return Ok((c.clone(), format!("{} → {}（复用缓存）", host, addr)));
            }
        }
    }
    let client = pool_client_builder(bucket)
        .resolve(&host, addr)
        .build()
        .map_err(|e| EngErr::Fatal(format!("初始化 HTTP 连接池失败：{}", e)))?;
    if let Ok(mut m) = cache.lock() {
        if m.len() >= 64 {
            m.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(300));
            if m.len() >= 64 {
                m.clear();
            }
        }
        m.insert(key, (Instant::now(), client.clone()));
    }
    Ok((client, format!("{} → {}（已固定）", host, addr)))
}

fn pool_request(
    client: &reqwest::blocking::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    start: u64,
    end: u64,
) -> reqwest::blocking::RequestBuilder {
    // 不设请求级总时限：空闲超时由 pool_client 的阻塞层 timeout 统一控制
    // （等待响应头 + 每次读操作各自最多 POOL_IDLE_TIMEOUT，慢而持续有进展的流不被打断）
    let mut rb = client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, format!("bytes={}-{}", start, end));
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if kl == "range" || kl == "accept-encoding" || kl == "host" || kl == "if-range" {
            continue;
        }
        rb = rb.header(k.as_str(), v.as_str());
    }
    rb
}

fn cd_name(cd: &str) -> Option<String> {
    cd.split(';').find_map(|seg| {
        let seg = seg.trim();
        seg.strip_prefix("filename=")
            .map(|v| v.trim_matches('"').to_string())
    })
}

/// 阻塞版 reqwest 把超时错误包成 `io::Error::new(Other, reqwest::Error)`，
/// 这里拆一层判断是不是空闲/等待超时（用于「卡流换路」而不是当普通断开）
fn io_timeout(e: &std::io::Error) -> bool {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
        .map(|re| re.is_timeout())
        .unwrap_or(false)
}

/// 把 reqwest 的错误链展开：只看第一层通常只有一句「error sending request」
fn err_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(src) = cur {
        s.push_str(": ");
        s.push_str(&src.to_string());
        cur = src.source();
    }
    s
}

/// 位图第 u 位 = 第 u 个 unit 已完成
#[inline]
fn bit_done(bits: &[AtomicU64], u: usize) -> bool {
    bits.get(u >> 6)
        .map(|w| (w.load(Ordering::Relaxed) >> (u & 63)) & 1 == 1)
        .unwrap_or(false)
}

/// 把「未完成的单元」合并成下载段：
/// - 普通区按 seg 切大块；
/// - 尾段（最后 pool_tail 字节）按 512KB 切小块；
/// - 已完成单元跳过（续传）。
fn build_ranges(size: u64, unit: u64, seg: u64, bits: &[AtomicU64]) -> Vec<(u64, u64)> {
    let tail = pool_tail(size, seg);
    let tail_start = size - tail;
    let mut out = Vec::new();
    let mut i = 0u64;
    while i * unit < size {
        let u_start = i * unit;
        if bit_done(bits, i as usize) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j * unit < size && !bit_done(bits, j as usize) {
            j += 1;
        }
        let run_end = (j * unit).min(size) - 1;
        let mut s = u_start;
        while s <= run_end {
            let e = if s >= tail_start {
                (s + POOL_TAIL_BLOCK - 1).min(run_end)
            } else {
                (s + seg - 1).min(run_end).min(tail_start - 1)
            };
            out.push((s, e));
            s = e + 1;
        }
        i = j;
    }
    out
}

/// v1 魔数（纯位图，无元数据）；v2 在其后追加 JSON 元数据，读取同时兼容 v1 与旧版 JSON
const POOL_STATE_MAGIC: &[u8; 8] = b"DLKBIT01";
const POOL_STATE_MAGIC_V2: &[u8; 8] = b"DLKBIT02";

/// 状态文件附加元数据（v2）：If-Range 续传校验与最终跳转地址缓存
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct PoolStateMeta {
    /// 发起任务时的原始链接（只有同一链接才复用缓存跳转/校验器）
    #[serde(default)]
    url: String,
    /// 探测阶段最终跳转到的直链地址（缓存起来供下次直接请求）
    #[serde(default)]
    final_url: Option<String>,
    /// 远端 ETag（响应头原值）
    #[serde(default)]
    etag: Option<String>,
    /// 远端 Last-Modified（响应头原值）
    #[serde(default)]
    last_modified: Option<String>,
    /// 用于 If-Range 的校验器（强 ETag 优先，否则 Last-Modified）
    #[serde(default)]
    validator: Option<String>,
}

/// 从响应头提取 (ETag, Last-Modified, If-Range 校验器)。
/// RFC 9110：If-Range 的 ETag 必须是强校验器（不以 W/ 开头），弱 ETag 时改用 Last-Modified。
fn validator_from_headers(
    head: &reqwest::header::HeaderMap,
) -> (Option<String>, Option<String>, Option<String>) {
    let etag = head
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let lm = head
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let strong_etag = etag
        .as_ref()
        .filter(|e| !e.starts_with("W/") && !e.starts_with("w/"))
        .cloned();
    let validator = strong_etag.or_else(|| lm.clone());
    (etag, lm, validator)
}

/// 响应头里的远端文件是否已和续传记录不同（服务端忽略 If-Range 时兜底比较）
fn remote_changed(meta: &PoolStateMeta, head: &reqwest::header::HeaderMap) -> bool {
    let (etag, lm, _) = validator_from_headers(head);
    if let (Some(old), Some(new)) = (meta.etag.as_deref(), etag.as_deref()) {
        if old != new {
            return true;
        }
    }
    if let (Some(old), Some(new)) = (meta.last_modified.as_deref(), lm.as_deref()) {
        if old != new {
            return true;
        }
    }
    false
}

/// 状态文件解析结果（不校验大小/粒度）
struct StateRaw {
    size: u64,
    unit: u64,
    words: Vec<u64>,
    meta: PoolStateMeta,
}

/// 解析状态文件：兼容 v2（位图+元数据）、v1（纯位图）与旧版 JSON（{size, block, done:[...]}）
fn read_state_raw(path: &Path) -> Option<StateRaw> {
    let raw = fs::read(path).ok()?;
    if raw.len() >= 32 && (&raw[..8] == POOL_STATE_MAGIC || &raw[..8] == POOL_STATE_MAGIC_V2) {
        let size = u64::from_le_bytes(raw[8..16].try_into().ok()?);
        let unit = u64::from_le_bytes(raw[16..24].try_into().ok()?);
        let n = u64::from_le_bytes(raw[24..32].try_into().ok()?) as usize;
        let need = 32usize.checked_add(n.checked_mul(8)?)?;
        if raw.len() < need {
            return None;
        }
        let mut words = Vec::with_capacity(n);
        for i in 0..n {
            words.push(u64::from_le_bytes(
                raw[32 + i * 8..40 + i * 8].try_into().ok()?,
            ));
        }
        let mut meta = PoolStateMeta::default();
        if &raw[..8] == POOL_STATE_MAGIC_V2 && raw.len() >= need + 4 {
            let mlen = u32::from_le_bytes(raw[need..need + 4].try_into().ok()?) as usize;
            if raw.len() >= need + 4 + mlen {
                if let Ok(m) =
                    serde_json::from_slice::<PoolStateMeta>(&raw[need + 4..need + 4 + mlen])
                {
                    meta = m;
                }
            }
        }
        return Some(StateRaw {
            size,
            unit,
            words,
            meta,
        });
    }
    #[derive(serde::Deserialize)]
    struct Old {
        size: u64,
        block: u64,
        done: Vec<u64>,
    }
    let old = serde_json::from_slice::<Old>(&raw).ok()?;
    let unit = old.block.max(1);
    let units = ((old.size + unit - 1) / unit).max(1);
    let words_n = ((units + 63) / 64) as usize;
    let mut words = vec![0u64; words_n];
    for o in old.done {
        let u = (o / unit) as usize;
        if u >> 6 < words.len() {
            words[u >> 6] |= 1u64 << (u & 63);
        }
    }
    Some(StateRaw {
        size: old.size,
        unit: old.block,
        words,
        meta: PoolStateMeta::default(),
    })
}

/// 续传状态落盘（v2）：8 字节魔数 + size + unit + 位图字数 + 位图 + 元数据长度 + JSON 元数据
/// （位图仍是紧凑二进制，26 万单元约 32KB；旧版 JSON 每次要序列化 2MB 以上还要持锁）
fn save_pool_state(
    path: &Path,
    size: u64,
    unit: u64,
    bits: &[AtomicU64],
    meta: &PoolStateMeta,
) {
    let meta_raw = serde_json::to_vec(meta).unwrap_or_default();
    let mut out = Vec::with_capacity(36 + bits.len() * 8 + meta_raw.len());
    out.extend_from_slice(POOL_STATE_MAGIC_V2);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&unit.to_le_bytes());
    out.extend_from_slice(&(bits.len() as u64).to_le_bytes());
    for w in bits {
        out.extend_from_slice(&w.load(Ordering::Relaxed).to_le_bytes());
    }
    out.extend_from_slice(&(meta_raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta_raw);
    let _ = fs::write(path, out);
}

/// 按当前大小/粒度从原始状态构造位图；不匹配视为空。返回 (位图, 是否已有完成单元)
fn load_pool_state_from(
    raw: Option<&StateRaw>,
    size: u64,
    unit: u64,
    units: usize,
) -> (Vec<AtomicU64>, bool) {
    let words = (units + 63) / 64;
    let mut loaded: Vec<u64> = Vec::new();
    if let Some(r) = raw {
        if r.size == size && r.unit == unit && r.words.len() == words {
            loaded = r.words.clone();
        }
    }
    let had = loaded.iter().any(|w| *w != 0);
    let out: Vec<AtomicU64> = (0..words)
        .map(|i| AtomicU64::new(loaded.get(i).copied().unwrap_or(0)))
        .collect();
    // 清掉超出 units 的尾部位，避免把越界位当成已完成单元
    if units % 64 != 0 {
        if let Some(last) = out.last() {
            let mask = (1u64 << (units % 64)) - 1;
            last.store(last.load(Ordering::Relaxed) & mask, Ordering::Relaxed);
        }
    }
    (out, had)
}

/// 进程内最终跳转地址缓存：原始链接 → (最终地址, 记住时刻)。有效期 10 分钟；
/// 失败（401/403/404/410/连接失败）时立即丢弃并回原始地址重探。
const REDIRECT_TTL: Duration = Duration::from_secs(600);

fn redirect_cache() -> &'static Mutex<BTreeMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn redirect_lookup(url: &str) -> Option<String> {
    let mut m = redirect_cache().lock().ok()?;
    if let Some((u, at)) = m.get(url) {
        if at.elapsed() < REDIRECT_TTL && u != url {
            return Some(u.clone());
        }
        m.remove(url);
    }
    None
}

fn redirect_remember(orig: &str, final_url: &str) {
    if let Ok(mut m) = redirect_cache().lock() {
        if m.len() >= 128 {
            m.retain(|_, (_, at)| at.elapsed() < REDIRECT_TTL);
            if m.len() >= 128 {
                m.clear();
            }
        }
        if final_url == orig {
            m.remove(orig);
        } else {
            m.insert(orig.to_string(), (final_url.to_string(), Instant::now()));
        }
    }
}

fn redirect_forget(orig: &str) {
    if let Ok(mut m) = redirect_cache().lock() {
        m.remove(orig);
    }
}

/// 在途区间状态：原连接每写一段就更新 off；空闲连接可加锁把 end 缩到中点，
/// 拿走后半段 [mid+1, 旧 end]。两者共用同一把锁，保证不重不漏。
struct StealState {
    off: u64,
    end: u64,
    active: bool,
}

struct PoolCtx {
    client: reqwest::blocking::Client,
    sources: Arc<Sources>,
    headers: BTreeMap<String, String>,
    file: Arc<File>,
    counter: Arc<AtomicU64>,
    counts: Vec<AtomicU32>,
    unit: u64,
    size: u64,
    seg: u64,
    min_split: u64,
    io: Arc<IoStats>,
    limiter: Arc<Limiter>,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    shutdown: AtomicBool,
    fatal: Arc<Mutex<Option<String>>>,
    task: Shared,
    queue: Mutex<Vec<(u64, u64)>>,
    /// 完成位图：第 u 位表示第 u 个 unit 已写完（无锁，替代 BTreeSet + Mutex）
    done_bits: Vec<AtomicU64>,
    done_count: AtomicU64,
    /// 最近一次被限流（429/5xx）的时刻，自适应加并发前要看它
    last_throttle: Mutex<Option<Instant>>,
    /// 下一个可用的流速度槽位（自适应扩容时新线程取号）
    next_slot: AtomicUsize,
    /// 每条 worker 的在途区间（工作窃取用），下标与 rates 一致
    slots: Vec<Mutex<StealState>>,
    /// 成功窃取次数（只用于日志/基准）
    steals: AtomicUsize,
    /// 扩容时一次均分剩余区间的次数（只用于日志/基准）
    rebalances: AtomicUsize,
    /// 空闲/卡流超时触发重试的次数（只用于日志/基准）
    stalls: AtomicUsize,
    /// 低速滴流兜底触发换路的次数（只用于日志/基准）
    low_rates: AtomicUsize,
    /// 上一次打印空闲超时日志的时刻（一轮卡流可能同时有上百条连接超时，限频）
    last_stall_log: Mutex<Option<Instant>>,
    /// 活跃流的中位速度（KB/s），用于判断「这条流是不是明显拖后腿」
    median: AtomicU32,
    /// 每条流的当前速度（KB/s），下标即 worker 槽位
    rates: Vec<AtomicU32>,
    /// 允许启动的备用连接数（spare 线程取走一个就转正）
    spare_permits: AtomicUsize,
    spare_started: AtomicUsize,
    extra: usize,
    /// 真正在下载的 worker 数（不含等活/备用连接）
    working: AtomicUsize,
    /// 首段连接是否还在跑；空闲 worker 靠它判断“还有没有活会从别处冒出来”
    boot_active: AtomicBool,
    fails: AtomicUsize,
    head_bytes: Arc<Mutex<Vec<u8>>>,
    #[cfg(feature = "enhanced")]
    rate: Option<Arc<TaskRate>>,
    /// 本任务开始时刻：基准统计（首字节 / 90% 进度）从这里起算
    t0: Instant,
    /// 首字节到达耗时（毫秒；0 = 未到达）
    ttfb_ms: AtomicU64,
    /// 首次达到 90% 进度的时刻（毫秒；0 = 未达到）
    t90_ms: AtomicU64,
}

impl PoolCtx {
    fn stop(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
            || self.pause.load(Ordering::SeqCst)
            || self.shutdown.load(Ordering::SeqCst)
            || self.fatal.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    fn fail(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.fatal.lock() {
            if g.is_none() {
                *g = Some(msg.into());
            }
        }
    }

    /// 写入一段数据，并按单元累计完成度
    fn add_written(&self, off: u64, n: u64) {
        let now_done = self.counter.fetch_add(n, Ordering::Relaxed) + n;
        // 基准统计：在写入路径上直接记首字节与 90% 进度时刻（不依赖 --bench 的轮询）
        if now_done > 0 {
            if self.ttfb_ms.load(Ordering::Relaxed) == 0 {
                let ms = (self.t0.elapsed().as_millis() as u64).max(1);
                let _ = self.ttfb_ms.compare_exchange(0, ms, Ordering::Relaxed, Ordering::Relaxed);
            }
            if self.size > 0
                && self.t90_ms.load(Ordering::Relaxed) == 0
                && now_done.saturating_mul(10) >= self.size.saturating_mul(9)
            {
                let ms = (self.t0.elapsed().as_millis() as u64).max(1);
                let _ = self.t90_ms.compare_exchange(0, ms, Ordering::Relaxed, Ordering::Relaxed);
            }
        }
        let mut pos = off;
        let end = (off + n).min(self.size);
        while pos < end {
            let u = (pos / self.unit) as usize;
            let u_start = u as u64 * self.unit;
            let u_end = (u_start + self.unit).min(self.size);
            let seg_end = end.min(u_end);
            let add = (seg_end - pos) as u32;
            if let Some(c) = self.counts.get(u) {
                let prev = c.fetch_add(add, Ordering::Relaxed);
                if prev as u64 + add as u64 >= u_end - u_start {
                    if let Some(w) = self.done_bits.get(u >> 6) {
                        let bit = 1u64 << (u & 63);
                        if w.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
                            self.done_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            pos = seg_end;
        }
    }

    /// 启用一条备用连接（已有预热好的 TCP/TLS 连接在池子里等）
    fn activate_spare(&self, why: &str) {
        let started = self.spare_started.fetch_add(1, Ordering::Relaxed);
        if started >= self.extra {
            self.spare_started.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        self.spare_permits.fetch_add(1, Ordering::Relaxed);
        // 备用连接转正也要占并发名额：上限同步 +1，否则会被闸门挡住
        self.limiter.set_cap(self.limiter.cap() + 1);
        log_line(&self.task, format!("启用备用连接：{}", why));
    }

    fn queue_empty(&self) -> bool {
        self.queue.lock().map(|q| q.is_empty()).unwrap_or(true)
    }

    /// 读取某槽位当前在途末尾（可能已被窃取者缩小）
    fn slot_end(&self, slot: usize, fallback: u64) -> u64 {
        self.slots
            .get(slot)
            .and_then(|s| s.lock().ok().map(|g| g.end))
            .unwrap_or(fallback)
    }

    /// 工作窃取：空闲连接从在途大段里拿走后半段，立刻开工。
    /// 挑「预计完成最晚」的可切段（剩余字节 / 本流速率最大；速率未知用中位数兜底），
    /// 原连接保留前半段并在下次写盘时按新 end 收尾。切分下限分三档（见函数内），
    /// 尾段/小文件可细到 64KB 粒度；预计剩余不足 250ms 的段不切，免得高速链路白开请求。
    fn try_steal(&self, thief: usize) -> Option<(u64, u64)> {
        let working = self.working.load(Ordering::Relaxed);
        let cap = self.limiter.cap().max(1);
        let remaining = self
            .size
            .saturating_sub(self.counter.load(Ordering::Relaxed));
        // 三档切分下限：
        //   · 总剩余已不足每路 512KB，或一半以上连接空闲（尾段/小文件）→ 细切到 64KB 粒度；
        //   · 1/4 以上连接空闲 → 256KB；
        //   · 其余（主力下载阶段）→ 正常 min_split，避免把大段切太碎。
        let floor = if remaining <= (cap as u64).saturating_mul(512 << 10) || working * 2 <= cap {
            POOL_FINE_FLOOR
        } else if working * 4 <= cap {
            256 << 10
        } else {
            self.min_split
        };
        // 预计剩余时间 = 剩余字节 / 本流速度（KB/s）；还没测过速的槽位用中位数兜底，
        // 中位数也没有时按 4MB/s 估（宁可先不切，等 200ms 探针出读数）
        let fallback_rate = (self.median.load(Ordering::Relaxed) as u64).max(POOL_UNKNOWN_KBPS);
        // 并发窃取时多个空闲连接会同时盯上同一「最晚完成」的段：先抢到的切完后，
        // 后到的必须换下一个目标，而不是直接放弃再睡 15ms（否则切分级联要慢好几轮）
        for _ in 0..6 {
            let mut best: Option<(usize, u64, u64)> = None;
            for (i, s) in self.slots.iter().enumerate() {
                if i == thief {
                    continue;
                }
                // 写盘/限速期间槽位被锁住，本轮先跳过它
                let g = match s.try_lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if !g.active || g.off > g.end {
                    continue;
                }
                let rem = g.end - g.off + 1;
                if rem <= floor * 2 {
                    continue;
                }
                let rate = self
                    .rates
                    .get(i)
                    .map(|r| r.load(Ordering::Relaxed) as u64)
                    .filter(|v| *v > 0)
                    .unwrap_or(fallback_rate);
                // 剩余时间不到 ~250ms 的段不切：高速链路为几毫秒的尾巴多开请求不划算
                if rem.saturating_mul(1000) <= rate.saturating_mul(250 * 1024) {
                    continue;
                }
                // 优先偷“预计完成最晚”的段：慢连接即使剩得少也先切走后半段，避免拖尾；
                // 流速相同时自然退化为挑剩余最多的段（与之前行为一致）。
                let better = match best {
                    None => true,
                    Some((_, brem, brate)) => {
                        rem as u128 * brate as u128 > brem as u128 * rate as u128
                    }
                };
                if better {
                    best = Some((i, rem, rate));
                }
            }
            let Some((idx, _, _)) = best else {
                return None;
            };
            let mut g = match self.slots.get(idx)?.lock() {
                Ok(g) => g,
                Err(_) => continue,
            };
            if !g.active || g.off > g.end {
                continue;
            }
            let rem = g.end - g.off + 1;
            if rem <= floor * 2 {
                continue;
            }
            let mid = g.off + rem / 2 - 1;
            let upper = (mid + 1, g.end);
            g.end = mid;
            self.steals.fetch_add(1, Ordering::Relaxed);
            return Some(upper);
        }
        None
    }

    /// 扩容时一次性均分剩余区间（替代 8→64 的逐级对半窃取）：把队列区间与在途槽位
    /// 尚未写完的后半段合在一起，按「每段尽量等长」一次性切给「在途连接 + 新线程」。
    /// 在途槽位保留自己那一段（原地收缩 end），其余段按长度升序进队列（先取大块，
    /// 小块留到最后收尾）。队列里已有足够新线程直接领取的任务（Q ≥ add）时不动。
    /// 返回 (成功快照的在途槽位数, 原工作项数, 切分后的总段数)。
    fn rebalance_for_growth(&self, add: usize, min_piece: u64) -> (usize, usize, usize) {
        if add == 0 || min_piece == 0 {
            return (0, 0, 0);
        }
        let mut q = match self.queue.lock() {
            Ok(q) => q,
            Err(_) => return (0, 0, 0),
        };
        if q.len() >= add {
            return (0, 0, 0);
        }
        // 持队列锁期间用 try_lock 拿住在途槽位：原连接无法推进 off，切分点与队列区间
        // 严格互补、不重不漏；拿不到锁的槽位（正在限速/写盘）跳过即可。
        // 全工程没有「持槽位锁再等队列锁」的路径，这里不会死锁。
        let mut items: Vec<(u64, u64, Option<usize>)> = Vec::new(); // (起点, 长度, 槽位 guard 下标)
        for (s, e) in q.drain(..) {
            if s <= e {
                items.push((s, e - s + 1, None));
            }
        }
        let mut guards: Vec<std::sync::MutexGuard<'_, StealState>> = Vec::new();
        for sl in self.slots.iter() {
            if let Ok(g) = sl.try_lock() {
                if g.active && g.off <= g.end {
                    items.push((g.off, g.end - g.off + 1, Some(guards.len())));
                    guards.push(g);
                }
            }
        }
        let active = guards.len();
        let restore = |q: &mut Vec<(u64, u64)>, items: &[(u64, u64, Option<usize>)]| {
            for &(s, len, g) in items {
                if g.is_none() {
                    q.push((s, s + len - 1));
                }
            }
        };
        if items.is_empty() {
            return (0, 0, 0);
        }
        let orig_items = items.len();
        let total: u64 = items.iter().map(|it| it.1).sum();
        // 目标段数：每个在途槽位留一段 + 每个新线程一段；每段不少于 min_piece，
        // 剩余数据不够再细分时保持原样放回队列。
        let want = active.saturating_add(add).max(orig_items);
        let max_pieces = (total / min_piece).max(1) as usize;
        let target = want.min(max_pieces).max(orig_items);
        if target <= orig_items {
            restore(&mut q, &items);
            return (active, orig_items, orig_items);
        }
        // 贪心均分：每轮给「当前平均段长最大」的区间多切一段，直到目标段数
        let mut k: Vec<usize> = vec![1; orig_items];
        let mut pieces = orig_items;
        while pieces < target {
            let mut best: Option<usize> = None;
            for (i, it) in items.iter().enumerate() {
                if it.1 / (k[i] as u64 + 1) < min_piece {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some(b) => it.1 as u128 * k[b] as u128 > items[b].1 as u128 * k[i] as u128,
                };
                if better {
                    best = Some(i);
                }
            }
            let Some(b) = best else { break };
            k[b] += 1;
            pieces += 1;
        }
        // 按 k 切分并回填：在途槽位保留自己那一段（原地收缩 end），其余段进队列
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (i, &(start, len, gidx)) in items.iter().enumerate() {
            let parts = k[i];
            if parts == 1 {
                if gidx.is_none() {
                    out.push((start, start + len - 1));
                }
                continue;
            }
            let base = len / parts as u64;
            let extra = len % parts as u64;
            let mut pos = start;
            for j in 0..parts {
                let plen = base + if (j as u64) < extra { 1 } else { 0 };
                let pend = pos + plen - 1;
                if j == 0 {
                    if let Some(gi) = gidx {
                        guards[gi].end = pend;
                    } else {
                        out.push((pos, pend));
                    }
                } else {
                    out.push((pos, pend));
                }
                pos = pend + 1;
            }
        }
        // 队列用 pop() 从尾部取：按长度升序放，先下大块、尾段小块最后收尾
        out.sort_by_key(|&(s, e)| e - s);
        q.extend(out);
        (active, orig_items, pieces)
    }

    /// 记录一次空闲超时（累计计数 + 限频日志，避免一轮卡流刷屏）
    fn note_stall(&self, off: u64, end: u64, got: u64) {
        let n = self.stalls.fetch_add(1, Ordering::Relaxed) + 1;
        let mut g = match self.last_stall_log.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let now = Instant::now();
        let show = match *g {
            None => true,
            Some(t) => now.duration_since(t) >= Duration::from_secs(1),
        };
        if show {
            *g = Some(now);
            drop(g);
            log_line(
                &self.task,
                format!(
                    "分块 {}–{} 连续 {}s 无新数据，判定卡流并换路（本次已下 {}，累计 {} 次）",
                    off,
                    end,
                    POOL_IDLE_TIMEOUT.as_secs(),
                    human_size(got),
                    n
                ),
            );
        }
    }

    /// 记录一次低速滴流兜底（与空闲超时共用限频日志，避免刷屏）
    fn note_low_rate(&self, off: u64, end: u64, got: u64) {
        let n = self.low_rates.fetch_add(1, Ordering::Relaxed) + 1;
        let mut g = match self.last_stall_log.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let now = Instant::now();
        let show = match *g {
            None => true,
            Some(t) => now.duration_since(t) >= Duration::from_secs(1),
        };
        if show {
            *g = Some(now);
            drop(g);
            let cfg = low_rate_cfg();
            log_line(
                &self.task,
                format!(
                    "分块 {}–{} {:.0}s 内仅收到 {}（阈值 {}），判定低速滴流并换路（累计 {} 次）",
                    off,
                    end,
                    cfg.window.as_secs_f64(),
                    human_size(got),
                    human_size(cfg.min_bytes),
                    n
                ),
            );
        }
    }

    /// 下载 [off, end0]；成功返回 true。失败时把剩余区间放回队列。
    /// 在途期间进度登记在 slots[slot]：空闲连接可随时窃取后半段，原连接每次写盘
    /// 都在同一把锁下按最新 end 截断，保证不重不漏。
    fn fetch_range(&self, mut off: u64, end0: u64, slot: usize) -> bool {
        let slot_lock = match self.slots.get(slot) {
            Some(s) => s,
            None => return false,
        };
        if let Ok(mut g) = slot_lock.lock() {
            *g = StealState {
                off,
                end: end0,
                active: true,
            };
        }
        // 退出（完成/失败/暂停）时清掉在途标记，空闲连接就不会再窃取它
        struct SlotGuard<'a> {
            slot: &'a Mutex<StealState>,
        }
        impl Drop for SlotGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut g) = self.slot.lock() {
                    g.active = false;
                }
            }
        }
        let _slot_guard = SlotGuard { slot: slot_lock };
        let mut attempt = 0u32;
        // 读缓冲提到 1MB 并跨重试复用，减少大块读取的分配和系统调用
        let mut buf = vec![0u8; 1024 * 1024];
        // 低速/滴流兜底：跨重试累计窗口，窗口内字节不足阈值就换路（0 秒 = 关闭）
        let mut trickle = TrickleGuard::new();
        loop {
            // end 可能在下载过程中被窃取者缩小，每轮都取最新值
            let end = match slot_lock.lock() {
                Ok(g) => g.end,
                Err(_) => return false,
            };
            if off > end {
                return true;
            }
            if self.stop() {
                return false;
            }
            // 失败上限随并发放大（至少 60）：10s 级网络闪断会让全部在途连接同时空闲超时，
            // 不能让「一轮超时」就触发全局失败；连续两轮以上（> 2×cap）才放弃
            let fail_limit = self.limiter.cap().saturating_mul(2).max(60);
            if self.fails.load(Ordering::Relaxed) > fail_limit {
                self.fail("多次重试仍失败：网络不稳或站点限流");
                return false;
            }
            attempt += 1;
            if attempt > 6 {
                // 先在槽位锁内注销在途标记再取最新 end 放回队列：
                // 否则窃取者可能同时切走一段，造成同一区间既在队列又被偷走重复下载
                let (alive, cur_end) = match slot_lock.lock() {
                    Ok(mut g) => {
                        g.active = false;
                        (g.off <= g.end, g.end)
                    }
                    Err(_) => return false,
                };
                if alive {
                    self.queue.lock().unwrap().push((off, cur_end));
                }
                self.fails.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            let (src_idx, src) = match self.sources.pick((off / self.seg) as usize, attempt - 1) {
                Some(x) => x,
                None => {
                    self.fail("所有下载源都不可用");
                    return false;
                }
            };
            self.sources.begin(src_idx);
            let t0 = Instant::now();
            let start_off = off;
            // 并发闸门：真正限制同时在途的请求数。429 降并发后这里会挡住新请求，
            // 名额在本次请求结束（含提前 continue / return）时由 Drop 自动归还。
            self.limiter.acquire();
            let _limit_guard = LimitGuard(&self.limiter);
            let resp = pool_request(&self.client, &src, &self.headers, off, end).send();
            let mut reader = match resp {
                Ok(r) => {
                    let code = r.status().as_u16();
                    if matches!(code, 401 | 404 | 410) {
                        self.sources.end(src_idx);
                        self.fail(status_text(code));
                        return false;
                    }
                    if code == 403 || code == 429 || code >= 500 {
                        self.sources.end(src_idx);
                        // 人机验证/风控页不重试，直接给出指引
                        if let Some(hint) = challenge_hint_resp(&r) {
                            self.fail(hint);
                            return false;
                        }
                        if src_idx > 0 {
                            self.sources.mark_bad(src_idx);
                        }
                        // 限流/服务端错误：记录时刻并收缩并发（真正生效，worker 会卡在闸门上）；
                        // 健康一段时间后再由监视线程逐级加回
                        if let Ok(mut g) = self.last_throttle.lock() {
                            *g = Some(Instant::now());
                        }
                        if code == 429 || code >= 500 {
                            let cap = self.limiter.cap();
                            if cap > 4 {
                                self.limiter.shrink((cap * 3 / 4).max(4));
                            }
                        }
                        thread::sleep(Duration::from_millis(400 * (attempt as u64).min(4)));
                        continue;
                    }
                    if code != 206 && !(code == 200 && off == 0) {
                        self.sources.end(src_idx);
                        thread::sleep(Duration::from_millis(300));
                        continue;
                    }
                    r
                }
                Err(e) => {
                    self.sources.end(src_idx);
                    if e.is_timeout() {
                        // 连接/等响应头超时（含复用的旧连接已失效）：只冷却当前源，
                        // 让其它就绪源接手；不会把镜像永久标坏
                        self.sources.cool(src_idx, POOL_STALL_COOLDOWN);
                        self.note_stall(off, end, 0);
                    } else if src_idx > 0 {
                        self.sources.mark_bad(src_idx);
                    }
                    self.fails.fetch_add(1, Ordering::Relaxed);
                    log_line(
                        &self.task,
                        format!("分块 {}–{} 连接失败：{}", off, end, err_chain(&e)),
                    );
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };

            let mut probe_written = 0u64;
            let mut last_probe = Instant::now();
            // 首次探针 200ms 就出读数，让自适应扩容尽早触发；之后每 0.5s 更新
            let mut probe_gap = Duration::from_millis(200);
            let mut net_err = false;
            // 本次请求是否因空闲超时（连续 POOL_IDLE_TIMEOUT 没收到新字节）被打断
            let mut timed_out = false;
            // 本次请求是否因低速滴流（窗口内字节低于阈值）被打断，附带该窗口收到的字节数
            let mut low_got: Option<u64> = None;
            loop {
                if self.stop() {
                    self.sources.end(src_idx);
                    return false;
                }
                if src_idx > 0 && self.sources.is_slow(src_idx) {
                    net_err = true;
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        // 与窃取者互斥：持锁期间按最新 end 截断、限速、写盘、推进 off。
                        // 窃取者只能拿 off 之后的未写区间（mid ≥ off）；超读的字节丢弃。
                        let mut st = match slot_lock.lock() {
                            Ok(g) => g,
                            Err(_) => return false,
                        };
                        let avail = if st.end >= off { st.end - off + 1 } else { 0 };
                        let take = (n as u64).min(avail) as usize;
                        if take == 0 {
                            break;
                        }
                        bandwidth().throttle(take as u64);
                        #[cfg(feature = "enhanced")]
                        if let Some(r) = &self.rate {
                            r.throttle(take as u64);
                        }
                        let tw = Instant::now();
                        if self.file.seek_write(&buf[..take], off).is_err() {
                            drop(st);
                            self.sources.end(src_idx);
                            self.fail("写入磁盘失败");
                            return false;
                        }
                        self.io
                            .disk_ns
                            .fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        self.io
                            .disk_bytes
                            .fetch_add(take as u64, Ordering::Relaxed);
                        let off_before = off;
                        off += take as u64;
                        st.off = off;
                        let left = st.end.saturating_add(1).saturating_sub(off);
                        drop(st);
                        self.add_written(off_before, take as u64);
                        self.sources.note_bytes(src_idx, take as u64);
                        trickle.add(take as u64);
                        if let Some(got) = trickle.tripped() {
                            low_got = Some(got);
                            break;
                        }

                        // 速率探针（只给监视/自适应并发用）：每 512KB 或每 1s 记一次；
                        // 用本次请求的累计写入 / 请求耗时，避免分段探针把速率算成一半
                        probe_written += take as u64;
                        if probe_written >= 512 << 10 || last_probe.elapsed() >= probe_gap {
                            let secs = t0.elapsed().as_secs_f64().max(0.001);
                            let total = off - start_off;
                            let kbps = (total as f64 / secs / 1024.0) as u32;
                            if let Some(r) = self.rates.get(slot) {
                                r.store(kbps.max(1), Ordering::Relaxed);
                            }
                            probe_written = 0;
                            probe_gap = Duration::from_millis(500);
                            last_probe = Instant::now();
                        }
                        // 到达（或被窃取后收缩到的）当前末尾；多读的字节属于窃取者
                        if left == 0 || take < n {
                            break;
                        }
                    }
                    Err(e) => {
                        net_err = true;
                        timed_out = io_timeout(&e);
                        break;
                    }
                }
            }
            self.sources.end(src_idx);
            // end 可能刚被窃取者缩小
            let now_end = self.slot_end(slot, end);
            if off > now_end {
                self.sources.prove(src_idx);
                // 本次请求完整交付：说明链路已恢复，清零全局累计失败计数，
                // 避免长时间下载里零星卡流/闪断累计到阈值后误判失败
                self.fails.store(0, Ordering::Relaxed);
                return true;
            }
            if let Some(got) = low_got {
                // 低速滴流：和空闲超时一样冷却当前源、保留已写字节、不重置 attempt；
                // 计入失败次数，避免整条线路都在滴流时无限拖下去
                self.sources.cool(src_idx, POOL_STALL_COOLDOWN);
                self.note_low_rate(off, now_end, got);
                net_err = true;
            } else if timed_out {
                // 卡流/空闲超时：冷却当前源，有镜像时下一次 pick 自动换到别的源；
                // 单源时冷却不会挡住回退（pick 最后一档仍会选它），相当于重连一条新连接。
                // 已写字节保留；但不重置 attempt，同一段连续卡流多次后按失败把剩余区间
                // 放回队列，交给别的连接重试。
                self.sources.cool(src_idx, POOL_STALL_COOLDOWN);
                self.note_stall(off, now_end, off - start_off);
            } else if off > start_off {
                // 有进展就重置重试计数，从断点继续
                attempt = 0;
                if net_err {
                    self.fails.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            if net_err {
                self.fails.fetch_add(1, Ordering::Relaxed);
            }
            // 卡流后稍等片刻就换路重试，不必像普通断开那样等 300ms
            thread::sleep(Duration::from_millis(if timed_out || low_got.is_some() {
                100
            } else {
                300
            }));
        }
    }
}

/// 连接池 worker 循环。初始 conn 个 + extra 个备用；自适应扩容时再由监视线程追加。
///
/// 工作窃取模型：worker 先从队列取活；队列空了就立刻从在途大段里“偷”后半段
/// （直接切开在途区间，原连接继续前半段），所以连接不会因为队列空而空转；
/// 只有队列空、没有在途段、首段也结束时才退出。
fn pool_worker(ctx: Arc<PoolCtx>, id: usize, is_spare: bool) {
    if is_spare {
        // 备用连接：等许可。连接本身已经预热在池子里，转正即可开工。
        while !ctx.stop() {
            if ctx.spare_permits.load(Ordering::Relaxed) > 0 {
                ctx.spare_permits.fetch_sub(1, Ordering::Relaxed);
                break;
            }
            thread::sleep(Duration::from_millis(60));
        }
        if ctx.stop() {
            return;
        }
    }
    loop {
        if ctx.stop() {
            return;
        }
        // 先记“我在干活”再取活：避免 pop 到计数 +1 之间的空档被误判为“没人下”
        ctx.working.fetch_add(1, Ordering::Relaxed);
        let next = ctx.queue.lock().unwrap().pop();
        match next {
            Some((s, e)) => {
                ctx.fetch_range(s, e, id);
                ctx.working.fetch_sub(1, Ordering::Relaxed);
            }
            None => {
                ctx.working.fetch_sub(1, Ordering::Relaxed);
                if ctx.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                // 队列空了：看看有没有在途大段可以偷一半过来立刻开工
                if let Some((s, e)) = ctx.try_steal(id) {
                    ctx.working.fetch_add(1, Ordering::Relaxed);
                    ctx.fetch_range(s, e, id);
                    ctx.working.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                let working = ctx.working.load(Ordering::Relaxed);
                let boot = ctx.boot_active.load(Ordering::Relaxed);
                // 真的没活了（没有在途段、首段也结束）才退出
                if working == 0 && !boot {
                    return;
                }
                // 别人可能刚取走一个分块还没登记完，稍等再看
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

/// 采样一次每流速度，累加到任务的直方图（每 250ms 一次，开销很小）。
/// `only_active=true` 只统计在途 worker；收尾兜底时允许把本任务最后一个速率样本也算进去。
fn sample_flow_hist(ctx: &PoolCtx, only_active: bool) {
    let mut hist = [0u32; FLOW_BUCKETS];
    let mut n = 0u32;
    for (i, r) in ctx.rates.iter().enumerate() {
        let active = !only_active
            || ctx
                .slots
                .get(i)
                .and_then(|s| s.try_lock().ok().map(|g| g.active))
                .unwrap_or(false);
        let kbps = r.load(Ordering::Relaxed);
        if active && kbps > 0 {
            hist[flow_bucket(kbps as f64 / 1024.0)] += 1;
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    if let Ok(mut t) = ctx.task.lock() {
        for i in 0..FLOW_BUCKETS {
            t.flow_hist[i] = t.flow_hist[i].saturating_add(hist[i]);
        }
        t.flow_samples = t.flow_samples.saturating_add(n);
    }
}

/// 连接池版直链下载：探测与首段合并、段内动态切分、备用连接接管
pub fn run_pool(
    task: Shared,
    url: &str,
    headers: &BTreeMap<String, String>,
    out_dir: &Path,
    conn: usize,
) -> Result<PathBuf, EngErr> {
    // 基准统计从 run_pool 入口起算（含探测/跳转/TLS 握手），首字节时刻才是真正的 TTFB
    let task_t0 = Instant::now();
    let _ = fs::create_dir_all(out_dir);
    let pause = task
        .lock()
        .map(|t| t.pause.clone())
        .unwrap_or_else(|_| Arc::new(AtomicBool::new(false)));
    let cancel = task
        .lock()
        .map(|t| t.cancel.clone())
        .unwrap_or_else(|_| Arc::new(AtomicBool::new(false)));

    let conn = conn.max(1);
    let extra = ((conn as f64 * 0.25).ceil() as usize).max(1).min(16);
    #[cfg(feature = "enhanced")]
    let rate = task.lock().ok().and_then(|t| t.rate.clone());
    let client = pool_client(conn + extra)?;

    let base_name = sanitize_name(&filename_from_url(url));
    // 同名但来源不同的半成品保留，另选文件名。
    let (stem, ext) = split_ext(&base_name);
    let (name0, state_path, pre_state, reuse_name) = (0..=999)
        .find_map(|n| {
            let name = if n == 0 { base_name.clone() } else { format!("{} ({}){}", stem, n, ext) };
            let path = out_dir.join(&name);
            let state = out_dir.join(format!("{}.dlkit.state", name));
            if !path.try_exists().ok()? {
                return Some((name, state, None, false));
            }
            let raw = read_state_raw(&state)?;
            (raw.meta.url == url).then_some((name, state, Some(raw), true))
        })
        .ok_or_else(|| EngErr::Fatal("找不到可用的下载文件名".into()))?;
    let mut out_path = out_dir.join(&name0);

    #[cfg(feature = "enhanced")]
    log_line(
        &task,
        format!(
            "目标：{}（{} 路 + {} 备用，单任务限速 {}）",
            url,
            conn,
            extra,
            match &rate {
                Some(_) => "已启用",
                None => "跟随全局",
            }
        ),
    );
    #[cfg(not(feature = "enhanced"))]
    log_line(
        &task,
        format!("目标：{}（{} 路 + {} 备用）", url, conn, extra),
    );

    // 先读旧状态：续传时用其中的校验器做 If-Range，并可直接尝试上次缓存的最终地址
    let pre_state = pre_state.filter(|s| {
        s.size > 0 && s.unit == pool_unit(s.size)
            && fs::metadata(&out_path).is_ok_and(|m| m.is_file() && m.len() == s.size)
    });
    let state_has_done = pre_state
        .as_ref()
        .map(|s| s.words.iter().any(|w| *w != 0))
        .unwrap_or(false)
        && out_path.exists();
    let same_url = pre_state
        .as_ref()
        .map(|s| s.meta.url == url)
        .unwrap_or(false);
    let mut if_range: Option<String> = if state_has_done && same_url {
        pre_state.as_ref().and_then(|s| s.meta.validator.clone())
    } else {
        None
    };
    let mut boot_targets: Vec<(String, bool)> = Vec::new();
    let cached_target = redirect_lookup(url).or_else(|| {
        if same_url {
            pre_state.as_ref().and_then(|s| s.meta.final_url.clone())
        } else {
            None
        }
    });
    if let Some(c) = cached_target {
        if c != url {
            boot_targets.push((c, true));
        }
    }
    boot_targets.push((url.to_string(), false));

    // 首段请求：同时完成「探测大小」和「下载第一段」，不给握手多付一次时间。
    // 只用 1MB：太大会让首条连接独占大块，后面的 worker 分不到活，反而拖慢峰值。
    // 有旧续传记录时带 If-Range：远端文件变了服务端会返回 200 而不是 206，据此丢弃旧位图重下。
    let mut boot_from_cache = false;
    let mut resp = loop {
        let Some((target, is_cached)) = boot_targets.first().cloned() else {
            return Err(EngErr::Soft("连接失败：没有可用的下载地址".into()));
        };
        boot_targets.remove(0);
        let mut rb = pool_request(&client, &target, headers, 0, POOL_BOOT - 1);
        if let Some(v) = if_range.as_deref() {
            rb = rb.header(IF_RANGE, v);
        }
        match rb.send() {
            Ok(r) => {
                let c = r.status().as_u16();
                if is_cached && (matches!(c, 401 | 403 | 404 | 410) || c >= 500) {
                    // 缓存的最终地址已失效（签名过期/临时链接/节点异常）：丢弃后回原始地址重探
                    redirect_forget(url);
                    log_line(
                        &task,
                        format!("缓存的最终地址返回 HTTP {}，回原始地址重新探测", c),
                    );
                    continue;
                }
                if is_cached {
                    boot_from_cache = true;
                }
                break r;
            }
            Err(e) => {
                if is_cached {
                    redirect_forget(url);
                    log_line(
                        &task,
                        format!(
                            "缓存的最终地址连接失败（{}），回原始地址重新探测",
                            err_chain(&e)
                        ),
                    );
                    continue;
                }
                return Err(EngErr::Soft(format!("连接失败：{}", err_chain(&e))));
            }
        }
    };

    // If-Range 校验失败（远端已变化）时丢弃旧续传记录并从 0 重下：
    //   · 带 If-Range 的 Range 请求收到 200 → 校验器不匹配（或服务端不再支持 Range）；
    //   · 收到 206 但响应头 ETag/Last-Modified 与记录不符 → 服务端忽略了 If-Range。
    let mut restart_from_scratch = false;
    let mut code = resp.status().as_u16();
    let changed_206 = code == 206
        && pre_state
            .as_ref()
            .map(|s| remote_changed(&s.meta, resp.headers()))
            .unwrap_or(false);
    if if_range.is_some() && (code == 200 || changed_206) {
        restart_from_scratch = true;
        if_range = None;
        log_line(
            &task,
            "远端文件已变化（If-Range 校验不一致），丢弃旧续传记录并从 0 重新下载".into(),
        );
        // 向刚解析出的最终地址重发不带 If-Range 的首段请求（省一次 302）；
        // 最终地址不可用（跳转后的签名地址可能随旧文件一起失效）时回原始地址兜底
        let retry_url = resp.url().to_string();
        drop(resp);
        let mut again = pool_request(&client, &retry_url, headers, 0, POOL_BOOT - 1).send();
        if !matches!(&again, Ok(r) if r.status().as_u16() < 400) {
            again = pool_request(&client, url, headers, 0, POOL_BOOT - 1).send();
        }
        resp = again.map_err(|e| EngErr::Soft(format!("连接失败：{}", err_chain(&e))))?;
        code = resp.status().as_u16();
    }

    if matches!(code, 401 | 404 | 410) || code == 403 {
        return Err(if matches!(code, 401 | 404 | 410) {
            EngErr::Fatal(status_text(code))
        } else {
            EngErr::Soft(status_text(code))
        });
    }
    if code >= 400 {
        return Err(EngErr::Soft(status_text(code)));
    }
    let final_url = resp.url().to_string();
    let head = resp.headers().clone();
    let (etag, last_modified, validator) = validator_from_headers(&head);
    let state_meta = PoolStateMeta {
        url: url.to_string(),
        final_url: Some(final_url.clone()),
        etag,
        last_modified,
        validator,
    };
    if final_url != url {
        redirect_remember(url, &final_url);
    } else {
        redirect_forget(url);
    }
    let http_ver = if resp.version() == reqwest::Version::HTTP_2 {
        "h2"
    } else {
        "h1.1"
    };
    let ranges = code == 206;
    let size = if ranges {
        head.get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
    } else {
        head.get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let mut probe_msg = format!(
        "探测：HTTP {} / {}，{}，大小 {}；最终地址 {}",
        code,
        http_ver,
        if ranges { "支持分片" } else { "不支持分片" },
        human_size(size),
        final_url
    );
    if boot_from_cache {
        probe_msg.push_str("（命中缓存地址，跳过跳转）");
    }
    if if_range.is_some() {
        probe_msg.push_str("（已带 If-Range 校验）");
    }
    log_line(&task, probe_msg);
    if ranges && size == 0 {
        return Err(EngErr::Soft("无法从 Content-Range 获取文件大小".into()));
    }

    let name = head
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(cd_name)
        .unwrap_or_else(|| filename_from_url(&final_url));
    let final_name = pick_name(out_dir, &sanitize_name(&name), Some(&out_path));
    if let Ok(mut t) = task.lock() {
        if size > 0 {
            t.total = size;
        }
        if t.name.is_empty() || t.name == "解析中…" {
            t.name = final_name.clone();
        }
    }

    let file = Arc::new(
        OpenOptions::new()
            .create_new(!reuse_name)
            .read(true)
            .write(true)
            .open(&out_path)
            .map_err(|e| EngErr::Fatal(format!("无法打开目标文件：{}", e)))?,
    );
    // 必须在预分配之前验长度，重下前清理位图，防止中途退出后复用旧块。
    let can_resume = ranges && size > 0 && !restart_from_scratch
        && if_range.is_some() && !changed_206
        && pre_state.as_ref().is_some_and(|s| {
            s.size == size && s.words.len() as u64 == size.div_ceil(s.unit).div_ceil(64)
        })
        && file.metadata().is_ok_and(|m| m.len() == size);
    if !can_resume {
        match fs::remove_file(&state_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(EngErr::Fatal(format!("无法清除失效续传记录：{}", e))),
        }
        if reuse_name {
            log_line(&task, "续传条件不满足，从零下载".into());
            file.set_len(0)
                .map_err(|e| EngErr::Fatal(format!("无法重置目标文件：{}", e)))?;
        }
    }

    if !ranges || size == 0 {
        if let Ok(mut t) = task.lock() {
            t.message = "单连接下载中…".into();
        }
        log_line(&task, "目标不支持分片，单连接下载".into());
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        let mut last = Instant::now();
        let mut last_off = 0u64;
        // 低速/滴流兜底：单连接既没有 Range 可换路、也没有 worker 可窃取，
        // 窗口内字节不足阈值时直接报错退出，由上层改用 aria2/重试，避免永远卡住
        let mut trickle = TrickleGuard::new();
        loop {
            if cancel.load(Ordering::SeqCst) || pause.load(Ordering::SeqCst) {
                return Err(EngErr::Soft("已中断，进度已保留".into()));
            }
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    trickle.add(n as u64);
                    if let Some(got) = trickle.tripped() {
                        let cfg = low_rate_cfg();
                        log_line(
                            &task,
                            format!(
                                "单连接下载 {:.0}s 内仅收到 {}（阈值 {}），判定低速滴流并中止",
                                cfg.window.as_secs_f64(),
                                human_size(got),
                                human_size(cfg.min_bytes)
                            ),
                        );
                        return Err(EngErr::Soft(format!(
                            "下载速率过低（{:.0}s 内仅收到 {}），已中止；可重试或改用 aria2",
                            cfg.window.as_secs_f64(),
                            human_size(got)
                        )));
                    }
                    bandwidth().throttle(n as u64);
                    #[cfg(feature = "enhanced")]
                    if let Some(r) = &rate {
                        r.throttle(n as u64);
                    }
                    if file.seek_write(&buf[..n], off).is_err() {
                        return Err(EngErr::Fatal("写入磁盘失败".into()));
                    }
                    off += n as u64;
                    if last.elapsed() >= Duration::from_millis(300) {
                        let secs = last.elapsed().as_secs_f64().max(0.001);
                        let sp = (off - last_off) as f64 / 1048576.0 / secs;
                        set_progress(&task, off, size.max(off), sp);
                        last = Instant::now();
                        last_off = off;
                    }
                }
                Err(e) => return Err(EngErr::Soft(format!("下载中断：{}", e))),
            }
        }
        let got = off;
        if got == 0 {
            return Err(EngErr::Soft("没有收到任何数据".into()));
        }
        if size > 0 && got != size {
            return Err(EngErr::Soft(format!(
                "收到 {} / {} 字节，可能被站点中断",
                got, size
            )));
        }
        set_progress(&task, got, got.max(size), 0.0);
        drop(file);
        if final_name != name0 {
            out_path = rename_out(&out_path, out_dir, &final_name);
        }
        return Ok(out_path);
    }

    if file.metadata().map(|m| m.len()).unwrap_or(0) != size {
        ensure_space(out_dir, size)?;
        file.set_len(size)
            .map_err(|e| EngErr::Fatal(format!("预分配磁盘空间失败：{}", e)))?;
    }

    let unit = pool_unit(size);
    let seg = pool_seg(size, conn);
    // 工作窃取的最小分块：大约每块允许被均分到 1/32 再停（下限 256KB、上限 2MB）。
    // 下限太小会放大请求开销，太大则高并发时剩余数据喂不饱所有连接（128 路至少需要 32MB）。
    let min_split = (seg / 32).clamp(256 << 10, 2 << 20);
    let units = ((size + unit - 1) / unit) as usize;
    let done_bits = if !can_resume {
        load_pool_state_from(None, size, unit, units).0
    } else {
        load_pool_state_from(pre_state.as_ref(), size, unit, units).0
    };
    let mut done_units = 0u64;
    let mut base = 0u64;
    for u in 0..units {
        if bit_done(&done_bits, u) {
            done_units += 1;
            let u_start = u as u64 * unit;
            base += (u_start + unit).min(size) - u_start;
        }
    }
    if done_units > 0 {
        log_line(
            &task,
            format!(
                "发现续传记录：已完成 {}/{} 块，跳过已下载部分",
                done_units, units
            ),
        );
    }
    let counts: Vec<AtomicU32> = (0..units)
        .map(|i| {
            let u_start = i as u64 * unit;
            let len = ((u_start + unit).min(size) - u_start) as u32;
            AtomicU32::new(if bit_done(&done_bits, i) { len } else { 0 })
        })
        .collect();
    let counter = Arc::new(AtomicU64::new(base));

    let boot_end = (POOL_BOOT - 1).min(size - 1);
    let boot_done = (0..=boot_end / unit).all(|u| bit_done(&done_bits, u as usize));
    let mut queue = build_ranges(size, unit, seg, &done_bits);
    // queue 用 pop() 取活（从尾部取）：反转后先下大块，512KB 尾段小块留在最后收尾，
    // 收尾时每条连接拿到的都是小块，不会出现「最后只剩一条连接磨一个大段」。
    queue.reverse();
    let tail_blocks = queue
        .iter()
        .filter(|(s, _)| *s >= size - pool_tail(size, seg))
        .count();
    if !boot_done {
        // 首段由已经打开的那条连接负责，别让 worker 重复下
        queue.retain_mut(|(s, e)| {
            if *s <= boot_end {
                *s = boot_end + 1;
            }
            *s <= *e
        });
    }

    // 镜像：校验通过后逐个加入（首段数据流会顺带填好比对用的开头字节）
    let cands = if size >= 4 << 20 && std::env::var("DLKIT_NO_MIRROR").is_err() {
        mirror_candidates_for(&[url, final_url.as_str()])
    } else {
        Vec::new()
    };
    let sources = Arc::new(Sources::new(final_url.clone(), cands.len()));
    let head_bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    for (i, curl_url) in cands.into_iter().enumerate() {
        let sources_v = sources.clone();
        let headers_v = headers.clone();
        let head_v = head_bytes.clone();
        let task_v = task.clone();
        thread::spawn(move || {
            if let Ok(()) = verify_mirror(&curl_url, size, &headers_v, &head_v) {
                sources_v.set_url(i + 1, curl_url.clone());
                log_line(
                    &task_v,
                    format!(
                        "镜像已加入：{}（{} 源并行下载）",
                        host_of(&curl_url).unwrap_or_else(|| curl_url.clone()),
                        sources_v.ready()
                    ),
                );
            }
        });
    }

    if let Ok(mut t) = task.lock() {
        t.message = format!("{} 路连接池下载中…", conn);
    }
    log_line(
        &task,
        format!(
            "{} 个分块 × {:.2} MB（其中尾段 {} 块 × {} KB），连接池 {} + 备用 {}，{}",
            queue.len() + if boot_done { 0 } else { 1 },
            seg as f64 / 1048576.0,
            tail_blocks,
            POOL_TAIL_BLOCK / 1024,
            conn,
            extra,
            http_ver
        ),
    );

    // DNS 固定：探测阶段已完成域名解析，后续几十条连接共用同一个解析结果，
    // 不再各自查 DNS（解析失败或 IP 直链时自动退回共享 Client）
    let (pool_cli, dns_note) = match pool_client_pinned(conn + extra, &final_url) {
        Ok(x) => x,
        Err(_) => (client.clone(), String::new()),
    };
    if !dns_note.is_empty() {
        log_line(&task, format!("DNS 固定：{}", dns_note));
    }

    let ctx = Arc::new(PoolCtx {
        client: pool_cli,
        sources,
        headers: headers.clone(),
        file: file.clone(),
        counter: counter.clone(),
        counts,
        unit,
        size,
        seg,
        min_split,
        io: Arc::new(IoStats::default()),
        limiter: Arc::new(Limiter::new(conn)),
        cancel: cancel.clone(),
        pause: pause.clone(),
        shutdown: AtomicBool::new(false),
        fatal: Arc::new(Mutex::new(None)),
        task: task.clone(),
        queue: Mutex::new(queue),
        done_bits,
        done_count: AtomicU64::new(done_units),
        last_throttle: Mutex::new(None),
        // 槽位编号：0..conn+extra 是常驻 worker，conn+extra 留给首段连接（可被窃取），
        // 之后的号给自适应扩容的新 worker
        next_slot: AtomicUsize::new(conn + extra + 1),
        slots: (0..conn + extra + 1 + POOL_ADAPT_MAX)
            .map(|_| {
                Mutex::new(StealState {
                    off: 0,
                    end: 0,
                    active: false,
                })
            })
            .collect(),
        steals: AtomicUsize::new(0),
        rebalances: AtomicUsize::new(0),
        stalls: AtomicUsize::new(0),
        low_rates: AtomicUsize::new(0),
        last_stall_log: Mutex::new(None),
        median: AtomicU32::new(0),
        // 预留首段 + 自适应扩容的槽位，新线程按 next_slot 取号
        rates: (0..conn + extra + 1 + POOL_ADAPT_MAX)
            .map(|_| AtomicU32::new(0))
            .collect(),
        spare_permits: AtomicUsize::new(0),
        spare_started: AtomicUsize::new(0),
        extra,
        working: AtomicUsize::new(0),
        boot_active: AtomicBool::new(!boot_done),
        fails: AtomicUsize::new(0),
        head_bytes: head_bytes.clone(),
        #[cfg(feature = "enhanced")]
        rate,
        t0: task_t0,
        ttfb_ms: AtomicU64::new(0),
        t90_ms: AtomicU64::new(0),
    });

    // 首段：已经在传的这条连接直接写进文件。
    // 同样登记到槽位 boot_slot：1MB 首段在按连接限速的站点上要跑 3s+，
    // 必须允许空闲连接窃取它的后半段，否则小文件/短任务会被首段拖住。
    let boot_slot = conn + extra;
    let boot = {
        let ctx = ctx.clone();
        thread::spawn(move || {
            if boot_done {
                ctx.boot_active.store(false, Ordering::Relaxed);
                return;
            }
            ctx.working.fetch_add(1, Ordering::Relaxed);
            let boot_lock = ctx.slots.get(boot_slot);
            if let Some(sl) = boot_lock {
                if let Ok(mut g) = sl.lock() {
                    *g = StealState {
                        off: 0,
                        end: boot_end,
                        active: true,
                    };
                }
            }
            struct BootGuard<'a> {
                slot: Option<&'a Mutex<StealState>>,
            }
            impl Drop for BootGuard<'_> {
                fn drop(&mut self) {
                    if let Some(sl) = self.slot {
                        if let Ok(mut g) = sl.lock() {
                            g.active = false;
                        }
                    }
                }
            }
            let _boot_guard = BootGuard { slot: boot_lock };
            let mut off = 0u64;
            let t0 = Instant::now();
            let mut probe_written = 0u64;
            let mut last_probe = Instant::now();
            let mut probe_gap = Duration::from_millis(200);
            let mut buf = vec![0u8; 1024 * 1024];
            // 低速/滴流兜底：首段连接窗口内字节不足阈值时同样中止并回收剩余区间
            let mut trickle = TrickleGuard::new();
            loop {
                if ctx.stop() {
                    break;
                }
                match resp.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let Some(sl) = boot_lock else { break };
                        // 与窃取者互斥：按最新 end 截断、限速、写盘、推进 off
                        let mut st = match sl.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        let avail = if st.end >= off { st.end - off + 1 } else { 0 };
                        let take = (n as u64).min(avail) as usize;
                        if take == 0 {
                            break;
                        }
                        bandwidth().throttle(take as u64);
                        #[cfg(feature = "enhanced")]
                        if let Some(r) = &ctx.rate {
                            r.throttle(take as u64);
                        }
                        let tw = Instant::now();
                        if ctx.file.seek_write(&buf[..take], off).is_err() {
                            drop(st);
                            ctx.fail("写入磁盘失败");
                            break;
                        }
                        ctx.io
                            .disk_ns
                            .fetch_add(tw.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        ctx.io
                            .disk_bytes
                            .fetch_add(take as u64, Ordering::Relaxed);
                        if off < 1024 {
                            if let Ok(mut h) = ctx.head_bytes.lock() {
                                if h.len() < 1024 {
                                    let from = (h.len() as u64).saturating_sub(off) as usize;
                                    if from < take {
                                        h.extend_from_slice(&buf[from..take]);
                                    }
                                }
                            }
                        }
                        let off_before = off;
                        off += take as u64;
                        st.off = off;
                        let left = st.end.saturating_add(1).saturating_sub(off);
                        drop(st);
                        ctx.add_written(off_before, take as u64);
                        trickle.add(take as u64);
                        if let Some(got) = trickle.tripped() {
                            ctx.sources.cool(0, POOL_STALL_COOLDOWN);
                            ctx.note_low_rate(off, boot_end, got);
                            break;
                        }
                        // 首段连接的速率也记入 rates，供自适应并发判断（含在 live 里）
                        probe_written += take as u64;
                        if probe_written >= 512 << 10 || last_probe.elapsed() >= probe_gap {
                            let secs = t0.elapsed().as_secs_f64().max(0.001);
                            let kbps = (off as f64 / secs / 1024.0) as u32;
                            if let Some(r) = ctx.rates.get(boot_slot) {
                                r.store(kbps.max(1), Ordering::Relaxed);
                            }
                            probe_written = 0;
                            probe_gap = Duration::from_millis(500);
                            last_probe = Instant::now();
                        }
                        // 到达（或被窃取后收缩到的）当前末尾；多读的字节属于窃取者
                        if left == 0 || take < n {
                            break;
                        }
                    }
                    Err(e) => {
                        // 首段/长连接卡流：冷却主源并计数，未收完区间稍后会放回队列，
                        // 由其它连接（或重连后的新连接）接着下
                        if io_timeout(&e) {
                            ctx.sources.cool(0, POOL_STALL_COOLDOWN);
                            ctx.note_stall(off, boot_end, off);
                        }
                        break;
                    }
                }
            }
            // 先在槽位锁内注销，再把没收完的剩余区间放回队列：
            // 原实现首段读出错时只退出不回收，会留下永远补不上的 1MB 空洞。
            let (alive, cur_end) = match boot_lock {
                Some(sl) => match sl.lock() {
                    Ok(mut g) => {
                        g.active = false;
                        (g.off <= g.end, g.end)
                    }
                    Err(_) => (false, 0),
                },
                None => (false, 0),
            };
            if alive && off <= cur_end && !ctx.stop() {
                ctx.queue.lock().unwrap().push((off, cur_end));
                ctx.fails.fetch_add(1, Ordering::Relaxed);
            }
            ctx.working.fetch_sub(1, Ordering::Relaxed);
            ctx.boot_active.store(false, Ordering::Relaxed);
        })
    };

    let mut handles = Vec::new();
    for id in 0..conn + extra {
        let ctx = ctx.clone();
        let is_spare = id >= conn;
        handles.push(thread::spawn(move || pool_worker(ctx, id, is_spare)));
    }

    // 备用连接预热：先把 TCP/TLS 建好放进池子，需要时直接开工，不再等握手
    if ranges && extra > 0 {
        let ctx_w = ctx.clone();
        let url_w = final_url.clone();
        let headers_w = headers.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            let mut hs = Vec::new();
            for _ in 0..ctx_w.extra {
                let client = ctx_w.client.clone();
                let url = url_w.clone();
                let headers = headers_w.clone();
                hs.push(thread::spawn(move || {
                    if let Ok(mut r) = pool_request(&client, &url, &headers, 0, 0).send() {
                        let mut b = [0u8; 1];
                        let _ = r.read(&mut b);
                    }
                }));
            }
            for h in hs {
                let _ = h.join();
            }
        });
    }

    // 监视：进度、速度、中位数、备用触发、状态落盘
    let mut last_done = counter.load(Ordering::Relaxed);
    let mut last_t = Instant::now();
    let mut speed = 0.0f64;
    let mut peak = 0.0f64;
    let mut low_streak = 0u32;
    let mut last_save = Instant::now();
    let mut last_median = Instant::now();
    let mut last_hist = Instant::now();
    let mut hist_any = false;
    // 扩容/验证调度：条件满足就立即扩容（200ms 速率探针 + 300ms 首个吞吐样本后即可触发），
    // 每次扩容/验证失败后隔 0.5s 再检查；没提升（本机带宽打满/账号限速）则冷却 8s。
    let mut next_adapt = Instant::now();
    // 扩容验证：grow_base 记录上轮扩容时的吞吐，下一轮看是否真的涨了
    let mut grow_base: Option<f64> = None;
    let mut grow_hold = Instant::now();
    let mut cap_noted = false;
    let mut peak_conn = ctx.limiter.cap();
    let mut smooth_disk = 0.0f64;
    let mut snap = (0u64, 0u64);
    // 调试开关：DLKIT_POOL_DEBUG=1 时每秒记录调度器内部状态（不设该环境变量时无开销）
    let dbg = std::env::var("DLKIT_POOL_DEBUG").is_ok();
    let mut last_dbg = Instant::now();
    loop {
        let now = Instant::now();
        if dbg && now.duration_since(last_dbg) >= Duration::from_secs(1) {
            last_dbg = now;
            let ql = ctx.queue.lock().map(|q| q.len()).unwrap_or(0);
            let cap = ctx.limiter.cap();
            let w = ctx.working.load(Ordering::Relaxed);
            let st = ctx.steals.load(Ordering::Relaxed);
            let live: Vec<u32> = ctx
                .rates
                .iter()
                .map(|r| r.load(Ordering::Relaxed))
                .filter(|v| *v > 0)
                .collect();
            let mn = live.iter().min().copied().unwrap_or(0);
            let mx = live.iter().max().copied().unwrap_or(0);
            log_line(
                &ctx.task,
                format!(
                    "[dbg] done={:.1}M speed={:.2} work={} q={} cap={} live={} rate={}k-{}k steals={} rebal={} stall={} lowrate={}",
                    counter.load(Ordering::Relaxed) as f64 / 1048576.0,
                    speed,
                    w,
                    ql,
                    cap,
                    live.len(),
                    mn,
                    mx,
                    st,
                    ctx.rebalances.load(Ordering::Relaxed),
                    ctx.stalls.load(Ordering::Relaxed),
                    ctx.low_rates.load(Ordering::Relaxed)
                ),
            );
        }
        let cur = counter.load(Ordering::Relaxed).min(size);
        peak_conn = peak_conn.max(ctx.limiter.cap());
        let dt = now.duration_since(last_t).as_secs_f64();
        // 首个吞吐样本 200ms 就出：与 200ms 速率探针同步，让自适应扩容尽早触发；
        // 之后按 300ms 窗口做 EWMA
        if dt >= if speed == 0.0 { 0.2 } else { 0.3 } {
            let inst = cur.saturating_sub(last_done) as f64 / 1048576.0 / dt;
            speed = if speed == 0.0 {
                inst
            } else {
                speed * 0.65 + inst * 0.35
            };
            set_progress(&task, cur, size, speed);

            let db = ctx.io.disk_bytes.load(Ordering::Relaxed);
            let dn = ctx.io.disk_ns.load(Ordering::Relaxed);
            let disk_inst = if dn > snap.1 && db >= snap.0 {
                (db - snap.0) as f64 / ((dn - snap.1) as f64 / 1e9) / 1048576.0
            } else {
                smooth_disk
            };
            smooth_disk = if smooth_disk == 0.0 {
                disk_inst
            } else {
                smooth_disk * 0.6 + disk_inst * 0.4
            };
            snap = (db, dn);
            set_io(&task, speed, smooth_disk);
            if speed > peak {
                peak = speed;
            }
            last_done = cur;
            last_t = now;
        }
        if now.duration_since(last_median) >= Duration::from_secs(1) {
            last_median = now;
            let mut v: Vec<u32> = ctx
                .rates
                .iter()
                .map(|r| r.load(Ordering::Relaxed))
                .filter(|v| *v > 0)
                .collect();
            if !v.is_empty() {
                v.sort_unstable();
                ctx.median.store(v[v.len() / 2], Ordering::Relaxed);
            }
            // 多源：明显慢于最快源的镜像不再分配新分块
            let ready = ctx.sources.ready_flags();
            if ready.iter().filter(|r| **r).count() > 1 {
                let speeds: Vec<f64> = (0..ready.len())
                    .map(|i| if ready[i] { ctx.sources.speed_of(i) } else { 0.0 })
                    .collect();
                let fastest = speeds.iter().cloned().fold(0.0f64, f64::max);
                if fastest >= 0.5 {
                    for i in 1..speeds.len() {
                        if ready[i]
                            && speeds[i] > 0.0
                            && speeds[i] < fastest * 0.25
                            && ctx.sources.mark_slow(i)
                        {
                            log_line(
                                &ctx.task,
                                format!("镜像过慢（{:.2} MB/s），不再使用", speeds[i]),
                            );
                        }
                    }
                }
            }
            // 整体吞吐明显低于峰值、且还有活（排队或在途）时，才启用备用
            let pending = !ctx.queue_empty() || ctx.working.load(Ordering::Relaxed) > 0;
            if pending && peak > 2.0 && speed < peak * 0.6 {
                low_streak += 1;
            } else {
                low_streak = 0;
            }
            if pending && low_streak >= 2 {
                low_streak = 0;
                let why = format!("整体 {:.2} MB/s 低于峰值 {:.2} MB/s", speed, peak);
                ctx.activate_spare(&why);
            }
        }
        // 自适应并发（目标并发模型）：速率探针 200ms + 首个吞吐样本 200ms 就出，条件满足立即扩容。
        // 大多数连接都在忙、速度均匀 → 多半是服务端按连接限速或高延迟链路：
        //   · 首轮目标并发 8 倍、已验证轮次 4 倍（8→64→128，128 路封顶），并受
        //     「剩余数据能喂饱多少路」限制（按最慢流 250ms 能传的字节数估，至少 64KB 一块；
        //     短文件/尾段也能扩起来）。
        // 新线程会窃取在途大段的后半段立刻开工，不用等队列有剩块。加完一轮 0.5s 后对比整体
        // 吞吐是否真的涨 ≥20%；没涨（本机带宽打满/账号限速）就冷却 8s 再试，避免盲目堆线程。
        // 最近被限流（429/5xx）→ 10s 内不扩。
        if now >= next_adapt && now >= grow_hold {
            let cap = ctx.limiter.cap();
            if cap < POOL_ADAPT_MAX {
                let busy = ctx.working.load(Ordering::Relaxed);
                let remaining = size.saturating_sub(counter.load(Ordering::Relaxed));
                let has_work = !ctx.queue_empty() || busy > 0;
                let throttled = ctx
                    .last_throttle
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .map(|t| t.elapsed() < Duration::from_secs(10))
                    .unwrap_or(false);
                let mut live_n = 0usize;
                let mut mn = u32::MAX;
                let mut mx = 0u32;
                for r in &ctx.rates {
                    let v = r.load(Ordering::Relaxed);
                    if v > 0 {
                        live_n += 1;
                        if v < mn {
                            mn = v;
                        }
                        if v > mx {
                            mx = v;
                        }
                    }
                }
                // 至少 80% 的并发在忙（留余量给轮询/窃取切换的瞬间），且已有首个吞吐样本
                if speed > 0.0
                    && has_work
                    && !throttled
                    && live_n >= 2
                    && busy * 5 >= cap * 4
                {
                    // 200ms 短窗口测速有抖动（实测 0.6–1.0 MB/s 都属正常），阈值放宽到 0.45
                    let even = (mn as f64) / (mx as f64) > 0.45;
                    if even {
                        // 扩容倍数：首轮直接 8 倍（8→64→128；条件已要求各流均匀、连接全忙，
                        // 说明多半按连接限速；首轮只翻倍/4 倍会让 8 路起步的限速站点多等 0.5s，
                        // 短任务/小文件损失明显），已验证则 4 倍。两者都受 128 封顶与
                        // 「剩余数据可喂饱路数」限制；加完 0.5s 后仍要验证吞吐 ≥1.2×。
                        let factor = if grow_base.is_some() { 4 } else { 8 };
                        // 剩余数据还能喂饱多少路：按「最慢一条流 250ms 能传的字节数」
                        // （至少 64KB）为一块估算——短文件/尾段也能继续扩容，
                        // 不会被 min_split 卡住；250ms 内能下完的段不值得再开连接。
                        let unit = (mn as u64).saturating_mul(256).max(POOL_FINE_UNIT);
                        let feedable = (remaining / unit).max(cap as u64) as usize;
                        let want = cap
                            .saturating_mul(factor)
                            .max(cap + 4)
                            .min(POOL_ADAPT_MAX)
                            .min(feedable);
                        if want > cap {
                            next_adapt = now + Duration::from_millis(500);
                            let verified = match grow_base {
                                None => true,
                                Some(base) => speed >= base * 1.2,
                            };
                            if verified {
                                let add = want - cap;
                                // 一次性均分剩余区间：让在途连接与新线程各拿一段大小相近的活，
                                // 避免新线程排队逐个对半窃取（8→64 级联）拖慢短任务/小文件。
                                // 最小段取 64KB（与细切下限 32KB×2 一致）；队列已够新线程直接
                                // 领取（Q ≥ add）时函数原样返回、不做任何切分。
                                let (ra, ri, rp) = ctx.rebalance_for_growth(add, POOL_FINE_UNIT);
                                if rp > ri {
                                    ctx.rebalances.fetch_add(1, Ordering::Relaxed);
                                    log_line(
                                        &ctx.task,
                                        format!(
                                            "扩容时一次均分剩余区间：{} 条在途 + {} 个排队 → {} 段（每条约 {} KB）",
                                            ra,
                                            ri - ra,
                                            rp,
                                            remaining / rp as u64 / 1024
                                        ),
                                    );
                                }
                                ctx.limiter.set_cap(cap + add);
                                for _ in 0..add {
                                    let slot = ctx.next_slot.fetch_add(1, Ordering::Relaxed);
                                    if slot < ctx.rates.len() && slot < ctx.slots.len() {
                                        let c2 = ctx.clone();
                                        handles.push(thread::spawn(move || {
                                            pool_worker(c2, slot, false)
                                        }));
                                    }
                                }
                                grow_base = Some(speed.max(0.01));
                                log_line(
                                    &ctx.task,
                                    format!(
                                        "各流速度均匀（{:.2}–{:.2} MB/s）且连接在忙，目标并发 {} → {} 路",
                                        mn as f64 / 1024.0,
                                        mx as f64 / 1024.0,
                                        cap,
                                        ctx.limiter.cap()
                                    ),
                                );
                                if ctx.limiter.cap() >= POOL_ADAPT_MAX && !cap_noted {
                                    cap_noted = true;
                                    log_line(
                                        &ctx.task,
                                        format!(
                                            "已用到 {} 路并发，若速度仍低可能是账号/IP 限速或服务端瓶颈",
                                            POOL_ADAPT_MAX
                                        ),
                                    );
                                }
                            } else {
                                // 上一轮加并发没带来吞吐提升：冷却后再试，别继续堆线程
                                let base = grow_base.unwrap_or(speed);
                                grow_base = None;
                                grow_hold = now + Duration::from_secs(8);
                                log_line(
                                    &ctx.task,
                                    format!(
                                        "上轮扩容后吞吐 {:.2}→{:.2} MB/s 提升不明显，暂停自动扩容 8s",
                                        base, speed
                                    ),
                                );
                            }
                        } else {
                            // 剩余数据喂不饱更多连接：放慢检查频率
                            next_adapt = now + Duration::from_secs(1);
                        }
                    }
                }
            }
        }
        if now.duration_since(last_save) >= Duration::from_secs(5) {
            last_save = now;
            save_pool_state(&state_path, size, unit, &ctx.done_bits, &state_meta);
        }
        // 每流速度直方图：前 300ms 内先采到第一份样本（短任务也有数据），之后每 250ms 一次
        if now.duration_since(last_hist)
            >= if hist_any {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(100)
            }
        {
            last_hist = now;
            let before = ctx.task.lock().map(|t| t.flow_samples).unwrap_or(0);
            sample_flow_hist(&ctx, true);
            if !hist_any {
                let after = ctx.task.lock().map(|t| t.flow_samples).unwrap_or(0);
                hist_any = after > before;
            }
        }

        let idle = ctx.queue_empty()
            && ctx.working.load(Ordering::Relaxed) == 0
            && !ctx.boot_active.load(Ordering::Relaxed);
        if idle || ctx.stop() {
            break;
        }
        // 50ms 轮询：收尾判断和扩容响应都更及时（原先 120ms 会在每次完成时白等最多 0.12s）
        thread::sleep(Duration::from_millis(50));
    }

    ctx.shutdown.store(true, Ordering::SeqCst);
    let _ = boot.join();
    for h in handles {
        let _ = h.join();
    }
    // 收尾补齐基准指标：很短的任务可能在 300ms 速度窗口到来前就结束（原先 peak 会记 0）
    let final_cur = counter.load(Ordering::Relaxed).min(size);
    let final_dt = last_t.elapsed().as_secs_f64();
    if final_cur > last_done && final_dt >= 0.005 {
        let inst = (final_cur - last_done) as f64 / 1048576.0 / final_dt;
        if inst > peak {
            peak = inst;
        }
    }
    // 极短任务连第一份在途样本都没采到：把本任务已测出的最后速率兜底计入一次
    let hist_before = task.lock().map(|t| t.flow_samples).unwrap_or(0);
    if hist_before == 0 {
        sample_flow_hist(&ctx, false);
    }
    let finish_ms = (ctx.t0.elapsed().as_millis() as u64).max(1);
    if let Ok(mut t) = task.lock() {
        if peak > t.peak_speed {
            t.peak_speed = peak;
        }
        t.ttfb_ms = ctx.ttfb_ms.load(Ordering::Relaxed);
        t.t90_ms = ctx.t90_ms.load(Ordering::Relaxed);
        t.finish_ms = finish_ms;
    }
    save_pool_state(&state_path, size, unit, &ctx.done_bits, &state_meta);

    if let Some(msg) = ctx.fatal.lock().unwrap().take() {
        return Err(EngErr::Fatal(msg));
    }
    if pause.load(Ordering::SeqCst) {
        return Err(EngErr::Soft("已暂停，进度已保留".into()));
    }
    if cancel.load(Ordering::SeqCst) {
        return Err(EngErr::Soft("已取消，进度已保留".into()));
    }
    let finished = ctx.done_count.load(Ordering::Relaxed) as usize;
    if finished < units {
        return Err(EngErr::Soft(format!(
            "已完成 {}/{} 块，进度已保留，重新运行可续传",
            finished, units
        )));
    }
    let _ = fs::remove_file(&state_path);
    set_progress(&task, size, size, 0.0);
    let elapsed = task
        .lock()
        .map(|t| t.started.elapsed().as_secs_f32())
        .unwrap_or(0.0);
    log_line(
        &task,
        format!(
            "完成：{}，用时 {:.1}s，平均 {:.2} MB/s（并发峰值 {} 路，工作窃取 {} 次，扩容均分 {} 次，空闲超时换路 {} 次，低速滴流换路 {} 次）",
            human_size(size),
            elapsed,
            if elapsed > 0.0 {
                size as f64 / 1048576.0 / elapsed as f64
            } else {
                0.0
            },
            peak_conn,
            ctx.steals.load(Ordering::Relaxed),
            ctx.rebalances.load(Ordering::Relaxed),
            ctx.stalls.load(Ordering::Relaxed),
            ctx.low_rates.load(Ordering::Relaxed)
        ),
    );
    drop(file);
    drop(ctx);
    if final_name != name0 {
        out_path = rename_out(&out_path, out_dir, &final_name);
    }
    Ok(out_path)
}
