//! 应用内测速：走真实目录列举路径（`browser::list_with_hidden`：枚举 + 逐项
//! metadata + 建行 + 默认排序）的端到端耗时，供用户自己复现"卡不卡"的体感。
//! 纯测量函数，可在单测里对临时目录运行。
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// 与 `browser::MAX_LIST_ROWS` 对齐：目录列举的安全上限。
pub const MAX_ENTRIES: usize = crate::browser::MAX_LIST_ROWS;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchReport {
    pub root: String,
    pub entries: usize,
    /// 真实列举全流程：枚举 + metadata + 建行 + 默认排序（`browser::list`）。
    pub enumerate_ms: f64,
    /// 对已得行做一次逆序后重排（同一默认排序键）的耗时，单独看排序成本。
    pub sort_ms: f64,
    /// 行的内存估算：固定结构体 + name/path 堆字节。
    pub rows_bytes: u64,
    pub truncated: bool,
}

impl BenchReport {
    pub fn per_entry_ms(&self) -> f64 {
        if self.entries == 0 {
            0.0
        } else {
            (self.enumerate_ms + self.sort_ms) / self.entries as f64
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "列举 {:.1} ms（含默认排序）· 重排 {:.1} ms · 行内存 {:.0} KB · 平均 {:.4} ms/项",
            self.enumerate_ms,
            self.sort_ms,
            self.rows_bytes as f64 / 1024.0,
            self.per_entry_ms()
        )
    }
}

fn estimate_rows_bytes(rows: &[findx2_ipc::SearchHitDto]) -> u64 {
    let heap: usize = rows.iter().map(|r| r.name.len() + r.path.len()).sum();
    (heap + rows.len() * std::mem::size_of::<findx2_ipc::SearchHitDto>()) as u64
}

/// 在 root 上跑测量；cancel 已置位时直接返回空报告。
pub fn run(root: &Path, cancel: &AtomicBool) -> BenchReport {
    let mut report = BenchReport {
        root: root.to_string_lossy().into_owned(),
        ..Default::default()
    };
    if cancel.load(Ordering::Acquire) {
        return report;
    }
    let list_cancel: crate::browser::Cancel = Arc::new(AtomicBool::new(false));

    let started = Instant::now();
    let listed = crate::browser::list(root, &list_cancel);
    report.enumerate_ms = started.elapsed().as_secs_f64() * 1000.0;
    let rows = match listed {
        Ok((_dir, rows, truncated)) => {
            report.entries = rows.len();
            report.truncated = truncated;
            rows
        }
        Err(_) => Vec::new(),
    };
    report.rows_bytes = estimate_rows_bytes(&rows);

    if !cancel.load(Ordering::Acquire) {
        let started = Instant::now();
        let mut resort = rows.clone();
        resort.reverse();
        crate::browser::sort_default(&mut resort);
        report.sort_ms = started.elapsed().as_secs_f64() * 1000.0;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "findx-bench-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn measures_a_real_directory_and_counts_every_entry() {
        let dir = temp_dir("real");
        for i in 0..50 {
            std::fs::write(dir.join(format!("file-{i:02}.txt")), b"x").unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let report = run(&dir, &AtomicBool::new(false));
        assert_eq!(report.entries, 51);
        assert!(!report.truncated);
        assert!(report.enumerate_ms >= 0.0);
        assert!(report.sort_ms >= 0.0);
        assert!(report.rows_bytes > 0);
        assert!(report.summary().contains("列举"));
        assert!(report.summary().contains("重排"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_run_reports_nothing_and_missing_root_is_zero() {
        let dir = temp_dir("cancel");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let report = run(&dir, &AtomicBool::new(true));
        assert_eq!(report.entries, 0);
        let missing = run(&dir.join("missing"), &AtomicBool::new(false));
        assert_eq!(missing.entries, 0);
        assert_eq!(missing.enumerate_ms, missing.enumerate_ms.max(0.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn max_entries_matches_browser_listing_cap() {
        assert_eq!(MAX_ENTRIES, 100_000);
    }

    /// 手动瓶颈拆分：`FINDX_BENCH_DIR=<目录> cargo test -p findx2-gui-native --lib manual_list_breakdown -- --ignored --nocapture`
    #[test]
    #[ignore = "manual listing breakdown measurement"]
    fn manual_list_breakdown() {
        let Ok(dir) = std::env::var("FINDX_BENCH_DIR") else {
            return;
        };
        let dir = Path::new(&dir);
        let t0 = Instant::now();
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let canonical_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        let mut names = 0usize;
        if let Ok(rd) = std::fs::read_dir(&canonical) {
            for e in rd.flatten() {
                let _ = e.file_name();
                names += 1;
            }
        }
        let read_dir_only_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let t2 = Instant::now();
        let mut metas = 0usize;
        let mut total_bytes = 0u64;
        if let Ok(rd) = std::fs::read_dir(&canonical) {
            for e in rd.flatten() {
                if let Ok(m) = e.metadata() {
                    total_bytes = total_bytes.wrapping_add(m.len());
                    metas += 1;
                }
            }
        }
        let read_dir_meta_ms = t2.elapsed().as_secs_f64() * 1000.0;
        let cancel = crate::browser::Cancel::new(false.into());
        let t3 = Instant::now();
        let listed = crate::browser::list_with_hidden(dir, &cancel, true, None);
        let list_ms = t3.elapsed().as_secs_f64() * 1000.0;
        let rows = listed.as_ref().map(|(_, r, _)| r.len()).unwrap_or(0);
        println!(
            "breakdown: drive={:?} canonicalize={canonical_ms:.2}ms read_dir_names={read_dir_only_ms:.2}ms ({names}) read_dir+meta={read_dir_meta_ms:.2}ms ({metas}, bytes={total_bytes}) list_with_hidden={list_ms:.2}ms (rows={rows}) | {}",
            crate::drive_profile::listing_profile(dir),
            canonical.display()
        );
    }

    /// 手动基线：`FINDX_BENCH_DIR=<目录> cargo test -p findx2-gui-native --lib manual_bench_report -- --ignored --nocapture`
    #[test]
    #[ignore = "manual baseline measurement"]
    fn manual_bench_report() {
        let Ok(dir) = std::env::var("FINDX_BENCH_DIR") else {
            return;
        };
        for round in 0..3 {
            let report = run(Path::new(&dir), &AtomicBool::new(false));
            println!(
                "round {round}: {} | entries={} rows_bytes={} truncated={} | {}",
                report.summary(),
                report.entries,
                report.rows_bytes,
                report.truncated,
                report.root
            );
        }
    }
}