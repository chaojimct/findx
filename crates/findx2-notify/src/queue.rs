//! 去重与合并队列。
//!
//! 为什么需要：索引建库、批量整理这类操作会短时间产生大量同类事件。
//! 如果一条一条弹，用户会被淹没（500 个文件 = 500 条气泡），且没有意义。
//!
//! 规则：
//! - 只有 `mergeable == true` **且** `dedupe_key` 非空的通知参与合并；
//! - 同键新通知**折叠**进已有条目：`repeat_count += 1`，正文/标题更新为最新，
//!   但**保留最早的 `id` 与 `created_at_ms`**（用户看到的是「这件事从什么时候开始」）；
//! - `mergeable == false` 的通知一律独立入队（审批请求必须如此）。
//!
//! 队列本身不负责投递，只负责「攒」。投递策略在 [`crate::dispatch`]。
//! 这样测试可以不碰任何 Windows API 就验证合并语义。

use crate::model::Notice;
use std::collections::VecDeque;

/// 合并窗口：同键通知在这么多毫秒内折叠成一条。
///
/// 取值权衡：太短则一次建库仍会拆成多条；太长则「上午整理完成」和
/// 「下午整理完成」被错误合并成一条。30s 覆盖单次批量操作，又不至于跨用户操作。
pub const MERGE_WINDOW_MS: u64 = 30_000;

/// 有界通知队列。超出容量时丢弃**最旧**的（通知不是日志，旧的先没价值）。
pub struct NoticeQueue {
    items: VecDeque<Notice>,
    capacity: usize,
}

impl NoticeQueue {
    /// 创建容量为 `capacity` 的队列（至少 1）。
    pub fn new(capacity: usize) -> Self {
        Self {
            items: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// 当前条数。
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 入队。可合并时折叠进已有条目并返回该条目；否则追加。
    ///
    /// 返回被**更新后**的那条通知（折叠时是队列里的老条目，新建时是新条目）。
    pub fn push(&mut self, notice: Notice) -> &Notice {
        if notice.mergeable {
            if let Some(key) = notice.dedupe_key.as_deref() {
                if let Some(pos) = self.merge_target(key, notice.created_at_ms) {
                    let slot = &mut self.items[pos];
                    slot.repeat_count = slot.repeat_count.saturating_add(1);
                    // 正文/标题用最新的（用户关心「现在什么状态」），
                    // id 与 created_at 保留最早（用户关心「什么时候开始的」）。
                    slot.title = notice.title;
                    slot.body = notice.body;
                    slot.severity = notice.severity;
                    slot.action = notice.action;
                    slot.payload = notice.payload;
                    return &self.items[pos];
                }
            }
        }
        self.items.push_back(notice);
        while self.items.len() > self.capacity {
            self.items.pop_front();
        }
        self.items.back().expect("just pushed")
    }

    /// 找到可折叠目标：同 dedupe_key 且在合并窗口内。
    fn merge_target(&self, key: &str, now_ms: u64) -> Option<usize> {
        self.items.iter().rposition(|n| {
            n.mergeable
                && n.dedupe_key.as_deref() == Some(key)
                && now_ms.saturating_sub(n.created_at_ms) <= MERGE_WINDOW_MS
        })
    }

    /// 取出全部待投递通知（投递成功后调用方应 `ack` 或整体丢弃）。
    pub fn drain(&mut self) -> Vec<Notice> {
        self.items.drain(..).collect()
    }

    /// 只读快照，用于 GUI 渲染「未读通知列表」。
    pub fn snapshot(&self) -> Vec<Notice> {
        self.items.iter().cloned().collect()
    }

    /// 按 id 移除（GUI 用户点掉一条）。
    pub fn remove(&mut self, id: &str) -> bool {
        if let Some(pos) = self.items.iter().position(|n| n.id == id) {
            self.items.remove(pos);
            true
        } else {
            false
        }
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NoticeKind, Severity};

    fn n(key: &str, body: &str, at_ms: u64) -> Notice {
        let mut x = Notice::new(NoticeKind::OperationComplete, "整理完成", body)
            .with_dedupe_key(key);
        x.created_at_ms = at_ms;
        x
    }

    #[test]
    fn same_key_within_window_merges_into_one_entry() {
        let mut q = NoticeQueue::new(16);
        q.push(n("organize", "整理了 1 个文件", 1_000));
        q.push(n("organize", "整理了 2 个文件", 1_500));
        let merged = q.push(n("organize", "整理了 3 个文件", 2_000));
        let merged_count = merged.repeat_count;
        let merged_body = merged.body.clone();
        let merged_at = merged.created_at_ms;
        assert_eq!(q.len(), 1, "同键应折叠成一条");
        assert_eq!(merged_count, 3);
        assert_eq!(merged_body, "整理了 3 个文件", "正文取最新");
        assert_eq!(merged_at, 1_000, "保留最早时间");
    }

    #[test]
    fn same_key_outside_window_stays_separate() {
        let mut q = NoticeQueue::new(16);
        q.push(n("organize", "上午", 1_000));
        q.push(n("organize", "下午", 1_000 + MERGE_WINDOW_MS + 1));
        assert_eq!(q.len(), 2, "超窗口不应合并");
    }

    #[test]
    fn different_keys_never_merge() {
        let mut q = NoticeQueue::new(16);
        q.push(n("volume:C", "C 盘", 1_000));
        q.push(n("volume:D", "D 盘", 1_000));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn non_mergeable_notices_are_never_folded() {
        let mut q = NoticeQueue::new(16);
        let mut a = Notice::new(NoticeKind::ApprovalPending, "待审批 A", "计划 A");
        a.dedupe_key = Some("approval".into());
        a.created_at_ms = 1_000;
        let mut b = Notice::new(NoticeKind::ApprovalPending, "待审批 B", "计划 B");
        b.dedupe_key = Some("approval".into());
        b.created_at_ms = 1_100;
        q.push(a);
        q.push(b);
        assert_eq!(q.len(), 2, "审批请求即使同键也不能折叠");
    }

    #[test]
    fn capacity_evicts_oldest_first() {
        let mut q = NoticeQueue::new(2);
        q.push(n("a", "1", 1));
        q.push(n("b", "2", 2));
        q.push(n("c", "3", 3));
        assert_eq!(q.len(), 2);
        let bodies: Vec<_> = q.snapshot().into_iter().map(|x| x.body).collect();
        assert_eq!(bodies, vec!["2", "3"], "最旧的被丢弃");
    }

    #[test]
    fn merged_severity_follows_latest() {
        let mut q = NoticeQueue::new(4);
        let mut ok = Notice::new(NoticeKind::OperationComplete, "完成", "a").with_dedupe_key("k");
        ok.created_at_ms = 1;
        let mut bad = Notice::new(NoticeKind::OperationComplete, "完成", "b").with_dedupe_key("k");
        bad.created_at_ms = 2;
        bad.severity = Severity::Error;
        q.push(ok);
        let got = q.push(bad);
        assert_eq!(got.severity, Severity::Error, "级别跟随最新事件");
    }

    #[test]
    fn drain_empties_queue_and_remove_works_by_id() {
        let mut q = NoticeQueue::new(8);
        let a = q.push(n("a", "1", 1)).id.clone();
        q.push(n("b", "2", 2));
        assert!(q.remove(&a));
        assert!(!q.remove("nope"));
        let rest = q.drain();
        assert_eq!(rest.len(), 1);
        assert!(q.is_empty());
    }
}
