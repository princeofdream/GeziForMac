//! 桌面端壳：把 [`gezi_service::Service`] 包成 Tauri 命令，并额外负责
//! 「内嵌登录窗口抓 Cookie」这件只有桌面端才做得到的事。
//!
//! 业务逻辑一律写在 `gezi-service`，无头 Web 端（`gezi-server`）复用同一份实现。

use std::collections::HashMap;
use std::sync::Arc;

use gezi_service::{
    DirListing, HistoryItem, ParseHistoryItem, ParseShareResult, PreparedLink, QrStart, QrStatus,
    Service, SessionStatus, StartDownload,
};
use tauri::{Emitter, Manager, State};

const PUUS_REFRESH_HINT: &str = "登录态即将过期时后端会自动换新令牌";
const LOGIN_WINDOW: &str = "quark-login";
const LOGIN_URL: &str = "https://pan.quark.cn/?fr=pc&platform=pc";

type Svc = Arc<Service>;

// ---------------- 登录 ----------------

/// 打开内嵌登录窗口（扫码 / 账号密码都行）。Cookie 只在登录成功后抓取。
#[tauri::command]
async fn login_open(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(LOGIN_WINDOW) {
        let _ = w.destroy();
    }
    let url = LOGIN_URL
        .parse()
        .map_err(|e| format!("登录地址无效: {e}"))?;
    tauri::WebviewWindowBuilder::new(&app, LOGIN_WINDOW, tauri::WebviewUrl::External(url))
        .title("登录夸克网盘")
        .inner_size(520.0, 760.0)
        .build()
        .map_err(|e| format!("打开登录窗口失败: {e}"))?;
    Ok(())
}

/// 从登录窗口的 Cookie 存储里取出登录态（含 HTTP-only 的 `__pus`/`__puus`）。
#[tauri::command]
async fn login_capture(app: tauri::AppHandle, svc: State<'_, Svc>) -> Result<SessionStatus, String> {
    let win = app
        .get_webview_window(LOGIN_WINDOW)
        .ok_or_else(|| "登录窗口已关闭，请重新点「登录夸克」".to_string())?;

    let cookies = win
        .cookies()
        .map_err(|e| format!("读取登录 Cookie 失败: {e}"))?;

    // 同名 Cookie 可能出现在多个域（`pan.quark.cn` / `.quark.cn` / `uop.quark.cn`），
    // 登录态一定来自网盘主域，按域优先级取，避免把别的域的值混进来。
    let mut best: HashMap<String, (u8, String)> = HashMap::new();
    for c in cookies.iter() {
        let domain = c.domain().unwrap_or_default();
        if !domain.contains("quark.cn") || c.value().is_empty() {
            continue;
        }
        let rank = if domain == ".quark.cn" || domain == "pan.quark.cn" || domain == ".pan.quark.cn"
        {
            2
        } else if domain.starts_with('.') {
            1
        } else {
            0
        };
        let name = c.name().to_string();
        let replace = match best.get(&name) {
            Some((cur, _)) => rank > *cur,
            None => true,
        };
        if replace {
            best.insert(name, (rank, c.value().to_string()));
        }
    }
    let map: HashMap<String, String> = best.into_iter().map(|(k, (_, v))| (k, v)).collect();
    let cookie = gezi_net::cookie_header(&map);

    if !gezi_net::has_login(&cookie) {
        return Err("还没检测到登录态：请在窗口里完成登录后再点「我已登录」".to_string());
    }

    let status = svc.login_by_cookie(&cookie).await?;
    let _ = win.close();
    Ok(status)
}

#[tauri::command]
fn login_close(app: tauri::AppHandle) {
    if let Some(w) = app.get_webview_window(LOGIN_WINDOW) {
        let _ = w.close();
    }
}

/// 手动粘贴 Cookie（登录窗口不可用时的兜底；Web 端则只有这条路）。
#[tauri::command]
async fn set_cookie(svc: State<'_, Svc>, cookie: String) -> Result<SessionStatus, String> {
    svc.login_by_cookie(&cookie).await
}

#[tauri::command]
async fn logout(app: tauri::AppHandle, svc: State<'_, Svc>) -> Result<(), String> {
    svc.logout();
    login_close(app);
    Ok(())
}

#[tauri::command]
async fn session_status(svc: State<'_, Svc>) -> Result<SessionStatus, String> {
    Ok(svc.session_status().await)
}

/// 扫码登录：取二维码（桌面端与 Web 端共用同一套接口）。
#[tauri::command]
async fn qr_create(svc: State<'_, Svc>) -> Result<QrStart, String> {
    svc.qr_create().await
}

#[tauri::command]
async fn qr_poll(svc: State<'_, Svc>, token: String) -> Result<QrStatus, String> {
    svc.qr_poll(&token).await
}

/// 浏览服务器/本机目录（Web 端选下载目录用；桌面端有系统弹窗）。
#[tauri::command]
async fn browse_dir(svc: State<'_, Svc>, path: String) -> Result<DirListing, String> {
    svc.browse_dir(&path)
}

// ---------------- 业务命令 ----------------

#[tauri::command]
async fn parse_share(
    svc: State<'_, Svc>,
    input: String,
    passcode: Option<String>,
) -> Result<ParseShareResult, String> {
    svc.parse_share(&input, passcode).await
}

#[tauri::command]
async fn list_share_dir(
    svc: State<'_, Svc>,
    pwd_id: String,
    stoken: String,
    pdir_fid: String,
) -> Result<Vec<gezi_core::models::PanFileEntry>, String> {
    svc.list_share_dir(&pwd_id, &stoken, &pdir_fid).await
}

#[tauri::command]
async fn list_my_drive(
    svc: State<'_, Svc>,
    pdir_fid: String,
) -> Result<Vec<gezi_core::models::PanFileEntry>, String> {
    svc.list_my_drive(&pdir_fid).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn prepare_share_download(
    svc: State<'_, Svc>,
    pwd_id: String,
    stoken: String,
    fid: String,
    token: String,
    name: String,
    size: i64,
    transfer: bool,
) -> Result<PreparedLink, String> {
    svc.prepare_share_download(&pwd_id, &stoken, &fid, &token, &name, size, transfer)
        .await
}

#[tauri::command]
async fn prepare_my_download(
    svc: State<'_, Svc>,
    fid: String,
    name: String,
    size: i64,
) -> Result<PreparedLink, String> {
    svc.prepare_my_download(&fid, &name, size).await
}

#[tauri::command]
async fn delete_my_files(svc: State<'_, Svc>, fids: Vec<String>) -> Result<(), String> {
    svc.delete_my_files(&fids).await
}

#[tauri::command]
async fn cleanup_temp(svc: State<'_, Svc>) -> Result<usize, String> {
    svc.cleanup_temp().await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn start_download(
    svc: State<'_, Svc>,
    url: String,
    name: String,
    size: i64,
    fid: String,
    token: String,
    saved_fid: String,
    pwd_id: String,
    stoken: String,
    dest_dir: String,
) -> Result<String, String> {
    svc.start_download(StartDownload {
        url,
        name,
        size,
        fid,
        token,
        saved_fid,
        pwd_id,
        stoken,
        dest_dir,
    })
    .await
}

#[tauri::command]
async fn pause_download(svc: State<'_, Svc>, task_id: String) -> Result<(), String> {
    svc.pause_download(&task_id)
}

#[tauri::command]
async fn cancel_download(svc: State<'_, Svc>, task_id: String) -> Result<(), String> {
    svc.cancel_download(&task_id)
}

#[tauri::command]
async fn discard_download(
    svc: State<'_, Svc>,
    dest_dir: String,
    name: String,
    saved_fid: Option<String>,
) -> Result<(), String> {
    svc.discard_download(&dest_dir, &name, saved_fid).await
}

#[tauri::command]
async fn load_history(svc: State<'_, Svc>) -> Result<Vec<HistoryItem>, String> {
    Ok(svc.history())
}

#[tauri::command]
async fn clear_history(svc: State<'_, Svc>) -> Result<(), String> {
    svc.clear_history();
    Ok(())
}

#[tauri::command]
async fn load_parse_history(svc: State<'_, Svc>) -> Result<Vec<ParseHistoryItem>, String> {
    Ok(svc.parse_history())
}

#[tauri::command]
async fn clear_parse_history(svc: State<'_, Svc>) -> Result<(), String> {
    svc.clear_parse_history();
    Ok(())
}

/// 桌面端特有的一句提示（Web 端没有内嵌登录窗口）。
#[tauri::command]
fn app_info() -> serde_json::Value {
    serde_json::json!({
        "mode": "desktop",
        "hint": PUUS_REFRESH_HINT,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("gezi-downloader"));
            let svc = Arc::new(Service::new(dir));
            app.manage(svc.clone());

            // 把 service 的事件转成 Tauri 事件（前端监听 `download-state`）。
            let app2 = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut rx = svc.subscribe();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let _ = app2.emit("download-state", ev);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            login_open,
            login_capture,
            login_close,
            set_cookie,
            logout,
            session_status,
            qr_create,
            qr_poll,
            browse_dir,
            parse_share,
            list_share_dir,
            list_my_drive,
            prepare_share_download,
            prepare_my_download,
            delete_my_files,
            cleanup_temp,
            start_download,
            pause_download,
            cancel_download,
            discard_download,
            load_history,
            clear_history,
            load_parse_history,
            clear_parse_history,
            app_info
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
