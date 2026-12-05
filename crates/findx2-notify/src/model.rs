//! 通知的数据模型。
//!
//! 设计约束（决定了这里每个类型的样子）：
//!
//! 1. **`Notice` 是数据，不是动作。** 它只描述「发生了什么」，不携带「怎么投递」。
//!    投递策略在 [`crate::dispatch`]，这样同一个 `Notice` 可以被 GUI 弹气泡、
//!    被 MCP 宿主写日志、被测试断言，而三者不需要知道彼此存在。
//! 2. **可跨进程序列化。** service（Session 0）产生的事件要能被用户会话的 GUI 消费，
//!    所以全部字段都是 `Serialize`/`Deserialize`，且不依赖任何 Windows 类型。
//! 3. **幂等可合并。** 带 `dedupe_key` 且 `mergeable` 的通知会被折叠成一条并累加
//!    `repeat_count`。索引重建一次只该有一条「建库完成」，不是 500 条。

use serde::{Deserialize, Serialize};

/// 通知类别。决定默认图标与默认路由，也方便消费方按类订阅/静音。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    /// 索引首次建库完成（全量 MFT 扫描结束）。
    IndexBuildComplete,
    /// 索引建库失败。
    IndexBuildFailed,
    /// 增量索引已追平（USN 追到当前）。
    IndexUpdated,
    /// 写操作（plan/apply）执行完成。
    OperationComplete,
    /// 写操作执行失败。
    OperationFailed,
    /// 有待审批的计划（AI 提交、等用户决定）。
    ApprovalPending,
    /// 审批结果已出（通过/拒绝/超时）。
    ApprovalDecided,
    /// 发现新版本。
    UpdateAvailable,
    /// 其他（保留给插件/后续能力）。
    Other,
}

impl NoticeKind {
    /// 默认严重级别。调用方可在构造 `Notice` 时覆盖。
    pub fn default_severity(self) -> Severity {
        match self {
            NoticeKind::IndexBuildComplete | NoticeKind::IndexUpdated => Severity::Success,
            NoticeKind::OperationComplete | NoticeKind::ApprovalDecided => Severity::Success,
            NoticeKind::IndexBuildFailed | NoticeKind::OperationFailed => Severity::Error,
            NoticeKind::ApprovalPending => Severity::Warning,
            NoticeKind::UpdateAvailable => Severity::Info,
            NoticeKind::Other => Severity::Info,
        }
    }

    /// 默认是否可合并。审批请求**绝不合并**——每个计划都是一次独立的用户决策，
    /// 折叠会导致用户只看到最后一个、却以为全部批过了。
    pub fn default_mergeable(self) -> bool {
        !matches!(self, NoticeKind::ApprovalPending)
    }
}

/// 严重级别。映射到托盘气泡图标（`NIIF_*`）与 GUI 内的配色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// 普通信息（无图标）。
    Info,
    /// 成功完成（无图标，正向确认）。
    Success,
    /// 需要注意但不致命（黄色感叹号）。
    Warning,
    /// 失败（红色叉号）。
    Error,
}

impl Severity {
    /// 是否需要在「有未读」时点亮托盘红点。
    pub fn is_attention(self) -> bool {
        matches!(self, Severity::Warning | Severity::Error)
    }
}

/// 通知上的可点击动作。`route` 是**不透明字符串**，由 GUI 解释
/// （例如 `open://approvals`、`open://settings/notifications`）。
///
/// 用字符串而不是枚举，是为了让 `findx2-notify` 不依赖 GUI 的路由表——
/// 新增一个跳转目标不需要改通知 crate。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeAction {
    /// 按钮文字（如「查看」「去处理」）。
    pub label: String,
    /// 不透明路由串，由 GUI 解释（如 `open://approvals`）。
    pub route: String,
}

impl NoticeAction {
    /// 构造一个动作。
    pub fn new(label: impl Into<String>, route: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            route: route.into(),
        }
    }
}

/// 一条通知。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// 稳定 id（`<kind>-<created_at_ms>-<seq>`）。用于去重投递与 GUI 标记已读。
    pub id: String,
    /// 通知类别。
    pub kind: NoticeKind,
    /// 严重级别。
    pub severity: Severity,
    /// 标题，托盘气泡的 `szInfoTitle`（≤63 字符，投递时截断）。
    pub title: String,
    /// 正文，托盘气泡的 `szInfo`（≤255 字符，投递时截断）。
    pub body: String,
    /// 创建时间，Unix 毫秒。
    pub created_at_ms: u64,
    /// 合并键：非空且 `mergeable` 时，同键通知折叠为一条。
    pub dedupe_key: Option<String>,
    /// 是否允许折叠。见 [`NoticeKind::default_mergeable`]。
    pub mergeable: bool,
    /// 已折叠次数（含首次，最小 1）。合并时递增，GUI 显示「×3」。
    #[serde(default = "one")]
    pub repeat_count: u32,
    /// 可点击动作。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<NoticeAction>,
    /// 结构化附加数据（如 plan id、卷名、统计数字）。消费方自解释。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

fn one() -> u32 {
    1
}

impl Notice {
    /// 构造一条通知，自动补 id、时间、默认级别与默认可合并性。
    pub fn new(kind: NoticeKind, title: impl Into<String>, body: impl Into<String>) -> Self {
        let created_at_ms = now_ms();
        let id = format!(
            "{:?}-{}-{}",
            kind,
            created_at_ms,
            next_seq()
        );
        Self {
            id,
            kind,
            severity: kind.default_severity(),
            title: title.into(),
            body: body.into(),
            created_at_ms,
            dedupe_key: None,
            mergeable: kind.default_mergeable(),
            repeat_count: 1,
            action: None,
            payload: None,
        }
    }

    /// 覆盖严重级别。
    pub fn with_severity(mut self, s: Severity) -> Self {
        self.severity = s;
        self
    }

    /// 设置合并键。同键的后续通知会折叠进这一条。
    pub fn with_dedupe_key(mut self, key: impl Into<String>) -> Self {
        self.dedupe_key = Some(key.into());
        self
    }

    /// 附加可点击动作。
    pub fn with_action(mut self, label: impl Into<String>, route: impl Into<String>) -> Self {
        self.action = Some(NoticeAction::new(label, route));
        self
    }

    /// 附加结构化数据。
    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }

    /// 强制不可合并（覆盖 kind 默认）。
    pub fn not_mergeable(mut self) -> Self {
        self.mergeable = false;
        self
    }

    /// 投递到托盘前的标题截断（`szInfoTitle` 为 64 wchar，含结尾 NUL）。
    pub fn title_for_balloon(&self) -> &str {
        truncate_chars(&self.title, 63)
    }

    /// 投递到托盘前的正文截断（`szInfo` 为 256 wchar，含结尾 NUL）。
    pub fn body_for_balloon(&self) -> String {
        let base = truncate_chars(&self.body, 255).to_string();
        if self.repeat_count > 1 {
            // 折叠后的重复次数对用户有意义，用有限长度补在正文尾。
            format!("{base}（共 {} 次）", self.repeat_count)
        } else {
            base
        }
    }
}

/// 按**字符**（不是字节）截断，避免把 UTF-8 多字节字符切坏。
fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 同毫秒内多次构造时的自增后缀，保证 id 唯一。
fn next_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_fills_defaults_from_kind() {
        let n = Notice::new(NoticeKind::IndexBuildFailed, "索引失败", "原因");
        assert_eq!(n.severity, Severity::Error);
        assert!(n.mergeable);
        assert_eq!(n.repeat_count, 1);
        assert!(n.dedupe_key.is_none());
    }

    #[test]
    fn approval_pending_is_never_mergeable_by_default() {
        // 折叠审批请求会让用户以为「只有一个」，实际可能有多个待批。
        let n = Notice::new(NoticeKind::ApprovalPending, "待审批", "AI 想删除 3 个文件");
        assert!(!n.mergeable);
    }

    #[test]
    fn ids_are_unique_within_same_millisecond() {
        let a = Notice::new(NoticeKind::Other, "a", "");
        let b = Notice::new(NoticeKind::Other, "b", "");
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn balloon_title_and_body_are_truncated_by_chars_not_bytes() {
        let long = "汉".repeat(400);
        let n = Notice::new(NoticeKind::Other, long.clone(), long.clone());
        // szInfoTitle 是 64 wchar（含 NUL）→ 最多 63 字符。
        assert_eq!(n.title_for_balloon().chars().count(), 63);
        // 多字节字符不能被切坏。
        assert!(n.title_for_balloon().chars().all(|c| c == '汉'));
        // szInfo 是 256 wchar（含 NUL）→ 最多 255 字符。
        assert_eq!(n.body_for_balloon().chars().count(), 255);
        assert!(n.body_for_balloon().chars().all(|c| c == '汉'));
    }

    #[test]
    fn merged_notice_reports_repeat_count_in_body() {
        let mut n = Notice::new(NoticeKind::OperationComplete, "完成", "整理了 10 个文件");
        n.repeat_count = 3;
        assert!(n.body_for_balloon().contains("共 3 次"));
    }

    #[test]
    fn notice_roundtrips_through_json() {
        let n = Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "C: 共 120 万文件")
            .with_dedupe_key("index-build:C")
            .with_action("查看", "open://index")
            .with_payload(serde_json::json!({"files": 1_200_000u64}));
        let s = serde_json::to_string(&n).expect("serialize");
        let back: Notice = serde_json::from_str(&s).expect("deserialize");
        assert_eq!(n, back);
    }

    #[test]
    fn severity_attention_matches_warning_and_error() {
        assert!(!Severity::Info.is_attention());
        assert!(!Severity::Success.is_attention());
        assert!(Severity::Warning.is_attention());
        assert!(Severity::Error.is_attention());
    }
}
