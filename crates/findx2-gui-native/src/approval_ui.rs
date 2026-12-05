//! 审批队列的界面状态（与 GPUI 渲染解耦）。
//!
//! ## 为什么先做状态层
//!
//! GPUI 渲染代码几乎无法单测（要窗口、要事件循环）。而审批队列最容易出错的
//! 是**状态机**：刷新时机、选中项、批量批准、过期处理、决定后的列表更新。
//!
//! 把状态抽成纯结构后：
//! - 状态机逻辑可以完整单测；
//! - 渲染层只负责「把状态画出来 + 把点击翻译成状态操作」；
//! - 将来换渲染框架不影响业务逻辑。

use findx2_actions::approval::{ApprovalQueue, ApprovalRequest, Decision};

/// 队列界面状态。
pub struct ApprovalUi {
    queue: ApprovalQueue,
    /// 当前待批列表（已过滤过期，最新在前）。
    items: Vec<ApprovalRequest>,
    /// 选中项 id（用于详情面板）。
    selected: Option<String>,
    /// 上次刷新时间（毫秒），用于节流。
    last_refresh_ms: u64,
    /// 是否显示已过期项（用户可切换「历史」）。
    show_expired: bool,
    /// 已过期项（从 pending 目录读，供历史视图）。
    expired: Vec<ApprovalRequest>,
}

impl ApprovalUi {
    /// 在给定队列上构造。
    pub fn new(queue: ApprovalQueue) -> Self {
        Self {
            queue,
            items: Vec::new(),
            selected: None,
            last_refresh_ms: 0,
            show_expired: false,
            expired: Vec::new(),
        }
    }

    /// 默认位置（`%LOCALAPPDATA%\FindX\approvals`）。
    pub fn default_location() -> Option<Self> {
        ApprovalQueue::default_location().map(Self::new)
    }

    /// 刷新列表。
    ///
    /// `min_interval_ms` 用于节流：GUI 每帧调用会很浪费（每帧读一次磁盘）。
    /// 传 0 表示强制刷新（用户点「刷新」按钮）。
    pub fn refresh(&mut self, now_ms: u64, min_interval_ms: u64) {
        if min_interval_ms > 0 && now_ms.saturating_sub(self.last_refresh_ms) < min_interval_ms {
            return;
        }
        self.last_refresh_ms = now_ms;
        self.items = self.queue.list_active(now_ms);
        if self.show_expired {
            self.expired = self
                .queue
                .list_pending()
                .into_iter()
                .filter(|r| r.expires_at_ms <= now_ms)
                .collect();
        }
        // 选中项如果已不在列表里（被处理掉了），清空选择。
        if let Some(sel) = self.selected.as_deref() {
            if !self.items.iter().any(|r| r.id == sel)
                && !self.expired.iter().any(|r| r.id == sel)
            {
                self.selected = None;
            }
        }
    }

    /// 待批条目。
    pub fn items(&self) -> &[ApprovalRequest] {
        &self.items
    }

    /// 已过期条目（仅 `show_expired` 时填充）。
    pub fn expired(&self) -> &[ApprovalRequest] {
        &self.expired
    }

    /// 待批数量（用于托盘红点/侧栏徽标）。
    pub fn pending_count(&self) -> usize {
        self.items.len()
    }

    /// 是否有待批（决定托盘是否亮红点）。
    pub fn has_pending(&self) -> bool {
        !self.items.is_empty()
    }

    /// 选中项。
    pub fn selected(&self) -> Option<&ApprovalRequest> {
        let id = self.selected.as_deref()?;
        self.items
            .iter()
            .chain(self.expired.iter())
            .find(|r| r.id == id)
    }

    /// 选中某条（点列表行）。
    pub fn select(&mut self, id: &str) {
        self.selected = Some(id.to_string());
    }

    /// 清除选择。
    pub fn clear_selection(&mut self) {
        self.selected = None;
    }

    /// 批准选中项。
    pub fn approve_selected(&mut self, note: Option<String>) -> Option<String> {
        let id = self.selected.clone()?;
        self.decide(&id, Decision::Approved, note);
        Some(id)
    }

    /// 拒绝选中项。
    pub fn deny_selected(&mut self, note: Option<String>) -> Option<String> {
        let id = self.selected.clone()?;
        self.decide(&id, Decision::Denied, note);
        Some(id)
    }

    /// 对指定条目做决定。成功后从列表移除。
    pub fn decide(&mut self, id: &str, decision: Decision, note: Option<String>) -> bool {
        if self.queue.decide(id, decision, note).is_err() {
            return false;
        }
        self.items.retain(|r| r.id != id);
        if self.selected.as_deref() == Some(id) {
            // 自动选中下一条，方便连续处理。
            self.selected = self.items.first().map(|r| r.id.clone());
        }
        true
    }

    /// 批准全部（用户信任这一批 AI 操作）。
    ///
    /// 返回批准数量。**不**批准已过期项——过期意味着用户没在窗口期看，
    /// 按安全默认应视为拒绝。
    pub fn approve_all(&mut self) -> usize {
        let ids: Vec<String> = self.items.iter().map(|r| r.id.clone()).collect();
        let mut n = 0;
        for id in ids {
            if self.decide(&id, Decision::Approved, None) {
                n += 1;
            }
        }
        self.selected = None;
        n
    }

    /// 拒绝全部。
    pub fn deny_all(&mut self) -> usize {
        let ids: Vec<String> = self.items.iter().map(|r| r.id.clone()).collect();
        let mut n = 0;
        for id in ids {
            if self.decide(&id, Decision::Denied, None) {
                n += 1;
            }
        }
        self.selected = None;
        n
    }

    /// 切换「显示历史」。
    pub fn toggle_expired(&mut self) {
        self.show_expired = !self.show_expired;
    }

    /// 是否显示历史。
    pub fn showing_expired(&self) -> bool {
        self.show_expired
    }

    /// 归档已过期项（用户点「清理历史」）。
    pub fn archive_expired(&mut self, now_ms: u64) -> usize {
        let n = self.queue.expire_stale(now_ms);
        self.expired.clear();
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use findx2_actions::approval::{new_request_id, now_ms};

    fn tmp_ui(tag: &str) -> ApprovalUi {
        let p = std::env::temp_dir().join(format!(
            "findx2-approval-ui-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&p).expect("mkdir");
        ApprovalUi::new(ApprovalQueue::new(p))
    }

    fn submit(ui: &ApprovalUi, summary: &str, ttl_ms: u64) -> String {
        let now = now_ms();
        let req = ApprovalRequest {
            id: new_request_id(),
            created_at_ms: now,
            expires_at_ms: now + ttl_ms,
            kind: "organize".into(),
            summary: summary.into(),
            affected_count: 3,
            plan: serde_json::json!([]),
            client: "test".into(),
            undo_available: true,
        };
        ui.queue.submit(&req).expect("submit");
        req.id
    }

    fn cleanup(ui: &ApprovalUi) {
        let _ = std::fs::remove_dir_all(ui.queue.root());
    }

    #[test]
    fn refresh_populates_items_newest_first() {
        let mut ui = tmp_ui("refresh");
        submit(&ui, "第一批", 60_000);
        std::thread::sleep(std::time::Duration::from_millis(2));
        submit(&ui, "第二批", 60_000);
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.pending_count(), 2);
        assert_eq!(ui.items()[0].summary, "第二批", "最新的在前");
        cleanup(&ui);
    }

    #[test]
    fn refresh_is_throttled_so_gui_can_call_it_every_frame() {
        let mut ui = tmp_ui("throttle");
        submit(&ui, "x", 60_000);
        let now = now_ms();
        ui.refresh(now, 500);
        assert_eq!(ui.pending_count(), 1);
        // 同一时刻再次刷新（未超间隔）应被跳过——这里靠「新提交但不刷新」验证。
        submit(&ui, "y", 60_000);
        ui.refresh(now + 100, 500);
        assert_eq!(ui.pending_count(), 1, "节流窗口内不应刷新");
        ui.refresh(now + 600, 500);
        assert_eq!(ui.pending_count(), 2, "超过间隔应刷新");
        cleanup(&ui);
    }

    #[test]
    fn approve_removes_item_and_selects_next() {
        let mut ui = tmp_ui("approve");
        let a = submit(&ui, "A", 60_000);
        std::thread::sleep(std::time::Duration::from_millis(2));
        submit(&ui, "B", 60_000);
        ui.refresh(now_ms(), 0);
        ui.select(&a);
        assert!(ui.approve_selected(None).is_some());
        assert_eq!(ui.pending_count(), 1, "批准的应移出列表");
        // 自动选中下一条，方便连续处理。
        assert!(ui.selected().is_some(), "应自动选中下一条");
        cleanup(&ui);
    }

    #[test]
    fn deny_removes_item_too() {
        let mut ui = tmp_ui("deny");
        let a = submit(&ui, "A", 60_000);
        ui.refresh(now_ms(), 0);
        ui.select(&a);
        assert!(ui.deny_selected(None).is_some());
        assert_eq!(ui.pending_count(), 0);
        assert!(ui.selected().is_none());
        cleanup(&ui);
    }

    #[test]
    fn approve_all_handles_whole_batch() {
        let mut ui = tmp_ui("all");
        for i in 0..4 {
            submit(&ui, &format!("批 {i}"), 60_000);
        }
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.approve_all(), 4);
        assert_eq!(ui.pending_count(), 0);
        assert!(!ui.has_pending());
        cleanup(&ui);
    }

    #[test]
    fn expired_items_are_not_in_active_list_but_visible_in_history() {
        let mut ui = tmp_ui("expired");
        submit(&ui, "过期项", 0);
        submit(&ui, "活跃项", 60_000);
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.pending_count(), 1, "过期的不能出现在待批");
        assert_eq!(ui.items()[0].summary, "活跃项");

        ui.toggle_expired();
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.expired().len(), 1, "历史视图应能看到过期项");
        assert_eq!(ui.expired()[0].summary, "过期项");
        cleanup(&ui);
    }

    #[test]
    fn approve_all_never_approves_expired_items() {
        // 安全：用户点「全部批准」不能把已过期的也批了——
        // 过期意味着用户没在窗口期看，应当视为拒绝。
        let mut ui = tmp_ui("all-not-expired");
        submit(&ui, "过期", 0);
        submit(&ui, "活跃", 60_000);
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.approve_all(), 1, "只应批准活跃的那一条");
        cleanup(&ui);
    }

    #[test]
    fn selection_is_cleared_when_item_disappears() {
        let mut ui = tmp_ui("sel-clear");
        let a = submit(&ui, "A", 60_000);
        ui.refresh(now_ms(), 0);
        ui.select(&a);
        assert!(ui.selected().is_some());
        // 外部把它处理掉了（比如另一个窗口/进程）。
        ui.queue.decide(&a, Decision::Denied, None).expect("decide");
        ui.refresh(now_ms(), 0);
        assert!(ui.selected().is_none(), "选中项消失后应清空选择");
        cleanup(&ui);
    }

    #[test]
    fn has_pending_drives_tray_badge() {
        let mut ui = tmp_ui("badge");
        ui.refresh(now_ms(), 0);
        assert!(!ui.has_pending(), "空队列不该亮红点");
        submit(&ui, "x", 60_000);
        ui.refresh(now_ms(), 0);
        assert!(ui.has_pending(), "有待批应亮红点");
        cleanup(&ui);
    }

    #[test]
    fn archive_expired_clears_history_view() {
        let mut ui = tmp_ui("archive");
        submit(&ui, "旧", 0);
        ui.toggle_expired();
        ui.refresh(now_ms(), 0);
        assert_eq!(ui.expired().len(), 1);
        assert_eq!(ui.archive_expired(now_ms()), 1);
        assert!(ui.expired().is_empty());
        cleanup(&ui);
    }
}
