//! App-controlled file clipboard. No hidden system-clipboard reads and no implicit overwrites.
//!
//! 传输执行委托给 `findx2_actions::transfer`（冲突解析 / 字节级进度 / 跨卷目录移动）；
//! 本模块只负责：剪贴板来源模型、身份核对（revalidate）、冲突答案路由、进度计数桥接。
use crate::{
    browser::{self, FileAction},
    file_identity::{self, FileStamp},
};
use findx2_actions::transfer::{self as engine, ConflictAction, Counters, Job, Summary};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    pub stamp: FileStamp,
}
/// Normalized path key used by the cut-row fade (case-insensitive, slash
/// canonical, verbatim prefix stripped). One implementation for the clipboard
/// set and the table lookups so they can never drift.
///
/// 实现已下沉到 `findx2-actions::paths`，与整理计划、标签键共用同一口径。
/// 保留这个转发函数是为了 GUI 内既有调用点零改动。
pub fn path_key(path: &Path) -> String {
    findx2_actions::paths::path_key(path)
}

#[derive(Clone, Default)]
pub struct Clipboard {
    pub sources: Vec<Source>,
    pub cut: bool,
}
/// Live batch counters shared with the UI (atomic: background worker writes,
/// the 250 ms status ticker reads).
#[derive(Default, Debug)]
pub struct BatchProgress {
    /// 字节级进度（引擎直接写，大文件每 ≤250ms 递增）。
    pub bytes: Counters,
    pub items_total: AtomicUsize,
    pub items_done: AtomicUsize,
    pub failed: AtomicUsize,
}

impl BatchProgress {
    pub fn new(items_total: usize, total_bytes: u64) -> Self {
        let s = Self::default();
        s.items_total.store(items_total, Ordering::Relaxed);
        s.bytes.total_bytes.store(total_bytes, Ordering::Relaxed);
        s
    }
    pub fn done_bytes(&self) -> u64 {
        self.bytes.done_bytes.load(Ordering::Relaxed)
    }
    pub fn total_bytes(&self) -> u64 {
        self.bytes.total_bytes.load(Ordering::Relaxed)
    }
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub completed: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    pub cancelled: bool,
    pub skipped: usize,
}
pub fn transfer(clipboard: &Clipboard, directory: &Path, cancel: &Arc<AtomicBool>) -> Outcome {
    transfer_with_progress(clipboard, directory, cancel, None)
}

/// 无冲突答案的默认路径：同名目标一律跳过并记为失败（不覆盖）。
pub fn transfer_with_progress(
    clipboard: &Clipboard,
    directory: &Path,
    cancel: &Arc<AtomicBool>,
    progress: Option<&BatchProgress>,
) -> Outcome {
    transfer_resolved(clipboard, directory, cancel, progress, &HashMap::new())
}

/// 带冲突答案的传输：`answers` 以源路径的 [`path_key`] 为键。
/// - 有答案 `Replace` → 临时副本校验后原子换入（目录：备份-换入）；
/// - `KeepBoth` → 目标顺延为 `name (2).ext` 且不覆盖；
/// - `Skip` 或无答案 → 跳过（无答案的运行时新冲突按失败上报，保持旧语义）。
pub fn transfer_resolved(
    clipboard: &Clipboard,
    directory: &Path,
    cancel: &Arc<AtomicBool>,
    progress: Option<&BatchProgress>,
    answers: &HashMap<String, ConflictAction>,
) -> Outcome {
    let mut result = Outcome::default();
    let owned_counters;
    let counters: &Counters = match progress {
        Some(p) => &p.bytes,
        None => {
            owned_counters = Counters::new();
            &owned_counters
        }
    };
    let item_done = |failed: bool, progress: Option<&BatchProgress>| {
        if let Some(p) = progress {
            p.items_done.fetch_add(1, Ordering::Relaxed);
            if failed {
                p.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    let mut jobs: Vec<Job> = Vec::new();
    for source in &clipboard.sources {
        if cancel.load(Ordering::Acquire) {
            result.cancelled = true;
            break;
        }
        let planned = (|| -> Result<Option<Job>, String> {
            file_identity::revalidate(&source.path, source.stamp)?;
            if !directory.is_dir() {
                return Err("目标目录不可用；没有执行此项".to_string());
            }
            let name = source.path.file_name().ok_or("源位置没有文件名")?;
            let mut dst = directory.join(name);
            let is_dir = std::fs::symlink_metadata(&source.path)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            let mut replace = false;
            if std::fs::symlink_metadata(&dst).is_ok() {
                match answers.get(&path_key(&source.path)) {
                    Some(ConflictAction::Replace) => replace = true,
                    Some(ConflictAction::KeepBoth) => {
                        dst = engine::keep_both_destination(&dst, is_dir);
                    }
                    Some(ConflictAction::Skip) => return Ok(None),
                    None => return Err("目标已存在；不会覆盖或合并".into()),
                }
            }
            Ok(Some(Job {
                src: source.path.clone(),
                dst,
                is_dir,
                replace,
            }))
        })();
        match planned {
            Ok(Some(job)) => jobs.push(job),
            Ok(None) => {
                result.skipped += 1;
                item_done(false, progress);
            }
            Err(e) => {
                if let Some(p) = progress {
                    p.bytes.done_bytes.fetch_add(source.stamp.size, Ordering::Relaxed);
                }
                item_done(true, progress);
                result.failed.push((source.path.clone(), e));
            }
        }
    }
    // 逐项推进引擎（共享同一组原子计数），让 items_done 在每项完成后立刻更新。
    let paused = AtomicBool::new(false);
    for job in &jobs {
        if cancel.load(Ordering::Acquire) {
            result.cancelled = true;
            break;
        }
        let s: Summary = engine::run(
            std::slice::from_ref(job),
            clipboard.cut,
            cancel,
            &paused,
            counters,
        );
        result.cancelled |= s.cancelled;
        let failed = !s.failed.is_empty();
        result.completed.extend(s.completed);
        result.failed.extend(s.failed);
        if !s.cancelled {
            item_done(failed, progress);
        }
        if s.cancelled || cancel.load(Ordering::Acquire) {
            result.cancelled = true;
            break;
        }
    }
    result.cancelled |= cancel.load(Ordering::Acquire);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (PathBuf, PathBuf, Clipboard) {
        let root = std::env::temp_dir().join(format!(
            "findx-transfer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("dst")).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let c = Clipboard {
            sources: ["a.txt", "b.txt"]
                .iter()
                .map(|n| {
                    let path = root.join(n);
                    Source {
                        stamp: file_identity::capture(&path).unwrap(),
                        path,
                    }
                })
                .collect(),
            cut: false,
        };
        (root.clone(), root.join("dst"), c)
    }
    #[test]
    fn batch_conflict_keeps_original_and_reports_partial_success() {
        let (root, dst, c) = setup();
        std::fs::write(dst.join("a.txt"), "keep").unwrap();
        let out = transfer(&c, &dst, &Arc::new(AtomicBool::new(false)));
        assert_eq!(out.completed.len(), 1);
        assert_eq!(out.failed.len(), 1);
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "keep");
        assert!(root.join("b.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancelled_batch_performs_no_work() {
        let (root, dst, c) = setup();
        let out = transfer(&c, &dst, &Arc::new(AtomicBool::new(true)));
        assert!(out.cancelled);
        assert!(out.completed.is_empty());
        assert!(!dst.join("a.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn changed_source_is_not_moved() {
        let (root, dst, mut c) = setup();
        c.cut = true;
        std::fs::write(root.join("a.txt"), "changed source").unwrap();
        let out = transfer(&c, &dst, &Arc::new(AtomicBool::new(false)));
        assert_eq!(out.completed.len(), 1);
        assert_eq!(out.failed.len(), 1);
        assert!(root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn resolved_answers_replace_and_keep_both() {
        let (root, dst, c) = setup();
        std::fs::write(dst.join("a.txt"), "old-a").unwrap();
        let mut answers = HashMap::new();
        answers.insert(path_key(&root.join("a.txt")), ConflictAction::Replace);
        let out = transfer_resolved(&c, &dst, &Arc::new(AtomicBool::new(false)), None, &answers);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(out.completed.len(), 2);
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "a.txt");
        // 保留两者
        std::fs::write(dst.join("b.txt"), "old-b").unwrap();
        let c2 = Clipboard {
            sources: vec![Source {
                stamp: file_identity::capture(&root.join("b.txt")).unwrap(),
                path: root.join("b.txt"),
            }],
            cut: false,
        };
        let mut answers = HashMap::new();
        answers.insert(path_key(&root.join("b.txt")), ConflictAction::KeepBoth);
        let out = transfer_resolved(&c2, &dst, &Arc::new(AtomicBool::new(false)), None, &answers);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(std::fs::read_to_string(dst.join("b.txt")).unwrap(), "old-b");
        assert_eq!(
            std::fs::read_to_string(dst.join("b (2).txt")).unwrap(),
            "b.txt"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cut_directory_across_volumes_via_engine() {
        // 同卷会走 rename；这里验证目录移动经引擎完整重放（保留源→提交→删源）的结果一致。
        let (root, dst, mut c) = setup();
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        std::fs::write(root.join("dir/sub/x.txt"), "x").unwrap();
        c.cut = true;
        // 只保留目录这一项
        c.sources.retain(|s| s.path == root.join("dir"));
        if c.sources.is_empty() {
            c.sources.push(Source {
                stamp: file_identity::capture(&root.join("dir")).unwrap(),
                path: root.join("dir"),
            });
        }
        let out = transfer(&c, &dst, &Arc::new(AtomicBool::new(false)));
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert!(!root.join("dir").exists());
        assert_eq!(std::fs::read_to_string(dst.join("dir/sub/x.txt")).unwrap(), "x");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn byte_progress_advances_during_large_file() {
        let (root, dst, c) = setup();
        let big = root.join("big.bin");
        std::fs::write(&big, vec![5u8; 3 * 1024 * 1024]).unwrap();
        let c = Clipboard {
            sources: vec![Source {
                stamp: file_identity::capture(&big).unwrap(),
                path: big.clone(),
            }],
            cut: false,
        };
        let progress = BatchProgress::new(1, 3 * 1024 * 1024);
        let out = transfer_with_progress(
            &c,
            &dst,
            &Arc::new(AtomicBool::new(false)),
            Some(&progress),
        );
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(progress.done_bytes(), 3 * 1024 * 1024);
        assert_eq!(progress.total_bytes(), 3 * 1024 * 1024);
        assert_eq!(progress.items_done.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::metadata(dst.join("big.bin")).unwrap().len(), 3 * 1024 * 1024);
        std::fs::remove_dir_all(root).unwrap();
    }
}