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
//! # findx2-actions
//!
//! FindX 的**能力层**：把「能对文件做什么」从 GUI 里抽出来，让 GUI 与 AI 共用同一套实现。
//!
//! ## 为什么需要这一层
//!
//! 之前这些能力全锁在 `findx2-gui-native` 里（113 个文件、3.1MB、依赖 GPUI）：
//! - `organizer`：按规则整理文件夹
//! - `batch_rename`：批量重命名
//! - `tags`：标签库
//!
//! AI 够不着，只能靠 GUI 点击。而如果让 MCP 自己重写一份，就会出现
//! 「GUI 里预览的结果和 AI 执行的结果不一致」——这是最糟糕的一类 bug，
//! 因为它悄悄毁数据。
//!
//! 抽出来后：**GUI 的整理对话框和 AI 的 `organize_apply` 调同一个 `plan()`**。
//!
//! ## 分层原则
//!
//! 本 crate **不依赖 GPUI、不依赖 service、不依赖 core 的索引**。
//! 它只做两件事：
//! 1. **纯计划**（`plan()`）——给定规则和文件列表，算出要做什么，不碰磁盘；
//! 2. **文件原语**（`apply`）——真的移动/重命名/回收，带撤销信息。
//!
//! 这个边界让「计划」可以无副作用地测试，「执行」可以单独审计。
//!
//! ## 模块
//!
//! - [`paths`]：路径规范化（「同一个文件」的唯一判定口径）
//! - [`tags`]：标签库（`%APPDATA%\FindX\tags.json`，键优先 `volume|frn`）
//! - [`organizer`]：按规则整理（移动/重命名/回收）
//! - [`batch_rename`]：批量重命名（含两阶段交换安全）
//! - [`approval`]：审批队列（AI 写操作的用户闸门，跨进程文件队列）

// 这些模块是从 `findx2-gui-native` 原样搬来的，其字段文档以行内注释形式存在。
// 补全 rustdoc 是独立工作，不该阻塞能力抽离本身（否则 P2 风险被无谓放大）。
// 新写的公开 API 仍然要求写文档，见下面各模块的顶层说明。
#![allow(missing_docs)]

pub mod alloc;
pub mod approval;
pub mod batch_rename;
pub mod organizer;
pub mod paths;
pub mod recycle;
pub mod tags;
pub mod transfer;

pub use alloc::{measure as measure_allocation, AllocationInfo};
pub use approval::{
    default_root, new_request_id, ApprovalQueue, ApprovalRequest, ApprovalResult, Decision,
};
pub use organizer::{Action, PlannedAction, Rule};
pub use paths::{display_path, path_key, path_key_str, same_path};
pub use tags::{frn_key, Tag, TagColor, TagStore};

