// 阶段 0：验证 Rust 的 TLS 栈能否过夸克/UC 的 WAF 指纹检测。
// 关键点：C# 版的问题是 .NET Framework SChannel 不支持 TLS1.3、ClientHello 过小被 RST。
// Rust 的 rustls 默认 TLS1.3，ClientHello 正常，预期能过。

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) quark-cloud-drive/3.14.2 Chrome/112.0.5615.165 \
Electron/24.1.3.8 Safari/537.36 Channel/pckk_other_ch";

fn main() {
    let targets = [
        "https://pan.quark.cn/",
        "https://drive-pc.quark.cn/",
        "https://pc-api.uc.cn/",
    ];

    let client = reqwest::blocking::Client::builder()
        .user_agent(UA)
        .build()
        .expect("build client");

    let mut all_ok = true;
    for url in targets {
        match client.get(url).send() {
            Ok(resp) => {
                let status = resp.status();
                println!("{url} -> HTTP {status}");
                if !(status.is_success() || status.is_client_error() || status.is_redirection()) {
                    all_ok = false;
                }
            }
            Err(e) => {
                all_ok = false;
                println!("{url} -> ERROR: {e}");
            }
        }
    }

    if all_ok {
        println!("\nRESULT: PASS — Rust TLS 栈能完成握手并拿到 HTTP 响应");
    } else {
        println!("\nRESULT: FAIL — 存在被拒/失败的目标，需要走 openssl 特定版本方案");
        std::process::exit(1);
    }
}
