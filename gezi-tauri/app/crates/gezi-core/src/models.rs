//! 统一 DTO（移植自 GeZi.Core/Api/PanProvider.cs 与 Models/DownloadLink.cs）。
use serde::{Deserialize, Serialize};

/// 网盘类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanKind {
    #[default]
    Quark,
    Uc,
    Aliyun,
    Xunlei,
}

impl PanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PanKind::Quark => "quark",
            PanKind::Uc => "uc",
            PanKind::Aliyun => "aliyun",
            PanKind::Xunlei => "xunlei",
        }
    }
}

/// 从分享链接解析出的引用：拿 ID（+提取码）→ 换 token → 列目录 → 取直链。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PanShareRef {
    pub kind: PanKind,
    /// 分享 ID（`/s/` 后面那串）。
    pub share_id: String,
    /// 提取码/访问码，无密码为空串。
    pub passcode: String,
    /// 链接里带的子目录 fid（夸克/UC 的 `/s/xxx/fid` 形态）。
    pub start_fid: String,
    /// 原始输入（诊断/日志用，展示前需脱敏）。
    pub raw_url: String,
}

impl PanShareRef {
    pub fn has_passcode(&self) -> bool {
        !self.passcode.is_empty()
    }
}

/// 统一后的文件条目。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PanFileEntry {
    pub fid: String,
    pub name: String,
    pub size: i64,
    pub is_dir: bool,
    /// 分享场景下取直链所需的附加令牌（share_fid_token 等）。
    pub token: String,
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
}

/// 取直链接口返回的单条记录。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadLink {
    pub fid: String,
    pub download_url: String,
    pub name: String,
    pub size: i64,
    /// 服务端返回的内容哈希，没有为空串。
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
    /// 「为了取这条直链而转存」产生的文件 id；夸克/UC 免转存恒为空。
    pub stored_id: String,
}

/// 各网盘能力差异。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanCapabilities {
    pub transfer_free: bool,
    pub needs_captcha: bool,
    pub needs_signature: bool,
    pub supports_passcode: bool,
    pub supports_sub_folder: bool,
    pub requires_login: bool,
    pub note: String,
}

impl Default for PanCapabilities {
    fn default() -> Self {
        Self {
            transfer_free: false,
            needs_captcha: false,
            needs_signature: false,
            supports_passcode: true,
            supports_sub_folder: true,
            requires_login: true,
            note: String::new(),
        }
    }
}

/// 分享「是否还有效」的探测结论（三态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareProbeStatus {
    #[default]
    Unknown,
    Alive,
    Invalid,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShareProbeResult {
    pub status: ShareProbeStatus,
    pub reason: String,
}

impl ShareProbeResult {
    pub fn is_alive(&self) -> bool {
        self.status == ShareProbeStatus::Alive
    }
    pub fn is_invalid(&self) -> bool {
        self.status == ShareProbeStatus::Invalid
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PanSpaceInfo {
    pub total: i64,
    pub used: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_ref_passcode() {
        let r = PanShareRef { passcode: "abcd".into(), ..Default::default() };
        assert!(r.has_passcode());
        assert_eq!(r.kind, PanKind::Quark);
    }

    #[test]
    fn capabilities_defaults() {
        let c = PanCapabilities::default();
        assert!(c.supports_passcode);
        assert!(c.requires_login);
        assert!(!c.transfer_free);
    }
}
