//! 低频诊断日志的大小轮转追加器。
//!
//! 服务里有若干“关键节点”日志（例如 `service-win.log`、`content-timing.log`）。
//! 它们不是高频 tracing 事件，但长期运行后仍可能累积到几十 MB。这里统一按单文件
//! 大小轮转：当前文件超过阈值时改名为 `*.prev.log`（覆盖上一份），只保留一份历史。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 向 `path` 追加一行；超过 `max_bytes` 时先轮转为 `*.prev.log`。
///
/// 轮转和写入在同一把进程内锁中完成，避免多个服务线程同时改名/追加。
/// 日志失败只返回错误，由调用方决定是否忽略；诊断日志不能影响主流程。
pub(crate) fn append_line_rotating(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    rotate_if_needed(path, max_bytes);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

fn rotate_if_needed(path: &Path, max_bytes: u64) {
    if max_bytes == 0 {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() < max_bytes {
        return;
    }
    let Some(prev) = previous_path(path) else {
        return;
    };
    // Windows 上 rename 可替换已存在的目标；旧 prev 是上一轮诊断日志，覆盖符合
    // “只保留一份历史”的策略。改名失败时继续向原文件追加，不能丢当前证据。
    let _ = fs::rename(path, prev);
}

fn previous_path(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    Some(path.with_file_name(format!("{file_name}.prev")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("findx2-log-rotate-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn rotates_when_file_exceeds_limit_and_keeps_one_previous() {
        let dir = unique_dir();
        let path = dir.join("diag.log");
        let prev = dir.join("diag.log.prev");
        let big_line = format!("{}\n", "x".repeat(1024));

        append_line_rotating(&path, &big_line, 1024).unwrap();
        assert!(path.exists());
        assert!(!prev.exists());

        append_line_rotating(&path, "new\n", 1024).unwrap();
        assert!(prev.exists(), "超限后应轮转出上一份日志");
        let rotated = fs::read_to_string(&prev).unwrap();
        assert!(rotated.contains('x'));
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current, "new\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn does_not_rotate_small_files() {
        let dir = unique_dir();
        let path = dir.join("small.log");
        append_line_rotating(&path, "a\n", 4096).unwrap();
        append_line_rotating(&path, "b\n", 4096).unwrap();
        assert!(!dir.join("small.log.prev").exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
