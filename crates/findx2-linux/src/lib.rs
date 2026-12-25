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
//! Linux 后端：目录遍历建库 + fanotify / inotify 增量。

use findx2_core::{Result, VolumeScanner};

#[cfg(not(target_os = "linux"))]
use findx2_core::{ChangeEvent, ChangeWatcher, RawEntry, WatchCursor};

#[cfg(target_os = "linux")]
mod scan;
#[cfg(target_os = "linux")]
mod watch;

#[cfg(target_os = "linux")]
pub use scan::{
    default_scan_root, default_scan_roots, display_root_prefix, volume_id_for_path,
    LinuxVolumeScanner,
};
#[cfg(target_os = "linux")]
pub use watch::{take_watch_note, watch_loop, watch_loop_no_prime, watch_loop_no_prime_mode, LinuxChangeWatcher};

#[cfg(not(target_os = "linux"))]
pub struct LinuxVolumeScanner;

#[cfg(not(target_os = "linux"))]
impl VolumeScanner for LinuxVolumeScanner {
    fn scan_into(
        &self,
        _volume: &str,
        _out: &mut dyn FnMut(RawEntry) -> Result<()>,
    ) -> Result<WatchCursor> {
        Err(findx2_core::Error::Platform(
            "findx2-linux 仅在 Linux 上可用".into(),
        ))
    }
}

#[cfg(not(target_os = "linux"))]
pub struct LinuxChangeWatcher;

#[cfg(not(target_os = "linux"))]
impl ChangeWatcher for LinuxChangeWatcher {
    fn watch(&self, _tx: std::sync::mpsc::Sender<ChangeEvent>) -> Result<()> {
        Err(findx2_core::Error::Platform(
            "findx2-linux 仅在 Linux 上可用".into(),
        ))
    }
}

#[cfg(not(target_os = "linux"))]
pub fn default_scan_root() -> String {
    "/".into()
}

#[cfg(not(target_os = "linux"))]
pub fn default_scan_roots() -> Vec<String> {
    vec!["/".into()]
}

#[cfg(not(target_os = "linux"))]
pub fn display_root_prefix(scan_root: &str) -> String {
    scan_root.to_string()
}

#[cfg(not(target_os = "linux"))]
pub fn volume_id_for_path(path: &str) -> String {
    path.to_string()
}

#[cfg(not(target_os = "linux"))]
pub fn take_watch_note() -> Option<String> {
    None
}

pub fn build_full_disk_index(
    output: &std::path::Path,
    roots: Vec<String>,
    policy: findx2_policy::IndexPolicy,
    full_stat: bool,
    max_scan_threads: usize,
) -> Result<findx2_core::IndexStore> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (output, roots, policy, full_stat, max_scan_threads);
        return Err(findx2_core::Error::Platform(
            "findx2-linux 仅在 Linux 上可用".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use findx2_core::{merge_index_stores, save_exclude_sidecar, save_index_bin, IndexBuilder};

        let roots = if roots.is_empty() {
            default_scan_roots()
        } else {
            roots
        };
        let mut stores = Vec::new();
        for root in &roots {
            findx2_core::progress!("Linux 建库：{}", root);
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            let scanner = LinuxVolumeScanner {
                full_stat,
                max_threads: max_scan_threads,
            };
            let cursor = scanner.scan_into(root, &mut |e| {
                if e.is_dir {
                    dirs.push(e);
                } else {
                    files.push(e);
                }
                Ok(())
            })?;
            let store = IndexBuilder::new(0, 0, cursor.watch_gen, cursor.watch_cursor)
                .with_unix_volume(volume_id_for_path(root), display_root_prefix(root))
                .build_from_raw(files, dirs, full_stat)?;
            stores.push(store);
        }
        let mut store = if stores.len() == 1 {
            stores.pop().unwrap()
        } else {
            merge_index_stores(stores)?
        };
        // Create the official first-run data directory before persisting rules.
        // A missing/unwritable exclusion sidecar must never silently broaden a restart.
        if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let excluded = policy.legacy_excluded_dirs();
        store.excluded_dirs = excluded.clone();
        store
            .set_policy(policy.clone())
            .map_err(findx2_core::Error::Platform)?;
        store.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex);
        save_exclude_sidecar(output, &excluded)?;
        findx2_core::policy_io::save(output, &policy)?;
        findx2_core::policy_io::mark_applied(output, &policy, store.policy_excluded.len());
        let volumes: Vec<String> = store.volumes.iter().map(|v| v.volume_id.clone()).collect();
        findx2_core::build_id::write_new(output, "full", volumes)?;
        save_index_bin(output, &store)?;
        if let Err(e) = findx2_core::build_trigram_sidecar(&store, output) {
            findx2_core::progress!("trigram 边车构建失败（搜索将回退全表扫描）: {e}");
        }
        Ok(store)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod first_install_tests {
    #[test]
    fn tiny_fixture_first_run_keeps_exclusions_in_new_data_directory() {
        let root = std::env::temp_dir().join(format!("findx-first-run-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let volume = root.join("volume"); std::fs::create_dir(&volume).unwrap();
        let excluded = volume.join("private"); std::fs::create_dir(&excluded).unwrap();
        std::fs::write(excluded.join("excluded.txt"), "fixture").unwrap();
        let output = root.join("new-user-data/FindX/index.bin");
        let mut policy = findx2_policy::IndexPolicy::with_defaults();
        policy.add_user_dir(
            excluded.to_string_lossy().into_owned(),
            findx2_policy::Scopes::ALL,
        );
        super::build_full_disk_index(
            &output,
            vec![volume.to_string_lossy().into_owned()],
            policy,
            true,
            1,
        )
        .unwrap();
        let store = findx2_core::load_index_bin(&output).unwrap();
        assert!(!store.excluded_dirs.is_empty());
        assert!(output.with_file_name("index.bin.exclude.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
