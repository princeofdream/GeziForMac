//! GeZi 下载引擎：定长分片 + worker 池并发 + 慢连接抢占 + 断点续传。
//!
//! 旧实现是「片数 = 并发×8」的固定切片，跑起来有三个毛病，
//! 也是「传了一会就变慢」的直接原因：
//!
//! 1. **片太大**：16 并发 → 128 片 → 一个 10GB 文件每片 80MB。
//!    单连接跑 80MB，中间只要被 CDN 降速，剩下的几十 MB 就慢慢爬。
//! 2. **没有队列**：一片一个 task + 信号量。快连接跑完就结束，
//!    最后剩下的几个慢片没人帮 → 典型的长尾（进度条最后 1% 卡住）。
//! 3. **慢连接没人管**：连接被服务端限速后只能干等，
//!    而重连一条新连接通常能立刻恢复满速。
//!
//! 新实现：
//! - 分片按**固定大小**（默认 8MB）切，片数由文件大小决定；
//! - 队列 + worker 池：谁空谁取，无长尾；
//! - **慢连接抢占**：单连接速率持续低于阈值 → 砍掉连接、把剩余区间放回队头重连。
//!   重连**必须是新的 TCP 连接**（禁用连接池 + HTTP/1.1 + `Connection: close`），
//!   否则复用被限速的旧连接等于没抢；抢占额度由令牌桶持续补充，用完就放弃只会稳在低速。
//! - 记账全是原子量，进度 200ms 节流上报，不再每收一块数据抢一次锁；
//! - 下载走 [`gezi_net::build_download_client`]：没有整体请求超时，只有读超时兜底。
use futures_util::StreamExt;
use gezi_core::resume::{self, ResumeChunk, ResumeState};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// 默认分片大小：8MB。足够小，单连接被降速时损失有限；
/// 又足够大，不至于为一个大文件排出几万条 Range 请求。
pub const DEFAULT_CHUNK_SIZE: i64 = 8 * 1024 * 1024;
/// 单片下限：再小就只剩请求开销。
const MIN_CHUNK_SIZE: i64 = 512 * 1024;
/// 分片数上限（续传文件是逐片一行，太多会拖慢保存与加载）。
const MAX_CHUNKS: i64 = 4096;
/// 攒够这么多字节再落盘一次，避免小 write 打满系统调用。
const WRITE_BUFFER: usize = 256 * 1024;
/// 进度上报节流。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// 速率统计窗口。
const SPEED_WINDOW: Duration = Duration::from_secs(2);
/// 剩余不足这么多就不再抢占：快下完了，重连反而更慢。
const MIN_PREEMPT_REMAIN: i64 = 2 * 1024 * 1024;
/// 默认慢连接阈值：128KB/s（低于它说明这条连接基本没在跑）。
pub const DEFAULT_MIN_SPEED: u64 = 128 * 1024;
/// 同一片最多抢占几次（真正的限流靠全局令牌桶，这里只是防止单片死循环）。
const MAX_PREEMPT_PER_CHUNK: u8 = 30;

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub url: String,
    pub dest: PathBuf,
    /// 已知总大小；<=0 时自动探测。
    pub total_size: i64,
    pub validator: String,
    /// 源文件指纹（总长|网盘|fid），用于防止「同名不同源」误续传。
    pub source_key: String,
    pub concurrency: usize,
    /// 目标分片大小（字节），<=0 用 [`DEFAULT_CHUNK_SIZE`]。
    pub chunk_size: i64,
    /// 慢连接阈值（字节/秒），0 = 关闭抢占。
    pub min_speed: u64,
    pub ua: String,
    pub referer: String,
    /// 会话 Cookie。夸克 CDN 有防盗链：不带 Cookie 的直链请求会被判「直链失效」（406/412）。
    pub cookie: String,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            dest: PathBuf::new(),
            total_size: 0,
            validator: String::new(),
            source_key: String::new(),
            concurrency: 16,
            chunk_size: DEFAULT_CHUNK_SIZE,
            min_speed: DEFAULT_MIN_SPEED,
            ua: String::new(),
            referer: String::new(),
            cookie: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub downloaded: u64,
    pub total: u64,
}

/// 分片规划：按固定片大小切，片数不足并发数时自动缩小片长以吃满并发。
pub fn plan_chunks(total: i64, concurrency: usize, chunk_size: i64) -> Vec<ResumeChunk> {
    if total <= 0 {
        return vec![];
    }
    let conc = concurrency.max(1) as i64;
    let mut size = if chunk_size > 0 { chunk_size } else { DEFAULT_CHUNK_SIZE };
    if size < MIN_CHUNK_SIZE {
        size = MIN_CHUNK_SIZE;
    }
    // 小文件也要能跑满并发（否则 16 并发只有 1 条连接在干活）；
    // 但不会再切到 MIN_CHUNK_SIZE 以下，免得 1KB 文件被切成 16 个碎片。
    if (total + size - 1) / size < conc {
        size = ((total + conc - 1) / conc).max(MIN_CHUNK_SIZE);
    }
    // 片数上限：超大文件把片放大，别把续传文件撑爆。
    if (total + size - 1) / size > MAX_CHUNKS {
        size = (total + MAX_CHUNKS - 1) / MAX_CHUNKS;
    }
    if size < 1 {
        size = 1;
    }

    let mut chunks = Vec::new();
    let mut start = 0i64;
    while start < total {
        let end = (start + size - 1).min(total - 1);
        chunks.push(ResumeChunk { start, end, position: 0 });
        start = end + 1;
    }
    chunks
}

async fn probe_size(client: &reqwest::Client, opts: &DownloadOptions) -> Result<i64, String> {
    let resp = client
        .get(&opts.url)
        .header("Range", "bytes=0-0")
        .header("User-Agent", &opts.ua)
        .header("Referer", &opts.referer)
        .header("Cookie", &opts.cookie)
        .send()
        .await
        .map_err(|e| format!("探测大小失败: {e}"))?;

    if let Some(cr) = resp.headers().get("content-range").and_then(|v| v.to_str().ok()) {
        if let Some(slash) = cr.rfind('/') {
            if let Ok(n) = cr[slash + 1..].trim().parse::<i64>() {
                if n > 0 {
                    return Ok(n);
                }
            }
        }
    }
    if let Some(cl) = resp.headers().get("content-length").and_then(|v| v.to_str().ok()) {
        if let Ok(n) = cl.parse::<i64>() {
            return Ok(n);
        }
    }
    Ok(0)
}

type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

/// 所有 worker 共享的下载上下文（只读配置 + 原子量记账）。
struct Ctx {
    client: reqwest::Client,
    url: String,
    ua: String,
    referer: String,
    cookie: String,
    chunks: Vec<ResumeChunk>,
    positions: Arc<Vec<AtomicI64>>,
    downloaded: AtomicU64,
    total: u64,
    queue: StdMutex<VecDeque<usize>>,
    preempts: Vec<AtomicU8>,
    /// 抢占令牌：每秒补充 workers 个，上限 2×workers。
    /// 这样「重连换连接」能持续做，又不会在限速时疯狂握手。
    preempt_tokens: AtomicUsize,
    /// 诊断用：累计抢占次数。
    preempt_total: AtomicUsize,
    /// 抢占是否有收益：连续无收益就暂停，避免越抢越慢。
    preempt_enabled: AtomicBool,
    min_speed: u64,
    cancel: CancellationToken,
    failed: AtomicBool,
    err: StdMutex<Option<String>>,
}

enum Fetched {
    Done,
    /// 连接太慢，已落盘的部分保留，剩余区间需要重连继续。
    Preempt,
    Cancelled,
}

/// 单次 Range 请求的下载；过程中随时可能因为太慢而主动放弃。
async fn fetch(
    ctx: &Ctx,
    file: &mut tokio::fs::File,
    idx: usize,
    chunk: ResumeChunk,
    start_pos: i64,
) -> Result<Fetched, String> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let len = chunk.length();
    let mut pos = start_pos;
    if len <= 0 || pos >= len {
        return Ok(Fetched::Done);
    }

    let abs_start = chunk.start + pos;
    let resp = ctx
        .client
        .get(&ctx.url)
        .header("Range", format!("bytes={}-{}", abs_start, chunk.end))
        .header("Connection", "close")
        .header("User-Agent", &ctx.ua)
        .header("Referer", &ctx.referer)
        .header("Cookie", &ctx.cookie)
        .send()
        .await
        .map_err(|e| format!("分片请求失败: {e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        // 服务器认为已经到文件末尾：当作下完。
        ctx.positions[idx].store(len, Ordering::Relaxed);
        return Ok(Fetched::Done);
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!("分片下载失败: HTTP {status}（服务器未返回 206 Range 响应）"));
    }

    file.seek(std::io::SeekFrom::Start(abs_start as u64))
        .await
        .map_err(|e| format!("seek 失败: {e}"))?;

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(WRITE_BUFFER);
    let mut win_start = Instant::now();
    let mut win_bytes: u64 = 0;

    while let Some(item) = stream.next().await {
        if ctx.cancel.is_cancelled() {
            if !buf.is_empty() {
                file.write_all(&buf).await.map_err(|e| format!("写盘失败: {e}"))?;
            }
            file.flush().await.map_err(|e| format!("flush 失败: {e}"))?;
            return Ok(Fetched::Cancelled);
        }

        let bytes = item.map_err(|e| format!("流读取失败: {e}"))?;
        buf.extend_from_slice(&bytes);
        win_bytes += bytes.len() as u64;
        pos += bytes.len() as i64;
        ctx.positions[idx].store(pos, Ordering::Relaxed);
        ctx.downloaded.fetch_add(bytes.len() as u64, Ordering::Relaxed);

        if buf.len() >= WRITE_BUFFER {
            file.write_all(&buf).await.map_err(|e| format!("写盘失败: {e}"))?;
            buf.clear();
        }

        // 只在窗口内已有数据时才判定，避开连接刚建好的抖动。
        if win_start.elapsed() >= SPEED_WINDOW && win_bytes > 0 {
            let slow = should_preempt(ctx, idx, win_bytes, win_start.elapsed(), pos, len);
            win_bytes = 0;
            win_start = Instant::now();
            if slow {
                if !buf.is_empty() {
                    file.write_all(&buf).await.map_err(|e| format!("写盘失败: {e}"))?;
                }
                file.flush().await.map_err(|e| format!("flush 失败: {e}"))?;
                return Ok(Fetched::Preempt);
            }
        }
    }

    if !buf.is_empty() {
        file.write_all(&buf).await.map_err(|e| format!("写盘失败: {e}"))?;
    }
    file.flush().await.map_err(|e| format!("flush 失败: {e}"))?;
    Ok(Fetched::Done)
}

/// 这条连接是不是慢到该砍了。
fn should_preempt(ctx: &Ctx, idx: usize, bytes: u64, elapsed: Duration, pos: i64, len: i64) -> bool {
    if ctx.min_speed == 0 || !ctx.preempt_enabled.load(Ordering::Relaxed) {
        return false;
    }
    let secs = elapsed.as_secs_f64().max(0.001);
    if (bytes as f64 / secs) >= ctx.min_speed as f64 {
        return false;
    }
    // 快下完了就别折腾。
    if len - pos < MIN_PREEMPT_REMAIN {
        return false;
    }
    if ctx.preempts[idx].load(Ordering::Relaxed) >= MAX_PREEMPT_PER_CHUNK {
        return false;
    }
    // 全局预算：限速是整个账号级别的，抢太多次也没用。
    if ctx
        .preempt_tokens
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| b.checked_sub(1))
        .is_err()
    {
        return false;
    }
    ctx.preempts[idx].fetch_add(1, Ordering::Relaxed);
    ctx.preempt_total.fetch_add(1, Ordering::Relaxed);
    true
}

fn fail(ctx: &Ctx, msg: String) {
    if !ctx.failed.swap(true, Ordering::SeqCst) {
        *ctx.err.lock().unwrap() = Some(msg);
    }
    ctx.cancel.cancel();
}

async fn worker(ctx: Arc<Ctx>, mut file: tokio::fs::File) {
    loop {
        if ctx.cancel.is_cancelled() {
            return;
        }
        let idx = match ctx.queue.lock().unwrap().pop_front() {
            Some(i) => i,
            None => return,
        };
        let chunk = ctx.chunks[idx].clone();
        let pos = ctx.positions[idx].load(Ordering::Relaxed);
        if chunk.length() <= 0 || pos >= chunk.length() {
            continue;
        }

        let len = chunk.length();
        match fetch(&ctx, &mut file, idx, chunk, pos).await {
            Ok(Fetched::Done) => {
                // 服务端可能提前结束流（连接被掐、Content-Length 不符），
                // 这时「请求结束」不等于「这一片下完了」，要接着下。
                if ctx.positions[idx].load(Ordering::Relaxed) < len {
                    if ctx.preempts[idx].fetch_add(1, Ordering::Relaxed) < MAX_PREEMPT_PER_CHUNK {
                        ctx.queue.lock().unwrap().push_front(idx);
                    } else {
                        fail(&ctx, format!("分片 #{} 反复未下载完整", idx));
                        return;
                    }
                }
            }
            Ok(Fetched::Preempt) => {
                // 换个新连接继续下这一片（放回队头，下次优先拿到）。
                ctx.queue.lock().unwrap().push_front(idx);
            }
            Ok(Fetched::Cancelled) => return,
            Err(e) => {
                fail(&ctx, e);
                return;
            }
        }
    }
}

/// 由原子量拼出可保存的续传状态。
fn snapshot(ctx: &Ctx, base: &ResumeState) -> ResumeState {
    let mut st = base.clone();
    for (i, c) in st.chunks.iter_mut().enumerate() {
        if let Some(p) = ctx.positions.get(i) {
            c.position = p.load(Ordering::Relaxed);
        }
    }
    st
}

/// 执行一次下载；`on_progress` 用于进度上报，`cancel` 用于暂停/取消。
pub async fn download(
    opts: DownloadOptions,
    on_progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<(), String> {
    let client = gezi_net::build_download_client();

    let mut total = opts.total_size;
    if total <= 0 {
        total = probe_size(&client, &opts).await?;
    }
    if total <= 0 {
        return Err("无法确定文件大小".to_string());
    }
    let total_u = total as u64;

    // 恢复或新建续传状态
    let mut base = match resume::load(&opts.dest) {
        Some(s)
            if s.total_bytes == total
                && (s.source_key.is_empty() || s.source_key == opts.source_key) =>
        {
            s
        }
        _ => ResumeState {
            total_bytes: total,
            validator: opts.validator.clone(),
            source_key: opts.source_key.clone(),
            chunks: plan_chunks(total, opts.concurrency, opts.chunk_size),
            ..Default::default()
        },
    };
    base.fill_gaps_with_pending_chunks();
    // 片表必须严格连续覆盖：后续保存全靠这一点成立。
    if base.chunks.is_empty() {
        return Err("分片规划失败".to_string());
    }

    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&opts.dest)
        .map_err(|e| format!("打开文件失败: {e}"))?;
    file.set_len(total_u).map_err(|e| format!("预分配失败: {e}"))?;

    let chunks = base.chunks.clone();
    let positions: Arc<Vec<AtomicI64>> =
        Arc::new(chunks.iter().map(|c| AtomicI64::new(c.position)).collect());
    let queue: VecDeque<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_complete())
        .map(|(i, _)| i)
        .collect();
    let received = base.received_bytes() as u64;
    let workers = opts.concurrency.max(1).min(64);

    let ctx = Arc::new(Ctx {
        client,
        url: opts.url.clone(),
        ua: opts.ua.clone(),
        referer: opts.referer.clone(),
        cookie: opts.cookie.clone(),
        chunks,
        positions,
        downloaded: AtomicU64::new(received),
        total: total_u,
        queue: StdMutex::new(queue),
        preempts: (0..base.chunks.len()).map(|_| AtomicU8::new(0)).collect(),
        preempt_tokens: AtomicUsize::new(workers),
        preempt_total: AtomicUsize::new(0),
        preempt_enabled: AtomicBool::new(true),
        min_speed: opts.min_speed,
        cancel: cancel.clone(),
        failed: AtomicBool::new(false),
        err: StdMutex::new(None),
    });

    on_progress(Progress { downloaded: received, total: total_u });

    // 进度上报（节流），同一时刻只有一个 task 在回调，避免多线程抢进度锁。
    let progress_task = {
        let ctx = ctx.clone();
        let on_progress = on_progress.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(PROGRESS_INTERVAL) => {
                        on_progress(Progress {
                            downloaded: ctx.downloaded.load(Ordering::Relaxed),
                            total: ctx.total,
                        });
                    }
                }
            }
        })
    };

    // 续传状态落盘（每秒一次）。
    let saver = {
        let ctx = ctx.clone();
        let dest = opts.dest.clone();
        let base = base.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        let st = snapshot(&ctx, &base);
                        let _ = resume::save(&dest, &st);
                    }
                }
            }
        })
    };

    // 抢占令牌补充：每秒补充 workers 个，上限 2×workers。
    // 限速是持续性的，「抢几次就放弃」只会让速度稳定在低位；持续节流地抢，
    // 才能让每条连接尽量停在新建初期的快车道上。
    let refiller = {
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        let cap = workers * 2;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        if ctx.preempt_enabled.load(Ordering::Relaxed) {
                            let _ = ctx.preempt_tokens.fetch_update(
                                Ordering::Relaxed, Ordering::Relaxed,
                                |v| Some((v + workers).min(cap)),
                            );
                        }
                    }
                }
            }
        })
    };

    // 诊断 + 抢占收益反馈：每 10 秒评估一次。
    // 抢占的作用是「把速度维持在高位」，不能用相邻窗口的增速来判断。
    // 因此只做一次 10 秒 A/B 对照：关掉抢占后若速度明显下降 → 确认有效并长期开启；
    // 若速度持平 → 判定无收益，停止抢占。
    let monitor = {
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut last_bytes = ctx.downloaded.load(Ordering::Relaxed);
            let mut last_preempts = 0usize;
            let mut last_speed = 0.0f64;
            let mut no_gain = 0u8;
            let mut paused_until: Option<Instant> = None;
            let mut trial = false;
            let mut trial_speed = 0.0f64;
            let mut confirmed_gain = false;
            let mut tick = Instant::now();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {
                        let now = ctx.downloaded.load(Ordering::Relaxed);
                        let kib_s = (now.saturating_sub(last_bytes)) as f64
                            / tick.elapsed().as_secs_f64().max(0.001) / 1024.0;
                        let preempts = ctx.preempt_total.load(Ordering::Relaxed);
                        let delta = preempts.saturating_sub(last_preempts);

                        if let Some(until) = paused_until {
                            if Instant::now() >= until {
                                paused_until = None;
                                if trial {
                                    // A/B 对照结束：暂停期间若明显变慢，说明抢占是有收益的。
                                    // 一旦确认就长期开启，不再因为「速度平稳」误判成无收益。
                                    if kib_s < trial_speed * 0.9 {
                                        confirmed_gain = true;
                                    }
                                    trial = false;
                                }
                                ctx.preempt_enabled.store(true, Ordering::Relaxed);
                                no_gain = 0;
                            }
                        } else if !confirmed_gain && last_speed > 0.0 && delta > 0 {
                            // 「速度平稳」不等于抢占无收益 —— 抢占的价值是把速度
                            // 维持在高位，而不是让它一串界面持续上涨。
                            // 所以只做一次 10 秒对照，用关掉后的速度来判定。
                            no_gain = no_gain.saturating_add(1);
                            if no_gain >= 2 {
                                trial_speed = kib_s;
                                trial = true;
                                paused_until = Some(Instant::now() + Duration::from_secs(10));
                                ctx.preempt_enabled.store(false, Ordering::Relaxed);
                                no_gain = 0;
                            }
                        }

                        let state = if let Some(until) = paused_until {
                            if trial { "对照暂停 10s" } else { "暂停中" }
                        } else if confirmed_gain {
                            "开启(已确认收益)"
                        } else {
                            "开启"
                        };
                        eprintln!(
                            "[gezi-engine] {kib_s:.0} KiB/s | 抢占累计 {preempts} (+{delta}) | 待下分片 {} | 抢占{state}",
                            ctx.queue.lock().unwrap().len(),
                        );
                        last_bytes = now;
                        last_preempts = preempts;
                        last_speed = kib_s;
                        tick = Instant::now();
                    }
                }
            }
        })
    };

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        // ⚠️ 每个 worker 必须**独立 open** 文件，不能用 try_clone：
        // dup 出来的 fd 共享同一个文件偏移量，并发 seek+write 会互相踩踏，
        // 实测能把 4MB 的文件写出 6.4MB（数据错位且越写越长）。
        let dest = opts.dest.clone();
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            match tokio::fs::OpenOptions::new().write(true).open(&dest).await {
                Ok(f) => worker(ctx, f).await,
                Err(e) => {
                    if !ctx.failed.swap(true, Ordering::SeqCst) {
                        *ctx.err.lock().unwrap() = Some(format!("打开文件失败: {e}"));
                    }
                    ctx.cancel.cancel();
                }
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }

    // 收尾：最后一次进度 + 最终状态
    on_progress(Progress {
        downloaded: ctx.downloaded.load(Ordering::Relaxed),
        total: total_u,
    });
    let all_done = ctx
        .chunks
        .iter()
        .enumerate()
        .all(|(i, c)| ctx.positions[i].load(Ordering::Relaxed) >= c.length());
    let err = ctx.err.lock().unwrap().clone();

    cancel.cancel();
    let _ = saver.await;
    progress_task.abort();
    refiller.abort();
    monitor.abort();

    if all_done && err.is_none() {
        resume::clear(&opts.dest);
        Ok(())
    } else {
        // 保留 resume 供下次续传
        let st = snapshot(&ctx, &base);
        let _ = resume::save(&opts.dest, &st);
        Err(err.unwrap_or_else(|| "已取消".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_covers_whole_file() {
        let chunks = plan_chunks(100 * 1024 * 1024, 16, DEFAULT_CHUNK_SIZE);
        assert!(!chunks.is_empty());
        assert_eq!(chunks.first().unwrap().start, 0);
        assert_eq!(chunks.last().unwrap().end, 100 * 1024 * 1024 - 1);
        let mut expect = 0;
        for c in &chunks {
            assert_eq!(c.start, expect);
            expect = c.end + 1;
        }
        assert_eq!(expect, 100 * 1024 * 1024);
    }

    #[test]
    fn chunk_size_is_bounded() {
        // 10GB / 8MB = 1280 片，不应被拆成几万片
        let chunks = plan_chunks(10 * 1024 * 1024 * 1024, 16, DEFAULT_CHUNK_SIZE);
        assert!(chunks.len() <= 4096);
        // 每片不超过 8MB
        assert!(chunks[0].length() <= DEFAULT_CHUNK_SIZE);
    }

    #[test]
    fn small_file_fills_concurrency() {
        // 8MB 文件、16 并发：片长缩小到 512KB，能开出 16 条连接
        let chunks = plan_chunks(8 * 1024 * 1024, 16, DEFAULT_CHUNK_SIZE);
        assert_eq!(chunks.len(), 16);
        assert_eq!(chunks[0].length() as usize, 512 * 1024);
    }

    #[test]
    fn tiny_file_single_chunk() {
        let chunks = plan_chunks(1024, 16, DEFAULT_CHUNK_SIZE);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[0].end, 1023);
    }

    #[test]
    fn zero_size_no_chunks() {
        assert!(plan_chunks(0, 16, DEFAULT_CHUNK_SIZE).is_empty());
    }
}
