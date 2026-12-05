//! GeZi 网络层：HTTP 客户端与 Cookie 工具。
//!
//! 阶段 0 已验证：Rust 的 rustls 栈可直接通过夸克/UC 的 WAF，
//! 无需复刻 C# 版特定的 OpenSSL 3.5.7 P/Invoke 方案。
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;
use std::time::Duration;

/// 构造共享 HTTP 客户端（rustls TLS、连接池复用）。
pub fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(64)
        .build()
        .expect("build reqwest client")
}

/// 下载专用客户端：**不设整体超时**，只留连接超时与读超时。
///
/// 为什么不能复用 [`build_client`]：那里的 `timeout(60s)` 是整个请求（含读 body）的
/// 硬超时，一个 8MB 分片在慢速链路上跑满 60 秒就会被直接掐断，
/// 表现为「下着下着就报错/中断」。下载的正确语义是：
/// 连接阶段限时（15s），**数据块之间**限时（`read_timeout`），整条流不限时。
pub fn build_download_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(15))
        // 两个数据块之间超过 30s 没有任何字节 → 认为连接已死，交给引擎重连。
        .read_timeout(Duration::from_secs(30))
        // ⚠️ 禁用连接池 + 强制 HTTP/1.1：
        // CDN 常见做法是「单连接跑几秒后开始限速」。若从池里复用旧连接，
        // 所谓「抢占重连」其实还是同一条被限速的 TCP 连接，速度不会回来。
        // h2 多路复用同理（多条 Range 挤在一条连接上），必须走 http/1.1。
        // 多一次 TLS 握手的代价（几十毫秒）远小于被限速的损失。
        .http1_only()
        .pool_max_idle_per_host(0)
        .tcp_nodelay(true)
        .build()
        .expect("build download client")
}

/// 解析 `k=v; k2=v2` 形式的 Cookie 串。
pub fn parse_cookies(s: &str) -> HashMap<String, String> {
    let mut d = HashMap::new();
    for part in s.split(';') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some(eq) = p.find('=') {
            if eq == 0 {
                continue;
            }
            let k = p[..eq].trim();
            let v = p[eq + 1..].trim();
            if !k.is_empty() {
                d.insert(k.to_string(), v.to_string());
            }
        }
    }
    d
}

/// 把 Cookie map 拼成请求头值。
pub fn cookie_header(map: &HashMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 从响应头合并 Set-Cookie（只合并非空值）。
pub fn merge_set_cookie(map: &mut HashMap<String, String>, headers: &HeaderMap) {
    for v in headers.get_all("set-cookie") {
        if let Ok(s) = v.to_str() {
            if let Some(first) = s.split(';').next() {
                if let Some(eq) = first.find('=') {
                    let k = first[..eq].trim();
                    let val = first[eq + 1..].trim();
                    if !k.is_empty() && !val.is_empty() {
                        map.insert(k.to_string(), val.to_string());
                    }
                }
            }
        }
    }
}

/// 把用户粘贴的东西清洗成标准 Cookie 头。
///
/// 用户可能粘的是 `Cookie: a=1; b=2`、多行 DevTools 文本、或者带引号的一整串，
/// 这里统一拆成 `k=v` 对再拼回去，顺带丢掉空值。
pub fn sanitize_cookie(raw: &str) -> String {
    let cleaned = raw
        .replace("Cookie:", " ")
        .replace("cookie:", " ")
        .replace(['\r', '\n', '\t'], ";")
        .replace(";;", ";");
    let map = parse_cookies(&cleaned);
    let map: HashMap<String, String> = map
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .map(|(k, v)| (k.trim().to_string(), v.trim_matches('"').to_string()))
        .collect();
    cookie_header(&map)
}

/// 是否包含夸克关键登录字段（`__pus` + `__puus`）。
///
/// 夸克的登录态由这两个字段自证：`__pus` 标识账号，`__puus` 是直链签名所需的
/// 短期令牌（约 3 小时）。缺任一都说明「没登录」或「登录已彻底过期」。
pub fn has_login(cookie: &str) -> bool {
    let m = parse_cookies(cookie);
    let ok = |k: &str| m.get(k).map(|v| !v.is_empty()).unwrap_or(false);
    ok("__pus") && ok("__puus")
}

/// 返回去掉指定字段后的 Cookie 串（用于触发服务端重新下发 `__puus`）。
pub fn without_cookie(cookie: &str, name: &str) -> String {
    let prefix = format!("{name}=");
    cookie
        .split(';')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.starts_with(&prefix))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 由 `(name, value)` 数组构造 HeaderMap，非法值忽略。
pub fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut m = HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            m.insert(name, val);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_handles_prefix_and_newlines() {
        let raw = "Cookie: __pus=abc; __puus=def\nfoo=bar\nempty=; =bad";
        let out = sanitize_cookie(raw);
        assert!(out.contains("__pus=abc"));
        assert!(out.contains("__puus=def"));
        assert!(out.contains("foo=bar"));
        assert!(!out.contains("empty="));
    }

    #[test]
    fn sanitize_strips_quotes() {
        assert_eq!(sanitize_cookie("__puus=\"x y\""), "__puus=x y");
    }

    #[test]
    fn login_requires_pus_and_puus() {
        assert!(has_login("__pus=a; __puus=b"));
        assert!(!has_login("__pus=a"));
        assert!(!has_login("__puus=b"));
        assert!(!has_login(""));
    }

    #[test]
    fn without_cookie_drops_field() {
        let out = without_cookie("__pus=a; __puus=b; k=v", "__puus");
        assert_eq!(out, "__pus=a; k=v");
        assert_eq!(without_cookie("__pus=a", "__puus"), "__pus=a");
    }

    #[test]
    fn parse_and_build_cookie() {
        let m = parse_cookies("a=1; b=2; c=; =bad");
        assert_eq!(m.get("a").map(String::as_str), Some("1"));
        assert_eq!(m.get("b").map(String::as_str), Some("2"));
        assert_eq!(m.get("c").map(String::as_str), Some(""));
        let h = cookie_header(&m);
        assert!(h.contains("a=1"));
        assert!(h.contains("b=2"));
    }
}
