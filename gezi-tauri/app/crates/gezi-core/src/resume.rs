//! 断点续传状态（移植自 GeZi.DownloadEngine/Resume/FileResumeStore.cs 与 IResumeStore.cs）。
//!
//! 文本格式（`<key>.geziresume`），与 C# 版保持一致：
//! ```text
//! GZRESUME 1
//! total <len>
//! validator <base64>
//! sourcekey <base64>
//! saved <dotnet-ticks>
//! chunk <start> <end> <position>
//! ...
//! ```
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAGIC: &str = "GZRESUME";
pub const CURRENT_VERSION: i32 = 1;
pub const EXTENSION: &str = ".geziresume";
/// 补洞默认上限：16MB。
pub const DEFAULT_MAX_GAP_BYTES: i64 = 16 * 1024 * 1024;
/// .NET DateTime.Ticks 在 Unix epoch 时刻的值。
const NET_TICKS_AT_UNIX_EPOCH: i64 = 621_355_968_000_000_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResumeChunk {
    pub start: i64,
    pub end: i64,
    pub position: i64,
}

impl ResumeChunk {
    /// 本片长度（含首尾）。
    pub fn length(&self) -> i64 {
        if self.end >= self.start {
            self.end - self.start + 1
        } else {
            0
        }
    }

    pub fn is_complete(&self) -> bool {
        let len = self.length();
        len > 0 && self.position >= len
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeState {
    pub version: i32,
    pub total_bytes: i64,
    pub validator: String,
    pub source_key: String,
    pub chunks: Vec<ResumeChunk>,
    /// 保存时刻，.NET ticks（兼容旧文件）。
    pub saved_at_utc: i64,
}

impl Default for ResumeState {
    fn default() -> Self {
        Self {
            version: CURRENT_VERSION,
            total_bytes: 0,
            validator: String::new(),
            source_key: String::new(),
            chunks: Vec::new(),
            saved_at_utc: 0,
        }
    }
}

impl ResumeState {
    /// 已写入字节总数。
    pub fn received_bytes(&self) -> i64 {
        self.chunks.iter().filter(|c| c.position > 0).map(|c| c.position).sum()
    }

    /// 分片表是否严格连续、覆盖整个文件。
    pub fn is_usable(&self) -> bool {
        if self.version != CURRENT_VERSION || self.total_bytes <= 0 {
            return false;
        }
        if self.chunks.is_empty() {
            return false;
        }
        let mut expected = 0i64;
        for c in &self.chunks {
            let len = c.length();
            if len <= 0 || c.start != expected {
                return false;
            }
            if c.position < 0 || c.position > len {
                return false;
            }
            expected = c.end + 1;
        }
        expected == self.total_bytes
    }

    /// 分片表是否完整覆盖（允许中间有洞，洞的两侧都有片）。
    pub fn covers_all(&self) -> bool {
        if self.version != CURRENT_VERSION || self.total_bytes <= 0 || self.chunks.is_empty() {
            return false;
        }
        let mut min_start = i64::MAX;
        let mut max_end = -1;
        for c in &self.chunks {
            let len = c.length();
            if len <= 0 || c.start < 0 || c.position < 0 || c.position > len {
                return false;
            }
            if c.start < min_start {
                min_start = c.start;
            }
            if c.end > max_end {
                max_end = c.end;
            }
        }
        min_start == 0 && max_end == self.total_bytes - 1
    }

    /// 保存前吃掉分片表里的空洞：把每个 ≤ max_gap 的 gap 并入前一片 End，
    /// 并把其 Position 回退到 gap 起点。返回补掉的空洞数量。
    pub fn normalize_gaps(&mut self, max_gap_bytes: i64) -> usize {
        let max_gap = if max_gap_bytes <= 0 { DEFAULT_MAX_GAP_BYTES } else { max_gap_bytes };
        if self.chunks.len() < 2 {
            return 0;
        }

        let mut sorted: Vec<ResumeChunk> = self.chunks.iter().cloned().collect();
        sorted.sort_by_key(|c| c.start);

        let mut merged: Vec<ResumeChunk> = Vec::with_capacity(sorted.len());
        let mut filled = 0usize;

        for c in sorted {
            if merged.is_empty() {
                merged.push(c);
                continue;
            }
            let prev = merged.last_mut().unwrap();
            let expect = prev.end + 1;

            if c.start <= expect {
                // 重叠或相邻：并入前一片
                if c.end > prev.end {
                    let prev_done = prev.position;
                    let c_done = c.position;
                    prev.end = c.end;
                    let new_len = prev.length();
                    let new_pos = prev_done + c_done;
                    prev.position = if new_pos > new_len { new_len } else { new_pos };
                }
                continue;
            }

            let gap = c.start - expect;
            if gap <= max_gap {
                // 只跨过洞，不吞并 c 本身
                let prev_len_before = prev.length();
                prev.end = c.start - 1;
                prev.position = prev_len_before;
                filled += 1;
                merged.push(c);
            } else {
                // gap 太大：不补（is_usable 会判废）
                merged.push(c);
            }
        }

        if filled > 0 {
            self.chunks = merged;
        }
        filled
    }

    /// 把分片表补齐成无洞的连续表：对每处 gap 插入一个 Position=0 的分片。
    pub fn fill_gaps_with_pending_chunks(&mut self) -> usize {
        if self.chunks.is_empty() {
            return 0;
        }
        let mut sorted = self.chunks.clone();
        sorted.sort_by_key(|c| c.start);

        let mut result: Vec<ResumeChunk> = Vec::with_capacity(sorted.len() + 8);
        let mut inserted = 0usize;
        let mut expect = 0i64;

        for c in sorted {
            if c.start > expect {
                result.push(ResumeChunk { start: expect, end: c.start - 1, position: 0 });
                inserted += 1;
            }
            let next = c.end + 1;
            result.push(c);
            if next > expect {
                expect = next;
            }
        }

        if inserted > 0 {
            self.chunks = result;
        }
        inserted
    }
}

/// 由目标文件路径推导状态文件路径。
pub fn state_path_of(key: &Path) -> PathBuf {
    let mut s = key.as_os_str().to_owned();
    s.push(EXTENSION);
    PathBuf::from(s)
}

fn now_ticks() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| {
            d.as_secs() as i64 * 10_000_000 + (d.subsec_nanos() as i64) / 100
        })
        .unwrap_or(0)
        + NET_TICKS_AT_UNIX_EPOCH
}

/// 从目标文件路径读取续传状态；没有或不可用时返回 None。
pub fn load(key: &Path) -> Option<ResumeState> {
    let path = state_path_of(key);
    let text = fs::read_to_string(&path).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 3 {
        return None;
    }

    let head: Vec<&str> = lines[0].trim().split(' ').collect();
    if head.len() < 2 || head[0] != MAGIC {
        return None;
    }
    let version: i32 = head[1].parse().ok()?;
    if version != CURRENT_VERSION {
        return None;
    }

    let mut state = ResumeState { version, ..Default::default() };

    for line in &lines[1..] {
        if line.is_empty() {
            continue;
        }
        let sp = line.find(' ')?;
        if sp == 0 {
            return None;
        }
        let tag = &line[..sp];
        let rest = line[sp + 1..].trim();
        match tag {
            "total" => state.total_bytes = rest.parse().ok()?,
            "validator" => state.validator = decode(rest),
            "sourcekey" => state.source_key = decode(rest),
            "saved" => {
                if let Ok(t) = rest.parse() {
                    state.saved_at_utc = t;
                }
            }
            "chunk" => state.chunks.push(parse_chunk(rest)?),
            _ => {}
        }
    }

    if state.is_usable() {
        Some(state)
    } else {
        None
    }
}

/// 写入续传状态（先写临时文件再原子替换）。
pub fn save(key: &Path, state: &ResumeState) -> std::io::Result<()> {
    if state.chunks.is_empty() {
        return Ok(());
    }

    let mut s = String::with_capacity(64 + state.chunks.len() * 40);
    s.push_str(&format!("{MAGIC} {}\n", state.version));
    s.push_str(&format!("total {}\n", state.total_bytes));
    s.push_str(&format!("validator {}\n", encode(&state.validator)));
    s.push_str(&format!("sourcekey {}\n", encode(&state.source_key)));
    let saved = if state.saved_at_utc > 0 { state.saved_at_utc } else { now_ticks() };
    s.push_str(&format!("saved {saved}\n"));
    for c in &state.chunks {
        s.push_str(&format!("chunk {} {} {}\n", c.start, c.end, c.position));
    }

    let path = state_path_of(key);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = PathBuf::from(format!("{}.{}.{}.tmp", path.display(), std::process::id(), nanos));

    fs::write(&tmp, s.as_bytes())?;
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Windows: rename 不覆盖已存在目标，先删再改名。
            let _ = fs::remove_file(&path);
            let r = fs::rename(&tmp, &path);
            if r.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            r.map_err(|_| e)
        }
    }
}

/// 删除续传状态。
pub fn clear(key: &Path) {
    let _ = fs::remove_file(state_path_of(key));
}

fn parse_chunk(text: &str) -> Option<ResumeChunk> {
    let parts: Vec<&str> = text.split(' ').collect();
    if parts.len() < 3 {
        return None;
    }
    Some(ResumeChunk {
        start: parts[0].parse().ok()?,
        end: parts[1].parse().ok()?,
        position: parts[2].parse().ok()?,
    })
}

fn encode(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    B64.encode(value.as_bytes())
}

fn decode(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    B64.decode(value).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uniq_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("gezi-test-{tag}-{nanos}.bin"))
    }

    #[test]
    fn chunk_length_and_complete() {
        let c = ResumeChunk { start: 0, end: 99, position: 100 };
        assert_eq!(c.length(), 100);
        assert!(c.is_complete());
        let c2 = ResumeChunk { start: 10, end: 5, position: 0 };
        assert_eq!(c2.length(), 0);
    }

    #[test]
    fn is_usable_strict() {
        let mut st = ResumeState { total_bytes: 100, ..Default::default() };
        st.chunks = vec![
            ResumeChunk { start: 0, end: 49, position: 50 },
            ResumeChunk { start: 50, end: 99, position: 0 },
        ];
        assert!(st.is_usable());

        // 有洞
        let mut st2 = ResumeState { total_bytes: 100, ..Default::default() };
        st2.chunks = vec![ResumeChunk { start: 0, end: 49, position: 50 }];
        assert!(!st2.is_usable());
    }

    #[test]
    fn normalize_gaps_fills_small_hole() {
        let mut st = ResumeState { total_bytes: 100, ..Default::default() };
        st.chunks = vec![
            ResumeChunk { start: 0, end: 39, position: 40 },
            ResumeChunk { start: 50, end: 99, position: 20 },
        ];
        let filled = st.normalize_gaps(0);
        assert_eq!(filled, 1);
        // 补洞后应连续且覆盖
        assert!(st.covers_all());
    }

    #[test]
    fn fill_gaps_inserts_pending() {
        let mut st = ResumeState { total_bytes: 100, ..Default::default() };
        st.chunks = vec![
            ResumeChunk { start: 0, end: 39, position: 40 },
            ResumeChunk { start: 50, end: 99, position: 20 },
        ];
        let inserted = st.fill_gaps_with_pending_chunks();
        assert_eq!(inserted, 1);
        assert_eq!(st.chunks.len(), 3);
        assert!(st.is_usable());
    }

    #[test]
    fn save_load_roundtrip() {
        let key = uniq_path("resume");
        let mut st = ResumeState { total_bytes: 200, validator: "etag \"x y\"".into(), ..Default::default() };
        st.source_key = "200|quark|fid123".into();
        st.chunks = vec![
            ResumeChunk { start: 0, end: 99, position: 100 },
            ResumeChunk { start: 100, end: 199, position: 0 },
        ];
        save(&key, &st).unwrap();

        let loaded = load(&key).expect("should load");
        assert_eq!(loaded.total_bytes, 200);
        assert_eq!(loaded.validator, "etag \"x y\"");
        assert_eq!(loaded.source_key, "200|quark|fid123");
        assert_eq!(loaded.chunks.len(), 2);

        clear(&key);
        assert!(load(&key).is_none());
    }

    #[test]
    fn load_rejects_garbage() {
        let key = uniq_path("garbage");
        let p = state_path_of(&key);
        fs::write(&p, "NOTMAGIC 1\n").unwrap();
        assert!(load(&key).is_none());
        let _ = fs::remove_file(&p);
    }
}
