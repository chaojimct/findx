//! 应用内测速：目录枚举 / 名称过滤 / 排序三段时间，供用户自己复现
//! "卡不卡" 的体感。纯测量函数，可在单测里对临时目录运行。
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const MAX_ENTRIES: usize = 200_000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchReport {
    pub root: String,
    pub entries: usize,
    pub enumerate_ms: f64,
    pub filter_ms: f64,
    pub sort_ms: f64,
    pub truncated: bool,
}

impl BenchReport {
    pub fn summary(&self) -> String {
        let per_entry = if self.entries == 0 {
            0.0
        } else {
            (self.enumerate_ms + self.filter_ms + self.sort_ms) / self.entries as f64
        };
        format!(
            "枚举 {:.1} ms · 过滤 {:.1} ms · 排序 {:.1} ms · 平均 {:.4} ms/项",
            self.enumerate_ms, self.filter_ms, self.sort_ms, per_entry
        )
    }
}

/// 在 root 上跑三段测量；cancel 置位后提前返回已完成的部分。
pub fn run(root: &Path, cancel: &AtomicBool) -> BenchReport {
    let mut report = BenchReport {
        root: root.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let started = Instant::now();
    let mut names: Vec<String> = Vec::new();
    if let Ok(iter) = std::fs::read_dir(root) {
        for entry in iter.flatten() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            if names.len() >= MAX_ENTRIES {
                report.truncated = true;
                break;
            }
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    report.enumerate_ms = started.elapsed().as_secs_f64() * 1000.0;
    report.entries = names.len();

    let started = Instant::now();
    let mut hits = 0usize;
    let mut lowercase: Vec<String> = Vec::with_capacity(names.len());
    for name in &names {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let lower = name.to_lowercase();
        if lower.contains('a') {
            hits += 1;
        }
        lowercase.push(lower);
    }
    report.filter_ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = hits;

    let started = Instant::now();
    lowercase.sort_unstable();
    report.sort_ms = started.elapsed().as_secs_f64() * 1000.0;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn measures_a_real_directory_and_counts_every_entry() {
        let dir = std::env::temp_dir().join(format!(
            "findx-bench-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..50 {
            std::fs::write(dir.join(format!("file-{i:02}.txt")), b"x").unwrap();
        }
        let report = run(&dir, &AtomicBool::new(false));
        assert_eq!(report.entries, 50);
        assert!(!report.truncated);
        assert!(report.enumerate_ms >= 0.0);
        assert!(report.filter_ms >= 0.0);
        assert!(report.sort_ms >= 0.0);
        assert!(report.summary().contains("枚举"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_run_reports_what_it_saw_and_missing_root_is_zero() {
        let dir = std::env::temp_dir().join(format!(
            "findx-bench2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let report = run(&dir, &AtomicBool::new(true));
        assert_eq!(report.entries, 0);
        let missing = run(&dir.join("missing"), &AtomicBool::new(false));
        assert_eq!(missing.entries, 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}
