//! GeZi 下载引擎：分片规划、并发下载、断点续传、随机写落盘。
//!
//! MVP 简化：顺序/随机写（多分片各自 seek 写同一文件），不做共写重排、
//! 不做慢连接抢占与限速。断点续传复用 gezi-core 的 `.geziresume`。
use gezi_core::resume::{self, ResumeChunk, ResumeState};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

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

/// 分片规划：片数 = max(基础, 并发×8)，夹 [1,4096]，单片下限 512KB。
pub fn split_chunks(total: i64, concurrency: usize) -> Vec<ResumeChunk> {
    if total <= 0 {
        return vec![];
    }
    let min_chunk: i64 = 512 * 1024;
    let conc = if concurrency == 0 { 16 } else { concurrency };
    let mut n: i64 = (conc.max(1).saturating_mul(8)).min(4096) as i64;
    if n < 1 {
        n = 1;
    }
    if (conc as i64) > n {
        n = conc as i64;
    }
    let max_by_min = ((total + min_chunk - 1) / min_chunk).max(1);
    if n > max_by_min {
        n = max_by_min;
    }
    let chunk_size = ((total + n - 1) / n).max(1);

    let mut chunks = Vec::new();
    let mut start = 0i64;
    while start < total {
        let end = (start + chunk_size - 1).min(total - 1);
        chunks.push(ResumeChunk {
            start,
            end,
            position: 0,
        });
        start = end + 1;
    }
    chunks
}

async fn probe_size(
    client: &reqwest::Client,
    opts: &DownloadOptions,
) -> Result<i64, String> {
    let resp = client
        .get(&opts.url)
        .header("Range", "bytes=0-0")
        .header("User-Agent", &opts.ua)
        .header("Referer", &opts.referer)
        .header("Cookie", &opts.cookie)
        .send()
        .await
        .map_err(|e| format!("探测大小失败: {e}"))?;

    if let Some(cr) = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(slash) = cr.rfind('/') {
            if let Ok(n) = cr[slash + 1..].trim().parse::<i64>() {
                if n > 0 {
                    return Ok(n);
                }
            }
        }
    }
    if let Some(cl) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(n) = cl.parse::<i64>() {
            return Ok(n);
        }
    }
    Ok(0)
}

type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

#[allow(clippy::too_many_arguments)]
async fn download_chunk(
    client: reqwest::Client,
    url: String,
    ua: String,
    referer: String,
    cookie: String,
    mut file: tokio::fs::File,
    start: i64,
    end: i64,
    pos: i64,
    idx: usize,
    state: Arc<Mutex<ResumeState>>,
    downloaded: Arc<AtomicU64>,
    total: u64,
    on_progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<(), String> {
    use futures_util::StreamExt;
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let range_start = start + pos;
    if range_start > end {
        return Ok(());
    }

    let resp = client
        .get(&url)
        .header("Range", format!("bytes={}-{}", range_start, end))
        .header("User-Agent", &ua)
        .header("Referer", &referer)
        .header("Cookie", &cookie)
        .send()
        .await
        .map_err(|e| format!("分片请求失败: {e}"))?;

    let status = resp.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!("分片下载失败: HTTP {status}（服务器未返回 206 Range 响应）"));
    }

    file.seek(std::io::SeekFrom::Start(range_start as u64))
        .await
        .map_err(|e| format!("seek 失败: {e}"))?;

    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;
    while let Some(item) = stream.next().await {
        if cancel.is_cancelled() {
            return Err("已取消".to_string());
        }
        let bytes = item.map_err(|e| format!("流读取失败: {e}"))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| format!("写盘失败: {e}"))?;
        written += bytes.len() as u64;
        let now = downloaded.fetch_add(bytes.len() as u64, Ordering::Relaxed) + bytes.len() as u64;

        {
            let mut st = state.lock().await;
            if let Some(c) = st.chunks.get_mut(idx) {
                c.position = pos + written as i64;
            }
        }
        on_progress(Progress { downloaded: now, total });
    }

    file.flush().await.map_err(|e| format!("flush 失败: {e}"))?;
    Ok(())
}

/// 执行一次下载；`on_progress` 用于进度上报，`cancel` 用于暂停/取消。
pub async fn download(
    opts: DownloadOptions,
    on_progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<(), String> {
    let client = gezi_net::build_client();

    let mut total = opts.total_size;
    if total <= 0 {
        total = probe_size(&client, &opts).await?;
    }
    if total <= 0 {
        return Err("无法确定文件大小".to_string());
    }
    let total_u = total as u64;

    // 恢复或新建续传状态
    let mut state = match resume::load(&opts.dest) {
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
            chunks: split_chunks(total, opts.concurrency),
            ..Default::default()
        },
    };
    state.fill_gaps_with_pending_chunks();

    // 打开并预分配目标文件
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&opts.dest)
        .map_err(|e| format!("打开文件失败: {e}"))?;
    file.set_len(total_u).map_err(|e| format!("预分配失败: {e}"))?;

    let downloaded = Arc::new(AtomicU64::new(state.received_bytes() as u64));
    on_progress(Progress {
        downloaded: downloaded.load(Ordering::Relaxed),
        total: total_u,
    });

    let state = Arc::new(Mutex::new(state));

    // 后台每 2 秒保存一次续传状态
    let saver = {
        let st = state.clone();
        let dest = opts.dest.clone();
        let c = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c.cancelled() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                        let snapshot = st.lock().await.clone();
                        let _ = resume::save(&dest, &snapshot);
                    }
                }
            }
        })
    };

    let snapshot = state.lock().await.chunks.clone();
    let sem = Arc::new(Semaphore::new(opts.concurrency.max(1)));
    let mut handles = Vec::new();

    for (idx, c) in snapshot.into_iter().enumerate() {
        if c.length() <= 0 || c.position >= c.length() {
            continue;
        }
        let cloned_file = file
            .try_clone()
            .map_err(|e| format!("复制文件句柄失败: {e}"))?;
        let client = client.clone();
        let state = state.clone();
        let sem = sem.clone();
        let downloaded = downloaded.clone();
        let cancel = cancel.clone();
        let on_progress = on_progress.clone();
        let url = opts.url.clone();
        let ua = opts.ua.clone();
        let referer = opts.referer.clone();
        let cookie = opts.cookie.clone();

        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.map_err(|e| format!("信号量已关闭: {e}"))?;
            let file = tokio::fs::File::from_std(cloned_file);
            download_chunk(
                client, url, ua, referer, cookie, file, c.start, c.end, c.position, idx, state,
                downloaded, total_u, on_progress, cancel,
            )
            .await
        }));
    }

    let mut first_err: Option<String> = None;
    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(format!("下载任务异常: {e}"));
                }
            }
        }
    }

    cancel.cancel();
    let _ = saver.await;

    match first_err {
        Some(e) => {
            // 保留 resume 供下次续传
            let snapshot = state.lock().await.clone();
            let _ = resume::save(&opts.dest, &snapshot);
            Err(e)
        }
        None => {
            resume::clear(&opts.dest);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_covers_whole_file() {
        let chunks = split_chunks(10 * 1024 * 1024, 16);
        assert!(!chunks.is_empty());
        // 首尾覆盖
        assert_eq!(chunks.first().unwrap().start, 0);
        assert_eq!(chunks.last().unwrap().end, 10 * 1024 * 1024 - 1);
        // 连续无洞
        let mut expect = 0;
        for c in &chunks {
            assert_eq!(c.start, expect);
            expect = c.end + 1;
        }
        assert_eq!(expect, 10 * 1024 * 1024);
    }

    #[test]
    fn tiny_file_single_chunk() {
        let chunks = split_chunks(1024, 16);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[0].end, 1023);
    }

    #[test]
    fn zero_size_no_chunks() {
        assert!(split_chunks(0, 16).is_empty());
    }

    #[test]
    fn respects_min_chunk_size() {
        // 1MB 文件，最小片 512KB → 最多 2 片
        let chunks = split_chunks(1024 * 1024, 16);
        assert!(chunks.len() <= 2);
    }
}
