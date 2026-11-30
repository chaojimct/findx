//! 文件索引命名空间身份（build id）边车。
//!
//! 全文/压缩包索引是文件索引的派生索引，必须能判断“文件索引是否已重建”。
//! `entry_count + volumes` 不是稳定身份：USN 新增、压缩、单卷重建都会改变。
//! 这里用 `<index>.build-id` 记录一个随机 ID：
//!
//! - 全量建库 / 单卷重建 / 删卷：生成新 ID；
//! - compact、v5→v6 转换、USN 增量：保留 ID；
//! - 派生索引的 meta 记录该 ID，不匹配即 `Stale`。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const SUFFIX: &str = ".build-id";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildId {
    pub build_id: String,
    pub created_unix: u64,
    pub kind: String,
    #[serde(default)]
    pub volumes: Vec<String>,
}

impl BuildId {
    pub fn new(kind: &str, volumes: Vec<String>) -> Self {
        let mut raw = [0u8; 16];
        let _ = getrandom::fill(&mut raw);
        let build_id = raw.iter().map(|b| format!("{b:02x}")).collect();
        Self {
            build_id,
            created_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            kind: kind.to_string(),
            volumes,
        }
    }
}

pub fn build_id_path(index: &Path) -> PathBuf {
    let mut p = index.as_os_str().to_owned();
    p.push(SUFFIX);
    PathBuf::from(p)
}

pub fn read(index: &Path) -> Option<BuildId> {
    let bytes = std::fs::read(build_id_path(index)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn id_of(index: &Path) -> String {
    read(index).map(|b| b.build_id).unwrap_or_default()
}

/// 原子写入新的 build id。
pub fn write_new(index: &Path, kind: &str, volumes: Vec<String>) -> std::io::Result<BuildId> {
    let id = BuildId::new(kind, volumes);
    write(index, &id)?;
    Ok(id)
}

pub fn write(index: &Path, id: &BuildId) -> std::io::Result<()> {
    let path = build_id_path(index);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("build-id.tmp");
    let bytes = serde_json::to_vec_pretty(id).unwrap_or_default();
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 如果不存在则生成；compact / v5→v6 转换用。
pub fn ensure(index: &Path, kind: &str, volumes: Vec<String>) -> std::io::Result<BuildId> {
    if let Some(id) = read(index) {
        return Ok(id);
    }
    write_new(index, kind, volumes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_ensure_keeps_existing() {
        let dir = std::env::temp_dir().join(format!(
            "findx-build-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        let a = ensure(&index, "full", vec!["C".into()]).unwrap();
        let b = ensure(&index, "compact", vec!["C".into()]).unwrap();
        assert_eq!(a.build_id, b.build_id);
        let c = write_new(&index, "volume-rebuild", vec!["C".into()]).unwrap();
        assert_ne!(a.build_id, c.build_id);
        assert_eq!(id_of(&index), c.build_id);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
