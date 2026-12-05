//! 业务核心：登录会话、分享解析、转存、自己的网盘、下载任务与历史。
//!
//! 这一层不依赖 Tauri，也不依赖任何 UI：桌面端（Tauri 命令）与无头 Web 端
//! （`gezi-server` 的 HTTP 接口）都只是它的薄封装，两边行为保持一致。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gezi_core::models::PanFileEntry;
use gezi_engine::{download, DownloadOptions, Progress as EngineProgress};
use gezi_providers::{QuarkClient, TaskState};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 转存用的临时目录（取链成功后清理，不留垃圾在用户网盘里）。
pub const TEMP_DIR_NAME: &str = "GeZi临时转存";
/// `__puus` 约 3 小时过期；空闲超过这个时长就先换新令牌再发请求。
const PUUS_TTL_SECS: i64 = 90 * 60;
/// 分片并发连接数。
///
/// 每个连接下一片（默认 8MB），32 条连接 ≈ 256MB 在途。
/// 夸克 CDN 实测可承受数百条并发（C# 版默认 512），32 属于保守值：
/// 既能吃满家用/机房带宽，又不容易触发风控。链路更快可继续往上调。
pub const DOWNLOAD_CONNECTIONS: usize = 32;

// ---------------- 对外数据结构（同时是前后端的线上格式） ----------------

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Settings {
    pub cookie: String,
    /// 上次刷新 `__puus` 的时间（Unix 秒）。
    #[serde(default)]
    pub last_refresh: i64,
    /// 临时转存目录 fid 缓存（失效时自动重建）。
    #[serde(default)]
    pub temp_dir_fid: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryItem {
    pub name: String,
    pub size: i64,
    pub downloaded: u64,
    /// done | paused | error | cancelled
    pub state: String,
    pub dest_dir: String,
    pub dest_path: String,
    pub fid: String,
    pub token: String,
    pub pwd_id: String,
    pub stoken: String,
    /// 转存后自己网盘的 fid（空 = 免转存直链）。续传时优先靠它重新取链。
    #[serde(default)]
    pub saved_fid: String,
    /// 本次传输的平均速度（字节/秒）。
    #[serde(default)]
    pub avg_speed: f64,
    /// 记录时间（Unix 秒）。
    pub time: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ParseHistoryItem {
    pub input: String,
    pub passcode: String,
    pub time: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct ParseShareResult {
    pub pwd_id: String,
    pub stoken: String,
    /// 当前列出的目录 fid（用于前端目录栈）。
    pub pdir: String,
    pub files: Vec<PanFileEntry>,
}

/// 下载准备结果：直链 + 是否经过转存。
#[derive(Serialize, Clone, Debug)]
pub struct PreparedLink {
    pub url: String,
    pub name: String,
    pub size: i64,
    /// 取直链用的 fid（转存后是**自己网盘**的新 fid）。
    pub fid: String,
    /// 非空表示这是转存产生的临时文件，下载结束后要删掉。
    pub saved_fid: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct SessionStatus {
    pub logged_in: bool,
    pub message: String,
}

/// 扫码登录：二维码内容与渲染好的 SVG。
#[derive(Serialize, Clone, Debug)]
pub struct QrStart {
    pub token: String,
    pub qr_url: String,
    /// 直接给前端当 `data:image/svg+xml` 用。
    pub svg: String,
}

/// 扫码状态：waiting | scanned | expired | ok。
#[derive(Serialize, Clone, Debug)]
pub struct QrStatus {
    pub stage: String,
    pub message: String,
    pub logged_in: bool,
}

/// 目录浏览（Web 端没有系统目录弹窗，用它代替）。
#[derive(Serialize, Clone, Debug)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct DirListing {
    pub path: String,
    pub parent: Option<String>,
    pub dirs: Vec<DirEntryInfo>,
    /// 路径分隔符（Windows 是 `\`）。
    pub sep: String,
}

/// 一条下载进度事件（Tauri 事件 / SSE 推送共用同一份 JSON）。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DownloadEvent {
    pub task_id: String,
    /// started | progress | done | paused | cancelled | error
    pub state: String,
    pub downloaded: u64,
    pub total: u64,
    /// 瞬时速度（字节/秒）；非下载中状态为 0。
    pub speed: f64,
    pub error: Option<String>,
}

/// 启动下载的入参（HTTP 端按 camelCase 接收，和前端 `invoke` 的参数名一致）。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct StartDownload {
    pub url: String,
    pub name: String,
    pub size: i64,
    pub fid: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub saved_fid: String,
    #[serde(default)]
    pub pwd_id: String,
    #[serde(default)]
    pub stoken: String,
    pub dest_dir: String,
}

// ---------------- 内部状态 ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StopKind {
    None,
    Pause,
    Cancel,
}

#[derive(Clone)]
struct TaskHandle {
    cancel: CancellationToken,
    stop: Arc<Mutex<StopKind>>,
}

/// 传输速度采样：节流上报 + 指数平滑，避免每写一块就刷一次界面。
#[derive(Default)]
struct SpeedMeter {
    last_at: Option<std::time::Instant>,
    last_bytes: u64,
    speed: f64,
}

impl SpeedMeter {
    /// 返回 (这次要不要上报, 平滑后的速度)。
    fn update(&mut self, downloaded: u64, total: u64) -> (bool, f64) {
        let now = std::time::Instant::now();
        let Some(prev_at) = self.last_at else {
            // 首次采样只记基线（续传时 downloaded 已经是断点位置）。
            self.last_at = Some(now);
            self.last_bytes = downloaded;
            return (true, 0.0);
        };
        let dt = now.duration_since(prev_at).as_secs_f64();
        // 200ms 内且未完成 → 攒着，别刷爆推送通道。
        if dt < 0.2 && downloaded < total {
            return (false, self.speed);
        }
        if dt > 0.0 {
            // 超过 2 秒没有进展（连接卡住/断流）就别再拿旧速度做平滑，重新起算。
            if dt > 2.0 {
                self.speed = 0.0;
            }
            let inst = downloaded.saturating_sub(self.last_bytes) as f64 / dt;
            self.speed = if self.speed <= 0.0 {
                inst
            } else {
                self.speed * 0.6 + inst * 0.4
            };
        }
        self.last_at = Some(now);
        self.last_bytes = downloaded;
        (true, self.speed)
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn gen_task_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("dl-{nanos}")
}

// ---------------- Service ----------------

pub struct Service {
    data_dir: PathBuf,
    /// 可访问/可保存的根目录（Web 端限制在 home）。`None` = 不限制（桌面端自己弹窗）。
    root: Option<PathBuf>,
    settings: Mutex<Settings>,
    tasks: Mutex<HashMap<String, TaskHandle>>,
    tx: broadcast::Sender<DownloadEvent>,
}

impl Service {
    pub fn new(data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let settings = std::fs::read_to_string(data_dir.join("gezi-settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let (tx, _) = broadcast::channel(256);
        Self {
            data_dir,
            root: None,
            settings: Mutex::new(settings),
            tasks: Mutex::new(HashMap::new()),
            tx,
        }
    }

    /// 限制可浏览/可保存的根目录（Web 端部署时设为 home，避免整个文件系统被浏览）。
    pub fn with_root(mut self, root: Option<PathBuf>) -> Self {
        self.root = root.map(|r| std::fs::canonicalize(&r).unwrap_or(r));
        self
    }

    pub fn root(&self) -> Option<&PathBuf> {
        self.root.as_ref()
    }

    /// 目标路径是否在允许的根目录内（未设根目录则一律放行）。
    fn check_allowed(&self, path: &Path, what: &str) -> Result<(), String> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let target = normalize_path(path)
            .map_err(|_| format!("{what}路径不合法: {}", path.display()))?;
        if !target.starts_with(root) {
            return Err(format!(
                "{what}只能位于 {} 之下（当前: {}）",
                root.display(),
                target.display()
            ));
        }
        Ok(())
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// 订阅下载事件（Tauri 转 emit，Web 端转 SSE）。
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.tx.subscribe()
    }

    fn save_settings(&self, s: &Settings) {
        if let Ok(json) = serde_json::to_string_pretty(s) {
            let _ = std::fs::write(self.data_dir.join("gezi-settings.json"), json);
        }
    }

    /// 把（可能已被响应刷新的）Cookie 记进会话。
    ///
    /// 只有服务端真的换发了新 Cookie 才更新「刷新时间」：这样若长时间没有 `Set-Cookie`，
    /// [`Self::ensure_cookie`] 会按 90 分钟阈值主动换新令牌，而不是误以为会话一直新鲜。
    fn commit_cookie(&self, cookie: &str) {
        let (changed, snapshot) = {
            let mut s = self.settings.lock().unwrap();
            let changed = s.cookie != cookie;
            if changed {
                s.cookie = cookie.to_string();
                s.last_refresh = now_secs();
            }
            (changed, s.clone())
        };
        if changed {
            self.save_settings(&snapshot);
        }
    }

    fn touch_refresh(&self) {
        let snapshot = {
            let mut s = self.settings.lock().unwrap();
            if now_secs().saturating_sub(s.last_refresh) < 30 {
                return;
            }
            s.last_refresh = now_secs();
            s.clone()
        };
        self.save_settings(&snapshot);
    }

    fn set_temp_fid(&self, fid: &str) {
        let snapshot = {
            let mut s = self.settings.lock().unwrap();
            if s.temp_dir_fid == fid {
                return;
            }
            s.temp_dir_fid = fid.to_string();
            s.clone()
        };
        self.save_settings(&snapshot);
    }

    /// 取当前会话 Cookie，必要时先刷新 `__puus`（这是 406/412 的根因）。
    async fn ensure_cookie(&self) -> Result<String, String> {
        let (cookie, last) = {
            let s = self.settings.lock().unwrap();
            (s.cookie.clone(), s.last_refresh)
        };
        if cookie.is_empty() {
            return Err("尚未登录夸克账号".to_string());
        }
        if now_secs().saturating_sub(last) < PUUS_TTL_SECS {
            return Ok(cookie);
        }
        let mut client = QuarkClient::new(&cookie);
        if client.refresh_puus().await.is_ok() {
            let fresh = client.cookie_string();
            if gezi_net::has_login(&fresh) {
                self.commit_cookie(&fresh);
            }
            // 不管服务端这次有没有换发新值，都记下「刚确认过一次」，避免每次调用都重复刷新。
            self.touch_refresh();
        }
        Ok(self.settings.lock().unwrap().cookie.clone())
    }

    // ---------------- 登录 ----------------

    /// 当前登录态（会真实打一次网盘接口确认，不是只看本地有没有字符串）。
    pub async fn session_status(&self) -> SessionStatus {
        let cookie = match self.ensure_cookie().await {
            Ok(c) => c,
            Err(msg) => {
                return SessionStatus {
                    logged_in: false,
                    message: msg,
                }
            }
        };
        let mut client = QuarkClient::new(&cookie);
        match client.validate().await {
            Ok((true, _)) => {
                self.commit_cookie(&client.cookie_string());
                SessionStatus {
                    logged_in: true,
                    message: "登录态有效".to_string(),
                }
            }
            Ok((false, msg)) => SessionStatus {
                logged_in: false,
                message: if msg.is_empty() {
                    "登录态已失效，请重新登录".to_string()
                } else {
                    msg
                },
            },
            Err(e) => SessionStatus {
                logged_in: false,
                message: e.message,
            },
        }
    }

    /// 保存一份 Cookie 作为登录态（内嵌登录窗口抓取 / 手动粘贴都走这里）。
    pub async fn login_by_cookie(&self, cookie: &str) -> Result<SessionStatus, String> {
        if cookie.trim().is_empty() {
            return Err("Cookie 为空".to_string());
        }
        let mut client = QuarkClient::new(cookie);
        let (ok, msg) = client.validate().await.map_err(|e| e.message)?;
        if !ok {
            return Err(format!("Cookie 无效：{msg}"));
        }
        self.commit_cookie(&client.cookie_string());
        Ok(SessionStatus {
            logged_in: true,
            message: "登录成功".to_string(),
        })
    }

    pub fn logout(&self) {
        let snapshot = {
            let mut s = self.settings.lock().unwrap();
            s.cookie.clear();
            s.last_refresh = 0;
            s.temp_dir_fid.clear();
            s.clone()
        };
        self.save_settings(&snapshot);
    }

    // ---------------- 扫码登录 ----------------

    /// 取二维码（含渲染好的 SVG），前端展示后按 2 秒一轮调 [`Self::qr_poll`]。
    pub async fn qr_create(&self) -> Result<QrStart, String> {
        let (token, qr_url) = gezi_providers::create_qr().await?;
        let svg = render_qr_svg(&qr_url)?;
        Ok(QrStart { token, qr_url, svg })
    }

    /// 轮询一次扫码状态；拿到 ticket 时顺手换 Cookie 并落成登录态。
    pub async fn qr_poll(&self, token: &str) -> Result<QrStatus, String> {
        let p = gezi_providers::poll_qr(token).await?;
        if p.stage != gezi_providers::QrStage::GotTicket {
            return Ok(QrStatus {
                stage: p.stage.as_str().to_string(),
                message: p.message,
                logged_in: false,
            });
        }
        let cookie = gezi_providers::exchange_ticket(&p.ticket).await?;
        let st = self.login_by_cookie(&cookie).await?;
        Ok(QrStatus {
            stage: "ok".to_string(),
            message: st.message,
            logged_in: st.logged_in,
        })
    }

    // ---------------- 目录浏览（Web 端选下载目录用） ----------------

    /// 列出某个目录下的子目录。`path` 为空时从根目录（未设则用户主目录）开始。
    pub fn browse_dir(&self, path: &str) -> Result<DirListing, String> {
        let sep = if cfg!(windows) { "\\" } else { "/" };
        let raw = if path.trim().is_empty() {
            self.root.clone().unwrap_or_else(default_browse_root)
        } else {
            PathBuf::from(path.trim())
        };
        // canonicalize 统一成绝对路径，顺带校验目录是否存在
        let base = std::fs::canonicalize(&raw)
            .map_err(|e| format!("无法打开目录 {}: {e}", raw.display()))?;
        if let Some(root) = &self.root {
            if !base.starts_with(root) {
                return Err(format!("只能浏览 {} 之下的目录", root.display()));
            }
        }

        let mut dirs = Vec::new();
        let read = std::fs::read_dir(&base).map_err(|e| format!("无法读取 {}: {e}", base.display()))?;
        for entry in read.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            dirs.push(DirEntryInfo {
                name,
                path: p.display().to_string(),
            });
        }
        dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        dirs.truncate(500);

        // 到根目录就停住，前端「上一级」自然置灰
        let at_root = self.root.as_ref().map(|r| r == &base).unwrap_or(false);
        let parent = if at_root {
            None
        } else {
            base.parent().map(|p| p.display().to_string())
        };

        Ok(DirListing {
            path: base.display().to_string(),
            parent,
            dirs,
            sep: sep.to_string(),
        })
    }

    // ---------------- 分享 / 网盘 ----------------

    pub async fn parse_share(
        &self,
        input: &str,
        passcode: Option<String>,
    ) -> Result<ParseShareResult, String> {
        let cookie = self.ensure_cookie().await?;
        let share =
            gezi_providers::parse_share_url(input).ok_or_else(|| "无法解析分享链接".to_string())?;
        let pass = passcode
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| share.passcode.clone());

        let mut client = QuarkClient::new(&cookie);
        let stoken = client
            .get_stoken(&share.share_id, &pass)
            .await
            .map_err(|e| e.message)?;
        let pdir = if share.start_fid.is_empty() {
            "0".to_string()
        } else {
            share.start_fid.clone()
        };
        let files = client
            .share_detail(&share.share_id, &stoken, &pdir)
            .await
            .map_err(|e| e.message)?;
        self.commit_cookie(&client.cookie_string());

        self.record_parse_history(ParseHistoryItem {
            input: input.to_string(),
            passcode: pass,
            time: now_secs(),
        });

        Ok(ParseShareResult {
            pwd_id: share.share_id,
            stoken,
            pdir,
            files,
        })
    }

    pub async fn list_share_dir(
        &self,
        pwd_id: &str,
        stoken: &str,
        pdir_fid: &str,
    ) -> Result<Vec<PanFileEntry>, String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);
        let files = client
            .share_detail(pwd_id, stoken, pdir_fid)
            .await
            .map_err(|e| e.message)?;
        self.commit_cookie(&client.cookie_string());
        Ok(files)
    }

    pub async fn list_my_drive(&self, pdir_fid: &str) -> Result<Vec<PanFileEntry>, String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);
        let files = client
            .list_my_drive(pdir_fid)
            .await
            .map_err(|e| e.message)?;
        self.commit_cookie(&client.cookie_string());
        Ok(files)
    }

    /// 确保临时转存目录存在，返回其 fid。
    async fn ensure_temp_dir(&self, client: &mut QuarkClient) -> Result<String, String> {
        let cached = self.settings.lock().unwrap().temp_dir_fid.clone();
        if !cached.is_empty() {
            return Ok(cached);
        }
        let list = client.list_my_drive("0").await.map_err(|e| e.message)?;
        if let Some(dir) = list
            .iter()
            .find(|f| f.is_dir && f.name == TEMP_DIR_NAME)
            .cloned()
        {
            self.set_temp_fid(&dir.fid);
            return Ok(dir.fid);
        }
        let fid = client
            .create_folder(TEMP_DIR_NAME, "0")
            .await
            .map_err(|e| e.message)?;
        if fid.is_empty() {
            return Err("创建临时转存目录失败".to_string());
        }
        self.set_temp_fid(&fid);
        Ok(fid)
    }

    /// 分享文件 → 直链。默认先转存到自己网盘的临时目录，再按自己的 fid 取链；
    /// 转存不可用时回退到「免转存直链」。两条路都会带上最新会话 Cookie。
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_share_download(
        &self,
        pwd_id: &str,
        stoken: &str,
        fid: &str,
        token: &str,
        name: &str,
        size: i64,
        transfer: bool,
    ) -> Result<PreparedLink, String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);

        if transfer {
            let mut dir = self.ensure_temp_dir(&mut client).await?;
            let mut saved = client
                .save_share(&[fid.to_string()], &[token.to_string()], pwd_id, stoken, &dir)
                .await;

            // 缓存的临时目录可能已被用户删掉：清缓存重建一次。
            if saved.is_err() {
                self.set_temp_fid("");
                dir = self.ensure_temp_dir(&mut client).await?;
                saved = client
                    .save_share(&[fid.to_string()], &[token.to_string()], pwd_id, stoken, &dir)
                    .await;
            }

            if let Ok(task_id) = saved {
                let mut new_fid = String::new();
                for _ in 0..60 {
                    match client.query_task(&task_id).await {
                        Ok(TaskState::Done(ids)) => {
                            new_fid = ids.first().cloned().unwrap_or_default();
                            break;
                        }
                        Ok(TaskState::Pending) => {
                            tokio::time::sleep(Duration::from_millis(1000)).await;
                        }
                        Err(e) => return Err(format!("查询转存任务失败: {}", e.message)),
                    }
                }
                if !new_fid.is_empty() {
                    match client.get_own_download(&[new_fid.clone()]).await {
                        Ok(links) if !links.is_empty() => {
                            let l = &links[0];
                            self.commit_cookie(&client.cookie_string());
                            return Ok(PreparedLink {
                                url: l.download_url.clone(),
                                name: if l.name.is_empty() {
                                    name.to_string()
                                } else {
                                    l.name.clone()
                                },
                                size: if l.size > 0 { l.size } else { size },
                                fid: new_fid.clone(),
                                saved_fid: new_fid,
                            });
                        }
                        Ok(_) => {}
                        Err(e) => return Err(format!("取网盘直链失败: {}", e.message)),
                    }
                }
            }
            // 转存路不通（空间不足等）→ 继续走免转存。
        }

        let links = client
            .get_share_download(&[fid.to_string()], &[token.to_string()], pwd_id, stoken)
            .await
            .map_err(|e| e.message)?;
        let l = links
            .into_iter()
            .next()
            .ok_or_else(|| "未获取到直链".to_string())?;
        self.commit_cookie(&client.cookie_string());
        Ok(PreparedLink {
            name: if l.name.is_empty() {
                name.to_string()
            } else {
                l.name
            },
            size: if l.size > 0 { l.size } else { size },
            url: l.download_url,
            fid: fid.to_string(),
            saved_fid: String::new(),
        })
    }

    /// 自己网盘里的文件 → 直链（不再有转存步骤）。
    pub async fn prepare_my_download(
        &self,
        fid: &str,
        name: &str,
        size: i64,
    ) -> Result<PreparedLink, String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);
        let links = client
            .get_own_download(&[fid.to_string()])
            .await
            .map_err(|e| e.message)?;
        let l = links
            .into_iter()
            .next()
            .ok_or_else(|| "未获取到直链".to_string())?;
        self.commit_cookie(&client.cookie_string());
        Ok(PreparedLink {
            name: if l.name.is_empty() {
                name.to_string()
            } else {
                l.name
            },
            size: if l.size > 0 { l.size } else { size },
            url: l.download_url,
            fid: fid.to_string(),
            saved_fid: String::new(),
        })
    }

    pub async fn delete_my_files(&self, fids: &[String]) -> Result<(), String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);
        let res = client.delete_files(fids).await.map_err(|e| e.message);
        self.commit_cookie(&client.cookie_string());
        res
    }

    /// 清空临时转存目录，返回删掉的文件数。
    pub async fn cleanup_temp(&self) -> Result<usize, String> {
        let cookie = self.ensure_cookie().await?;
        let mut client = QuarkClient::new(&cookie);
        let cached = self.settings.lock().unwrap().temp_dir_fid.clone();
        let dir = if cached.is_empty() {
            match client.list_my_drive("0").await {
                Ok(list) => list
                    .iter()
                    .find(|f| f.is_dir && f.name == TEMP_DIR_NAME)
                    .map(|f| f.fid.clone())
                    .unwrap_or_default(),
                Err(e) => return Err(e.message),
            }
        } else {
            cached
        };
        if dir.is_empty() {
            return Ok(0);
        }
        let files = client.list_my_drive(&dir).await.map_err(|e| e.message)?;
        let fids: Vec<String> = files.iter().map(|f| f.fid.clone()).collect();
        let n = fids.len();
        if !fids.is_empty() {
            client.delete_files(&fids).await.map_err(|e| e.message)?;
        }
        self.commit_cookie(&client.cookie_string());
        Ok(n)
    }

    // ---------------- 下载 ----------------

    /// 启动一个后台下载任务，立即返回 task_id。进度通过 [`Self::subscribe`] 推送。
    pub async fn start_download(
        self: &Arc<Self>,
        req: StartDownload,
    ) -> Result<String, String> {
        let cookie = self.ensure_cookie().await?;
        let name = req.name.clone();
        let size = req.size;
        let fid = req.fid.clone();
        self.check_allowed(&PathBuf::from(&req.dest_dir), "下载目录")?;
        let dest = PathBuf::from(&req.dest_dir).join(&name);
        self.check_allowed(&dest, "下载文件")?;
        let dest_path = dest.display().to_string();
        let source_key = format!("{}|quark|{}", size, fid);
        let opts = DownloadOptions {
            url: req.url.clone(),
            dest: dest.clone(),
            total_size: size,
            validator: String::new(),
            source_key,
            concurrency: DOWNLOAD_CONNECTIONS,
            chunk_size: gezi_engine::DEFAULT_CHUNK_SIZE,
            min_speed: gezi_engine::DEFAULT_MIN_SPEED,
            ua: gezi_providers::API_UA.to_string(),
            referer: gezi_providers::REFERER.to_string(),
            cookie,
        };

        let task_id = gen_task_id();
        let cancel = CancellationToken::new();
        let stop = Arc::new(Mutex::new(StopKind::None));
        self.tasks.lock().unwrap().insert(
            task_id.clone(),
            TaskHandle {
                cancel: cancel.clone(),
                stop: stop.clone(),
            },
        );

        let svc = Arc::clone(self);
        let tid = task_id.clone();
        let dest2 = dest.clone();
        let total_hint = size.max(0) as u64;
        let saved_fid = req.saved_fid.clone();
        let pwd_id = req.pwd_id.clone();
        let stoken = req.stoken.clone();
        let token = req.token.clone();
        let dest_dir = req.dest_dir.clone();

        tokio::spawn(async move {
            let meter = Arc::new(Mutex::new(SpeedMeter::default()));
            let on_progress: Arc<dyn Fn(EngineProgress) + Send + Sync> = Arc::new({
                let meter = meter.clone();
                let svc = Arc::clone(&svc);
                let tid = tid.clone();
                move |p: EngineProgress| {
                    let (should_emit, speed) = {
                        let mut m = meter.lock().unwrap();
                        m.update(p.downloaded, p.total)
                    };
                    if !should_emit {
                        return;
                    }
                    let _ = svc.tx.send(DownloadEvent {
                        task_id: tid.clone(),
                        state: "progress".into(),
                        downloaded: p.downloaded,
                        total: p.total,
                        speed,
                        error: None,
                    });
                }
            });

            let started_at = std::time::Instant::now();
            let cookie_used = opts.cookie.clone();
            let result = download(opts, on_progress, cancel).await;
            let elapsed = started_at.elapsed().as_secs_f64();
            let kind = *stop.lock().unwrap();

            let (final_state, err_msg, downloaded) = match &result {
                Ok(()) => ("done", None, total_hint),
                Err(e) => match kind {
                    StopKind::Pause => {
                        let d = gezi_core::resume::load(&dest2)
                            .map(|s| s.received_bytes() as u64)
                            .unwrap_or(0);
                        ("paused", None, d)
                    }
                    StopKind::Cancel => {
                        let _ = std::fs::remove_file(&dest2);
                        gezi_core::resume::clear(&dest2);
                        ("cancelled", None, 0)
                    }
                    StopKind::None => {
                        let d = gezi_core::resume::load(&dest2)
                            .map(|s| s.received_bytes() as u64)
                            .unwrap_or(0);
                        ("error", Some(e.clone()), d)
                    }
                },
            };

            // 转存产生的临时文件：下载完成或用户放弃时清掉（暂停要保留，续传还要用）。
            if !saved_fid.is_empty() && matches!(final_state, "done" | "cancelled") {
                let mut c = QuarkClient::new(&cookie_used);
                let _ = c.delete_files(&[saved_fid.clone()]).await;
                let fresh = c.cookie_string();
                if gezi_net::has_login(&fresh) {
                    svc.commit_cookie(&fresh);
                }
            }

            let _ = svc.tx.send(DownloadEvent {
                task_id: tid.clone(),
                state: final_state.to_string(),
                downloaded,
                total: total_hint,
                speed: 0.0,
                error: err_msg,
            });

            // 写历史（cancelled 不记录）
            if final_state != "cancelled" {
                let avg_speed = if elapsed > 0.0 {
                    downloaded as f64 / elapsed
                } else {
                    0.0
                };
                svc.record_history(HistoryItem {
                    name,
                    size,
                    downloaded,
                    state: final_state.to_string(),
                    dest_dir,
                    dest_path,
                    fid,
                    token,
                    pwd_id,
                    stoken,
                    saved_fid,
                    avg_speed,
                    time: now_secs(),
                });
            }

            svc.tasks.lock().unwrap().remove(&tid);
        });

        let _ = self.tx.send(DownloadEvent {
            task_id: task_id.clone(),
            state: "started".into(),
            downloaded: 0,
            total: total_hint,
            speed: 0.0,
            error: None,
        });

        Ok(task_id)
    }

    /// 暂停：停止下载并保留断点，稍后可用同样参数续传。
    pub fn pause_download(&self, task_id: &str) -> Result<(), String> {
        let tasks = self.tasks.lock().unwrap();
        match tasks.get(task_id) {
            Some(h) => {
                *h.stop.lock().unwrap() = StopKind::Pause;
                h.cancel.cancel();
                Ok(())
            }
            None => Err("任务不存在或已结束".to_string()),
        }
    }

    /// 取消：停止下载并删除断点与半成品文件。
    pub fn cancel_download(&self, task_id: &str) -> Result<(), String> {
        let tasks = self.tasks.lock().unwrap();
        match tasks.get(task_id) {
            Some(h) => {
                *h.stop.lock().unwrap() = StopKind::Cancel;
                h.cancel.cancel();
                Ok(())
            }
            None => Err("任务不存在或已结束".to_string()),
        }
    }

    /// 放弃一个已结束/失败的下载：删除半成品、断点，以及转存出来的临时文件。
    pub async fn discard_download(
        &self,
        dest_dir: &str,
        name: &str,
        saved_fid: Option<String>,
    ) -> Result<(), String> {
        let dest = PathBuf::from(dest_dir).join(name);
        self.check_allowed(&dest, "待删除文件")?;
        let _ = std::fs::remove_file(&dest);
        gezi_core::resume::clear(&dest);

        if let Some(fid) = saved_fid.filter(|f| !f.is_empty()) {
            if let Ok(cookie) = self.ensure_cookie().await {
                let mut c = QuarkClient::new(&cookie);
                let _ = c.delete_files(&[fid]).await;
                let fresh = c.cookie_string();
                if gezi_net::has_login(&fresh) {
                    self.commit_cookie(&fresh);
                }
            }
        }
        Ok(())
    }

    // ---------------- 历史 ----------------

    pub fn history(&self) -> Vec<HistoryItem> {
        std::fs::read_to_string(self.data_dir.join("gezi-history.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn record_history(&self, item: HistoryItem) {
        let mut items = self.history();
        if let Some(existing) = items.iter_mut().find(|x| x.dest_path == item.dest_path) {
            *existing = item;
        } else {
            items.insert(0, item);
        }
        items.truncate(200);
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let _ = std::fs::write(self.data_dir.join("gezi-history.json"), json);
        }
    }

    pub fn clear_history(&self) {
        let _ = std::fs::remove_file(self.data_dir.join("gezi-history.json"));
    }

    pub fn parse_history(&self) -> Vec<ParseHistoryItem> {
        std::fs::read_to_string(self.data_dir.join("gezi-parse-history.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn record_parse_history(&self, item: ParseHistoryItem) {
        let mut items = self.parse_history();
        items.retain(|x| x.input != item.input);
        items.insert(0, item);
        items.truncate(100);
        if let Ok(json) = serde_json::to_string_pretty(&items) {
            let _ = std::fs::write(self.data_dir.join("gezi-parse-history.json"), json);
        }
    }

    pub fn clear_parse_history(&self) {
        let _ = std::fs::remove_file(self.data_dir.join("gezi-parse-history.json"));
    }
}

/// 把扫码地址渲染成 SVG（前端直接塞进 `data:image/svg+xml`）。
fn render_qr_svg(data: &str) -> Result<String, String> {
    let code = qrcode::QrCode::new(data.as_bytes()).map_err(|e| format!("生成二维码失败: {e}"))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(220, 220)
        .quiet_zone(true)
        .build())
}

/// 把路径规范成绝对路径，供根目录校验使用。
///
/// 目标（及其上层）可能还不存在，此时退到最近一个存在的祖先目录做 `canonicalize`，
/// 再把剩下的纯名字组件拼回去。`..` / `.` 一律拒绝，避免借未解析的组件绕过根目录限制。
fn normalize_path(path: &Path) -> std::io::Result<PathBuf> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径含非法组件");
    let mut rest: Vec<String> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(base) = std::fs::canonicalize(cur) {
            let mut out = base;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let name = cur.file_name().ok_or_else(bad)?;
        if name == ".." || name == "." {
            return Err(bad());
        }
        rest.push(name.to_string_lossy().to_string());
        cur = cur.parent().ok_or_else(bad)?;
    }
}

/// 目录浏览的默认起点：用户主目录。
fn default_browse_root() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home);
    }
    if cfg!(windows) {
        if let Ok(p) = std::env::var("USERPROFILE") {
            return PathBuf::from(p);
        }
        return PathBuf::from("C:\\");
    }
    PathBuf::from("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_svg_renders() {
        let svg = render_qr_svg("https://su.quark.cn/4_eMHBJ?token=abc").unwrap();
        assert!(svg.contains("<svg"));
    }

    #[test]
    fn speed_meter_first_sample_is_zero() {
        let mut m = SpeedMeter::default();
        let (emit, speed) = m.update(1024, 10 * 1024 * 1024);
        assert!(emit);
        assert_eq!(speed, 0.0);
    }

    #[test]
    fn settings_roundtrip_ignores_missing_fields() {
        let s: Settings = serde_json::from_str(r#"{"cookie":"__pus=a"}"#).unwrap();
        assert_eq!(s.cookie, "__pus=a");
        assert_eq!(s.last_refresh, 0);
        assert!(s.temp_dir_fid.is_empty());
    }

    #[test]
    fn history_item_tolerates_old_records() {
        let h: HistoryItem = serde_json::from_str(
            r#"{"name":"a","size":1,"downloaded":0,"state":"done","dest_dir":"/tmp",
                "dest_path":"/tmp/a","fid":"f","token":"t","pwd_id":"p","stoken":"s","time":0}"#,
        )
        .unwrap();
        assert!(h.saved_fid.is_empty());
        assert_eq!(h.avg_speed, 0.0);
    }

    /// 建一个独立的临时根目录（先 canonicalize，避免 /var 之类符号链接干扰比较）。
    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gezi-svc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn check_allowed_keeps_paths_inside_root() {
        let root = temp_root("jail");
        let svc = Service::new(root.join(".data")).with_root(Some(root.clone()));
        // 根目录之内（含尚不存在的子目录）放行
        assert!(svc.check_allowed(&root.join("sub/a.bin"), "下载文件").is_ok());
        // 直接越界、以及用 `..` 逃逸，都要拒绝
        let outside = root.parent().unwrap().join("escape.bin");
        assert!(svc.check_allowed(&outside, "下载文件").is_err());
        assert!(svc.check_allowed(&root.join("../escape.bin"), "下载文件").is_err());
    }

    #[test]
    fn browse_dir_stops_at_root() {
        let root = temp_root("browse");
        std::fs::create_dir_all(root.join("child")).unwrap();
        let svc = Service::new(root.join(".data")).with_root(Some(root.clone()));

        let listing = svc.browse_dir("").unwrap();
        assert_eq!(listing.path, root.display().to_string());
        assert!(listing.parent.is_none(), "根目录不应再暴露上一级");
        assert_eq!(listing.dirs.len(), 1);
        assert_eq!(listing.dirs[0].name, "child");

        // 越界浏览被拒绝
        let up = root.parent().unwrap().to_string_lossy().to_string();
        assert!(svc.browse_dir(&up).is_err());
    }
}
