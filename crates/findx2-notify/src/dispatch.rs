//! 调度器：队列 + 投递 + 落盘补发 + 去重。
//!
//! 这是 `findx2-notify` 的对外主入口。消费方只需要：
//!
//! ```no_run
//! # use findx2_notify::*;
//! # fn demo() {
//! let mut d = Dispatcher::new(DispatcherConfig::default());
//! d.notify(Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "C: 120 万文件"));
//! d.flush(); // 投递；失败自动落盘
//! # }
//! ```
//!
//! ## 线程安全
//!
//! `Dispatcher` 本身不是 `Sync`（内部有 `&mut` 队列操作），调用方用
//! `Mutex<Dispatcher>` 或放在单线程事件循环里。投递器 [`Notifier`] 是 `Send + Sync`，
//! 可以跨线程共享。
//!
//! 这样设计的理由：通知的产生点（service 主循环、MCP 宿主、GUI 事件）各自是
//! 单线程的，不需要内部锁；需要跨线程时由调用方加锁，语义更清楚。

use crate::delivery::{Delivery, Notifier, Spool};
use crate::model::Notice;
use crate::queue::NoticeQueue;
use std::path::PathBuf;

/// 调度器配置。
#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    /// 队列容量（超出丢最旧）。
    pub capacity: usize,
    /// 落盘目录。None = 不落盘（纯内存，测试用）。
    pub spool_dir: Option<PathBuf>,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            capacity: 256,
            spool_dir: default_spool_dir(),
        }
    }
}

/// 默认落盘目录：`%LOCALAPPDATA%\FindX\notify`。
///
/// 用 `LOCALAPPDATA` 而不是 `APPDATA`：通知是机器本地状态，不跟随漫游配置。
pub fn default_spool_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("FindX").join("notify"))
}

/// service 侧落盘目录：`%ProgramData%\FindX\notify`。
///
/// ## 为什么 service 用 ProgramData 而不是 LOCALAPPDATA
///
/// service 以 `LocalSystem` 运行在 Session 0。它的 `%LOCALAPPDATA%` 指向
/// `C:\Windows\System32\config\systemprofile\AppData\Local`——那是系统账户的
/// 私有目录，交互用户既读不到也想不到去那里找。
///
/// 所以 service 写 `%ProgramData%`（机器级、所有用户可读），GUI 启动时
/// 从这里补发。**这两个目录必须由同一个函数族管理**，否则就会出现
/// 「service 写了通知、用户永远看不到」的静默失败。
pub fn service_spool_dir() -> Option<PathBuf> {
    std::env::var_os("ProgramData")
        .map(|p| PathBuf::from(p).join("FindX").join("notify"))
}

/// GUI 补发时应读取的全部目录：自己的 + service 的。
///
/// 顺序：先自己的（本地、更新），再 service 的（可能是上次开机攒下的）。
pub fn resend_source_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(p) = default_spool_dir() {
        dirs.push(p);
    }
    if let Some(p) = service_spool_dir() {
        // 极端情况下两个路径可能相同（ProgramData 与 LOCALAPPDATA 被重定向到同处）。
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// 通知调度器。
pub struct Dispatcher {
    queue: NoticeQueue,
    notifier: Box<dyn Notifier>,
    spool: Option<Spool>,
    /// 已投递但未确认的记录，用于统计与调试。
    delivered: u64,
    deferred: u64,
    dropped: u64,
}

impl Dispatcher {
    /// 用默认（空）投递器构造：所有通知走落盘补发。
    pub fn new(config: DispatcherConfig) -> Self {
        Self::with_notifier(config, Box::new(NullNotifier))
    }

    /// 用指定投递器构造。
    pub fn with_notifier(config: DispatcherConfig, notifier: Box<dyn Notifier>) -> Self {
        let spool = config.spool_dir.as_deref().map(Spool::new);
        Self {
            queue: NoticeQueue::new(config.capacity),
            notifier,
            spool,
            delivered: 0,
            deferred: 0,
            dropped: 0,
        }
    }

    /// 换一个投递器（例如 GUI 启动后从「仅落盘」切成「托盘气泡」）。
    pub fn set_notifier(&mut self, notifier: Box<dyn Notifier>) {
        self.notifier = notifier;
    }

    /// 入队一条通知（不立即投递）。可合并的会被折叠。
    pub fn notify(&mut self, notice: Notice) -> &Notice {
        self.queue.push(notice)
    }

    /// 投递队列里所有待发通知。
    ///
    /// 逐条尝试；失败的落盘等下次 [`Self::resend_pending`]。
    /// 返回本次的投递结果明细（顺序与入队一致）。
    pub fn flush(&mut self) -> Vec<Delivery> {
        let batch = self.queue.drain();
        let mut results = Vec::with_capacity(batch.len());
        for notice in batch {
            let result = self.deliver_one(&notice);
            match &result {
                Delivery::Shown => self.delivered += 1,
                Delivery::Deferred { .. } => self.deferred += 1,
                Delivery::Dropped { .. } => self.dropped += 1,
            }
            results.push(result);
        }
        results
    }

    /// 补发上次落盘的通知。投递成功的从盘上移除。
    ///
    /// 返回 (成功数, 仍失败数)。
    pub fn resend_pending(&mut self) -> (usize, usize) {
        self.resend_from_dirs(&resend_source_dirs())
    }

    /// 从指定目录列表补发（GUI 用这个把 service 的通知也捞出来）。
    ///
    /// ## 为什么要显式传目录
    ///
    /// service 与 GUI 的 spool 在不同位置（见 [`service_spool_dir`] 的说明）。
    /// GUI 启动时必须同时读两处，否则 service 在 Session 0 攒下的通知
    /// 永远到不了用户眼前。
    ///
    /// 每个目录独立处理：某目录不可读（权限/不存在）不影响其它目录。
    pub fn resend_from_dirs(&mut self, dirs: &[PathBuf]) -> (usize, usize) {
        let mut ok = 0usize;
        let mut still = 0usize;
        for dir in dirs {
            let spool = Spool::new(dir);
            let pending = spool.load();
            if pending.is_empty() {
                continue;
            }
            let mut still_pending: Vec<Notice> = Vec::new();
            for notice in &pending {
                match self.deliver_one(notice) {
                    Delivery::Shown => ok += 1,
                    // 补发时若再次失败，保留在盘上，别丢。
                    Delivery::Deferred { .. } | Delivery::Dropped { .. } => {
                        still_pending.push(notice.clone())
                    }
                }
            }
            still += still_pending.len();
            // 落盘失败也不能让调用方崩；这里只忽略错误。
            let _ = spool.retain(&still_pending);
        }
        (ok, still)
    }

    /// 单条投递，含降级。
    fn deliver_one(&self, notice: &Notice) -> Delivery {
        if self.notifier.available() {
            match self.notifier.show(notice) {
                Ok(()) => return Delivery::Shown,
                Err(reason) => {
                    // 展示失败 → 尝试落盘。
                    if let Some(spool) = self.spool.as_ref() {
                        return match spool.append(notice) {
                            Ok(()) => Delivery::Deferred {
                                path: spool.path().to_path_buf(),
                            },
                            Err(e) => Delivery::Dropped {
                                reason: format!("展示失败({reason})且落盘失败({e})"),
                            },
                        };
                    }
                    return Delivery::Dropped { reason };
                }
            }
        }
        // 无可用通道 → 直接落盘。
        if let Some(spool) = self.spool.as_ref() {
            match spool.append(notice) {
                Ok(()) => Delivery::Deferred {
                    path: spool.path().to_path_buf(),
                },
                Err(e) => Delivery::Dropped {
                    reason: format!("无可用通知通道且落盘失败: {e}"),
                },
            }
        } else {
            Delivery::Dropped {
                reason: "无可用通知通道且未配置落盘".into(),
            }
        }
    }

    /// 当前待投递条数（未 flush 的）。
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// 队列快照（GUI 渲染未读列表用）。
    pub fn snapshot(&self) -> Vec<Notice> {
        self.queue.snapshot()
    }

    /// 统计：(已展示, 已落盘, 已丢弃)。
    pub fn stats(&self) -> (u64, u64, u64) {
        (self.delivered, self.deferred, self.dropped)
    }
}

/// 空投递器：什么都不做，`show` 返回失败。
///
/// 用于「还没有可用通道」的场景（service 在 Session 0 启动时），
/// 让所有通知走落盘补发路径。
pub struct NullNotifier;

impl Notifier for NullNotifier {
    fn show(&self, _notice: &Notice) -> Result<(), String> {
        Err("当前进程无通知通道".into())
    }

    fn available(&self) -> bool {
        false
    }
}

/// 内存投递器：记录所有通知，供测试与 GUI 内提示使用。
#[derive(Default)]
pub struct MemoryNotifier {
    shown: std::sync::Mutex<Vec<Notice>>,
    fail: bool,
}

impl MemoryNotifier {
    /// 新建一个记录型投递器（展示成功）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造一个「总是失败」的投递器，用于验证落盘降级。
    pub fn failing() -> Self {
        Self {
            shown: std::sync::Mutex::new(Vec::new()),
            fail: true,
        }
    }

    /// 已展示的通知（按展示顺序）。
    pub fn shown(&self) -> Vec<Notice> {
        self.shown.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl Notifier for MemoryNotifier {
    fn show(&self, notice: &Notice) -> Result<(), String> {
        if self.fail {
            return Err("模拟展示失败".into());
        }
        if let Ok(mut v) = self.shown.lock() {
            v.push(notice.clone());
        }
        Ok(())
    }

    fn available(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NoticeKind;

    fn mem_dispatcher(fail: bool) -> (Dispatcher, std::sync::Arc<MemoryNotifier>) {
        let notifier = if fail {
            std::sync::Arc::new(MemoryNotifier::failing())
        } else {
            std::sync::Arc::new(MemoryNotifier::new())
        };
        // 用 Arc 包一层再克隆引用不方便，这里用转发器。
        struct Fwd(std::sync::Arc<MemoryNotifier>);
        impl Notifier for Fwd {
            fn show(&self, n: &Notice) -> Result<(), String> {
                self.0.show(n)
            }
            fn available(&self) -> bool {
                self.0.available()
            }
        }
        let d = Dispatcher::with_notifier(
            DispatcherConfig {
                capacity: 16,
                spool_dir: None,
            },
            Box::new(Fwd(notifier.clone())),
        );
        (d, notifier)
    }

    #[test]
    fn flush_delivers_queued_notices_in_order() {
        let (mut d, sink) = mem_dispatcher(false);
        d.notify(Notice::new(NoticeKind::IndexBuildComplete, "一", "a"));
        d.notify(Notice::new(NoticeKind::IndexUpdated, "二", "b"));
        assert_eq!(d.pending(), 2);
        let results = d.flush();
        assert_eq!(results, vec![Delivery::Shown, Delivery::Shown]);
        assert_eq!(d.pending(), 0);
        assert_eq!(sink.shown().len(), 2);
        assert_eq!(sink.shown()[0].title, "一");
    }

    #[test]
    fn mergeable_notices_are_folded_before_delivery() {
        let (mut d, sink) = mem_dispatcher(false);
        for i in 0..5 {
            d.notify(
                Notice::new(NoticeKind::OperationComplete, "整理", format!("{i} 个文件"))
                    .with_dedupe_key("organize"),
            );
        }
        assert_eq!(d.pending(), 1, "5 条同键应折叠为 1 条");
        d.flush();
        let shown = sink.shown();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].repeat_count, 5);
    }

    #[test]
    fn failed_delivery_without_spool_is_dropped_not_panicked() {
        let (mut d, _) = mem_dispatcher(true);
        d.notify(Notice::new(NoticeKind::Other, "x", "y"));
        let r = d.flush();
        assert!(matches!(r[0], Delivery::Dropped { .. }));
        assert_eq!(d.stats().2, 1);
    }

    #[test]
    fn null_notifier_always_defers_to_spool() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-notify-disp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut d = Dispatcher::new(DispatcherConfig {
            capacity: 8,
            spool_dir: Some(dir.clone()),
        });
        d.notify(Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "C:"));
        let r = d.flush();
        assert!(matches!(r[0], Delivery::Deferred { .. }), "无通道应落盘");
        assert_eq!(d.stats().1, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resend_pending_delivers_spooled_then_clears() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-notify-resend-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        // 先落盘两条。
        {
            let mut d = Dispatcher::new(DispatcherConfig {
                capacity: 8,
                spool_dir: Some(dir.clone()),
            });
            d.notify(Notice::new(NoticeKind::Other, "a", "1"));
            d.notify(Notice::new(NoticeKind::Other, "b", "2"));
            d.flush();
        }
        // 换一个能投递的 dispatcher 补发。
        let (mut d2, sink) = mem_dispatcher(false);
        // 用显式目录补发：不依赖真实 %LOCALAPPDATA%/%ProgramData%，
        // 否则测试会读到机器上别的通知而偶发失败。
        let (ok, left) = d2.resend_from_dirs(&[dir.clone()]);
        assert_eq!((ok, left), (2, 0));
        assert_eq!(sink.shown().len(), 2);
        assert!(!dir.join("pending.jsonl").exists(), "补发成功后应清空");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resend_from_dirs_collects_both_local_and_service_spools() {
        // 这条测试守着「service 写了通知但用户看不到」这个真实缺陷。
        let base = std::env::temp_dir().join(format!(
            "findx2-notify-multi-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let local = base.join("local");
        let service = base.join("service");

        // 本地 spool 一条。
        {
            let mut d = Dispatcher::new(DispatcherConfig {
                capacity: 8,
                spool_dir: Some(local.clone()),
            });
            d.notify(Notice::new(NoticeKind::Other, "local", "1"));
            d.flush();
        }
        // service spool 两条（模拟 Session 0 攒下的）。
        {
            let mut d = Dispatcher::new(DispatcherConfig {
                capacity: 8,
                spool_dir: Some(service.clone()),
            });
            d.notify(Notice::new(NoticeKind::IndexBuildComplete, "svc-a", "1"));
            d.notify(Notice::new(NoticeKind::IndexBuildComplete, "svc-b", "2"));
            d.flush();
        }

        let (mut d3, sink) = mem_dispatcher(false);
        let (ok, left) = d3.resend_from_dirs(&[local.clone(), service.clone()]);
        assert_eq!((ok, left), (3, 0), "两个目录的通知都应补发");
        assert_eq!(sink.shown().len(), 3);
        // 两处都应清空。
        assert!(!local.join("pending.jsonl").exists());
        assert!(!service.join("pending.jsonl").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resend_from_dirs_tolerates_missing_directory() {
        // 目录不存在（service 从未跑过）不能报错，也不能影响其它目录。
        let base = std::env::temp_dir().join(format!(
            "findx2-notify-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let existing = base.join("existing");
        {
            let mut d = Dispatcher::new(DispatcherConfig {
                capacity: 8,
                spool_dir: Some(existing.clone()),
            });
            d.notify(Notice::new(NoticeKind::Other, "x", "1"));
            d.flush();
        }
        let (mut d2, sink) = mem_dispatcher(false);
        let (ok, left) = d2.resend_from_dirs(&[base.join("does-not-exist"), existing.clone()]);
        assert_eq!((ok, left), (1, 0));
        assert_eq!(sink.shown().len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn service_and_local_spool_paths_are_distinct() {
        // 两者混同会导致 service 通知写进用户目录（或反之），
        // 在 Session 0 下表现为「写成功但用户看不到」。
        let local = default_spool_dir();
        let service = service_spool_dir();
        if let (Some(l), Some(s)) = (local, service) {
            assert_ne!(l, s, "GUI 与 service 的 spool 目录必须不同");
        }
    }
}
