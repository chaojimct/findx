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
//! findx2 全文内容索引（M0 PoC）。
//!
//! 设计原则（见全文搜索报告）：
//! - 文件名索引保持自研不动；本 crate 是**独立内容倒排**，只通过
//!   `volume_id + frn` 与 `IndexStore` 做关联（Rename 零重抽，Delete 删 doc）。
//! - schema v1 冻结字段，升级走版本号 + 重建，不做在线迁移。

pub mod bulk;
pub mod build;
pub mod doctext;
pub mod error;
pub mod extract;
pub mod facts;
pub mod guard;
pub mod ifilter;
pub mod ifilter_pool;
pub mod index;
pub mod light;
pub mod light_store;
pub mod ocr;
pub mod office;
pub mod office_media;
pub mod office_pool;
pub mod pdf_boxes;
pub mod pdf_pool;
pub mod pinyin_aux;
pub mod sandbox;
pub mod snippet;
pub use pinyin_aux::{
    aux_dir_for, build_aux_from_index, plain_ascii, full_text, initials_text, open_aux, pinyin_texts,
    split_pinyin_query, split_pinyin_query_loose, syllables_with_prefix, AuxStats,
    AUX_FULL_SUFFIX, AUX_INITIALS_SUFFIX,
    CHUNK_SYLLABLES, DOC_SHARD, MAX_FULL_CHARS,
};

pub use build::{
    build_from_plan, build_from_store, build_vols, compiled_policy_for_store, doc_tag_names,
    plan_class, plan_indices_from_store, plan_order_from_store, plan_range_from_store,
    prioritize_plan, retain_unchanged_skipped, sort_order_entries_by_lcn, sort_plan_by_lcn,
    sort_plan_for_locality, BuildConfig, BuildStats, ContentBuilder, PlanItem, PlanOrderEntry,
    ReuseSource,
};
pub use error::{Error, ExtractReason};
pub use extract::{
    indexed_text_cap, set_indexed_text_cap, truncate_text, DEFAULT_INDEXED_TEXT_BYTES,
    extract_text, file_name_supported, index_kinds, is_rich_ext, kind_of_ext, lower_name_supported,
    max_bytes_for_ext, max_bytes_for_ext_with_profile, max_bytes_for_lower_name,
    max_bytes_for_lower_name_with_profile, max_text_bytes,
    set_index_kinds, set_max_text_mb, set_size_limit_profile, should_extract,
    should_extract_known, size_limit_profile,
    ExtractMeta, ExtractedText, INDEX_ALL, INDEX_OFFICE, INDEX_PDF, INDEX_TEXT, MAX_EXTRACT_BYTES,
    MAX_RICH_BYTES, SUPPORTED_EXTENSIONS, SizeLimitProfile, WINSHUN_CODE_MAX_BYTES,
    WINSHUN_DATA_MAX_BYTES, WINSHUN_DOCUMENT_MAX_BYTES, WINSHUN_GENERAL_MAX_BYTES,
};
pub use facts::{ContentFlags, DocFacts, DocProps};
pub use index::{
    open_reader,
    content_dir_for, doc_count_readonly, doc_key, is_legacy_tantivy_dir,
    legacy_content_backup_dir, open_if_exists, open_or_create, rollback_legacy_content,
    schema_mismatch, ContentDocFlags, ContentFields, ContentHit, ContentIndex, DocMeta, MatchMode,
    RollbackOutcome, SCHEMA_VERSION, LEGACY_CONTENT_BACKUP_SUFFIX,
};

pub type Result<T> = std::result::Result<T, Error>;

/// 轻量内容段是否已有常驻内存缓存（已加载段被整段读入私有内存）。
/// 空闲工作集回收会把这些页刷进 pagefile/standby，必须避开。
pub fn content_memory_cache_active() -> bool {
    light_store::memory_cache_active()
}

/// 构建收尾回收所有富文档 worker 池里的空闲常驻进程。
///
/// worker 进程池按需补位：构建结束后清掉空闲 worker 不影响后续增量抽取，
/// 下次 checkout 会重新拉起；避免一次全量构建留下几十个 `pdf-worker.exe`
/// 常驻占内存/句柄。正在被增量线程 checkout 的 worker 带旧 generation，
/// 归还时自行退出，不会放回池里。
pub fn recycle_extract_workers() {
    pdf_pool::reset_global();
    office_pool::reset_global();
    ifilter_pool::reset_global();
}
