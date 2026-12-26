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
//! findx2 核心库：索引结构、查询解析、搜索引擎、持久化格式（平台无关）。

/// 统一进度日志：写 stderr，自动加 `[HH:MM:SS.mmm]` 本地时间戳前缀。
///
/// 之前各处用裸 `eprintln!`，没有时间，不利于排查「索引创建很慢、写盘耗时多少」的情况。
/// 注意：本宏走 stderr 而不是 tracing，是为了即便用户没有初始化 `tracing-subscriber`
/// 也能在控制台直接看到进度（CLI 默认就是这样）。
#[macro_export]
macro_rules! progress {
    ($($arg:tt)*) => {{
        ::std::eprintln!(
            "[{}] {}",
            $crate::log_now_local_short(),
            ::std::format_args!($($arg)*)
        );
    }};
}

/// 给 `progress!` 宏使用的本地时间字符串。也可用于其它地方的日志拼接。
pub fn log_now_local_short() -> impl std::fmt::Display {
    chrono::Local::now().format("%H:%M:%S%.3f")
}

pub mod alloc_col;
pub mod build_id;
pub mod checkpoint_fence;
pub mod error;
pub mod index;
pub mod lanes;
pub mod mem;
pub mod meta_overlay;
pub mod parent_wait;
pub mod persist;
pub mod persist_v6;
pub mod persist_tx;
mod persist_zst;
pub mod policy_io;
pub mod spill;
pub mod wal;

pub use findx2_policy as policy;

pub use persist::{
    exclude_sidecar_path, load_exclude_sidecar, load_index_bin, load_index_bin_with_progress,
    save_exclude_sidecar, save_index_bin, save_index_zst, write_index_bin, LoadPhase,
};
pub use persist_v6::{
    load_store_auto, v6_load, v6_save_full, v6_save_full_at, v6_try_commit, CommitBatch,
    CommitOutcome, V6Layout,
};
pub use persist_tx::{
    clear_persist_fault, generation_dir, generation_disk_bytes, has_published, published_path,
    read_published, set_persist_fault, take_clone_fallbacks, take_commit_physical_bytes,
    take_last_clone_error, PersistFault,
};
pub use wal::{
    pre_lengths, replay_frames_into_store, wal_append, wal_current_tip, wal_file_len,
    wal_read_from, wal_retain_from, wal_truncate_after, wal_truncate_tail_seq, PreLengths,
    ReplayOutcome, WalFrame, WalRead,
};

pub mod platform;
pub mod query;
pub mod search;
pub mod trigram;
pub mod usage;

pub use error::Error;
pub use alloc_col::AllocCol;
pub use index::{
    merge_index_stores, normalize_excluded_dir, FileEntry, IndexBuilder, IndexStore, Mutation,
    PolicyDelta, VolumeState,
};
pub use platform::{
    ChangeEvent, ChangeWatcher, CreateIfMissing, RawEntry, VolumeScanner, WatchCursor,
};
pub use query::{ParsedQuery, QueryParser, SortField};
pub use search::{BackfillProgress, ContentMatchMode, ContentSearch, HeartbeatBatch, HeartbeatOutcome, SearchEngine, SearchHit, SearchOptions, CONTENT_FAST_CAP, volume_key_for};
pub use trigram::{
    build_and_save as build_trigram_sidecar, load_pending_sidecar, pending_sidecar_path,
    save_pending_sidecar, tri_sidecar_path, TrigramIndex,
};

pub type Result<T> = std::result::Result<T, Error>;
