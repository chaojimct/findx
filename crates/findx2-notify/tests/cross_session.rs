//! 跨会话通知链路集成测试。
//!
//! 验证真实场景：service（Session 0）写投递箱 → 用户会话 GUI 读出并补发。
//!
//! 这里不碰真实的 `C:\ProgramData`（测试不该污染生产投递箱），
//! 而是用临时目录模拟同一个投递箱路径，验证：
//! 1. service 侧用 `NullNotifier` 时通知一定落盘（不丢）；
//! 2. GUI 侧用可用通道时 `resend_pending` 全部补发并清空投递箱；
//! 3. 补发失败时通知**留在盘上**（下次还能补），不会丢。

use findx2_notify::{
    Delivery, Dispatcher, DispatcherConfig, MemoryNotifier, Notice, NoticeKind, Notifier, Spool,
};

fn tmp_spool(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "findx2-crosssession-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&p).expect("create tmp spool");
    p
}

/// 转发器：让测试能同时持有 Dispatcher 与观察 MemoryNotifier。
struct Fwd(std::sync::Arc<MemoryNotifier>);
impl Notifier for Fwd {
    fn show(&self, n: &Notice) -> Result<(), String> {
        self.0.show(n)
    }
    fn available(&self) -> bool {
        self.0.available()
    }
}

#[test]
fn service_session0_spools_then_user_session_gui_resends() {
    let dir = tmp_spool("happy");

    // ── 阶段 1：service 侧（Session 0，无桌面通道）─────────────────
    {
        let mut svc = Dispatcher::new(DispatcherConfig {
            capacity: 16,
            spool_dir: Some(dir.clone()),
        });
        svc.notify(Notice::new(
            NoticeKind::IndexBuildComplete,
            "FindX 索引建库完成",
            "C: 已建立索引，共 1,204,331 个条目",
        ));
        let results = svc.flush();
        assert!(
            matches!(results[0], Delivery::Deferred { .. }),
            "Session 0 无通道时必须落盘，实际: {:?}",
            results[0]
        );
    }
    assert!(
        dir.join("pending.jsonl").exists(),
        "投递箱文件应存在，供用户会话补发"
    );

    // ── 阶段 2：用户会话 GUI 启动，补发 ────────────────────────────
    let sink = std::sync::Arc::new(MemoryNotifier::new());
    let mut gui = Dispatcher::with_notifier(
        DispatcherConfig {
            capacity: 16,
            spool_dir: Some(dir.clone()),
        },
        Box::new(Fwd(sink.clone())),
    );
    let (delivered, left) = gui.resend_from_dirs(&[dir.clone()]);
    assert_eq!(delivered, 1, "应补发 1 条");
    assert_eq!(left, 0, "不应有剩余");

    let shown = sink.shown();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].kind, NoticeKind::IndexBuildComplete);
    assert!(shown[0].body.contains("1,204,331"), "正文应保留统计数字");
    assert!(
        !dir.join("pending.jsonl").exists(),
        "补发成功后投递箱应清空"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resend_failure_keeps_notice_on_disk_for_next_time() {
    let dir = tmp_spool("keep");

    // 先落盘一条。
    {
        let mut svc = Dispatcher::new(DispatcherConfig {
            capacity: 8,
            spool_dir: Some(dir.clone()),
        });
        svc.notify(Notice::new(NoticeKind::OperationFailed, "整理失败", "权限不足"));
        svc.flush();
    }

    // GUI 侧通道**不可用**：补发应全部失败且通知留在盘上。
    let mut gui = Dispatcher::new(DispatcherConfig {
        capacity: 8,
        spool_dir: Some(dir.clone()),
    });
    let (delivered, left) = gui.resend_from_dirs(&[dir.clone()]);
    assert_eq!(delivered, 0, "无通道时不应报告成功");
    assert_eq!(left, 1, "通知必须留在盘上");
    assert!(
        dir.join("pending.jsonl").exists(),
        "投递箱不能被清空（否则通知永久丢失）"
    );

    // 再换一个可用通道，应该能补发成功。
    let sink = std::sync::Arc::new(MemoryNotifier::new());
    let mut gui2 = Dispatcher::with_notifier(
        DispatcherConfig {
            capacity: 8,
            spool_dir: Some(dir.clone()),
        },
        Box::new(Fwd(sink.clone())),
    );
    let (delivered2, left2) = gui2.resend_from_dirs(&[dir.clone()]);
    assert_eq!((delivered2, left2), (1, 0));
    assert_eq!(sink.shown().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_notice_survives_multiple_service_restarts() {
    let dir = tmp_spool("restart");

    // 模拟 service 反复重启、每次都产生一条建库通知（同 dedupe_key）。
    for i in 0..3 {
        let mut svc = Dispatcher::new(DispatcherConfig {
            capacity: 16,
            spool_dir: Some(dir.clone()),
        });
        svc.notify(
            Notice::new(
                NoticeKind::IndexBuildComplete,
                "建库完成",
                format!("第 {i} 次"),
            )
            .with_dedupe_key("index-build:C:"),
        );
        svc.flush();
    }

    // 注意：每次重启都是新的 Dispatcher，跨进程无法共享内存队列，
    // 所以盘上会有 3 条。这**符合预期**——合并窗口是进程内的；
    // 跨进程去重交给 GUI 补发时按 dedupe_key 折叠（见下）。
    let spooled = Spool::new(&dir).load();
    assert_eq!(spooled.len(), 3, "跨进程的重复通知会各自落盘");

    // GUI 侧按 dedupe_key 折叠后再投递，用户只看到一条「×3」。
    let sink = std::sync::Arc::new(MemoryNotifier::new());
    let mut gui = Dispatcher::with_notifier(
        DispatcherConfig {
            capacity: 16,
            spool_dir: Some(dir.clone()),
        },
        Box::new(Fwd(sink.clone())),
    );
    // 手工把盘上的按 key 折叠进队列（模拟 GUI 的合并逻辑）。
    for n in spooled {
        gui.notify(n);
    }
    assert_eq!(gui.pending(), 1, "GUI 队列应按 dedupe_key 折叠为一条");
    gui.flush();
    let shown = sink.shown();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].repeat_count, 3);

    let _ = std::fs::remove_dir_all(&dir);
}
