//! W3：v9 分块 zstd 压缩快照（v8 布局 + 块索引/校验）、并行解压、增量重基与 v7 迁移。
use findx2_core::index::{IndexBuilder, IndexStore};
use findx2_core::persist::file_entry_to_disk_bytes_v7;
use findx2_core::persist_v6::{V6Layout, V6Manifest, V6Volume};
use findx2_core::platform::RawEntry;
use findx2_core::{
    generation_dir, published_path, read_published, save_index_bin, v6_load, v6_save_full,
    v6_try_commit, ChangeEvent, CommitBatch, CommitOutcome, SearchEngine, SearchOptions,
};
use std::path::{Path, PathBuf};

fn tmp(label: &str) -> (PathBuf, V6Layout) {
    let dir = std::env::temp_dir().join(format!(
        "findx-v9-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let layout = V6Layout::for_index(&dir.join("index.bin"));
    (dir, layout)
}

fn raw(id: u64, parent: u64, name: &str, is_dir: bool, size: u64, allocated: u64) -> RawEntry {
    RawEntry {
        file_id: id,
        file_id_128: None,
        parent_id: parent,
        name: name.into(),
        size: if is_dir { 0 } else { size },
        allocated: if is_dir { 0 } else { allocated },
        mtime: 1_700_000_000 + id,
        ctime: 1_600_000_000 + id,
        attrs: if is_dir { 0x10 } else { 0x80 },
        is_dir,
    }
}

/// 合成多块语料：40k 条目（entries 原始 ~1.28 MB → 3 个 512KB 块），名字池 >1 MB，
/// 含长名/非 ASCII/变长后缀，覆盖块边界切分。
fn big_store() -> IndexStore {
    let dirs_raw: Vec<RawEntry> = (0..9u64).map(|i| raw(10 + i, 0, &format!("dir_{i:02}"), true, 0, 0)).collect();
    let mut files = Vec::with_capacity(40_000);
    for i in 0..40_000u64 {
        let parent = 10 + (i % 9);
        let pad = "x".repeat(4 + (i as usize % 37));
        let name = if i % 1000 == 0 {
            format!("项目资料_{i:05}_{pad}.pdf")
        } else {
            format!("file_{i:05}_{pad}{}.txt", i % 10)
        };
        files.push(raw(100_000 + i, parent, &name, false, i * 13, (i % 17) * 4096));
    }
    IndexBuilder::new(b'C', 7, 9, 10)
        .build_from_raw(files, dirs_raw, true)
        .unwrap()
}

fn batch_of(store: &mut IndexStore) -> CommitBatch {
    CommitBatch {
        mutations: store.take_mutations(),
        entry_count: store.entries.len(),
        dir_count: store.dirs.len(),
        names_len: store.names_buf.len(),
        dir_paths_len: store.dir_paths_buf.len(),
        metadata_ready: store.metadata_ready,
        volumes: store.volumes.clone(),
        tri_pending: store.tri_pending.clone(),
        tri_snap: 0,
        has_trigram: false,
        wal_seq: 0,
    }
}

fn assert_store_eq(loaded: &IndexStore, expect: &IndexStore) {
    assert_eq!(loaded.entries, expect.entries, "entries 逐条一致");
    assert_eq!(loaded.frns, expect.frns, "frns 一致");
    assert_eq!(loaded.dirs.len(), expect.dirs.len(), "dirs 数量一致");
    for (a, b) in loaded.dirs.iter().zip(expect.dirs.iter()) {
        assert_eq!(
            (a.frn, a.parent_idx, a.name_offset, a.name_len),
            (b.frn, b.parent_idx, b.name_offset, b.name_len),
            "dir 字段一致"
        );
    }
    assert_eq!(loaded.dir_path_ranges, expect.dir_path_ranges, "ranges 一致");
    assert_eq!(loaded.names_buf, expect.names_buf, "names_buf 逐字节一致");
    assert_eq!(loaded.dir_paths_buf, expect.dir_paths_buf, "dir_paths_buf 逐字节一致");
    assert_eq!(loaded.name_starts, expect.name_starts, "name_starts 派生表一致");
    assert_eq!(loaded.name_traits, expect.name_traits, "name_traits 派生表一致");
    assert_eq!(loaded.volumes.len(), expect.volumes.len());
    for i in 0..expect.entries.len() {
        assert_eq!(
            loaded.allocated.get(i),
            expect.allocated.get(i),
            "allocated[{i}] 一致"
        );
    }
}

fn dir_disk_bytes(p: &Path) -> u64 {
    let mut n = 0;
    for e in std::fs::read_dir(p).unwrap().flatten() {
        let meta = e.metadata().unwrap();
        if meta.is_dir() {
            n += dir_disk_bytes(&e.path());
        } else {
            n += meta.len();
        }
    }
    n
}

#[test]
fn v9_compressed_snapshot_roundtrip_blocks_and_size() {
    let (dir, layout) = tmp("roundtrip");
    let store = big_store();
    let raw_total = (store.entries.len() * 32
        + store.frns.len() * 8
        + store.dirs.len() * 24
        + store.dir_path_ranges.len() * 8
        + store.names_buf.len()
        + store.dir_paths_buf.len()) as u64;
    v6_save_full(&layout, &store).unwrap();
    let ptr = read_published(&layout).unwrap().unwrap();
    let gen = generation_dir(&layout, ptr.manifest.generation);
    assert_eq!(ptr.manifest.version, 9, "全量快照写入 v9 分块压缩代际");
    assert!(gen.join("entries.zst").is_file(), "entries 段为压缩容器");
    assert!(gen.join("names.zst").is_file(), "names 段为压缩容器");
    assert!(gen.join("frns.zst").is_file());
    assert!(gen.join("dirs.zst").is_file());
    assert!(gen.join("ranges.zst").is_file());
    assert!(gen.join("dirpaths.zst").is_file());
    assert!(gen.join("allocated.dat").is_file(), "allocated 列保持独立原始文件供 mmap");
    assert!(!gen.join("entries.dat").exists(), "v9 代际不写未压缩 entries.dat");

    // manifest 记录块索引摘要：entries 1.28 MB → ≥3 个 512KB 块；names 池 >1 MB → ≥2 块。
    let seg = &ptr.manifest.segments;
    let e_meta = seg.get("entries.zst").expect("manifest 记录 entries 块索引");
    assert_eq!(e_meta.raw_len, (store.entries.len() * 32) as u64);
    assert_eq!(
        e_meta.chunk_count,
        (e_meta.raw_len as usize).div_ceil(512 * 1024) as u32
    );
    assert!(e_meta.chunk_count >= 3, "entries 跨多块: {}", e_meta.chunk_count);
    let n_meta = seg.get("names.zst").expect("manifest 记录 names 块索引");
    assert_eq!(n_meta.raw_len, store.names_buf.len() as u64);
    assert!(n_meta.chunk_count >= 2, "names 跨块: {}", n_meta.chunk_count);
    assert!(seg.get("frns.zst").is_some() && seg.get("dirs.zst").is_some());
    assert!(seg.get("ranges.zst").is_some() && seg.get("dirpaths.zst").is_some());

    // 压缩后磁盘占用显著小于原始逻辑大小。
    let disk = dir_disk_bytes(&gen);
    assert!(disk < raw_total, "压缩后 {disk}B 应小于原始 {raw_total}B");
    assert!(
        disk * 10 < raw_total * 7,
        "压缩率应 ≥30%（disk={disk}, raw={raw_total}）"
    );

    // 读回逐条/逐字节等价。
    let loaded = v6_load(&layout).unwrap();
    assert_store_eq(&loaded, &store);

    // 块随机访问等价：抽查首/中/尾条目路径与名字。
    let engine = SearchEngine::new(loaded);
    let q = findx2_core::QueryParser::parse("file_12345").unwrap();
    let (hits, total) = engine.search(&q, &SearchOptions::default()).unwrap();
    assert_eq!(total, 1, "跨块后随机条目仍可搜索命中");
    assert!(hits[0].path.to_ascii_lowercase().contains("file_12345"));
    let q = findx2_core::QueryParser::parse("file_39999").unwrap();
    let (hits, total) = engine.search(&q, &SearchOptions::default()).unwrap();
    assert_eq!(total, 1);
    assert!(hits[0].path.to_ascii_lowercase().contains("file_39999"));
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn v9_delta_rebases_to_raw_v8_then_full_recompresses() {
    let (dir, layout) = tmp("delta");
    let store = big_store();
    v6_save_full(&layout, &store).unwrap();

    // 1) 在 v9 压缩基上做增量：新代际落到原始 v8 段（可原位 pwrite）。
    let mut working = v6_load(&layout).unwrap();
    working.set_track_mutations(true);
    let target = working.entries.iter().position(|e| !e.is_dir_entry()).unwrap();
    let frn = working.frns[target];
    working
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: frn,
            size: Some(987_654_321),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = batch_of(&mut working);
    let CommitOutcome::Delta { generation, .. } = v6_try_commit(&layout, &batch).unwrap() else {
        panic!("v9 压缩基应支持增量提交");
    };
    let ptr = read_published(&layout).unwrap().unwrap();
    let gen = generation_dir(&layout, generation);
    assert_eq!(ptr.manifest.version, 8, "增量产物为原始 v8 代际");
    assert!(gen.join("entries.dat").is_file());
    assert!(gen.join("names.dat").is_file());
    assert!(!gen.join("entries.zst").exists(), "增量代际不保留压缩文件");
    assert!(ptr.manifest.segments.is_empty());
    let loaded = v6_load(&layout).unwrap();
    assert_store_eq(&loaded, &working);

    // 2) 在原始 v8 基上再做一次增量（走既有 materialize 路径）。
    let mut working2 = loaded;
    working2.set_track_mutations(true);
    let target2 = working2.entries.iter().enumerate().find(|(_, e)| !e.is_dir_entry()).unwrap().0;
    let frn2 = working2.frns[target2];
    working2
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: frn2,
            size: Some(42),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = batch_of(&mut working2);
    let CommitOutcome::Delta { generation: g2, .. } = v6_try_commit(&layout, &batch).unwrap() else {
        panic!("v8 原始基应支持增量提交");
    };
    assert_eq!(read_published(&layout).unwrap().unwrap().manifest.version, 8);
    assert!(generation_dir(&layout, g2).join("entries.dat").is_file());
    assert_store_eq(&v6_load(&layout).unwrap(), &working2);

    // 3) 下一次全量快照重新压缩为 v9，读回一致。
    v6_save_full(&layout, &working2).unwrap();
    let ptr = read_published(&layout).unwrap().unwrap();
    assert_eq!(ptr.manifest.version, 9);
    assert!(generation_dir(&layout, ptr.manifest.generation).join("entries.zst").is_file());
    assert_store_eq(&v6_load(&layout).unwrap(), &working2);
    let _ = std::fs::remove_dir_all(dir);
}

fn update_published_digest(layout: &V6Layout, file_name: &str, bytes: &[u8]) {
    let p = published_path(layout);
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    let ent = v["files"].get_mut(file_name).expect("published 文件摘要项");
    ent["size"] = serde_json::json!(bytes.len() as u64);
    ent["crc32"] = serde_json::json!(crc32fast::hash(bytes));
    std::fs::write(&p, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

#[test]
fn v9_corrupt_chunk_reports_error_and_auto_falls_back_to_v5() {
    let (dir, layout) = tmp("corrupt");
    let store = big_store();
    // 同时放一份 v5 单文件只读副本（load_store_auto 的兜底）。
    save_index_bin(&layout.index_bin, &store).unwrap();
    v6_save_full(&layout, &store).unwrap();
    let ptr = read_published(&layout).unwrap().unwrap();
    let gen = generation_dir(&layout, ptr.manifest.generation);
    let zst_path = gen.join("entries.zst");
    let good = std::fs::read(&zst_path).unwrap();

    // 1) 翻末块载荷 1 bit，并同步改写 published 摘要让文件级校验通过 —— 必须由块校验拦下。
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0x80;
    std::fs::write(&zst_path, &bad).unwrap();
    update_published_digest(&layout, "entries.zst", &bad);
    let err = v6_load(&layout).err().expect("损坏块必须报错");
    assert!(err.to_string().contains("压缩段损坏"), "err={err}");
    // 自动加载回退 v5 单文件，数据无损失。
    let v5 = findx2_core::load_store_auto(&layout.index_bin).unwrap();
    assert_store_eq(&v5, &store);

    // 2) 截断容器（块表越界）同样报错。
    std::fs::write(&zst_path, &good[..good.len() - 7]).unwrap();
    let trunc = std::fs::read(&zst_path).unwrap();
    update_published_digest(&layout, "entries.zst", &trunc);
    let err = v6_load(&layout).err().expect("截断容器必须报错");
    assert!(err.to_string().contains("压缩段损坏"), "err={err}");

    // 3) 恢复文件字节但把 manifest 里的整段 crc 改坏 → 依然校验失败。
    std::fs::write(&zst_path, &good).unwrap();
    update_published_digest(&layout, "entries.zst", &good);
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(published_path(&layout)).unwrap()).unwrap();
    let crc = v["manifest"]["segments"]["entries.zst"]["crc32"].as_u64().unwrap() as u32;
    v["manifest"]["segments"]["entries.zst"]["crc32"] = serde_json::json!(crc ^ 1);
    std::fs::write(published_path(&layout), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let err = v6_load(&layout).err().expect("manifest crc 不一致必须报错");
    assert!(err.to_string().contains("压缩段损坏"), "err={err}");

    // 4) 恢复全部字节后加载成功。
    std::fs::write(&zst_path, &good).unwrap();
    update_published_digest(&layout, "entries.zst", &good);
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(published_path(&layout)).unwrap()).unwrap();
    v["manifest"]["segments"]["entries.zst"]["crc32"] = serde_json::json!(crc);
    std::fs::write(published_path(&layout), serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    assert_store_eq(&v6_load(&layout).unwrap(), &store);
    let _ = std::fs::remove_dir_all(dir);
}

/// 手工写一个 v7 扁平遗留段目录（entries.dat 40B 内联 allocated），验证：
/// v7 读取仍支持 → 首次增量提交返回 NeedFull（触发升级迁移）→ 全量快照写入 v9 压缩代际且无数据损失。
#[test]
fn v7_legacy_snapshot_migrates_to_v9_on_next_full_save() {
    let (dir, layout) = tmp("v7-migrate");
    std::fs::create_dir_all(&layout.dir).unwrap();
    // dirs: 仅一个 "Docs"（idx 0, frn 10）；entries: 目录 Docs + a.txt + b.txt。
    let names_buf = b"Docs\0a.txt\0b.txt\0";
    // names 偏移：Docs=0, a.txt=5, b.txt=11。
    let mut dirs_bytes = Vec::new();
    let mut rec = [0u8; 24];
    rec[0..8].copy_from_slice(&10u64.to_le_bytes());
    rec[8..12].copy_from_slice(&0u32.to_le_bytes());
    rec[12..16].copy_from_slice(&0u32.to_le_bytes());
    rec[16..18].copy_from_slice(&4u16.to_le_bytes());
    dirs_bytes.extend_from_slice(&rec);

    let mk = |frn: u64, dir_idx: u32, name_off: u32, name: &str, is_dir: bool, size: u64| {
        let mut e = findx2_core::FileEntry::default();
        e.size = size;
        e.name_offset = name_off;
        e.dir_idx = dir_idx;
        e.attrs = if is_dir { findx2_core::FileEntry::ATTR_IS_DIR } else { 0x80 };
        e.n_len = name.len() as u16;
        (frn, e)
    };
    let entries = vec![
        mk(10, 0, 0, "Docs", true, 0),
        mk(20, 0, 5, "a.txt", false, 111),
        mk(21, 0, 11, "b.txt", false, 222),
    ];
    let allocated = [0u64, 4096, 8192];
    let mut entries_bytes = Vec::new();
    let mut frns_bytes = Vec::new();
    for (i, (frn, e)) in entries.iter().enumerate() {
        entries_bytes.extend_from_slice(&file_entry_to_disk_bytes_v7(e, allocated[i]));
        frns_bytes.extend_from_slice(&frn.to_le_bytes());
    }
    let ranges_bytes = vec![0u8; 8];
    std::fs::write(layout.dir.join("entries.dat"), &entries_bytes).unwrap();
    std::fs::write(layout.dir.join("frns.dat"), &frns_bytes).unwrap();
    std::fs::write(layout.dir.join("dirs.dat"), &dirs_bytes).unwrap();
    std::fs::write(layout.dir.join("ranges.dat"), &ranges_bytes).unwrap();
    std::fs::write(layout.dir.join("names.dat"), names_buf).unwrap();
    std::fs::write(layout.dir.join("dirpaths.dat"), b"").unwrap();
    let manifest = V6Manifest {
        version: 7,
        generation: 1,
        entry_count: entries.len(),
        dir_count: 1,
        names_len: names_buf.len(),
        dir_paths_len: 0,
        metadata_ready: true,
        wal_seq: 0,
        segments: Default::default(),
        volumes: vec![V6Volume {
            letter: b'C',
            serial: 7,
            journal_id: 9,
            last_usn: 10,
            first_entry_idx: 0,
            root_prefix: "C:\\".into(),
            volume_id: "C".into(),
        }],
    };
    std::fs::write(
        layout.dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 1) v7 仍可读，allocated 从 40B 内联布局拆出。
    let mut loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entries.len(), 3);
    assert_eq!(loaded.entries[1].size, 111);
    assert_eq!(loaded.allocated.get(1), 4096);
    assert_eq!(loaded.allocated.get(2), 8192);
    assert!(loaded.allocated_ready, "v7 自带 allocated，加载即就绪");

    // 2) 首次增量提交：v7 代际不允许原地打补丁 → NeedFull（升级迁移）。
    loaded.set_track_mutations(true);
    loaded
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: 20,
            size: Some(555),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = batch_of(&mut loaded);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::NeedFull { .. } => {}
        CommitOutcome::Delta { .. } => panic!("v7 老代际应要求全量快照升级"),
    }

    // 3) 全量快照 → v9 压缩代际；读回数据/allocated 无损。
    v6_save_full(&layout, &loaded).unwrap();
    let ptr = read_published(&layout).unwrap().unwrap();
    assert_eq!(ptr.manifest.version, 9);
    assert!(generation_dir(&layout, ptr.manifest.generation)
        .join("entries.zst")
        .is_file());
    let migrated = v6_load(&layout).unwrap();
    assert_store_eq(&migrated, &loaded);
    assert_eq!(migrated.entries[1].size, 555);
    assert_eq!(migrated.allocated.get(1), 4096, "allocated 随迁移保留");
    let _ = std::fs::remove_dir_all(dir);
}

/// W3 冷加载/体积基准（ignored；release 下运行）：
/// `cargo test --release -p findx2-core --test v9_compressed_snapshot v9_cold_load_bench -- --ignored --nocapture --test-threads=1`
/// 可用环境变量 FINDX_W3_BENCH_ENTRIES 调整条目数（默认 200_000）。
#[test]
#[ignore]
fn v9_cold_load_bench() {
    let (dir, layout) = tmp("bench");
    let n: usize = std::env::var("FINDX_W3_BENCH_ENTRIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000);
    let dirs_n = (n / 200).max(4) as u64;
    let dirs_raw: Vec<RawEntry> = (0..dirs_n)
        .map(|i| raw(10 + i, 0, &format!("folder_{i:06}"), true, 0, 0))
        .collect();
    let mut files = Vec::with_capacity(n);
    for i in 0..n as u64 {
        let parent = 10 + (i % dirs_n);
        let name = match i % 4 {
            0 => format!("document_{i:08}_report.pdf"),
            1 => format!("IMG_{i:08}_vacation.jpg"),
            2 => format!("项目资料_{i:08}_汇总表.docx"),
            _ => format!("src_{i:08}.rs"),
        };
        files.push(raw(1_000_000 + i, parent, &name, false, i * 7, (i % 13) * 4096));
    }
    let store = IndexBuilder::new(b'C', 7, 9, 10)
        .build_from_raw(files, dirs_raw, true)
        .unwrap();
    let raw_bytes: u64 = (store.entries.len() * 32
        + store.frns.len() * 8
        + store.dirs.len() * 24
        + store.dir_path_ranges.len() * 8
        + store.names_buf.len()
        + store.dir_paths_buf.len()
        + store.entries.len() * 8) as u64;
    let t_save = std::time::Instant::now();
    v6_save_full(&layout, &store).unwrap();
    let save_ms = t_save.elapsed().as_secs_f64() * 1000.0;
    let ptr = read_published(&layout).unwrap().unwrap();
    let gen = generation_dir(&layout, ptr.manifest.generation);
    let disk = dir_disk_bytes(&gen);
    drop(store);
    let mut times = Vec::new();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let s = v6_load(&layout).unwrap();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(&s);
        drop(s);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "v9_bench entries={} raw_mb={:.1} disk_mb={:.1} ratio={:.3} save_ms={:.0} cold_load_ms=[{:.1},{:.1},{:.1}] median_ms={:.1}",
        n,
        raw_bytes as f64 / (1024.0 * 1024.0),
        disk as f64 / (1024.0 * 1024.0),
        disk as f64 / raw_bytes as f64,
        save_ms,
        times[0],
        times[1],
        times[2],
        times[1],
    );
    let _ = std::fs::remove_dir_all(dir);
}
/// 真实语料 v9 基准：`FINDX_W3_REAL_INDEX=<index.bin> FINDX_W3_REAL_OUT=<目录>`
/// `cargo test --release -p findx2-core --test v9_compressed_snapshot v9_real_corpus_bench -- --ignored --nocapture --test-threads=1`
#[test]
#[ignore]
fn v9_real_corpus_bench() {
    let src = std::env::var("FINDX_W3_REAL_INDEX").expect("FINDX_W3_REAL_INDEX");
    let out = PathBuf::from(std::env::var("FINDX_W3_REAL_OUT").expect("FINDX_W3_REAL_OUT"));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let layout = V6Layout::for_index(&out.join("index.bin"));
    let t_load = std::time::Instant::now();
    let store = findx2_core::load_store_auto(Path::new(&src)).unwrap();
    let src_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let n = store.entries.len();
    let raw_bytes: u64 = (store.entries.len() * 32
        + store.frns.len() * 8
        + store.dirs.len() * 24
        + store.dir_path_ranges.len() * 8
        + store.names_buf.len()
        + store.dir_paths_buf.len()
        + store.entries.len() * 8) as u64;
    let t_save = std::time::Instant::now();
    v6_save_full(&layout, &store).unwrap();
    let save_ms = t_save.elapsed().as_secs_f64() * 1000.0;
    let ptr = read_published(&layout).unwrap().unwrap();
    let gen = generation_dir(&layout, ptr.manifest.generation);
    let disk = dir_disk_bytes(&gen);
    drop(store);
    let mut times = Vec::new();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let s = v6_load(&layout).unwrap();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(&s);
        drop(s);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "v9_real_bench entries={} dirs={} raw_mb={:.1} disk_mb={:.1} ratio={:.3} src_v7_load_ms={:.0} save_ms={:.0} cold_load_ms=[{:.1},{:.1},{:.1}] median_ms={:.1}",
        n,
        ptr.manifest.dir_count,
        raw_bytes as f64 / (1024.0 * 1024.0),
        disk as f64 / (1024.0 * 1024.0),
        disk as f64 / raw_bytes as f64,
        src_load_ms,
        save_ms,
        times[0],
        times[1],
        times[2],
        times[1],
    );
    let _ = std::fs::remove_dir_all(&out);
}
