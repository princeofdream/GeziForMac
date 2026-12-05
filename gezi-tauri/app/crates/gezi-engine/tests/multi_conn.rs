//! 端到端验证：分块是否真的并发、并发峰值是否受 concurrency 约束、落盘内容是否正确。
//!
//! 起一个最小 HTTP/1.1 Range 服务器（只回 206 + 区间字节），
//! 用 4MB 数据 / 8 并发跑一次真实下载。
use gezi_engine::{download, DownloadOptions, DEFAULT_CHUNK_SIZE};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn parse_range(req: &[u8], len: usize) -> (usize, usize) {
    let text = String::from_utf8_lossy(req).to_lowercase();
    if let Some(i) = text.find("range: bytes=") {
        let rest = &text[i + "range: bytes=".len()..];
        let line_end = rest.find("\r\n").unwrap_or(rest.len());
        let spec = &rest[..line_end];
        if let Some((a, b)) = spec.split_once('-') {
            let start: usize = a.trim().parse().unwrap_or(0);
            let end: usize = b.trim().parse().unwrap_or(len - 1);
            return (start.min(len - 1), end.min(len - 1));
        }
    }
    (0, len - 1)
}

#[tokio::test]
async fn chunks_are_downloaded_concurrently() {
    const SIZE: usize = 4 * 1024 * 1024;
    const CONCURRENCY: usize = 8;

    let data: Arc<Vec<u8>> = Arc::new((0..SIZE).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    {
        let (data, active, peak) = (data.clone(), active.clone(), peak.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (data, active, peak) = (data.clone(), active.clone(), peak.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut req = Vec::new();
                    loop {
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        req.extend_from_slice(&buf[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let (start, end) = parse_range(&req, data.len());
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);

                    // 故意慢一点，让多个连接的时间窗重叠起来（否则可能先后完成看不出并发）
                    tokio::time::sleep(Duration::from_millis(30)).await;

                    let body = &data[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                         Content-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        start,
                        end,
                        data.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.flush().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
    }

    let dir = std::env::temp_dir().join(format!("gezi-engine-mc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("out.bin");

    let opts = DownloadOptions {
        url: format!("http://{addr}/file"),
        dest: dest.clone(),
        total_size: SIZE as i64,
        concurrency: CONCURRENCY,
        chunk_size: DEFAULT_CHUNK_SIZE,
        min_speed: 0,
        ..Default::default()
    };

    let result = download(opts, Arc::new(|_| {}), CancellationToken::new()).await;
    assert!(result.is_ok(), "下载失败: {result:?}");

    let got = std::fs::read(&dest).unwrap();
    assert_eq!(got.len(), SIZE, "落盘大小不对");
    assert_eq!(got, *data, "落盘内容与原数据不一致");

    let peak = peak.load(Ordering::SeqCst);
    assert!(peak >= 4, "并发峰值只有 {peak}，分块没有真正并行");
    assert!(
        peak <= CONCURRENCY,
        "并发峰值 {peak} 超过设定上限 {CONCURRENCY}"
    );
    assert!(
        !gezi_core::resume::state_path_of(&dest).exists(),
        "下载完成后应清掉续传文件"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 慢连接抢占：前几个连接故意按 ~160KB/s 爬，引擎应在速率窗口判定后
/// 主动断开重连（换一条快连接），最终仍能下完且内容正确。
#[tokio::test]
async fn slow_connections_get_preempted() {
    // 片必须比 MIN_PREEMPT_REMAIN(2MB) 明显大，否则「快下完了就别抢」会一直生效
    const SIZE: usize = 32 * 1024 * 1024;
    const CONCURRENCY: usize = 8;

    let data: Arc<Vec<u8>> = Arc::new((0..SIZE).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let requests = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(AtomicUsize::new(0));

    {
        let (data, requests, connections) = (data.clone(), requests.clone(), connections.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                connections.fetch_add(1, Ordering::SeqCst);
                let (data, requests) = (data.clone(), requests.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut req = Vec::new();
                    loop {
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        req.extend_from_slice(&buf[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let seq = requests.fetch_add(1, Ordering::SeqCst);
                    let (start, end) = parse_range(&req, data.len());
                    let body = &data[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                         Content-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        start,
                        end,
                        data.len()
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }

                    if seq < 3 {
                        // 前三条：每 100ms 才吐 16KB，约 160KB/s，会被判为慢连接
                        for piece in body.chunks(16 * 1024) {
                            if sock.write_all(piece).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    } else {
                        let _ = sock.write_all(body).await;
                    }
                    let _ = sock.flush().await;
                });
            }
        });
    }

    let dir = std::env::temp_dir().join(format!("gezi-engine-slow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("out.bin");

    let opts = DownloadOptions {
        url: format!("http://{addr}/file"),
        dest: dest.clone(),
        total_size: SIZE as i64,
        concurrency: CONCURRENCY,
        chunk_size: 4 * 1024 * 1024,
        // 阈值高于慢连接实测速率，低于正常连接速度
        min_speed: 400 * 1024,
        ..Default::default()
    };

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        download(opts, Arc::new(|_| {}), CancellationToken::new()),
    )
    .await
    .expect("下载超时：抢占后没有恢复");
    assert!(result.is_ok(), "下载失败: {result:?}");

    let got = std::fs::read(&dest).unwrap();
    assert_eq!(got, *data, "抢占后落盘内容错位");

    // 8 个片 + 至少 3 次抢占重连 → 请求数必然多于片数
    let n = requests.load(Ordering::SeqCst);
    assert!(n > 8, "只收到 {n} 个请求，说明慢连接没有被抢占重连");
    assert!(n <= 8 + 8, "抢占次数 {n} 异常，预算控制可能失效");

    // 核心验证：每个 Range 请求都走**新的 TCP 连接**。
    // 若 reqwest 从连接池复用了被限速的旧连接，抢占就只是假动作。
    let conns = connections.load(Ordering::SeqCst);
    assert_eq!(conns, n, "有请求复用了旧连接（{conns} 个连接 / {n} 个请求），抢占无法换连接");

    let _ = std::fs::remove_dir_all(&dir);
}
