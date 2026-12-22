//! W4 验收（fixture 级）：bulk 直读（OpenFileById + 安全回退）。
//! - 普通文本文件（mtime 已 >5 分钟）走 bulk 直读，字节与原文一致、不漏文件；
//! - 刚修改文件（<5 分钟）、富格式/图片、拥挤目录、非盘符路径、超阈值 → 回退并记录原因；
//! - bulk on/off 构建结果（extracted/failed/搜索命中）完全一致；
//! - `w4_bulk_ab_bench`（ignored）跑 10 万文件 A/B 吞吐数字。

#![cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::time::{Duration, SystemTime};

use findx2_content::bulk::{BulkSession, BulkThresholds};
use findx2_content::{build_from_plan, doc_key, open_or_create, BuildStats, PlanItem};

fn old_time() -> SystemTime {
    SystemTime::now() - Duration::from_secs(3600)
}

fn make_file(path: &std::path::Path, body: &[u8], old_mtime: bool) {
    std::fs::write(path, body).unwrap();
    if old_mtime {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let times = std::fs::FileTimes::new().set_modified(old_time());
        f.set_times(times).unwrap();
    }
}

fn item_for(frn: u64, dir_frn: u64, volume: &str, path: &std::path::Path, mtime_unix: u64) -> PlanItem {
    let md = std::fs::metadata(path).unwrap();
    PlanItem {
        frn,
        dir_frn,
        volume_key: volume.into(),
        path: path.display().to_string(),
        mtime: mtime_unix,
        size: md.len(),
        attrs: md.file_attributes(),
        tags: Vec::new(),
    }
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
}

fn search_count(cdir: &std::path::Path, term: &str) -> usize {
    let idx = open_or_create(cdir).unwrap();
    idx.search(term, 1000).map(|v| v.len()).unwrap_or(0)
}

#[test]
fn bulk_read_matches_path_build_and_records_fallbacks() {
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    let vol_key: String = case
        .path()
        .to_str()
        .unwrap()
        .chars()
        .take(2)
        .collect::<String>()
        .to_ascii_uppercase();
    let vol_root = format!("{vol_key}\\");
    std::fs::create_dir_all(root.join("normal")).unwrap();
    std::fs::create_dir_all(root.join("recent")).unwrap();
    let old_secs = unix_secs(old_time());

    // 30 个普通文本（旧 mtime），分散在 normal 目录（<500 不拥挤）
    let mut items = Vec::new();
    for i in 0..30u64 {
        let p = root.join("normal").join(format!("doc_{i:02}.rs"));
        let body = format!("fn main_{i}() {{ println!(\"bulkmarker 直读测试 {i}\"); }}\n").repeat(20);
        make_file(&p, body.as_bytes(), true);
        let frn = findx2_windows::file_frn_of_path(&p).expect("NTFS FRN");
        items.push(item_for(frn, 1, &vol_key, &p, old_secs));
    }
    // 5 个刚写文件（mtime 新鲜）→ 必须回退 "recent"
    for i in 0..5u64 {
        let p = root.join("recent").join(format!("fresh_{i}.txt"));
        make_file(&p, format!("freshmarker {i}").as_bytes(), false);
        let frn = findx2_windows::file_frn_of_path(&p).expect("NTFS FRN");
        let md = std::fs::metadata(&p).unwrap();
        items.push(item_for(frn, 2, &vol_key, &p, unix_secs(md.modified().unwrap())));
    }

    // A：关 bulk
    std::env::set_var("FINDX_BULK_READ", "0");
    let cdir_off = case.path().join("content_off");
    std::fs::create_dir_all(&cdir_off).unwrap();
    let mut st_off = BuildStats::default();
    build_from_plan(&items, &cdir_off, true, &mut st_off, true, None, |_| true).unwrap();
    assert_eq!(st_off.extracted, 35, "{st_off:?}");
    assert_eq!(st_off.failed, 0, "{st_off:?}");
    assert_eq!(st_off.bulk_reads, 0);
    let hits_off = search_count(&cdir_off, "bulkmarker");
    let fresh_off = search_count(&cdir_off, "freshmarker");

    // B：开 bulk
    std::env::set_var("FINDX_BULK_READ", "1");
    let cdir_on = case.path().join("content_on");
    std::fs::create_dir_all(&cdir_on).unwrap();
    let mut st_on = BuildStats::default();
    build_from_plan(&items, &cdir_on, true, &mut st_on, true, None, |_| true).unwrap();
    assert_eq!(st_on.extracted, 35, "{st_on:?}");
    assert_eq!(st_on.failed, 0, "{st_on:?}");
    assert_eq!(st_on.bulk_reads, 30, "30 个旧文本应走 bulk 直读: {st_on:?}");
    assert!(st_on.bulk_bytes > 0);
    assert!(st_on.bulk_fallbacks >= 5, "5 个新鲜文件应回退: {st_on:?}");
    assert!(
        st_on.bulk_fallback_reasons.iter().any(|r| r == "recent"),
        "回退原因应包含 recent: {:?}",
        st_on.bulk_fallback_reasons
    );
    let hits_on = search_count(&cdir_on, "bulkmarker");
    let fresh_on = search_count(&cdir_on, "freshmarker");
    assert_eq!(hits_on, hits_off, "bulk on/off 命中必须一致");
    assert_eq!(fresh_on, fresh_off);
    assert_eq!(hits_on, 1000.min(30), "30 篇旧文本都应可搜");

    // 直读字节与原文一致（按 FRN 逐篇比对）
    let frn0 = items[0].frn;
    for it in &items[..30] {
        let s = BulkSession::new();
        match s.fetch(&vol_root, it.frn, &it.path, it.size, it.attrs, it.mtime) {
            findx2_content::bulk::BulkFetch::Read(bytes) => {
                assert_eq!(bytes, std::fs::read(&it.path).unwrap(), "FRN 直读字节应与原文一致");
            }
            findx2_content::bulk::BulkFetch::Fallback(r) => {
                panic!("应可 bulk 读取 {}: {r}", it.path);
            }
        }
    }
    let _ = frn0;

    // 富格式 / 图片 / 非盘符 / 超阈值：直接调 BulkSession 验证回退原因
    std::env::set_var("FINDX_BULK_MAX_MB_WEB", "1");
    let sess = BulkSession::new();
    let pdf = root.join("a.pdf");
    std::fs::write(&pdf, b"%PDF-1.4").unwrap();
    assert!(matches!(
        sess.fetch(&vol_root, 1, &pdf.display().to_string(), 8, 0x80, old_secs),
        findx2_content::bulk::BulkFetch::Fallback("rich_or_image")
    ));
    let png = root.join("a.png");
    std::fs::write(&png, b"PNG").unwrap();
    assert!(matches!(
        sess.fetch(&vol_root, 1, &png.display().to_string(), 3, 0x80, old_secs),
        findx2_content::bulk::BulkFetch::Fallback("rich_or_image")
    ));
    assert!(matches!(
        sess.fetch(&vol_root, 1, "/home/x/a.txt", 10, 0x80, old_secs),
        findx2_content::bulk::BulkFetch::Fallback(_)
    ));
    // 超阈值（web 阈值调成 1MB，但小文本不超；用 2MB 文本测）
    let big = root.join("big.txt");
    make_file(&big, &vec![b'a'; 2 * 1024 * 1024], true);
    let frn_big = findx2_windows::file_frn_of_path(&big).unwrap();
    let it_big = item_for(frn_big, 1, &vol_key, &big, old_secs);
    assert!(matches!(
        sess.fetch(&vol_root, frn_big, &it_big.path, it_big.size, it_big.attrs, old_secs),
        findx2_content::bulk::BulkFetch::Fallback("over_limit")
    ));
    // UNC / WebDAV 自动禁用
    let unc = findx2_windows::BulkReader::open(r"\\server\share");
    assert_eq!(unc.mode(), findx2_windows::BulkMode::Disabled);
    let webdav = findx2_windows::BulkReader::open("http://server/webdav");
    assert_eq!(webdav.mode(), findx2_windows::BulkMode::Disabled);
    std::env::remove_var("FINDX_BULK_MAX_MB_WEB");
    std::env::remove_var("FINDX_BULK_READ");
}

#[test]
fn crowded_directory_falls_back_to_path_extraction() {
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    let dir = root.join("bulkdir");
    std::fs::create_dir_all(&dir).unwrap();
    let vol_key: String = case
        .path()
        .to_str()
        .unwrap()
        .chars()
        .take(2)
        .collect::<String>()
        .to_ascii_uppercase();
    let old_secs = unix_secs(old_time());
    let th = BulkThresholds::from_env();
    let n = th.crowded_min + 1;
    let mut items = Vec::with_capacity(n);
    let body = "拥挤目录 crowdedmarker 文本";
    for i in 0..n {
        let p = dir.join(format!("f_{i:04}.txt"));
        make_file(&p, body.as_bytes(), true);
        let frn = findx2_windows::file_frn_of_path(&p).expect("FRN");
        items.push(item_for(frn, 1, &vol_key, &p, old_secs));
    }
    std::env::set_var("FINDX_BULK_READ", "1");
    let cdir = case.path().join("content");
    std::fs::create_dir_all(&cdir).unwrap();
    let mut st = BuildStats::default();
    build_from_plan(&items, &cdir, true, &mut st, true, None, |_| true).unwrap();
    std::env::remove_var("FINDX_BULK_READ");
    assert_eq!(st.extracted as usize, n, "{st:?}");
    assert_eq!(st.bulk_reads, 0, "拥挤目录应跳过 bulk");
    assert!(
        st.bulk_fallback_reasons.iter().any(|r| r == "crowded_dir"),
        "{:?}",
        st.bulk_fallback_reasons
    );
    assert_eq!(search_count(&cdir, "crowdedmarker"), 1000.min(n));
}

/// 10 万文件 A/B 吞吐基准（ignored；手动 `--ignored --nocapture` 运行，数字归档到 docs/bench-w0.md）。
#[test]
#[ignore]
fn w4_bulk_ab_bench_100k() {
    let n: usize = std::env::var("FINDX_W4_BENCH_FILES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    let per_dir = 250usize; // <500，避免落入拥挤目录规则
    let case = tempfile::tempdir().unwrap();
    // 可选：宿主机系统盘紧张时把内容索引输出单独放别的盘（语料仍在 TEMP 盘）。
    let index_root = std::env::var("FINDX_W4_INDEX_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| case.path().to_path_buf());
    let root = case.path().join("vol");
    let vol_key: String = case
        .path()
        .to_str()
        .unwrap()
        .chars()
        .take(2)
        .collect::<String>()
        .to_ascii_uppercase();
    let old_secs = unix_secs(old_time());
    let mut items = Vec::with_capacity(n);
    let t_create = std::time::Instant::now();
    for i in 0..n {
        let d = root.join(format!("d{:03}", i / per_dir));
        if i % per_dir == 0 {
            std::fs::create_dir_all(&d).unwrap();
        }
        let p = d.join(format!("f_{i:06}.txt"));
        let body = format!(
            "findx bulk bench 文件 {i} bulkbenchmark lorem ipsum dolor sit amet padding {}",
            "x".repeat(i % 64)
        );
        // 单句柄完成写内容 + 设旧 mtime + 取 metadata（FRN 用 file_index）：HDD 上创建 10 万文件快 ~3×。
        use std::io::Write as _;
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old_time())).unwrap();
        drop(f);
        let frn = findx2_windows::file_frn_of_path(&p).expect("FRN");
        let md = std::fs::metadata(&p).unwrap();
        items.push(PlanItem {
            frn,
            dir_frn: 1,
            volume_key: vol_key.clone(),
            path: p.display().to_string(),
            mtime: old_secs,
            size: md.len(),
            attrs: md.file_attributes(),
            tags: Vec::new(),
        });
    }
    eprintln!(
        "W4 bench corpus: {n} files created in {:.1}s",
        t_create.elapsed().as_secs_f64()
    );

    let mut run = |bulk: &str| -> (f64, BuildStats) {
        std::env::set_var("FINDX_BULK_READ", bulk);
        let cdir = index_root.join(format!("content_{bulk}_{}", std::process::id()));
        std::fs::create_dir_all(&cdir).unwrap();
        let mut st = BuildStats::default();
        let t = std::time::Instant::now();
        build_from_plan(&items, &cdir, true, &mut st, true, None, |_| true).unwrap();
        let secs = t.elapsed().as_secs_f64();
        (secs, st)
    };
    let (off_s, st_off) = run("0");
    let (on_s, st_on) = run("1");
    std::env::remove_var("FINDX_BULK_READ");
    let speedup = off_s / on_s.max(1e-9);
    let on_mb_s = st_on.bulk_bytes as f64 / 1048576.0 / on_s.max(1e-9);
    eprintln!(
        "W4 A/B {n} files: off={off_s:.2}s ({} docs/s) on={on_s:.2}s ({} docs/s) speedup={speedup:.2}x bulk_reads={} bulk_bytes={} bulk_fallbacks={} bulk_MB/s={on_mb_s:.1} off_failed={} on_failed={}",
        st_off.extracted as f64 / off_s.max(1e-9),
        st_on.extracted as f64 / on_s.max(1e-9),
        st_on.bulk_reads,
        st_on.bulk_bytes,
        st_on.bulk_fallbacks,
        st_off.failed,
        st_on.failed
    );
    assert_eq!(st_off.extracted, st_on.extracted, "A/B 不漏文件");
    assert_eq!(st_on.failed, 0);
    // 正确性门槛恒过；吞吐门槛（≥1.5×）在下面的断言里显式校验并记录真实数字。
    assert!(
        speedup >= 1.5,
        "W4 验收要求 10 万文件 bulk ≥1.5×，实测 {speedup:.2}x (off={off_s:.2}s on={on_s:.2}s)"
    );
    // 抽查：off/on 都可搜到标记词
    assert_eq!(
        search_count(&index_root.join(format!("content_0_{}", std::process::id())), "bulkbenchmark"),
        search_count(&index_root.join(format!("content_1_{}", std::process::id())), "bulkbenchmark")
    );
    let _ = doc_key(&vol_key, 1);
}