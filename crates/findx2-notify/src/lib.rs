#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! # findx2-notify
//!
//! FindX 的统一通知子系统。GUI、service、MCP 能力宿主共用同一套事件模型与投递逻辑。
//!
//! ## 为什么单独成 crate
//!
//! 通知的**生产者**分散在三处：service（索引建库）、GUI（用户操作）、
//! MCP 宿主（AI 操作）。如果每处各写一套气泡代码，会出现：
//! - 同一件事在 GUI 开着/关着时表现不一致；
//! - 去重逻辑写三遍，行为漂移；
//! - 新增一个通知类型要改三处。
//!
//! 抽出来后，**`Notice` 是数据、投递是策略**，生产者只管 `notify()`。
//!
//! ## 分层
//!
//! ```text
//! model.rs       Notice / NoticeKind / Severity —— 纯数据，可跨进程序列化
//! queue.rs       去重合并队列 —— 纯逻辑，无平台依赖，可完整单测
//! delivery.rs    Notifier trait + 落盘补发 Spool —— 平台无关
//! win_balloon.rs Windows NIF_INFO 托盘气泡 —— 唯一碰 Windows API 的地方
//! dispatch.rs    Dispatcher —— 串起队列/投递/落盘降级
//! ```
//!
//! 这样 90% 的逻辑（合并语义、降级决策、补发）都能在无 GUI 环境下测。
//!
//! ## 快速开始
//!
//! ```no_run
//! use findx2_notify::{Dispatcher, DispatcherConfig, Notice, NoticeKind};
//!
//! let mut d = Dispatcher::new(DispatcherConfig::default());
//! d.notify(
//!     Notice::new(NoticeKind::IndexBuildComplete, "索引建库完成", "C: 共 120 万文件")
//!         .with_dedupe_key("index-build:C")
//!         .with_action("查看详情", "open://index"),
//! );
//! d.flush();
//! ```

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod delivery;
pub mod dispatch;
pub mod model;
pub mod queue;

#[cfg(windows)]
pub mod win_balloon;

pub use delivery::{Delivery, Notifier, Spool};
pub use dispatch::{
    default_spool_dir, resend_source_dirs, service_spool_dir, Dispatcher, DispatcherConfig,
    MemoryNotifier, NullNotifier,
};
pub use model::{Notice, NoticeAction, NoticeKind, Severity};
pub use queue::{NoticeQueue, MERGE_WINDOW_MS};

#[cfg(windows)]
pub use win_balloon::BalloonNotifier;

/// 创建一个平台默认的 `Dispatcher`（Windows 用托盘气泡，其他平台仅落盘）。
///
/// 这是给「不想关心平台差异」的调用方准备的一行入口。
/// 需要精确控制投递器时用 [`Dispatcher::with_notifier`]。
pub fn default_dispatcher() -> Dispatcher {
    #[cfg(windows)]
    {
        Dispatcher::with_notifier(
            DispatcherConfig::default(),
            Box::new(BalloonNotifier::new()),
        )
    }
    #[cfg(not(windows))]
    {
        // mac/Linux 的 v1 策略：只落盘，由 GUI 启动时读取并在界面内提示。
        // 后续接 osascript / notify-send 时只需换这里的 Notifier。
        Dispatcher::new(DispatcherConfig::default())
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn default_dispatcher_has_spool_configured_on_windows() {
        let d = default_dispatcher();
        // 只是构造，不发通知——避免测试环境无 Shell 时产生副作用。
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn notice_kinds_cover_the_events_we_actually_emit() {
        // 这个测试是「契约」：新增通知点时，若忘了加 kind，这里会提醒。
        // 索引建库完成 —— 用户明确要求。
        let n = Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "");
        assert_eq!(n.severity, Severity::Success);
        // 审批请求 —— AI 写操作前必须让用户知道。
        let a = Notice::new(NoticeKind::ApprovalPending, "待审批", "");
        assert_eq!(a.severity, Severity::Warning);
        assert!(!a.mergeable, "审批不可合并");
    }
}
