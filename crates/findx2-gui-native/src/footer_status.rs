//! Footer presentation only. Counts are global index entries, not a disk-root estimate.
use findx2_ipc::IpcResponse;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub live_entries: Option<u64>,
    pub healthy: bool,
    pub metadata_ready: bool,
    pub loading: bool,
    /// 加载阶段原文（例如 `建立首次索引（1/1 阶段，已 42s）`、`解析条目（3/8 阶段）`）。
    /// 底栏用它区分「加载已有索引 / 建立首次索引 / 自动压缩」。
    pub loading_stage: Option<String>,
    /// 元数据补全（Windows 目录批读）进度；完成后为 0。
    pub backfill_done: u64,
    pub backfill_total: u64,
    /// 目录批读阶段进度；旧版 service 或未进入该阶段时为 `None`。
    pub backfill_scanned_dirs: Option<u64>,
    pub backfill_total_dirs: Option<u64>,
    pub watching: bool,
    pub watch_error: Option<String>,
    pub metadata_error: Option<String>,
    /// WAL 未折叠字节数（0 = 无堆积或旧版 service）。
    pub wal_bytes: u64,
    /// 距上次成功 fold 的秒数（None = 本进程尚未 fold 或旧版 service）。
    pub last_fold_secs_ago: Option<u64>,
}
/// 索引统计悬浮卡的结构化内容（富文本 tooltip 用，替代裸字符串拼接）。
#[derive(Clone, Debug)]
pub struct IndexTooltip {
    /// 更新频率说明，如“约每 2 秒刷新”。
    pub freshness: String,
    /// WAL 当前状态行（`wal_label`），`None` 时不显示后台写入段。
    pub wal_state: Option<String>,
    /// 需要注意的问题（监听异常/不健康），`None` 时不显示该段。
    pub alert: Option<String>,
    /// 正在跑的后台任务说明（扫描中等），`None` 时不显示该段。
    pub scan: Option<String>,
}

/// 监听失败原因归纳（与 `tooltip()` 共用一套文案，改一处两处生效）。
fn watch_error_reason(e: &str) -> &'static str {
    if e.contains("internal namespace resolution") || e.contains("bound unlink identity") {
        "已删除文件的身份核对失败；为避免漏处理变更，已保留变更记录读取位置。这不等同于当前用户缺少管理员权限"
    } else if e.contains("拒绝访问") || e.contains("Access is denied") || e.contains("os error 5") {
        "读取被系统拒绝（原因尚未确认）"
    } else if e.contains("journal") || e.contains("日志") {
        "文件变更记录读取失败"
    } else {
        "文件变更监听失败"
    }
}
#[derive(Clone, Debug, Default)]
pub struct EngineFooter {
    pub source: Option<String>,
    pub connected: bool,
    pub last: Option<Snapshot>,
    pub error: Option<String>,
    pub busy: bool,
}
pub fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',')
        }
        out.push(c)
    }
    out
}

/// 紧凑字节数（状态栏用）：`0B` / `12.3KB` / `4.5MB`。
pub fn format_bytes_cn(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if n < KB {
        format!("{n}B")
    } else if n < MB {
        format!("{:.1}KB", n as f64 / KB as f64)
    } else {
        format!("{:.1}MB", n as f64 / MB as f64)
    }
}

/// 相对时间（状态栏用）：`刚刚` / `N分钟前` / `N小时前`。
pub fn format_ago_cn(secs: u64) -> String {
    if secs < 60 {
        "刚刚".to_string()
    } else if secs < 3600 {
        format!("{}分钟前", secs / 60)
    } else {
        format!("{}小时前", secs / 3600)
    }
}
/// 补全阶段的短标签（底栏用）。返回 `None` 表示不在补全阶段。
///
/// 旧库升级时目录批读可能几十分钟 `backfill_done == 0`；这时必须显示
/// “正在扫描目录 x%”，否则用户会认为索引卡死（真实反馈）。
fn backfill_label(s: &Snapshot) -> Option<String> {
    if s.metadata_ready {
        return None;
    }
    let total_dirs = s.backfill_total_dirs.unwrap_or(0);
    let scanned_dirs = s.backfill_scanned_dirs.unwrap_or(0);
    let dir_pct = |scanned: u64, total: u64| {
        ((scanned as f64 / total.max(1) as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u32
    };
    if s.backfill_total > 0 {
        let pct = ((s.backfill_done as f64 / s.backfill_total as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u32;
        if s.backfill_done == 0 && total_dirs > 0 {
            return Some(format!("正在扫描目录 {}%", dir_pct(scanned_dirs, total_dirs)));
        }
        return Some(format!("补全文件信息 {pct}%"));
    }
    if total_dirs > 0 {
        return Some(format!("正在扫描目录 {}%", dir_pct(scanned_dirs, total_dirs)));
    }
    None
}

impl EngineFooter {
    pub fn set_source(&mut self, endpoint: &str) {
        if self.source.as_deref() != Some(endpoint) {
            *self = Self::default();
            self.source = Some(endpoint.into());
        }
    }
    pub fn observe(&mut self, result: &Result<IpcResponse, String>) {
        match result {
            Err(e) => {
                self.connected = false;
                self.error = Some(e.clone());
                self.busy = false;
            }
            Ok(resp) if crate::status_logic::is_non_authoritative_status(resp) => self.busy = true,
            Ok(IpcResponse::StatusResult {
                entry_count,
                tombstone_count,
                healthy,
                metadata_ready,
                loading,
                loading_stage,
                last_usn,
                journal_id,
                watch_error,
                backfill_done,
                backfill_total,
                backfill_scanned_dirs,
                backfill_total_dirs,
                backfill_error,
                wal_bytes,
                last_fold_secs_ago,
                ..
            }) => {
                self.connected = true;
                self.error = None;
                self.busy = false;
                self.last = Some(Snapshot {
                    // entries includes both file and searchable directory rows; dirs is a
                    // separate topology arena. Only the tombstone subtraction is valid.
                    live_entries: tombstone_count.and_then(|n| entry_count.checked_sub(n)),
                    healthy: *healthy,
                    metadata_ready: *metadata_ready,
                    loading: *loading,
                    loading_stage: loading_stage.clone(),
                    backfill_done: *backfill_done,
                    backfill_total: *backfill_total,
                    backfill_scanned_dirs: *backfill_scanned_dirs,
                    backfill_total_dirs: *backfill_total_dirs,
                    watching: *last_usn > 0 && *journal_id > 0,
                    watch_error: watch_error.clone(),
                    metadata_error: backfill_error.clone(),
                    wal_bytes: *wal_bytes,
                    last_fold_secs_ago: *last_fold_secs_ago,
                });
            }
            Ok(IpcResponse::Error { message }) => {
                self.connected = true;
                self.error = Some(message.clone());
                self.busy = false;
            }
            Ok(_) => self.busy = true,
        }
    }
    pub fn warning(&self) -> bool {
        !self.connected
            || self.error.is_some()
            || self.busy
            || self.last.as_ref().is_some_and(|s| {
                s.metadata_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("文件信息补全已"))
            })
            || self
                .last
                .as_ref()
                .is_none_or(|s| s.loading || !s.healthy || s.watch_error.is_some())
    }
    pub fn needs_details(&self) -> bool {
        self.last
            .as_ref()
            .is_some_and(|s| !s.metadata_ready || s.metadata_error.is_some())
    }
    pub fn label(&self) -> String {
        if !self.connected {
            if self
                .error
                .as_deref()
                .is_some_and(crate::status_logic::is_service_not_listening)
            {
                return "服务未运行".into();
            }
            return if self.error.is_none() && self.last.is_none() {
                "连接中…"
            } else if self.last.is_some() {
                "连接已断开"
            } else {
                "未连接"
            }
            .into();
        }
        if self.error.is_some() {
            return "暂不可用".into();
        }
        let Some(s) = &self.last else {
            return "状态待确认".into();
        };
        if s.loading {
            let stage = s.loading_stage.as_deref().unwrap_or("");
            return if stage.contains("建立首次索引") {
                "正在建立首次索引".into()
            } else if stage.contains("修复异常索引") {
                "正在修复索引".into()
            } else if stage.contains("自动压缩") {
                "正在压缩索引".into()
            } else if stage.contains("重建") || stage.contains("升级") {
                stage
                    .split('（')
                    .next()
                    .unwrap_or("正在重建索引")
                    .trim()
                    .to_string()
            } else {
                "正在加载索引".into()
            };
        }
        if s.metadata_error
            .as_deref()
            .is_some_and(|e| e.starts_with("文件信息补全已"))
        {
            return "补全已停滞".into();
        }
        if s.watch_error.is_some() || !s.healthy {
            return "更新异常".into();
        }
        if !s.metadata_ready {
            if let Some(label) = backfill_label(s) {
                return label;
            }
        }
        if self.busy {
            return "刷新稍候".into();
        }
        if s.watching {
            "实时更新中"
        } else {
            "已连接"
        }
        .into()
    }
    pub fn counts_label(&self) -> String {
        let old = !self.connected
            || self.error.is_some()
            || self.busy
            || self.last.as_ref().is_some_and(|s| s.loading);
        match self.last.as_ref().and_then(|s| s.live_entries) {
            Some(n) => format!(
                "{}已索引 {} 项",
                if old { "上次：" } else { "" },
                grouped(n)
            ),
            None => "索引统计待获取".into(),
        }
    }
    pub fn counts_tooltip(&self) -> String {
        let freshness = if !self.connected || self.error.is_some() {
            "连接断开，显示上次统计。"
        } else if self.busy {
            "本次刷新暂忙，保留上次统计。"
        } else {
            "约每 2 秒刷新，统计全部已索引位置，不代表已扫描所有磁盘。"
        };
        // Older engines do not report live file/directory counts. Do not relabel
        // a root aggregate or the raw topology length as global file/dir counts.
        format!(
            "{freshness}总项数包含文件和目录，已扣除删除项；当前服务尚不能准确拆分文件数和目录数。"
        )
    }

    /// 结构化悬浮卡数据（替代裸字符串拼接，供富文本 tooltip 用）。
    /// `None` = 未连接/无快照，此时调用方保留旧的纯文本提示。
    pub fn index_tooltip(&self) -> Option<IndexTooltip> {
        if !self.connected || self.error.is_some() || self.last.is_none() {
            return None;
        }
        let freshness = if self.busy {
            "本次刷新暂忙，保留上次统计"
        } else {
            "约每 2 秒刷新"
        };
        let s = self.last.as_ref()?;
        let alert = if let Some(e) = &s.watch_error {
            Some(format!(
                "{}，列表可能不再及时更新。请检查服务状态后重试。",
                watch_error_reason(e)
            ))
        } else if !s.healthy {
            Some("文件变更监听异常，列表可能不再及时更新；请检查服务状态后重试。".into())
        } else {
            None
        };
        Some(IndexTooltip {
            freshness: freshness.into(),
            wal_state: self.wal_label(),
            alert,
            scan: None,
        })
    }
    /// WAL 健康段（Argus vitals band 的 FindX 版）：回答“后台在写什么”。
    /// `None` = 老版 service（未上报）或 WAL 为空且从未 fold —— 此时不显示，
    /// 状态栏保持原样。
    pub fn wal_label(&self) -> Option<String> {
        let s = self.last.as_ref()?;
        if !self.connected || self.error.is_some() {
            return None;
        }
        let fold = match s.last_fold_secs_ago {
            None if s.wal_bytes == 0 => return None,
            None => "fold 未发生".to_string(),
            Some(secs) => format!("fold {}", format_ago_cn(secs)),
        };
        Some(format!("WAL {} · {fold}", format_bytes_cn(s.wal_bytes)))
    }

    pub fn wal_tooltip(&self) -> String {
        "WAL（write-ahead log）攒改动，心跳每 5 秒 fsync 一次（KB 级）；\
        攒到 256MB / 2 小时 / 100 万条日志才做一次全量整段拷贝（fold）。\
        磁盘写入常态应接近 0；若 fold 频繁发生，说明有大批量变更或阈值被调低。"
            .to_string()
    }
    pub fn tooltip(&self) -> String {
        if !self.connected {
            if self
                .error
                .as_deref()
                .is_some_and(crate::status_logic::is_service_not_listening)
            {
                return "索引服务未运行。启动服务后即可搜索。".into();
            }
            return "未连接到索引服务，列表和统计暂不更新。".into();
        }
        if self.error.is_some() {
            return "服务暂时无法响应，保留上次统计；请稍后重试。".into();
        }
        let Some(s) = &self.last else {
            return "正在获取状态，请稍候。".into();
        };
        if s.loading {
            return match s.loading_stage.as_deref() {
                Some(stage) if !stage.trim().is_empty() => {
                    if stage.contains("重建") || stage.contains("升级") {
                        format!("{stage}。重建期间旧索引继续提供搜索，完成后自动切换。")
                    } else {
                        format!("{stage}。加载完成后即可搜索，无需重启。")
                    }
                }
                _ => "正在加载索引，完成后即可搜索。".into(),
            };
        }
        if !s.metadata_ready {
            if let Some(label) = backfill_label(s) {
                let detail = if s.backfill_total > 0 {
                    format!(
                        "已补全 {} / {} 个文件",
                        grouped(s.backfill_done),
                        grouped(s.backfill_total)
                    )
                } else {
                    "正在扫描目录".to_string()
                };
                return format!(
                    "{label}（{detail}）。名称搜索可用；补全完成前大小/时间筛选可能不全。"
                );
            }
        }
        if let Some(e) = &s.watch_error {
            let reason = watch_error_reason(e);
            return format!("{reason}，列表可能不再及时更新。请检查服务状态后重试。");
        }
        if !s.healthy {
            return "文件变更监听异常，列表可能不再及时更新；请检查服务状态后重试。".into();
        }
        if !s.metadata_ready {
            let detail = match s.metadata_error.as_deref() {
                Some(e) if e.contains("遍历完成但仍有") => {
                    let n = e
                        .split("遍历完成但仍有")
                        .nth(1)
                        .and_then(|s| s.split_whitespace().next())
                        .and_then(|s| s.parse::<u64>().ok());
                    n.map(|n| {
                        format!(
                            "最近一次检查有 {} 项大小或时间未读全，名称搜索可用，相关筛选可能不全",
                            grouped(n)
                        )
                    })
                    .unwrap_or_else(|| {
                        "部分文件大小或时间未读全，名称搜索可用，相关筛选可能不全".into()
                    })
                }
                Some(e) if e.starts_with("文件信息补全已") => {
                    return format!("{e}。可稍后重试内容索引；也可以重启服务让补采重新开始。");
                }
                Some(e) if e.contains("写入") || e.contains("persist") => {
                    "文件信息保存未完成".into()
                }
                Some(e) if e.contains("关闭") => "大小和时间补全已关闭，相关筛选可能不全".into(),
                Some(_) => "文件大小和时间读取遇到问题，名称搜索可用，相关筛选可能不全".into(),
                None => "正在补全文件大小和时间，名称搜索可用，相关筛选暂可能不全".into(),
            };
            return format!(
                "{detail}。更改尚未定期保存，请正常退出；异常退出可能需要恢复最近更新。"
            );
        }
        if self.busy {
            return "刷新暂忙，保留上次有效状态和统计；稍后自动重试。".into();
        }
        "已连接，文件列表随磁盘变化自动更新。".into()
    }
}
/// Original details stay available in the Usage hover, not in the single-line footer.
pub fn compact_usage(detail: &str, unknown: Option<u64>, scanning: bool, stale: bool) -> String {
    if detail.contains("超时") {
        return "读取超时，可重试".into();
    }
    // Accept original diagnostics and grouped presentation without changing health inference.
    let has_result=detail.contains("索引逻辑 ·") || detail.contains("索引逻辑\n");
    if !has_result && (detail.contains("失败") || detail.contains("错误") || detail.contains("异常") || detail.contains("不支持") || detail.contains("不可用")) {
        return "读取异常，查看详情".into();
    }
    if detail.contains("已取消") || detail.starts_with("取消") {
        return "已取消，保留已读结果".into();
    }
    if scanning || detail.contains("index loading") || detail.starts_with("正在读取") {
        return "正在读取…".into();
    }
    let mut s = "索引大小".to_string();
    if let Some(n) = unknown {
        if n > 0 {
            s.push_str(&format!("  {} 项信息不全", grouped(n)))
        }
    }
    if stale {
        s.push_str("  详情有提示")
    }
    s
}
#[cfg(test)]
mod tests {
    use super::*;
    fn status(entries: u64, deleted: u64) -> IpcResponse {
        serde_json::from_value(serde_json::json!({"type":"status_result","entry_count":entries,"dir_count":999999,"tombstone_count":deleted,"healthy":true,"metadata_ready":false,"last_usn":7,"journal_id":9,"backfill_error":"元数据回填遍历完成但仍有 80 条未验证（失败/并发变更）；metadata_ready 保持 false，重启/重建后可重试"})).unwrap()
    }
    #[test]
    fn observed_deleted_identity_failure_keeps_warning_without_admin_claim() {
        let mut f = EngineFooter::default();
        let mut s = status(4_649_367, 88_356);
        if let IpcResponse::StatusResult { healthy, watch_error, .. } = &mut s {
            *healthy = false;
            *watch_error = Some("C: internal namespace resolution failed; cursor retained: bound unlink identity metadata unavailable: 拒绝访问。 (0x80070005); cursor retained".into());
        }
        f.observe(&Ok(s));
        assert_eq!(f.label(), "更新异常");
        assert!(f.warning());
        assert_eq!(f.last.as_ref().unwrap().live_entries, Some(4_561_011));
        assert!(f.tooltip().contains("身份核对失败"));
        assert!(f.tooltip().contains("保留变更记录"));
        assert!(!f.tooltip().contains("读取权限不足"));
    }
    #[test]
    fn global_entries_are_not_files_or_topology_nodes() {
        let mut f = EngineFooter::default();
        f.observe(&Ok(status(500, 80)));
        assert_eq!(f.counts_label(), "已索引 420 项");
        assert!(!f.counts_label().contains("C:"));
        assert!(f.counts_tooltip().contains("文件和目录"));
    }

    #[test]
    fn wal_label_hidden_for_legacy_engines_without_wal() {
        let mut f = EngineFooter::default();
        f.observe(&Ok(status(500, 80)));
        assert_eq!(f.wal_label(), None);
        assert!(f.wal_tooltip().contains("fold"));
    }

    #[test]
    fn wal_label_shows_bytes_and_fold_age() {
        assert_eq!(format_bytes_cn(0), "0B");
        assert_eq!(format_bytes_cn(512), "512B");
        assert_eq!(format_bytes_cn(2048), "2.0KB");
        assert_eq!(format_bytes_cn(3_145_728), "3.0MB");
        assert_eq!(format_ago_cn(5), "刚刚");
        assert_eq!(format_ago_cn(125), "2分钟前");
        assert_eq!(format_ago_cn(7200), "2小时前");
        let mut f = EngineFooter::default();
        let mut s = status(500, 80);
        if let IpcResponse::StatusResult { wal_bytes, last_fold_secs_ago, .. } = &mut s {
            *wal_bytes = 3_145_728;
            *last_fold_secs_ago = Some(125);
        }
        f.observe(&Ok(s));
        assert_eq!(f.wal_label().as_deref(), Some("WAL 3.0MB · fold 2分钟前"));
    }

    #[test]
    fn natural_change_fixture_create_delete_rename_is_visible() {
        let mut f = EngineFooter::default();
        for (entries, deleted, total) in [(5, 1, 4), (6, 1, 5), (6, 2, 4), (6, 2, 4)] {
            f.observe(&Ok(status(entries, deleted)));
            assert!(f.counts_label().contains(&format!("{total} 项")));
        }
    }
    #[test]
    fn partial_completion_is_not_perpetual_work() {
        let mut f = EngineFooter::default();
        f.observe(&Ok(status(500, 80)));
        assert_eq!(f.label(), "实时更新中");
        assert!(!f.warning());
        assert!(f.needs_details());
        let t = f.tooltip();
        assert!(t.contains("最近一次检查有 80 项"));
        assert!(t.contains("尚未定期保存"));
        assert!(!t.contains("元数据"));
        assert!(!t.contains("USN"));
        assert!(!t.contains("metadata_ready"));
        assert!(!t.contains("正在补全"));
    }
    #[test]
    fn actual_work_loading_and_watch_failure_are_distinct() {
        let mut f = EngineFooter::default();
        let mut s = status(500, 80);
        if let IpcResponse::StatusResult { backfill_error, .. } = &mut s {
            *backfill_error = None
        };
        f.observe(&Ok(s.clone()));
        assert!(f.tooltip().contains("正在补全"));
        if let IpcResponse::StatusResult { watch_error, .. } = &mut s {
            *watch_error = Some("Access is denied (os error 5)".into())
        };
        f.observe(&Ok(s.clone()));
        assert_eq!(f.label(), "更新异常");
        assert!(f.tooltip().contains("原因尚未确认"));
        if let IpcResponse::StatusResult { loading, .. } = &mut s {
            *loading = true
        };
        f.observe(&Ok(s));
        assert_eq!(f.label(), "正在加载索引");
    }

    #[test]
    fn backfill_scan_and_file_progress_are_visible_not_stuck_at_zero() {
        let mut f = EngineFooter::default();
        let mut s = status(500, 80);
        if let IpcResponse::StatusResult {
            metadata_ready,
            backfill_done,
            backfill_total,
            backfill_scanned_dirs,
            backfill_total_dirs,
            backfill_error,
            ..
        } = &mut s
        {
            *metadata_ready = false;
            *backfill_done = 0;
            *backfill_total = 7_980_181;
            *backfill_scanned_dirs = Some(400_000);
            *backfill_total_dirs = Some(1_000_000);
            *backfill_error = None;
        }
        f.observe(&Ok(s.clone()));
        // 目录阶段 done 还是 0，但不能显示成“索引统计待获取/已连接”。
        assert_eq!(f.label(), "正在扫描目录 40%");
        assert!(f.tooltip().contains("正在扫描目录"));

        if let IpcResponse::StatusResult {
            backfill_done, ..
        } = &mut s
        {
            *backfill_done = 1_995_045;
        }
        f.observe(&Ok(s));
        assert_eq!(f.label(), "补全文件信息 25%");
    }
    #[test]
    fn zero_loading_preserves_counts_without_faking_zero_or_offline() {
        let mut f = EngineFooter::default();
        f.observe(&Ok(status(500, 80)));
        f.observe(&Ok(serde_json::from_str(
            r#"{"type":"status_result","entry_count":0,"loading":true}"#,
        )
        .unwrap()));
        assert_eq!(f.counts_label(), "上次：已索引 420 项");
        assert_eq!(f.label(), "刷新稍候");
        assert!(f.connected);
    }
    #[test]
    fn true_disconnect_stays_disconnected_after_sentinel() {
        let mut f = EngineFooter::default();
        f.observe(&Ok(status(500, 80)));
        f.observe(&Err("pipe closed".into()));
        f.observe(&Ok(serde_json::from_str(
            r#"{"type":"status_result","entry_count":0,"loading":true}"#,
        )
        .unwrap()));
        assert_eq!(f.label(), "连接已断开");
        assert!(f.counts_label().starts_with("上次"));
    }
    #[test]
    fn stopped_service_uses_a_short_unclipped_label() {
        let mut f = EngineFooter::default();
        f.observe(&Err("无法连接索引服务：服务未运行。".into()));
        assert_eq!(f.label(), "服务未运行");
        assert!(!f.label().contains('·'));
        assert!(!f.tooltip().contains("pipe"));
        assert!(!f.tooltip().contains("--live"));
        let mut other = EngineFooter::default();
        other.observe(&Err("暂时无法连接".into()));
        assert_eq!(other.label(), "未连接");
    }
    #[test]
    fn endpoint_change_drops_old_stats() {
        let mut f = EngineFooter::default();
        f.set_source("a");
        f.observe(&Ok(status(500, 80)));
        f.set_source("b");
        assert!(f.last.is_none());
        assert_eq!(f.label(), "连接中…");
    }
    #[test]
    fn unavailable_or_invalid_tombstones_never_invent_file_totals() {
        let mut f = EngineFooter::default();
        let mut s = status(500, 80);
        if let IpcResponse::StatusResult {
            tombstone_count, ..
        } = &mut s
        {
            *tombstone_count = None
        };
        f.observe(&Ok(s));
        assert_eq!(f.counts_label(), "索引统计待获取");
        f.observe(&Ok(status(5, 10)));
        assert_eq!(f.counts_label(), "索引统计待获取");
    }
    #[test]
    fn no_journal_does_not_claim_live_watching() {
        let mut f = EngineFooter::default();
        let mut s = status(5, 1);
        if let IpcResponse::StatusResult { journal_id, .. } = &mut s {
            *journal_id = 0
        };
        f.observe(&Ok(s));
        assert_eq!(f.label(), "已连接");
    }
    #[test]
    fn compact_usage_keeps_unknown_and_errors() {
        assert_eq!(
            compact_usage("g123 canonical indexed paths", Some(80), false, true),
            "索引大小  80 项信息不全  详情有提示"
        );
        assert!(compact_usage("索引请求失败", None, false, true).contains("异常"));
    }
    #[test]fn cancellable_pending_is_not_reported_as_already_cancelled(){assert_eq!(compact_usage("正在读取索引目录（最长 45 秒，可取消）",None,false,false),"正在读取…");}

    #[test]fn no_reported_watch_error_is_not_a_read_failure(){assert_eq!(compact_usage("索引逻辑 · 当前层完整 · 监控未报告错误（不代表全量新鲜）",Some(0),false,false),"索引大小");}

}

#[cfg(test)]
mod usage_copy_tests {
    use super::compact_usage;
    #[test]
    fn grouped_copy_preserves_unknown_health_and_legacy_diagnostics() {
        for detail in ["索引逻辑 · 当前层完整 · 错误详情保留", "索引逻辑\n当前层完整\n错误详情保留"] {
            assert_eq!(compact_usage(detail, Some(80), false, true), "索引大小  80 项信息不全  详情有提示");
        }
        for (detail, expected) in [("读取超时", "读取超时，可重试"), ("读取失败", "读取异常，查看详情"), ("已取消", "已取消，保留已读结果")] {
            assert_eq!(compact_usage(detail, Some(80), false, true), expected);
        }
        assert_eq!(compact_usage("正在读取索引", None, true, false), "正在读取…");
    }
}
