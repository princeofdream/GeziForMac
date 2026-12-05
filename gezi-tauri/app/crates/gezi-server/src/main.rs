//! 鸽子下载 · 无头服务端。
//!
//! 不带任何 GUI 依赖（不链接 GTK/WebKit），可在 NAS / 容器里跑：
//!
//! ```text
//! gezi-server --web --port 8787 --host 0.0.0.0 --data-dir /data/gezi
//! ```
//!
//! 前端产物（`dist/`）由本进程直接提供；接口是 `POST /api/<命令名>`，
//! 下载进度走 `GET /api/events`（Server-Sent Events）。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as UrlPath, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use gezi_service::{Service, StartDownload};
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::services::ServeDir;

type Svc = Arc<Service>;

// ---------------- 请求体 ----------------

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ParseShareReq {
    input: String,
    passcode: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ListShareDirReq {
    pwd_id: String,
    stoken: String,
    pdir_fid: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PdirReq {
    pdir_fid: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PrepareShareReq {
    pwd_id: String,
    stoken: String,
    fid: String,
    token: String,
    name: String,
    size: i64,
    transfer: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PrepareMineReq {
    fid: String,
    name: String,
    size: i64,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct FidsReq {
    fids: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TaskReq {
    task_id: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct DiscardReq {
    dest_dir: String,
    name: String,
    saved_fid: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct CookieReq {
    cookie: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TokenReq {
    token: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PathReq {
    path: String,
}

fn bad(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, msg.into()).into_response()
}

macro_rules! body {
    ($body:expr, $t:ty) => {
        match serde_json::from_value::<$t>($body.clone()) {
            Ok(v) => v,
            Err(e) => return bad(format!("参数错误: {e}")),
        }
    };
}

/// 一个入口分发所有命令，命令名和 Tauri 端保持一致。
async fn dispatch(svc: Svc, cmd: &str, body: Value) -> Response {
    macro_rules! ok {
        ($v:expr) => {
            Json(json!($v)).into_response()
        };
    }
    macro_rules! tryit {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(msg) => return bad(msg),
            }
        };
    }

    match cmd {
        "session_status" => {
            let s = svc.session_status().await;
            ok!(s)
        }
        "set_cookie" => {
            let r = body!(body, CookieReq);
            let s = tryit!(svc.login_by_cookie(&r.cookie).await);
            ok!(s)
        }
        "qr_create" => {
            let r = tryit!(svc.qr_create().await);
            ok!(r)
        }
        "qr_poll" => {
            let r = body!(body, TokenReq);
            let s = tryit!(svc.qr_poll(&r.token).await);
            ok!(s)
        }
        "browse_dir" => {
            let r = body!(body, PathReq);
            let d = tryit!(svc.browse_dir(&r.path));
            ok!(d)
        }
        "logout" => {
            svc.logout();
            Json(Value::Null).into_response()
        }
        "parse_share" => {
            let r = body!(body, ParseShareReq);
            let res = tryit!(svc.parse_share(&r.input, r.passcode).await);
            ok!(res)
        }
        "list_share_dir" => {
            let r = body!(body, ListShareDirReq);
            let res = tryit!(svc.list_share_dir(&r.pwd_id, &r.stoken, &r.pdir_fid).await);
            ok!(res)
        }
        "list_my_drive" => {
            let r = body!(body, PdirReq);
            let res = tryit!(svc.list_my_drive(&r.pdir_fid).await);
            ok!(res)
        }
        "prepare_share_download" => {
            let r = body!(body, PrepareShareReq);
            let res = tryit!(
                svc.prepare_share_download(
                    &r.pwd_id, &r.stoken, &r.fid, &r.token, &r.name, r.size, r.transfer
                )
                .await
            );
            ok!(res)
        }
        "prepare_my_download" => {
            let r = body!(body, PrepareMineReq);
            let res = tryit!(svc.prepare_my_download(&r.fid, &r.name, r.size).await);
            ok!(res)
        }
        "delete_my_files" => {
            let r = body!(body, FidsReq);
            tryit!(svc.delete_my_files(&r.fids).await);
            Json(Value::Null).into_response()
        }
        "cleanup_temp" => {
            let n = tryit!(svc.cleanup_temp().await);
            ok!(n)
        }
        "start_download" => {
            let r = body!(body, StartDownload);
            let id = tryit!(svc.start_download(r).await);
            ok!(id)
        }
        "pause_download" => {
            let r = body!(body, TaskReq);
            tryit!(svc.pause_download(&r.task_id));
            Json(Value::Null).into_response()
        }
        "cancel_download" => {
            let r = body!(body, TaskReq);
            tryit!(svc.cancel_download(&r.task_id));
            Json(Value::Null).into_response()
        }
        "discard_download" => {
            let r = body!(body, DiscardReq);
            tryit!(svc.discard_download(&r.dest_dir, &r.name, r.saved_fid).await);
            Json(Value::Null).into_response()
        }
        "load_history" => ok!(svc.history()),
        "clear_history" => {
            svc.clear_history();
            Json(Value::Null).into_response()
        }
        "load_parse_history" => ok!(svc.parse_history()),
        "clear_parse_history" => {
            svc.clear_parse_history();
            Json(Value::Null).into_response()
        }
        // 桌面端特有（内嵌登录窗口），Web 端只需要知道用不上。
        "login_open" | "login_capture" | "login_close" => bad(
            "Web 模式下没有内嵌登录窗口：请用「扫码登录」，\
             或粘贴从浏览器开发者工具复制的 Cookie",
        ),
        "app_info" => Json(json!({ "mode": "web", "hint": "扫码登录 或 粘贴 Cookie" }))
            .into_response(),
        other => bad(format!("未知命令: {other}")),
    }
}

async fn api_cmd(
    State(svc): State<Svc>,
    UrlPath(cmd): UrlPath<String>,
    Json(body): Json<Value>,
) -> Response {
    dispatch(svc, &cmd, body).await
}

/// 下载进度推送（SSE）。
async fn api_events(
    State(svc): State<Svc>,
) -> Sse<impl Stream<Item = Result<SseEvent, std::convert::Infallible>>> {
    let rx = svc.subscribe();
    let stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    return Some((Ok(SseEvent::default().data(data)), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---------------- 启动参数 ----------------

struct Options {
    host: String,
    port: u16,
    data_dir: PathBuf,
    dist: PathBuf,
    /// 可浏览/可保存的根目录（`None` = 不限制）。
    root: Option<PathBuf>,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn find_dist(explicit: Option<String>) -> PathBuf {
    if let Some(d) = explicit.or_else(|| std::env::var("GEZI_DIST").ok()) {
        return PathBuf::from(d);
    }
    // 常见布局：可执行文件旁边、仓库里的 app/dist、上级目录的 dist。
    let candidates = [
        PathBuf::from("dist"),
        PathBuf::from("../dist"),
        PathBuf::from("app/dist"),
        PathBuf::from("gezi-tauri/app/dist"),
    ];
    for c in &candidates {
        if c.join("index.html").is_file() {
            return c.clone();
        }
    }
    PathBuf::from("dist")
}

fn default_data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("GEZI_DATA_DIR") {
        return PathBuf::from(d);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".gezi-downloader");
    }
    PathBuf::from("gezi-data")
}

fn print_help() {
    println!(
        "鸽子下载 · 无头服务端

用法:
  gezi-server [--web] [选项]

选项:
  --web               以 Web 模式运行（兼容写法，本程序恒为 Web 模式）
  --host <地址>       监听地址，默认 0.0.0.0
  --port <端口>       监听端口，默认 8787
  --data-dir <目录>   配置/历史存放目录，默认 $GEZI_DATA_DIR 或 ~/.gezi-downloader
  --dist <目录>       前端产物目录，默认自动查找 dist/
  --root <目录>       可浏览/可保存的根目录，默认 $GEZI_ROOT 或 $HOME
                      （传空字符串表示不限制，注意风险）
  -h, --help          显示本帮助

环境变量: GEZI_HOST / GEZI_PORT / GEZI_DATA_DIR / GEZI_DIST / GEZI_ROOT"
    );
}

fn parse_args() -> Result<Option<Options>, String> {
    let mut host = env_or("GEZI_HOST", "0.0.0.0");
    let mut port: u16 = env_or("GEZI_PORT", "8787")
        .parse()
        .map_err(|_| "GEZI_PORT 不是合法端口".to_string())?;
    let mut data_dir = default_data_dir();
    let mut dist: Option<String> = None;
    // 默认限制在 home 之下；`--root ""` 或 GEZI_ROOT 置空表示不限制。
    let mut root: Option<PathBuf> = match std::env::var("GEZI_ROOT") {
        Ok(v) if v.trim().is_empty() => None,
        Ok(v) => Some(PathBuf::from(v)),
        Err(_) => std::env::var("HOME").ok().map(PathBuf::from),
    };

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--help" | "-h" => {
                print_help();
                return Ok(None);
            }
            // Web 模式是唯一模式，接收这个开关只是为了符合使用习惯。
            "--web" => {}
            "--host" => host = args.next().ok_or("--host 缺少参数")?,
            "--port" | "-p" => {
                let v = args.next().ok_or("--port 缺少参数")?;
                port = v.parse().map_err(|_| format!("端口不合法: {v}"))?;
            }
            "--data-dir" => data_dir = PathBuf::from(args.next().ok_or("--data-dir 缺少参数")?),
            "--dist" => dist = Some(args.next().ok_or("--dist 缺少参数")?),
            "--root" => {
                let v = args.next().ok_or("--root 缺少参数")?;
                root = if v.trim().is_empty() {
                    None
                } else {
                    Some(PathBuf::from(v))
                };
            }
            other => return Err(format!("未知参数: {other}（用 --help 查看用法）")),
        }
    }

    Ok(Some(Options {
        host,
        port,
        data_dir,
        dist: find_dist(dist),
        root,
    }))
}

#[tokio::main]
async fn main() {
    let opts = match parse_args() {
        Ok(Some(o)) => o,
        Ok(None) => return,
        Err(e) => {
            eprintln!("错误: {e}");
            std::process::exit(2);
        }
    };

    if !opts.dist.join("index.html").is_file() {
        eprintln!(
            "错误: 前端产物不存在（{}）。请先执行 `npm run build`，或用 --dist 指定目录。",
            opts.dist.display()
        );
        std::process::exit(2);
    }

    let svc = Arc::new(Service::new(opts.data_dir.clone()).with_root(opts.root.clone()));
    println!("配置/历史目录: {}", opts.data_dir.display());
    println!("前端产物目录: {}", opts.dist.display());
    match &opts.root {
        Some(r) => println!("可浏览/可保存根目录: {}", r.display()),
        None => println!("可浏览/可保存根目录: 未限制（注意风险）"),
    }

    // 静态资源走 `/assets`；其它 GET 一律回退到 index.html（SPA 路由）。
    let index_path = opts.dist.join("index.html");
    let serve_index = move || {
        let path = index_path.clone();
        async move {
            match tokio::fs::read(&path).await {
                Ok(bytes) => (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    bytes,
                )
                    .into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读取 index.html 失败: {e}"),
                )
                    .into_response(),
            }
        }
    };

    let app = Router::new()
        .route("/api/events", get(api_events))
        .route("/api/{cmd}", post(api_cmd))
        .nest_service("/assets", ServeDir::new(opts.dist.join("assets")))
        .fallback(get(serve_index))
        .with_state(svc);

    let addr: SocketAddr = match format!("{}:{}", opts.host, opts.port).parse() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("错误: 监听地址不合法: {}:{}", opts.host, opts.port);
            std::process::exit(2);
        }
    };
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("错误: 无法监听 {addr}: {e}");
            std::process::exit(1);
        }
    };

    println!("已启动: http://{addr}/   （Ctrl+C 退出）");
    if addr.ip().is_unspecified() {
        println!(
            "提示: 监听在 0.0.0.0，局域网内可访问；Cookie 等同账号凭据，\
             且目录浏览接口会暴露服务器目录结构，切勿直接暴露到公网。"
        );
    }

    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("服务退出: {e}");
        std::process::exit(1);
    }
}
