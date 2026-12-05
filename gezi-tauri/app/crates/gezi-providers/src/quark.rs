//! 夸克网盘客户端（移植自 GeZi.Providers/Quark/QuarkClient.cs + QuarkSession.cs 的核心链路）。
//!
//! 覆盖：会话 Cookie（`__puus` 过期自动续期）→ 分享解析（stoken）→ 免转存直链
//!      → 转存到自己网盘 → 自己的网盘目录浏览 / 取链 / 删除。
//! 不移植：扫码登录（改用内嵌登录窗口抓 Cookie）、回收站、头像、上传。
use gezi_core::models::{DownloadLink, PanFileEntry, PanKind, PanShareRef};
use gezi_net::{build_client, cookie_header, header_map, merge_set_cookie, parse_cookies};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const API_BASE: &str = "https://drive-pc.quark.cn";
pub const UC_API_BASE: &str = "https://pc-api.uc.cn";
pub const REFERER: &str = "https://pan.quark.cn/";
pub const ORIGIN: &str = "https://pan.quark.cn";
/// API 调用 UA（伪装成夸克网盘 PC 客户端）。
pub const API_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) quark-cloud-drive/3.14.2 Chrome/112.0.5615.165 \
Electron/24.1.3.8 Safari/537.36 Channel/pckk_other_ch";

#[derive(Debug, Clone)]
pub struct QuarkError {
    pub message: String,
    pub http_status: Option<u16>,
    pub code: Option<i64>,
}

impl std::fmt::Display for QuarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for QuarkError {}

impl QuarkError {
    fn new(msg: impl Into<String>) -> Self {
        Self { message: msg.into(), http_status: None, code: None }
    }
}

pub struct QuarkClient {
    http: reqwest::Client,
    cookies: HashMap<String, String>,
    api_base: String,
    pr: String,
}

impl QuarkClient {
    pub fn new(cookie: &str) -> Self {
        Self::with_kind(cookie, PanKind::Quark)
    }

    pub fn with_kind(cookie: &str, kind: PanKind) -> Self {
        let (api_base, pr) = match kind {
            PanKind::Uc => (UC_API_BASE, "UCBrowser"),
            _ => (API_BASE, "ucpro"),
        };
        Self {
            http: build_client(),
            cookies: parse_cookies(cookie),
            api_base: api_base.to_string(),
            pr: pr.to_string(),
        }
    }

    fn headers(&self) -> reqwest::header::HeaderMap {
        header_map(&[
            ("User-Agent", API_UA),
            ("Accept", "application/json, text/plain, */*"),
            ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8"),
            ("Referer", REFERER),
            ("Origin", ORIGIN),
            ("Cache-Control", "no-cache"),
            ("Pragma", "no-cache"),
            ("DNT", "1"),
            ("Connection", "keep-alive"),
            ("Sec-Fetch-Dest", "empty"),
            ("Sec-Fetch-Mode", "cors"),
            ("Sec-Fetch-Site", "same-site"),
        ])
    }

    async fn request_once(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, QuarkError> {
        let url = format!("{}{}", self.api_base, path);
        let headers = self.headers();
        let ck = cookie_header(&self.cookies);

        let mut rb = self.http.request(method, &url).headers(headers);
        if !query.is_empty() {
            rb = rb.query(query);
        }
        if !ck.is_empty() {
            rb = rb.header("Cookie", ck);
        }
        if let Some(b) = body {
            rb = rb
                .header("Content-Type", "application/json;charset=UTF-8")
                .body(b.to_string());
        }

        let resp = rb
            .send()
            .await
            .map_err(|e| QuarkError::new(format!("网络请求失败: {e}")))?;
        let status = resp.status().as_u16();
        let resp_headers = resp.headers().clone();
        merge_set_cookie(&mut self.cookies, &resp_headers);

        let text = resp
            .text()
            .await
            .map_err(|e| QuarkError::new(format!("读取响应失败: {e}")))?;
        serde_json::from_str(&text).map_err(|_| QuarkError {
            message: format!("HTTP {status}: {}", truncate(&text, 200)),
            http_status: Some(status),
            code: None,
        })
    }

    /// 发请求；遇到「登录态/直链签名过期」（401/403/406/412 或 31001）时
    /// 自动刷新 `__puus` 并重试一次 —— 这是 406 拒绝的主要来源。
    async fn request(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, QuarkError> {
        let first = self
            .request_once(method.clone(), path, query, body.clone())
            .await;
        if !is_stale(&first) {
            return first;
        }
        if self.refresh_puus_inner().await.is_err() {
            return first;
        }
        self.request_once(method, path, query, body).await
    }

    /// 刷新会话令牌：剥掉 `__puus` 后打一个轻量接口，服务端会重新下发 `__puus`/`__pus`。
    ///
    /// 对齐 AList 的 refreshPuus：`__puus` 约 3 小时过期，且是下载直链签名校验的关键字段，
    /// 过期后所有取链/下载请求都会被判「直链失效」（406/412）。
    pub async fn refresh_puus(&mut self) -> Result<(), QuarkError> {
        self.refresh_puus_inner().await
    }

    async fn refresh_puus_inner(&mut self) -> Result<(), QuarkError> {
        let stripped = gezi_net::without_cookie(&self.cookie_string(), "__puus");
        self.cookies = parse_cookies(&stripped);
        let pr = self.pr.clone();
        // 该接口只要触发响应头里的 Set-Cookie 即可，返回体不关心。
        self.request_once(
            Method::GET,
            "/1/clouddrive/config",
            &[("pr", pr.as_str()), ("fr", "pc")],
            None,
        )
        .await
        .map(|_| ())
    }

    /// 当前会话 Cookie 串（响应里的 `Set-Cookie` 已合并进来）。
    pub fn cookie_string(&self) -> String {
        cookie_header(&self.cookies)
    }

    /// 替换会话 Cookie（登录、手动粘贴、外部刷新时用）。
    pub fn set_cookie(&mut self, cookie: &str) {
        self.cookies = parse_cookies(cookie);
    }

    /// 是否已具备登录态（`__pus` + `__puus` 齐全）。
    pub fn has_login(&self) -> bool {
        gezi_net::has_login(&self.cookie_string())
    }

    /// 获取分享凭证 stoken。
    pub async fn get_stoken(&mut self, pwd_id: &str, passcode: &str) -> Result<String, QuarkError> {
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/share/sharepage/token",
                &[("pr", pr.as_str()), ("fr", "pc")],
                Some(json!({ "pwd_id": pwd_id, "passcode": passcode })),
            )
            .await?;
        check(&res, "获取分享凭证")?;
        Ok(res
            .pointer("/data/stoken")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    /// 读取分享目录（自动翻页，最多 200 页）。
    pub async fn share_detail(
        &mut self,
        pwd_id: &str,
        stoken: &str,
        pdir_fid: &str,
    ) -> Result<Vec<PanFileEntry>, QuarkError> {
        let mut merged = Vec::new();
        let mut page = 1i64;
        while page <= 200 {
            let pr = self.pr.clone();
            let page_s = page.to_string();
            let res = self
                .request(
                    Method::GET,
                    "/1/clouddrive/share/sharepage/detail",
                    &[
                        ("pr", pr.as_str()),
                        ("fr", "pc"),
                        ("pwd_id", pwd_id),
                        ("stoken", stoken),
                        ("pdir_fid", pdir_fid),
                        ("force", "0"),
                        ("_page", page_s.as_str()),
                        ("_size", "50"),
                        ("_fetch_banner", "0"),
                        ("_fetch_share", "0"),
                        ("_fetch_total", "1"),
                        ("_sort", "file_type:asc,updated_at:desc"),
                        ("ver", "2"),
                        ("fetch_share_full_path", "0"),
                    ],
                    None,
                )
                .await?;
            check(&res, "读取分享列表")?;

            let mut added = 0usize;
            if let Some(arr) = res.pointer("/data/list").and_then(|v| v.as_array()) {
                for it in arr {
                    merged.push(normalize(it, true));
                    added += 1;
                }
            }
            let total = res
                .pointer("/metadata/_total")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if added == 0 || (total > 0 && merged.len() as i64 >= total) {
                break;
            }
            page += 1;
        }
        Ok(merged)
    }

    /// 获取分享文件直链（免转存）。
    pub async fn get_share_download(
        &mut self,
        fids: &[String],
        tokens: &[String],
        pwd_id: &str,
        stoken: &str,
    ) -> Result<Vec<DownloadLink>, QuarkError> {
        let pr = self.pr.clone();
        let body = json!({
            "fids": fids,
            "fids_token": tokens,
            "pwd_id": pwd_id,
            "stoken": stoken,
        });
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/file/download",
                &[("entry", "ft"), ("pr", pr.as_str()), ("fr", "pc")],
                Some(body),
            )
            .await?;
        check(&res, "获取分享直链")?;
        Ok(parse_download_data(res.get("data").unwrap_or(&Value::Null)))
    }

    /// 校验登录态（轻量：取 1 条网盘目录）。
    pub async fn validate(&mut self) -> Result<(bool, String), QuarkError> {
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::GET,
                "/1/clouddrive/file/sort",
                &[
                    ("pr", pr.as_str()),
                    ("fr", "pc"),
                    ("pdir_fid", "0"),
                    ("_page", "1"),
                    ("_size", "1"),
                ],
                None,
            )
            .await;
        match res {
            Ok(v) => match check(&v, "校验登录") {
                Ok(()) => Ok((true, String::new())),
                Err(e) => Ok((false, e.message)),
            },
            Err(e) => Ok((false, e.message)),
        }
    }

    /// 读取**自己网盘**某个目录（自动翻页，最多 200 页）。
    pub async fn list_my_drive(&mut self, pdir_fid: &str) -> Result<Vec<PanFileEntry>, QuarkError> {
        let mut merged = Vec::new();
        let mut page = 1i64;
        while page <= 200 {
            let pr = self.pr.clone();
            let page_s = page.to_string();
            let res = self
                .request(
                    Method::GET,
                    "/1/clouddrive/file/sort",
                    &[
                        ("pr", pr.as_str()),
                        ("fr", "pc"),
                        ("uc_param_str", ""),
                        ("pdir_fid", pdir_fid),
                        ("_page", page_s.as_str()),
                        ("_size", "100"),
                        ("_fetch_total", "1"),
                        ("_fetch_sub_dirs", "0"),
                        ("_sort", "file_type:asc,updated_at:desc"),
                        ("_fetch_full_path", "0"),
                        ("fetch_all_file", "1"),
                        ("fetch_risk_file_name", "1"),
                    ],
                    None,
                )
                .await?;
            check(&res, "读取网盘列表")?;

            let mut added = 0usize;
            if let Some(arr) = res.pointer("/data/list").and_then(|v| v.as_array()) {
                for it in arr {
                    merged.push(normalize(it, false));
                    added += 1;
                }
            }
            let total = res
                .pointer("/metadata/_total")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if added == 0 || added < 100 || (total > 0 && merged.len() as i64 >= total) {
                break;
            }
            page += 1;
        }
        Ok(merged)
    }

    /// 在自己网盘建目录，返回新目录 fid。
    pub async fn create_folder(
        &mut self,
        name: &str,
        parent_fid: &str,
    ) -> Result<String, QuarkError> {
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/file",
                &[("pr", pr.as_str()), ("fr", "pc"), ("uc_param_str", "")],
                Some(json!({
                    "pdir_fid": parent_fid,
                    "file_name": name,
                    "dir_path": "",
                    "dir_init_lock": false,
                })),
            )
            .await?;
        check(&res, "创建目录")?;
        Ok(res
            .pointer("/data/fid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    /// 把分享里的文件转存到自己网盘目录，返回异步任务 ID。
    pub async fn save_share(
        &mut self,
        fids: &[String],
        tokens: &[String],
        pwd_id: &str,
        stoken: &str,
        to_pdir_fid: &str,
    ) -> Result<String, QuarkError> {
        let pr = self.pr.clone();
        let body = json!({
            "fid_list": fids,
            "fid_token_list": tokens,
            "to_pdir_fid": to_pdir_fid,
            "pwd_id": pwd_id,
            "stoken": stoken,
            "pdir_fid": "0",
            "scene": "link",
        });
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/share/sharepage/save",
                &[
                    ("pr", pr.as_str()),
                    ("fr", "pc"),
                    ("uc_param_str", ""),
                    ("app", "clouddrive"),
                ],
                Some(body),
            )
            .await?;
        check(&res, "转存")?;
        let task_id = res
            .pointer("/data/task_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if task_id.is_empty() {
            return Err(QuarkError::new("转存接口未返回任务 ID"));
        }
        Ok(task_id)
    }

    /// 查询一次转存任务。未完成返回 [`TaskState::Pending`]。
    pub async fn query_task(&mut self, task_id: &str) -> Result<TaskState, QuarkError> {
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::GET,
                "/1/clouddrive/task",
                &[
                    ("pr", pr.as_str()),
                    ("fr", "pc"),
                    ("task_id", task_id),
                    ("retry_index", "0"),
                ],
                None,
            )
            .await?;
        check(&res, "查询转存任务")?;

        let data = res.get("data").cloned().unwrap_or(Value::Null);
        let finished = data
            .get("finished_at")
            .and_then(|v| v.as_i64())
            .map(|n| n > 0)
            .unwrap_or(false)
            || data.get("status").and_then(|v| v.as_i64()) == Some(2)
            || data.get("task_status").and_then(|v| v.as_i64()) == Some(2);
        if !finished {
            return Ok(TaskState::Pending);
        }
        let ids = data
            .pointer("/save_as/save_as_top_fids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(TaskState::Done(ids))
    }

    /// 用**自己网盘**的 fid 取直链（转存之后走这一步，不再依赖分享 stoken）。
    pub async fn get_own_download(
        &mut self,
        fids: &[String],
    ) -> Result<Vec<DownloadLink>, QuarkError> {
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/file/download",
                &[
                    ("pr", pr.as_str()),
                    ("fr", "pc"),
                    ("sys", "win32"),
                    ("ve", "3.23.2"),
                ],
                Some(json!({ "fids": fids })),
            )
            .await?;
        check(&res, "获取网盘直链")?;
        Ok(parse_download_data(res.get("data").unwrap_or(&Value::Null)))
    }

    /// 删除自己网盘里的文件（清理临时转存用）。
    pub async fn delete_files(&mut self, fids: &[String]) -> Result<(), QuarkError> {
        if fids.is_empty() {
            return Ok(());
        }
        let pr = self.pr.clone();
        let res = self
            .request(
                Method::POST,
                "/1/clouddrive/file/delete",
                &[("pr", pr.as_str()), ("fr", "pc"), ("uc_param_str", "")],
                Some(json!({
                    "action_type": 2,
                    "filelist": fids,
                    "exclude_fids": [],
                })),
            )
            .await?;
        check(&res, "删除文件")
    }
}

/// 一次转存任务的查询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    /// 已完成，内含转存后的新 fid（用自己的账号取的，可直接取直链）。
    Done(Vec<String>),
}

/// 这个响应/错误是不是「登录态或直链签名过期」—— 需要刷新 `__puus` 再试。
fn is_stale(res: &Result<Value, QuarkError>) -> bool {
    match res {
        Err(e) => matches!(e.http_status, Some(401 | 403 | 406 | 412)),
        Ok(v) => {
            let status = v.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
            let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
            matches!(status, 401 | 403 | 406 | 412) || matches!(code, 31001 | 31002)
        }
    }
}

fn check(res: &Value, what: &str) -> Result<(), QuarkError> {
    let status = res.get("status").and_then(|v| v.as_i64()).unwrap_or(0);
    let code = res.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
    if status == 200 && code == 0 {
        return Ok(());
    }
    let msg = res
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Err(QuarkError {
        message: format!("[{what}] {msg}"),
        http_status: Some(status as u16),
        code: Some(code),
    })
}

fn as_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s
            .parse::<i64>()
            .map(|n| n != 0)
            .unwrap_or_else(|_| s.eq_ignore_ascii_case("true")),
        Some(Value::Number(n)) => n.as_i64().map(|x| x != 0).unwrap_or(false),
        _ => false,
    }
}

fn normalize(it: &Value, share: bool) -> PanFileEntry {
    PanFileEntry {
        fid: it.get("fid").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        name: it
            .get("file_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        size: it.get("size").and_then(|v| v.as_i64()).unwrap_or(0),
        is_dir: as_bool(it.get("dir")),
        token: if share {
            it.get("share_fid_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        },
        md5: String::new(),
        sha1: String::new(),
        sha256: String::new(),
    }
}

fn normalize_download(it: &Value) -> DownloadLink {
    let get_str = |k: &str| it.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    DownloadLink {
        fid: get_str("fid").unwrap_or_default(),
        download_url: get_str("download_url").unwrap_or_default(),
        name: get_str("file_name").unwrap_or_default(),
        size: it.get("size").and_then(|v| v.as_i64()).unwrap_or(0),
        md5: get_str("md5")
            .or_else(|| get_str("file_md5"))
            .unwrap_or_default(),
        sha1: get_str("sha1")
            .or_else(|| get_str("file_sha1"))
            .unwrap_or_default(),
        sha256: get_str("sha256")
            .or_else(|| get_str("file_sha256"))
            .unwrap_or_default(),
        stored_id: String::new(),
    }
}

fn parse_download_data(data: &Value) -> Vec<DownloadLink> {
    let mut result = Vec::new();
    if let Some(arr) = data.as_array() {
        for it in arr {
            result.push(normalize_download(it));
        }
    } else if data.is_object() {
        if let Some(arr) = data.get("list").and_then(|v| v.as_array()) {
            for it in arr {
                result.push(normalize_download(it));
            }
        } else if let Some(arr) = data.get("files").and_then(|v| v.as_array()) {
            for it in arr {
                result.push(normalize_download(it));
            }
        } else if data.get("download_url").is_some() || data.get("fid").is_some() {
            result.push(normalize_download(data));
        }
    }
    result
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 从分享链接/文案解析出夸克分享引用。
/// 支持 `https://pan.quark.cn/s/<id>`、`?pwd=xxxx`、`提取码：xxxx`。
pub fn parse_share_url(input: &str) -> Option<PanShareRef> {
    let idx = input.find("/s/")?;
    let rest = &input[idx + 3..];
    let share_id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    if share_id.is_empty() {
        return None;
    }

    let after = &rest[share_id.len()..];
    let sub = after.strip_prefix('/').unwrap_or("");
    let start_fid: String = sub.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();

    Some(PanShareRef {
        kind: PanKind::Quark,
        share_id,
        passcode: extract_passcode(input),
        start_fid: if start_fid.is_empty() {
            "0".to_string()
        } else {
            start_fid
        },
        raw_url: input.to_string(),
    })
}

fn extract_passcode(input: &str) -> String {
    if let Some(i) = input.find("pwd=") {
        return input[i + 4..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
    }
    if let Some(i) = input.find("提取码") {
        let rest = &input[i + "提取码".len()..];
        let rest = rest.trim_start_matches([':', '：', ' ', '\t']);
        return rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_basic() {
        let r = parse_share_url("https://pan.quark.cn/s/abcd1234ef").unwrap();
        assert_eq!(r.share_id, "abcd1234ef");
        assert_eq!(r.start_fid, "0");
        assert!(!r.has_passcode());
    }

    #[test]
    fn parse_url_with_passcode() {
        let r = parse_share_url("看看这个 https://pan.quark.cn/s/xyz789 提取码：a1b2").unwrap();
        assert_eq!(r.share_id, "xyz789");
        assert_eq!(r.passcode, "a1b2");
    }

    #[test]
    fn parse_url_with_pwd_query() {
        let r = parse_share_url("https://pan.quark.cn/s/xyz789?pwd=qwer").unwrap();
        assert_eq!(r.passcode, "qwer");
    }

    #[test]
    fn parse_url_with_subfid() {
        let r = parse_share_url("https://pan.quark.cn/s/xyz789/fidABC").unwrap();
        assert_eq!(r.start_fid, "fidABC");
    }

    #[test]
    fn normalize_share_item() {
        let v = json!({"fid":"f1","file_name":"a.mkv","size":123,"dir":false,"share_fid_token":"tok"});
        let e = normalize(&v, true);
        assert_eq!(e.fid, "f1");
        assert_eq!(e.name, "a.mkv");
        assert_eq!(e.size, 123);
        assert!(!e.is_dir);
        assert_eq!(e.token, "tok");
    }

    #[test]
    fn normalize_dir_item() {
        let v = json!({"fid":"d1","file_name":"folder","dir":true});
        let e = normalize(&v, false);
        assert!(e.is_dir);
        assert!(e.token.is_empty());
    }

    #[test]
    fn parse_download_array() {
        let v = json!([{"fid":"f1","download_url":"https://cdn/x","file_name":"a.bin","size":9,"md5":"m"}]);
        let list = parse_download_data(&v);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].download_url, "https://cdn/x");
        assert_eq!(list[0].md5, "m");
    }

    #[test]
    fn parse_download_object_list() {
        let v = json!({"list":[{"fid":"f1","download_url":"https://cdn/y"},{"fid":"f2","download_url":"https://cdn/z"}]});
        let list = parse_download_data(&v);
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].download_url, "https://cdn/z");
    }
}
