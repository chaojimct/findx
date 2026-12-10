//! WSL 发行版索引导入。
//!
//! WSL 的文件系统在发行版内部的 ext4 里，Windows 侧只能通过 9P（\\wsl.localhost）
//! 访问，速度约 1.8k 条/秒，不适合百万级目录。正式路径是在发行版里跑
//! `findx2-wsl-agent scan`（并行 getdents64），把 index.bin 写到
//! `C:\ProgramData\FindX\wsl\<发行版>.index.bin`；本模块在服务启动时把它们作为
//! 伪卷合并进主索引：
//! - 盘符用保留区 0xC0+n（非 A-Z，不会和真实盘符/Everything 掩码冲突）
//! - 显示根 `\\wsl.localhost\<发行版>`，Windows 侧可直接浏览/打开文件
//! - WSL 卷不参与 USN watch（没有 NTFS journal），增量由 agent 推送（后续接入）

use std::path::{Path, PathBuf};

use findx2_core::{merge_index_stores, IndexStore};

/// 伪卷盘符起始值：A-Z 之外，保证 `drive_mask`、`X:` 拼接等旧逻辑自动忽略。
const WSL_LETTER_BASE: u8 = 0xC0;

pub fn wsl_dir(index: &Path) -> PathBuf {
    index
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("wsl")
}

/// 启动时扫描 `wsl/` 下的 `<distro>.index.bin` 并合并进主索引。
///
/// 已经导入过的发行版（`volume_id == wsl:<distro>`）会跳过，重复启动不会重复合并。
/// 单个发行版失败只记日志，不影响其它卷。
fn signature_path(dir: &Path, distro: &str) -> PathBuf {
    dir.join(format!("{distro}.imported.json"))
}

fn file_signature(path: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((mtime, m.len()))
}

fn signature_matches(sig_path: &Path, sig: (u64, u64)) -> bool {
    let Ok(text) = std::fs::read_to_string(sig_path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    v.get("mtime").and_then(|x| x.as_u64()) == Some(sig.0)
        && v.get("length").and_then(|x| x.as_u64()) == Some(sig.1)
}

fn write_signature(sig_path: &Path, sig: (u64, u64)) {
    let body = format!("{{\"mtime\":{},\"length\":{}}}", sig.0, sig.1);
    let _ = std::fs::write(sig_path, body);
}

pub fn merge_imports(store: IndexStore, index: &Path) -> anyhow::Result<(IndexStore, usize)> {
    let dir = wsl_dir(index);
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".index.bin"))
            })
            .collect(),
        Err(_) => return Ok((store, 0)),
    };
    files.sort();
    if files.is_empty() {
        return Ok((store, 0));
    }

    let mut store = store;
    let mut stores: Vec<IndexStore> = Vec::with_capacity(files.len() + 1);
    let mut imported = 0usize;
    let mut pending = Vec::new();
    for path in files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let distro = name.trim_end_matches(".index.bin").to_string();
        if distro.is_empty() {
            continue;
        }
        let volume_id = format!("wsl:{distro}");
        let Some(sig) = file_signature(&path) else {
            continue;
        };
        let sig_path = signature_path(&dir, &distro);
        let already = store.volumes.iter().any(|v| v.volume_id == volume_id);
        if already && signature_matches(&sig_path, sig) {
            continue;
        }
        if already {
            // 发行版重新全量扫描过（或旧版本服务写坏了 WSL 段）：先摘掉旧伪卷再合并。
            if let Some(letter) = store
                .volumes
                .iter()
                .find(|v| v.volume_id == volume_id)
                .map(|v| v.volume_letter)
            {
                let removed = store.remove_volume_entries(letter as char);
                tracing::info!("WSL 刷新：{} 移除旧段 {} 条", distro, removed);
            }
        }
        match findx2_core::load_store_auto(&path) {
            Ok(extra) => pending.push((distro, volume_id, extra, sig, sig_path)),
            Err(e) => tracing::warn!("WSL 索引导入失败 {}: {e:#}", path.display()),
        }
    }
    if pending.is_empty() {
        return Ok((store, 0));
    }
    stores.push(store);
    let mut sigs_written: Vec<(PathBuf, (u64, u64))> = Vec::new();
    for (distro, volume_id, mut extra, sig, sig_path) in pending {
        sigs_written.push((sig_path, sig));
        let count = extra.volumes.len().max(1) as u32;
        let root_prefix = format!("\\\\wsl.localhost\\{distro}");
        for (i, v) in extra.volumes.iter_mut().enumerate() {
            v.volume_letter = WSL_LETTER_BASE.saturating_add((imported + i) as u8);
            v.root_prefix = root_prefix.clone();
            v.volume_id = if count == 1 {
                volume_id.clone()
            } else {
                format!("{volume_id}#{i}")
            };
            // WSL 没有 NTFS USN journal：0 表示“无增量游标”，watch 线程会跳过。
            v.volume_serial = 0;
            v.usn_journal_id = 0;
            v.last_usn = 0;
        }
        extra.legacy_global_scope = false;
        tracing::info!(
            "WSL 导入：{}（{} 条目，显示为 {}）",
            distro,
            extra.entry_count(),
            root_prefix
        );
        stores.push(extra);
        imported += 1;
    }
    let merged = merge_index_stores(stores)
        .map_err(|e| anyhow::anyhow!("WSL 索引合并失败（可删除 C:\\ProgramData\\FindX\\wsl 下的 .index.bin 后重试）: {e}"))?;
    for (path, sig) in sigs_written {
        write_signature(&path, sig);
    }
    Ok((merged, imported))
}