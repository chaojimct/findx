//! 通知设置：用户想收哪些通知、怎么收。
//!
//! ## 为什么设置要按「类别」而不是「通道」
//!
//! 用户的心智模型是「我不想被索引建库打扰，但 AI 要动我文件必须告诉我」，
//! 不是「我关掉 NIF_INFO」。所以开关按 [`NoticeKind`] 分组，
//! 通道选择（气泡/仅应用内）是独立的第二个维度。
//!
//! ## 三条不可关闭的底线
//!
//! 有些通知**不允许用户关掉**：
//! 1. `ApprovalPending`——AI 要改文件，用户必须知道；
//! 2. `OperationFailed`——失败比成功更需要知道；
//! 3. `IndexBuildFailed`——索引坏了，搜索就是错的。
//!
//! 这不是「不尊重用户选择」，而是安全模型的组成部分：
//! 如果用户能把审批通知关掉，AI 就能在无人知晓时改文件。

use serde::{Deserialize, Serialize};

/// 通知类别（面向用户的开关粒度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeCategory {
    /// 索引建库/更新完成。
    Index,
    /// 索引/服务出错。
    IndexFailure,
    /// AI 写操作待审批（**不可关闭**）。
    Approval,
    /// AI 操作结果（成功/失败）。
    Operation,
    /// 应用更新。
    Update,
}

impl NoticeCategory {
    /// 全部类别（设置页渲染顺序）。
    pub const ALL: [Self; 5] = [
        Self::Index,
        Self::IndexFailure,
        Self::Approval,
        Self::Operation,
        Self::Update,
    ];

    /// 界面显示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Index => "索引完成",
            Self::IndexFailure => "索引错误",
            Self::Approval => "AI 操作待审批",
            Self::Operation => "AI 操作结果",
            Self::Update => "应用更新",
        }
    }

    /// 说明文字（让用户知道关掉会怎样）。
    pub fn hint(self) -> &'static str {
        match self {
            Self::Index => "索引建库或更新完成时提醒。",
            Self::IndexFailure => "索引建库失败或服务异常时提醒。",
            Self::Approval => "AI 请求修改文件时必须通知你确认。此类别无法关闭。",
            Self::Operation => "AI 完成整理、打标签等操作后告知结果。",
            Self::Update => "有新版本可用时提醒。",
        }
    }

    /// 是否允许用户关闭。
    ///
    /// 三个 `true` 是安全底线，见模块文档。
    pub fn can_disable(self) -> bool {
        !matches!(
            self,
            Self::Approval | Self::IndexFailure | Self::Operation
        )
    }

    /// 从 `NoticeKind` 归类。
    pub fn of_kind(kind: findx2_notify::NoticeKind) -> Self {
        use findx2_notify::NoticeKind as K;
        match kind {
            K::IndexBuildComplete | K::IndexUpdated => Self::Index,
            K::IndexBuildFailed => Self::IndexFailure,
            K::ApprovalPending | K::ApprovalDecided => Self::Approval,
            K::OperationComplete | K::OperationFailed => Self::Operation,
            K::UpdateAvailable => Self::Update,
            K::Other => Self::Operation,
        }
    }
}

/// 通知投递方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// 系统托盘气泡 + 应用内列表（默认）。
    #[default]
    SystemAndInApp,
    /// 只进应用内列表，不弹系统通知。
    InAppOnly,
}

impl DeliveryMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::SystemAndInApp => "系统通知 + 应用内",
            Self::InAppOnly => "仅应用内",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::SystemAndInApp => Self::InAppOnly,
            Self::InAppOnly => Self::SystemAndInApp,
        }
    }
}

/// 通知设置（持久化到 prefs）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeSettings {
    /// 每个类别是否启用。缺失 = 用默认。
    #[serde(default)]
    enabled: std::collections::BTreeMap<String, bool>,
    /// 投递方式。
    #[serde(default)]
    pub mode: DeliveryMode,
    /// 合并窗口（秒）。0 = 不合并。
    #[serde(default = "default_merge_secs")]
    pub merge_secs: u32,
}

fn default_merge_secs() -> u32 {
    30
}

impl Default for NoticeSettings {
    fn default() -> Self {
        Self {
            enabled: Default::default(),
            mode: DeliveryMode::default(),
            merge_secs: 30,
        }
    }
}

impl NoticeSettings {
    /// 某类别是否启用。
    ///
    /// 不可关闭的类别**永远返回 true**，即使存的值是 false——
    /// 防止旧配置或手工编辑绕过安全底线。
    pub fn is_enabled(&self, cat: NoticeCategory) -> bool {
        if !cat.can_disable() {
            return true;
        }
        self.enabled
            .get(cat_key(cat))
            .copied()
            .unwrap_or(true)
    }

    /// 设置某类别。对不可关闭类别是 no-op（返回 false 表示未生效）。
    pub fn set_enabled(&mut self, cat: NoticeCategory, on: bool) -> bool {
        if !cat.can_disable() {
            return false;
        }
        self.enabled.insert(cat_key(cat).to_string(), on);
        true
    }

    /// 切换某类别。
    pub fn toggle(&mut self, cat: NoticeCategory) -> bool {
        let next = !self.is_enabled(cat);
        self.set_enabled(cat, next);
        self.is_enabled(cat)
    }

    /// 一条通知是否应投递到系统通知。
    pub fn should_deliver_system(&self, kind: findx2_notify::NoticeKind) -> bool {
        let cat = NoticeCategory::of_kind(kind);
        if !self.is_enabled(cat) {
            return false;
        }
        matches!(self.mode, DeliveryMode::SystemAndInApp)
    }

    /// 一条通知是否应进应用内列表。
    ///
    /// 启用类别总是进列表（即使用户选了「仅应用内」）——
    /// 「仅应用内」是关系统弹窗，不是丢弃通知。
    pub fn should_deliver_in_app(&self, kind: findx2_notify::NoticeKind) -> bool {
        self.is_enabled(NoticeCategory::of_kind(kind))
    }

    /// 合并窗口毫秒数。
    pub fn merge_window_ms(&self) -> u64 {
        u64::from(self.merge_secs) * 1000
    }

    /// 复位为默认。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

fn cat_key(cat: NoticeCategory) -> &'static str {
    match cat {
        NoticeCategory::Index => "index",
        NoticeCategory::IndexFailure => "index_failure",
        NoticeCategory::Approval => "approval",
        NoticeCategory::Operation => "operation",
        NoticeCategory::Update => "update",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use findx2_notify::NoticeKind as K;

    #[test]
    fn all_categories_are_enabled_by_default() {
        let s = NoticeSettings::default();
        for cat in NoticeCategory::ALL {
            assert!(s.is_enabled(cat), "{} 默认应启用", cat.label());
        }
    }

    #[test]
    fn approval_notification_can_never_be_disabled() {
        // 安全底线：用户能关掉审批通知的话，AI 就能在无人知晓时改文件。
        let mut s = NoticeSettings::default();
        assert!(!s.set_enabled(NoticeCategory::Approval, false), "设置应被拒绝");
        assert!(s.is_enabled(NoticeCategory::Approval), "必须仍为启用");
        assert!(s.should_deliver_system(K::ApprovalPending));
    }

    #[test]
    fn failure_notifications_can_never_be_disabled() {
        // 失败比成功更需要知道。
        let mut s = NoticeSettings::default();
        s.set_enabled(NoticeCategory::IndexFailure, false);
        assert!(s.is_enabled(NoticeCategory::IndexFailure));
        assert!(s.should_deliver_system(K::IndexBuildFailed));
    }

    #[test]
    fn operation_result_can_never_be_disabled() {
        // AI 动了用户文件，结果必须告知。
        let mut s = NoticeSettings::default();
        s.set_enabled(NoticeCategory::Operation, false);
        assert!(s.is_enabled(NoticeCategory::Operation));
    }

    #[test]
    fn index_and_update_can_be_disabled() {
        let mut s = NoticeSettings::default();
        assert!(s.set_enabled(NoticeCategory::Index, false));
        assert!(!s.is_enabled(NoticeCategory::Index));
        assert!(!s.should_deliver_system(K::IndexBuildComplete));

        assert!(s.set_enabled(NoticeCategory::Update, false));
        assert!(!s.should_deliver_system(K::UpdateAvailable));
    }

    #[test]
    fn tampered_config_cannot_disable_protected_categories() {
        // 手工编辑 prefs 把 approval 设成 false，也不能绕过。
        let json = r#"{"enabled":{"approval":false,"index_failure":false,"operation":false}}"#;
        let s: NoticeSettings = serde_json::from_str(json).expect("parse");
        assert!(s.is_enabled(NoticeCategory::Approval));
        assert!(s.is_enabled(NoticeCategory::IndexFailure));
        assert!(s.is_enabled(NoticeCategory::Operation));
    }

    #[test]
    fn in_app_only_mode_still_keeps_in_app_notifications() {
        // 「仅应用内」是关系统弹窗，不是丢弃通知。
        let mut s = NoticeSettings::default();
        s.mode = DeliveryMode::InAppOnly;
        assert!(!s.should_deliver_system(K::IndexBuildComplete));
        assert!(
            s.should_deliver_in_app(K::IndexBuildComplete),
            "关掉系统弹窗不等于丢通知"
        );
    }

    #[test]
    fn disabled_category_is_not_delivered_anywhere() {
        let mut s = NoticeSettings::default();
        s.set_enabled(NoticeCategory::Index, false);
        assert!(!s.should_deliver_system(K::IndexBuildComplete));
        assert!(!s.should_deliver_in_app(K::IndexBuildComplete));
    }

    #[test]
    fn toggle_flips_and_returns_new_state() {
        let mut s = NoticeSettings::default();
        assert!(!s.toggle(NoticeCategory::Index), "默认开 → 切换后关");
        assert!(s.toggle(NoticeCategory::Index), "再切换回来");
    }

    #[test]
    fn toggling_protected_category_keeps_it_on() {
        let mut s = NoticeSettings::default();
        assert!(s.toggle(NoticeCategory::Approval), "受保护类别切换后仍为开");
    }

    #[test]
    fn kind_maps_to_expected_category() {
        assert_eq!(
            NoticeCategory::of_kind(K::IndexBuildComplete),
            NoticeCategory::Index
        );
        assert_eq!(
            NoticeCategory::of_kind(K::IndexUpdated),
            NoticeCategory::Index
        );
        assert_eq!(
            NoticeCategory::of_kind(K::IndexBuildFailed),
            NoticeCategory::IndexFailure
        );
        assert_eq!(
            NoticeCategory::of_kind(K::ApprovalPending),
            NoticeCategory::Approval
        );
        assert_eq!(
            NoticeCategory::of_kind(K::OperationFailed),
            NoticeCategory::Operation
        );
        assert_eq!(
            NoticeCategory::of_kind(K::UpdateAvailable),
            NoticeCategory::Update
        );
    }

    #[test]
    fn settings_roundtrip_through_json() {
        let mut s = NoticeSettings::default();
        s.set_enabled(NoticeCategory::Index, false);
        s.mode = DeliveryMode::InAppOnly;
        s.merge_secs = 60;
        let json = serde_json::to_string(&s).expect("ser");
        let back: NoticeSettings = serde_json::from_str(&json).expect("de");
        assert!(!back.is_enabled(NoticeCategory::Index));
        assert_eq!(back.mode, DeliveryMode::InAppOnly);
        assert_eq!(back.merge_secs, 60);
        assert_eq!(back.merge_window_ms(), 60_000);
    }

    #[test]
    fn merge_window_defaults_when_field_absent() {
        // 旧配置文件没有 merge_secs，不能解析失败也不能变 0。
        let s: NoticeSettings = serde_json::from_str("{}").expect("parse");
        assert_eq!(s.merge_secs, 30);
        assert_eq!(s.merge_window_ms(), 30_000);
    }

    #[test]
    fn reset_restores_defaults() {
        let mut s = NoticeSettings::default();
        s.set_enabled(NoticeCategory::Index, false);
        s.mode = DeliveryMode::InAppOnly;
        s.reset();
        assert!(s.is_enabled(NoticeCategory::Index));
        assert_eq!(s.mode, DeliveryMode::SystemAndInApp);
    }
}
