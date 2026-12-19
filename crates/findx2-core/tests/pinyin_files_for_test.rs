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
//! 使用仓库根目录 `files_for_test` 下的真实文件名，覆盖拼音全拼、首字母、中英混合、多词 AND、OR、`!` 排除、`ext:` 等。
//! 运行：`cargo test -p findx2-core --features pinyin --test pinyin_files_for_test`
//! 合成大集上的拼音耗时：`cargo bench -p findx2-core --features pinyin --bench pinyin_perf`

use std::path::Path;

use findx2_core::index::IndexBuilder;
use findx2_core::platform::RawEntry;
use findx2_core::{QueryParser, SearchEngine, SearchOptions};

fn engine_from_fixture() -> SearchEngine {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../files_for_test");
    assert!(
        dir.is_dir(),
        "缺少目录 {}（与 README 中 files_for_test 约定一致）",
        dir.display()
    );

    const ROOT_FRN: u64 = 100;
    let dirs = vec![RawEntry {
        file_id: ROOT_FRN,
        file_id_128: None,
        parent_id: 0,
        name: "fixture_root".into(),
        size: 0,
allocated: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0x10,
        is_dir: true,
    }];

    let mut files: Vec<RawEntry> = Vec::new();
    let mut id: u64 = 10_000;
    for e in std::fs::read_dir(&dir).expect("read_dir") {
        let e = e.expect("dirent");
        let meta = e.metadata().expect("metadata");
        if !meta.is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        files.push(RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: ROOT_FRN,
            name,
            size: 1,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        });
        id += 1;
    }
    assert!(!files.is_empty(), "{} 下应有若干测试文件", dir.display());

    let store = IndexBuilder::new(b'C', 1, 1, 1)
        .build_from_raw(files, dirs, true)
        .expect("build_from_raw");
    SearchEngine::new(store)
}

fn names(engine: &SearchEngine, q: &str, allow_pinyin: bool) -> Vec<String> {
    let pq = QueryParser::parse(q).expect("parse");
    let (hits, _total) = engine
        .search(
            &pq,
            &SearchOptions {
                allow_pinyin,
                ..Default::default()
            },
        )
        .expect("search");
    hits.into_iter().map(|h| h.name).collect()
}

fn total_of(engine: &SearchEngine, q: &str, allow_pinyin: bool) -> u32 {
    let pq = QueryParser::parse(q).expect("parse");
    let (_hits, total) = engine
        .search_paged(
            q,
            &pq,
            &SearchOptions {
                allow_pinyin,
                ..Default::default()
            },
            0,
            20_000,
            None,
            None,
        )
        .expect("search_paged");
    total
}

fn assert_hit_contains(names: &[String], needle: &str) {
    assert!(
        names.iter().any(|n| n.contains(needle)),
        "期望命中文件名包含 {needle:?}，实际: {names:?}"
    );
}

#[test]
fn pinyin_full_spelling() {
    let engine = engine_from_fixture();
    let n = names(&engine, "beijing", true);
    assert_hit_contains(&n, "北京");
    let n = names(&engine, "chaoyang", true);
    assert_hit_contains(&n, "朝阳");
    let n = names(&engine, "shanghai", true);
    assert_hit_contains(&n, "上海");
    let n = names(&engine, "lujiazui", true);
    assert_hit_contains(&n, "陆家嘴");
}

#[test]
fn pinyin_initials() {
    let engine = engine_from_fixture();
    // ib-matcher 默认含 AsciiFirstLetter；「sh」应对「上海」等
    let n = names(&engine, "sh", true);
    assert_hit_contains(&n, "上海");
    // 「bj」→ 北京 常见首字母简拼
    let n = names(&engine, "bj", true);
    assert_hit_contains(&n, "北京");
}

#[test]
fn pinyin_and_combine_two_terms() {
    let engine = engine_from_fixture();
    let n = names(&engine, "shanghai lujiazui", true);
    assert_hit_contains(&n, "陆家嘴");
    assert_eq!(n.len(), 1, "应唯一命中 上海陆家嘴.md");
}

#[test]
fn pinyin_quanpin_and_file_word() {
    let engine = engine_from_fixture();
    let n = names(&engine, "quanpin", true);
    assert_hit_contains(&n, "全拼");
    let n = names(&engine, "pinyin", true);
    assert_hit_contains(&n, "拼音");
}

#[test]
fn ascii_substring_and_chinese_literal() {
    let engine = engine_from_fixture();
    let n = names(&engine, "english", true);
    assert_hit_contains(&n, "English");
    let n = names(&engine, "zi", true);
    assert_hit_contains(&n, "zi串");
    let n = names(&engine, "中文", true);
    assert_hit_contains(&n, "中文");
}

#[test]
fn ext_modifier_with_pinyin() {
    let engine = engine_from_fixture();
    let n = names(&engine, "ext:md shanghai", true);
    assert_hit_contains(&n, "陆家嘴");
    assert!(
        n.iter().all(|s| s.ends_with(".md")),
        "ext:md 应只保留 .md：{n:?}"
    );
}

#[test]
fn pinyin_only_and_no_pinyin_modifiers() {
    let engine = engine_from_fixture();
    let n = names(&engine, "beijing;py", true);
    assert_hit_contains(&n, "北京");
    let n = names(&engine, "english;en", true);
    assert_hit_contains(&n, "English");
}

#[test]
fn pinyin_file_folder_and_startwith_syntax() {
    let engine = engine_from_fixture();
    let n = names(&engine, "file:shanghai", true);
    assert_hit_contains(&n, "陆家嘴");
    assert!(n.iter().all(|s| !s.is_empty()));
    let n = names(&engine, "startwith:bei", true);
    assert_hit_contains(&n, "北京");
    let n = names(&engine, "file:beijing;py", true);
    assert_hit_contains(&n, "北京");
}

#[test]
fn pinyin_not_excludes_chinese_name() {
    let engine = engine_from_fixture();
    let n = names(&engine, "ext:txt !beijing", true);
    assert!(
        !n.iter().any(|s| s.contains("北京")),
        "拼音排除应去掉北京：{n:?}"
    );
}

fn unix_engine_from_fixture() -> SearchEngine {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../files_for_test");
    const ROOT_FRN: u64 = 100;
    let dirs = vec![RawEntry {
        file_id: ROOT_FRN,
        file_id_128: None,
        parent_id: 0,
        name: String::new(),
        size: 0,
allocated: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0x10,
        is_dir: true,
    }];
    let mut files: Vec<RawEntry> = Vec::new();
    let mut id: u64 = 10_000;
    for e in std::fs::read_dir(&dir).expect("read_dir") {
        let e = e.expect("dirent");
        if !e.metadata().expect("metadata").is_file() {
            continue;
        }
        files.push(RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: ROOT_FRN,
            name: e.file_name().to_string_lossy().into_owned(),
            size: 1,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        });
        id += 1;
    }
    let store = IndexBuilder::new(0, 0, 1, 1)
        .with_unix_volume("dev:test", "/tmp/findx-fixture")
        .build_from_raw(files, dirs, true)
        .expect("unix build_from_raw");
    SearchEngine::new(store)
}

#[test]
fn unix_path_syntax_with_pinyin() {
    let engine = unix_engine_from_fixture();
    let n = names(&engine, "/tmp/findx-fixture shanghai", true);
    assert_hit_contains(&n, "陆家嘴");
    let n = names(&engine, "path:/tmp/findx-fixture beijing", true);
    assert_hit_contains(&n, "北京");
    let n = names(&engine, "parent:/tmp/findx-fixture beijing", true);
    assert_hit_contains(&n, "北京");
}

#[test]
fn pinyin_disabled_no_match_on_chinese_name() {
    let engine = engine_from_fixture();
    let n = names(&engine, "beijing", false);
    assert!(
        n.is_empty(),
        "关闭拼音时不应仅靠 ascii 拼音命中中文名：{n:?}"
    );
}

/// 多裸词 AND：拼音 + 拼音（文件名「拼音全拼测试」）
#[test]
fn pinyin_two_terms_both_ascii_pinyin() {
    let engine = engine_from_fixture();
    let n = names(&engine, "pinyin quanpin", true);
    assert_hit_contains(&n, "拼音全拼");
}

/// 顶层 OR：任一分支命中即可
#[test]
fn pinyin_or_branch_ascii_pinyin() {
    let engine = engine_from_fixture();
    let n = names(&engine, "beijing | english", true);
    assert!(n.len() >= 2, "OR 应同时覆盖中文与英文文件名：{n:?}");
    assert_hit_contains(&n, "北京");
    assert_hit_contains(&n, "English");
}

/// `ext:` 缩小候选后，再用 `!` 排除英文名
#[test]
fn ext_filter_then_not_substring() {
    let engine = engine_from_fixture();
    let n = names(&engine, "ext:txt !english", true);
    assert!(
        !n.iter().any(|s| s.contains("English")),
        "应排除 English_only.txt：{n:?}"
    );
    assert_hit_contains(&n, "北京");
}

/// 字面「北京」：非 ASCII 关键词不走拼音分支，仅 memmem（UTF-8）
#[test]
fn chinese_literal_name_term_no_ascii_pinyin_path() {
    let engine = engine_from_fixture();
    let n = names(&engine, "北京", true);
    assert_hit_contains(&n, "北京");
    assert_eq!(n.len(), 1);
}

fn engine_from_names(names_list: &[&str]) -> SearchEngine {
    const ROOT_FRN: u64 = 100;
    let dirs = vec![RawEntry {
        file_id: ROOT_FRN,
        file_id_128: None,
        parent_id: 0,
        name: "fixture_root".into(),
        size: 0,
allocated: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0x10,
        is_dir: true,
    }];
    let files: Vec<RawEntry> = names_list
        .iter()
        .enumerate()
        .map(|(i, n)| RawEntry {
            file_id: 10_000 + i as u64,
            file_id_128: None,
            parent_id: ROOT_FRN,
            name: n.to_string(),
            size: 1,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        })
        .collect();
    let store = IndexBuilder::new(b'C', 1, 1, 1)
        .build_from_raw(files, dirs, true)
        .expect("build_from_raw");
    SearchEngine::new(store)
}

/// P0-P2（ASCII 门）决策记录：字面管够（≥8192）跳 pin；稀疏回补 pin。
/// `sh` 在 9000 个 `sh-*.log` 中只给字面（上海被门挡掉——这是决策，不是 bug）；
/// `shang` 字面稀疏，回补 pin 后上海必须在。
#[test]
fn ascii_gate_skips_pin_when_literal_abundant() {
    let mut owned: Vec<String> = (0..9000).map(|i| format!("sh-{i:05}.log")).collect();
    owned.push("上海.md".to_string());
    let refs: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
    let engine = engine_from_names(&refs);
    // search() 默认截断 1000，看 total（search_paged 不截断总数）。
    assert_eq!(total_of(&engine, "sh", true), 9000);
    // 前 200 条里不应出现上海（门挡掉 pin；字面页已满）。
    let n = names(&engine, "sh", true);
    assert!(
        !n.iter().any(|s| s.contains("上海")),
        "abundant-literal 下跳 pin"
    );
}

#[test]
fn ascii_gate_falls_back_to_pin_when_literal_sparse() {
    let engine = engine_from_names(&["a.txt", "b.txt", "上海.md"]);
    let n = names(&engine, "shang", true);
    assert_hit_contains(&n, "上海");
}

/// 拼音剪枝一致性回归：trigram 边车挂载前后，拼音 Auto / 字面查询结果必须逐条一致。
///
/// fixture（含中文名）+ 600 条 ASCII 噪声，保证 cjk_names ≪ n/3 ——
/// 否则 `pinyin_candidate_ids` 因候选过密回退全表，测不到剪枝分支。
#[test]
fn pinyin_prune_consistency_with_trigram_sidecar() {
    use findx2_core::{build_trigram_sidecar, load_index_bin, save_index_bin};

    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../files_for_test");
    assert!(fixture_dir.is_dir(), "缺少 {}", fixture_dir.display());

    const ROOT_FRN: u64 = 100;
    let dirs = vec![RawEntry {
        file_id: ROOT_FRN,
        file_id_128: None,
        parent_id: 0,
        name: "fixture_root".into(),
        size: 0,
allocated: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0x10,
        is_dir: true,
    }];

    let mut files: Vec<RawEntry> = Vec::new();
    let mut id: u64 = 10_000;
    for e in std::fs::read_dir(&fixture_dir).expect("read_dir") {
        let e = e.expect("dirent");
        if !e.metadata().expect("metadata").is_file() {
            continue;
        }
        files.push(RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: ROOT_FRN,
            name: e.file_name().to_string_lossy().into_owned(),
            size: 1,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        });
        id += 1;
    }
    // ASCII 噪声：一部分故意以 "beijing" 开头（字面 + 前缀命中），其余无关。
    for i in 0..600u64 {
        let name = if i % 7 == 0 {
            format!("beijing-noise-{i}.dat")
        } else if i % 11 == 0 {
            format!("noise-sh{i}.log")
        } else {
            format!("noise-file-{i}.bin")
        };
        files.push(RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: ROOT_FRN,
            name,
            size: 1,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        });
        id += 1;
    }

    let build = |files: &[RawEntry]| {
        IndexBuilder::new(b'C', 1, 1, 1)
            .build_from_raw(files.to_vec(), dirs.clone(), true)
            .expect("build_from_raw")
    };

    // 1) 无边车基线（trigram=None → fused_scan_pinyin 全表）。
    let engine_plain = SearchEngine::new(build(&files));

    // 2) 落盘 + 建边车 + 重载（mmap 挂载 + cjk_names 重建）。
    let tmp = std::env::temp_dir().join(format!("findx2-py-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let idx = tmp.join("index.bin");
    let store = build(&files);
    save_index_bin(&idx, &store).unwrap();
    build_trigram_sidecar(&store, &idx).unwrap();
    drop(store);
    let loaded = load_index_bin(&idx).unwrap();
    assert!(loaded.trigram.is_some(), "trigram 边车应挂载");
    assert!(!loaded.cjk_names.is_empty(), "cjk_names 应非空");
    let engine_pruned = SearchEngine::new(loaded);

    let queries = [
        "beijing",           // 全拼 → 北京 + noise-beijing-*（字面）
        "sh",                // 简拼 → 上海 + noise-sh*（字面）；<3 字节不剪枝
        "shanghai lujiazui", // 多 needle AND
        "pinyin quanpin",    // 双拼音词
        "中文",              // CJK needle（字面 UTF-8 窗口）
        "english",           // 纯 ASCII
        "startwith:beijing", // 前缀
        "startwith:noise",   // 前缀 + 高频候选
    ];
    for q in queries {
        let a = names(&engine_plain, q, true);
        let b = names(&engine_pruned, q, true);
        assert_eq!(a, b, "拼音 Auto 边车前后结果不一致: {q}");
        assert!(!a.is_empty(), "拼音 Auto 应至少命中一条: {q}");
        let a = names(&engine_plain, q, false);
        let b = names(&engine_pruned, q, false);
        assert_eq!(a, b, "字面查询边车前后结果不一致: {q}");
    }

    std::fs::remove_dir_all(&tmp).ok();
}
