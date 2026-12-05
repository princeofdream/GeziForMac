//! 夸克扫码登录（移植自 GeZi.Providers/Qr/LoginQrService.cs）。
//!
//! 流程：取二维码 token → 用户用夸克 App 扫码 → 轮询拿 `service_ticket`
//! → 用 ticket 换整套登录 Cookie（含 `__pus`/`__puus`）。
//!
//! 换 Cookie 这一步必须落在**网盘主域**（`pan.quark.cn`）：只有它会下发
//! `__puus`（直链签名用的短期令牌），`uop.quark.cn` 只给 `_UP_*` 系列。
//! 这里按「uop 激活 → pan 主域 → drive-pc 补全」的顺序都打一遍，缺哪个补哪个。
use gezi_net::{build_client, cookie_header, has_login, header_map, merge_set_cookie};
use reqwest::header::{HeaderValue, COOKIE};
use serde_json::Value;
use std::collections::HashMap;

pub const QR_TOKEN_URL: &str = "https://uop.quark.cn/cas/ajax/getTokenForQrcodeLogin";
pub const QR_TICKET_URL: &str = "https://uop.quark.cn/cas/ajax/getServiceTicketByQrcodeToken";
pub const QR_SCAN_BASE: &str = "https://su.quark.cn/4_eMHBJ";
pub const CAS_LOGIN_URL: &str = "https://uop.quark.cn/cas/login";
pub const ACCOUNT_INFO_URL: &str = "https://pan.quark.cn/account/info";

/// 客户端标识：取码与轮询**都必须带**，否则服务端认为这个 token 不属于任何客户端
/// （表现为「二维码刚出来就失效」）。
const CLIENT_ID: &str = "532";
const LOGIN_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 QuarkPC/6.0.8.649";

/// 未扫码：二维码还没被扫。
pub const ST_WAITING_SCAN: i64 = 50004001;
/// token 无效或已过期。
pub const ST_TOKEN_NOT_FOUND: i64 = 50004002;
/// token 已失效/被替换。
pub const ST_TOKEN_EXPIRED: i64 = 50004003;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrStage {
    WaitingScan,
    Scanned,
    Expired,
    GotTicket,
}

impl QrStage {
    pub fn as_str(self) -> &'static str {
        match self {
            QrStage::WaitingScan => "waiting",
            QrStage::Scanned => "scanned",
            QrStage::Expired => "expired",
            QrStage::GotTicket => "ticket",
        }
    }
}

#[derive(Debug, Clone)]
pub struct QrPoll {
    pub stage: QrStage,
    pub status: i64,
    pub message: String,
    pub ticket: String,
}

fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn pseudo_uuid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:032x}")
}

/// 取二维码 token 与扫码地址（扫码地址本身就是二维码内容）。
pub async fn create_qr() -> Result<(String, String), String> {
    let url = format!(
        "{QR_TOKEN_URL}?client_id={CLIENT_ID}&v=1.2&request_id={}",
        pseudo_uuid()
    );
    let client = build_client();
    let text = client
        .get(&url)
        .headers(header_map(&[
            ("User-Agent", LOGIN_UA),
            ("Referer", "https://pan.quark.cn/"),
        ]))
        .send()
        .await
        .map_err(|e| format!("扫码登录接口连接失败: {e}"))?
        .text()
        .await
        .map_err(|e| format!("读取扫码响应失败: {e}"))?;

    let v: Value = serde_json::from_str(&text)
        .map_err(|_| format!("扫码接口返回异常: {}", text.chars().take(160).collect::<String>()))?;
    let status = v.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
    let token = v
        .pointer("/data/members/token")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if status != 2_000_000 || token.is_empty() {
        let msg = v
            .get("message")
            .and_then(|x| x.as_str())
            .unwrap_or("未返回 token");
        return Err(format!("获取扫码二维码失败: {msg}"));
    }

    let qr_url = format!(
        "{QR_SCAN_BASE}?token={}&client_id={CLIENT_ID}&ssb=weblogin&uc_param_str=\
         &uc_biz_str=S:custom|OPT:SAREA@0|OPT:IMMERSIVE@1|OPT:BACK_BTN_STYLE@0",
        enc(token)
    );
    Ok((token.to_string(), qr_url))
}

/// 轮询一次扫码状态。
pub async fn poll_qr(token: &str) -> Result<QrPoll, String> {
    let url = format!(
        "{QR_TICKET_URL}?token={}&client_id={CLIENT_ID}&v=1.2",
        enc(token)
    );
    let client = build_client();
    let text = client
        .get(&url)
        .headers(header_map(&[
            ("User-Agent", LOGIN_UA),
            ("Referer", "https://pan.quark.cn/"),
        ]))
        .send()
        .await
        .map_err(|e| format!("扫码状态查询失败: {e}"))?
        .text()
        .await
        .map_err(|e| format!("读取扫码状态失败: {e}"))?;

    let v: Value = serde_json::from_str(&text)
        .map_err(|_| format!("扫码状态返回异常: {}", text.chars().take(160).collect::<String>()))?;
    let status = v.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
    let message = v
        .get("message")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let ticket = v
        .pointer("/data/members/service_ticket")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();

    let stage = if !ticket.is_empty() {
        QrStage::GotTicket
    } else if status == ST_TOKEN_NOT_FOUND || status == ST_TOKEN_EXPIRED {
        QrStage::Expired
    } else if status == ST_WAITING_SCAN {
        QrStage::WaitingScan
    } else {
        QrStage::Scanned
    };

    Ok(QrPoll {
        stage,
        status,
        message,
        ticket,
    })
}

async fn get_into(
    client: &reqwest::Client,
    jar: &mut HashMap<String, String>,
    url: &str,
    extra: &[(&str, &str)],
) {
    let mut pairs: Vec<(&str, &str)> = vec![("User-Agent", LOGIN_UA)];
    pairs.extend_from_slice(extra);
    let mut headers = header_map(&pairs);
    if !jar.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&cookie_header(jar)) {
            headers.insert(COOKIE, v);
        }
    }
    if let Ok(resp) = client.get(url).headers(headers).send().await {
        merge_set_cookie(jar, resp.headers());
        let _ = resp.text().await;
    }
}

/// 用 `service_ticket` 换整套登录 Cookie。
pub async fn exchange_ticket(ticket: &str) -> Result<String, String> {
    let client = build_client();
    let mut jar: HashMap<String, String> = HashMap::new();
    let st = enc(ticket);

    // 1) uop 域激活登录态（下发 _UP_* 系列）
    get_into(
        &client,
        &mut jar,
        &format!("{CAS_LOGIN_URL}?st={st}&lw=scan"),
        &[
            ("Origin", "https://pan.quark.cn"),
            ("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        ],
    )
    .await;

    // 2) 网盘主域（真正下发 __pus / __puus）
    get_into(
        &client,
        &mut jar,
        &format!("{ACCOUNT_INFO_URL}?st={st}&lw=scan"),
        &[
            ("Origin", "https://pan.quark.cn"),
            ("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
        ],
    )
    .await;

    // 3) 业务接口补全（部分 Cookie 只在这些响应里下发）
    for url in [
        "https://pan.quark.cn/list",
        "https://drive-pc.quark.cn/1/clouddrive/file/sort?pr=ucpro&fr=pc&uc_param_str=\
         &pdir_fid=0&_page=1&_size=50&_fetch_total=1&_sort=file_type:asc,updated_at:desc",
        "https://drive.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&uc_param_str=&fetch_subscribe=true",
    ] {
        get_into(
            &client,
            &mut jar,
            url,
            &[("Origin", "https://pan.quark.cn")],
        )
        .await;
    }

    let cookie = cookie_header(&jar);
    if has_login(&cookie) {
        return Ok(cookie);
    }
    // 只拿到 __pus 也算可用：调用方会用 refresh 接口补一张新的 __puus。
    if cookie.contains("__pus=") {
        return Ok(cookie);
    }
    Err("扫码已完成，但没能换到登录 Cookie。请改用「填写 Cookie」手动登录。".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_keeps_unreserved_only() {
        assert_eq!(enc("aZ9-_.~"), "aZ9-_.~");
        assert_eq!(enc("a b/c+d"), "a%20b%2Fc%2Bd");
    }

    #[test]
    fn stage_mapping() {
        assert_eq!(QrStage::WaitingScan.as_str(), "waiting");
        assert_eq!(QrStage::Expired.as_str(), "expired");
    }
}
