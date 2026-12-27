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
//! Windows：MFT 枚举（`FSCTL_ENUM_USN_DATA`）与 USN 增量。

#[cfg(windows)]
mod full_index_build;
mod bulk_read;
pub mod edge;
pub mod remote;
mod metadata_fill;
mod mft;
mod mft_extents;
mod mft_read;
mod nt_dir_query;
#[cfg(windows)]
mod open_by_id;
#[cfg(windows)]
mod usn;
#[cfg(windows)]
mod volumes;

#[cfg(windows)]
pub use full_index_build::{build_full_disk_index, metadata_is_complete, resolve_volume_list};
pub use bulk_read::{
    check_bulk_safe, file_frn_of_path, mft_data_cache_env_disabled, BulkMode, BulkOutcome,
    BulkPrefetchReq, BulkReader, MFT_DATA_CACHE_TTL_SECS, MFT_PREFETCH_BUDGET_BYTES,
};
pub use metadata_fill::{fill_metadata_by_id_pooled, MetaUpdate};
pub use mft::{scan_volume, scan_volume_fast, scan_volume_from_frn, MftScanner, SCAN_LIVE_ENTRIES};
pub use mft_extents::{file_lcn_map, open_file_by_id, FileIdOpener, scan_volume_extents};
#[cfg(windows)]
pub use mft_extents::{
    decode_mft_data_cache, decode_mft_data_cache_header, encode_mft_data_cache,
    mft_data_reason_str, parse_mft_data_record, scan_mft_data_wanted, write_mft_data_cache,
    MftDataCache, MftDataCacheHeader, MftDataEntry, MftDataRecord, MFT_DATA_CACHE_MAGIC,
    MFT_DATA_FLAG_RESIDENT, MFT_DATA_FLAG_UNSUPPORTED,
};
pub use nt_dir_query::{fetch_dir_meta_batched, DirMetaRec};
#[cfg(windows)]
pub use usn::{
    ensure_usn_journal, get_volume_serial_number, is_path_enumerated_filesystem,
    mft_cache_usn_reusable, mft_extent_count, query_journal_state, read_usn_changed_frns,
    usn_watch_forever, volume_filesystem_name, MFT_DATA_MAX_USN_DELTA_BYTES,
    volume_incurs_seek_penalty, UsnJournalWatcher, UsnResume, UsnState, UsnWatchMsg,
};
#[cfg(windows)]
pub use volumes::{enumerate_local_drive_letters, free_bytes, is_ssd, physical_disk_number};

#[cfg(windows)]
pub use nt_dir_query::DirMetadataReader;

#[cfg(windows)]
pub use open_by_id::metadata_terminal_counts;

mod ntfs_witness;
mod ntfs_namespace;
mod ntfs_identity;

#[cfg(windows)]
pub use ntfs_namespace::{
    is_retryable_namespace_error, NamespaceResolveError, NtfsUnlinkResolver,
};
#[cfg(windows)]
pub use ntfs_namespace::{DiagFileIdError, open_file_by_id_diagnostic_raw};
#[cfg(all(windows, test))]
pub(crate) use ntfs_namespace::inspect_identity_for_test;
