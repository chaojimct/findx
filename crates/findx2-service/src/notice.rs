//! service 侧的通知发射点。
//!
//! ## 为什么 service 不直接弹气泡
//!
//! `findx2-service` 跑在 `LocalSystem` / Session 0，**看不到用户桌面**，
//! 调用 `Shell_NotifyIconW` 会失败。所以这里一律用 [`findx2_notify::NullNotifier`]
//! （或落盘专用 dispatcher），把通知写进 `%LOCALAPPDATA%\FindX\notify\pending.jsonl`。
//!
//! 用户会话里的 GUI / MCP 宿主启动时调 `resend_pending()`，把攒下的通知补发出来。
//!
//! ## 落盘目录的选择（重要）
//!
//! service 是 `LocalSystem`，它的 `%LOCALAPPDATA%` 是
//! `C:\Windows\System32\config\systemprofile\AppData\Local`，**不是用户的**。
//! 直接调 [`findx2_notify::default_spool_dir`] 会把通知写到用户永远看不到的地方。
//! 因此这里显式解析「用户」的 `LOCALAPPDATA`：优先用 `ProgramData` 下的公共投递箱，
//! 由 GUI 读取后转投——公共投递箱对所有会话可见，是 Session 0 → 用户会话的可靠通道。

use findx2_notify::{
    Dispatcher, DispatcherConfig, Notice, NoticeKind, Severity,
};

/// 跨会话通知投递箱：`C:\ProgramData\FindX\notify`。
///
/// 选 `ProgramData` 而不是用户 `LOCALAPPDATA`，因为：
/// - service（LocalSystem）对它可写；
/// - 任何用户会话的 GUI 对它可读；
/// - 它是机器级状态，与「索引服务是机器级」一致。
///
/// 路径定义已下沉到 [`findx2_notify::service_spool_dir`]，与 GUI 侧补发
/// 使用的目录来自**同一个函数**——两边各写一份是「通知写了但没人读」
/// 这类静默故障的根源。
pub fn spool_dir() -> std::path::PathBuf {
    findx2_notify::service_spool_dir()
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData").join("FindX").join("notify"))
}

/// 构造 service 用的 dispatcher：无投递通道，只落盘。
fn dispatcher() -> Dispatcher {
    Dispatcher::new(DispatcherConfig {
        capacity: 64,
        spool_dir: Some(spool_dir()),
    })
}

/// 发一条通知（落盘，等 GUI 补发）。
pub fn emit(notice: Notice) {
    let mut d = dispatcher();
    d.notify(notice);
    // flush 的结果（Deferred/Dropped）在这里不抛给调用方：
    // 通知失败绝不能影响索引主流程。
    let _ = d.flush();
}

/// 索引首次建库结束：成功发「建库完成」，失败发「建库失败」。
///
/// `result` 是 `build_full_disk_index` 的返回值；`volumes` 是扫描的卷；`entries`
/// 是实际扫描到的条目数（成功时用于正文，让用户看到规模）。
pub fn emit_index_build_result(
    result: &anyhow::Result<()>,
    volumes: &[String],
    entries: u64,
) {
    let vol_text = if volumes.is_empty() {
        "索引".to_string()
    } else {
        volumes.join("、")
    };
    match result {
        Ok(()) => {
            let body = if entries > 0 {
                format!("{vol_text} 已建立索引，共 {} 个条目", format_count(entries))
            } else {
                format!("{vol_text} 已建立索引")
            };
            emit(
                Notice::new(NoticeKind::IndexBuildComplete, "FindX 索引建库完成", body)
                    // 同一卷的重复建库（如手动重建）折叠成一条，正文更新为最新。
                    .with_dedupe_key(format!("index-build:{vol_text}"))
                    .with_payload(serde_json::json!({
                        "volumes": volumes,
                        "entries": entries,
                    })),
            );
        }
        Err(e) => {
            emit(
                Notice::new(
                    NoticeKind::IndexBuildFailed,
                    "FindX 索引建库失败",
                    format!("{vol_text}：{e}"),
                )
                .with_severity(Severity::Error)
                // 失败**不合并**：不同原因的失败要分别看到。
                .not_mergeable()
                .with_action("查看日志", "open://logs"),
            );
        }
    }
}

/// 千分位格式化，让「1204331」读作「1,204,331」。
fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_dir_is_under_programdata_not_systemprofile() {
        let dir = spool_dir();
        let text = dir.to_string_lossy().to_ascii_lowercase();
        // 必须落在 ProgramData，绝不能是 LocalSystem 的 systemprofile。
        assert!(
            text.contains("programdata"),
            "投递箱必须在 ProgramData（跨会话可见），实际: {text}"
        );
        assert!(
            !text.contains("systemprofile"),
            "绝不能写进 LocalSystem 的 profile（用户看不到）: {text}"
        );
    }

    #[test]
    fn format_count_uses_thousands_separator() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_204_331), "1,204,331");
    }

    #[test]
    fn success_notice_is_mergeable_failure_is_not() {
        // 建库完成可合并（同卷重建折叠），失败不可合并（不同原因要分别看到）。
        let ok = Notice::new(NoticeKind::IndexBuildComplete, "完成", "C:")
            .with_dedupe_key("index-build:C:");
        assert!(ok.mergeable, "建库完成应可合并");

        let failed = Notice::new(NoticeKind::IndexBuildFailed, "失败", "磁盘错误")
            .not_mergeable();
        assert!(!failed.mergeable, "建库失败不应合并");
    }
}
