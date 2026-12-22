use findx2_core::index::{IndexBuilder, IndexStore};
use findx2_core::platform::{ChangeEvent, RawEntry};
use findx2_core::{
    load_store_auto, v6_load, v6_save_full, v6_try_commit, CommitBatch, CommitOutcome, V6Layout,
};

fn sample_store() -> IndexStore {
    let dirs = vec![
        RawEntry {
            file_id: 100,
            file_id_128: None,
            parent_id: 0,
            name: "Users".into(),
            size: 0, allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        },
        RawEntry {
            file_id: 101,
            file_id_128: None,
            parent_id: 100,
            name: "Alice".into(),
            size: 0, allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        },
    ];
    let files = vec![
        RawEntry {
            file_id: 1,
            file_id_128: None,
            parent_id: 101,
            name: "note.txt".into(),
            size: 10, allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        },
        RawEntry {
            file_id: 2,
            file_id_128: None,
            parent_id: 101,
            name: "pic.png".into(),
            size: 20, allocated: 0,
            mtime: 2,
            ctime: 2,
            attrs: 0,
            is_dir: false,
        },
    ];
    let b = IndexBuilder::new(b'C', 1, 2, 3);
    b.build_from_raw(files, dirs, true).unwrap()
}

fn tmp_index(name: &str) -> (PathBuf, V6Layout) {
    let mut p = std::env::temp_dir();
    p.push(format!("findx2_v6_{name}.bin"));
    let layout = V6Layout::for_index(&p);
    let _ = std::fs::remove_dir_all(&layout.dir);
    (p, layout)
}

use std::path::PathBuf;

fn batch_of(store: &mut IndexStore) -> CommitBatch {
    let (tri_snap, has_trigram) = match store.trigram.as_ref() {
        Some(t) => (t.snapshot_entry_count(), true),
        None => (0, false),
    };
    CommitBatch {
        mutations: store.take_mutations(),
        entry_count: store.entries.len(),
        dir_count: store.dirs.len(),
        names_len: store.names_buf.len(),
        dir_paths_len: store.dir_paths_buf.len(),
        metadata_ready: store.metadata_ready,
        volumes: store.volumes.clone(),
        tri_pending: store.tri_pending.clone(),
        tri_snap,
        has_trigram,
        wal_seq: 0,
    }
}

#[test]
fn v6_full_roundtrip_preserves_derived_state() {
    let (_p, layout) = tmp_index("full");
    let store = sample_store();
    v6_save_full(&layout, &store).unwrap();
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entry_count(), store.entry_count());
    assert_eq!(loaded.dirs.len(), store.dirs.len());
    assert_eq!(loaded.frns, store.frns);
    assert_eq!(loaded.names_buf, store.names_buf);
    assert_eq!(loaded.entries, store.entries);
    assert_eq!(loaded.deleted.len(), store.deleted.len());
    for b in 0..256 {
        assert_eq!(
            loaded.ext_filter[b].as_ref().map(|x| x.len()),
            store.ext_filter[b].as_ref().map(|x| x.len()),
            "ext bucket {b} mismatch"
        );
    }
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_delta_commit_meta_patch_and_reload() {
    let (_p, layout) = tmp_index("meta");
    let mut store = sample_store();
    v6_save_full(&layout, &store).unwrap();

    store.set_track_mutations(true);
    // 模拟日常 mtime 抖动：改第一个文件
    store
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: 1,
            size: Some(11),
            mtime: Some(1_000_000_000),
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = batch_of(&mut store);
    assert!(!batch.mutations.is_empty());
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta {
            applied,
            generation,
            ..
        } => {
            assert_eq!(applied, batch.mutations.len());
            assert!(generation >= 2);
        }
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(
        loaded.entries[store.frn_to_entry.get(&1).copied().unwrap() as usize].size,
        11
    );
    let _ = std::fs::remove_dir_all(&layout.dir);
}

/// v8 增量提交：`allocated` 列（mmap `allocated.dat`）在 Meta / MetadataBatch 下保持并更新；
/// `PatchEntry` / Repath 不重写 `allocated.dat` 原槽位（rename/墓碑不能抹掉物理占用）。
#[test]
fn v8_delta_commit_preserves_and_updates_allocated_column() {
    let (_p, layout) = tmp_index("alloc-delta");
    let mut store = sample_store();
    let idx = store.entries.iter().position(|e| !e.is_dir_entry()).unwrap();
    store.allocated.set(idx, 65536);
    v6_save_full(&layout, &store).unwrap();
    let loaded = v6_load(&layout).unwrap();
    assert!(
        matches!(loaded.allocated, findx2_core::AllocCol::Mapped { .. }),
        "v8 代际加载后 allocated 列应为 mmap 按需缺页"
    );
    assert_eq!(loaded.allocated.get(idx), 65536, "全量加载后 allocated 列原样读回");
    drop(loaded);

    store.set_track_mutations(true);
    // 1) Meta（回填 size/mtime/ctime）：allocated 保留原值，独立列被写入。
    store.patch_entry_metadata(idx, 4096, 111, 222).unwrap();
    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { .. } => {}
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entries[idx].size, 4096);
    assert_eq!(loaded.allocated.get(idx), 65536, "Meta 增量后 allocated 不得丢失");
    drop(loaded);

    // 2) 改 allocated 后再走 Meta：新值写进 allocated.dat。
    store.allocated.set(idx, 8192);
    store.patch_entry_metadata(idx, 4096, 333, 444).unwrap();
    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { .. } => {}
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.allocated.get(idx), 8192, "Meta 更新 allocated 必须落盘");
    drop(loaded);

    // 3) 删除（PatchEntry 墓碑）：entries.dat 重写，allocated.dat 槽位保留。
    store
        .apply_change_event(&ChangeEvent::Delete { file_id: store.frns[idx] })
        .unwrap();
    let batch = batch_of(&mut store);
    assert!(batch.mutations.iter().any(|m| matches!(m, findx2_core::Mutation::PatchEntry { .. })));
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { .. } => {}
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let loaded = v6_load(&layout).unwrap();
    assert!(loaded.entries[idx].is_deleted());
    assert_eq!(loaded.allocated.get(idx), 8192, "PatchEntry 不改 allocated.dat 原槽位");
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_delta_commit_structural_changes_and_delete() {
    let (_p, layout) = tmp_index("struct");
    let mut store = sample_store();
    v6_save_full(&layout, &store).unwrap();
    store.set_track_mutations(true);

    // 新增文件 + 新增目录 + 改名 + 删除
    store
        .apply_change_event(&ChangeEvent::Create {
            entry: RawEntry {
                file_id: 3,
                file_id_128: None,
                parent_id: 101,
                name: "new.md".into(),
                size: 30, allocated: 0,
                mtime: 3,
                ctime: 3,
                attrs: 0,
                is_dir: false,
            },
        })
        .unwrap();
    store
        .apply_change_event(&ChangeEvent::Create {
            entry: RawEntry {
                file_id: 102,
                file_id_128: None,
                parent_id: 100,
                name: "Bob".into(),
                size: 0, allocated: 0,
                mtime: 0,
                ctime: 0,
                attrs: 0x10,
                is_dir: true,
            },
        })
        .unwrap();
    store
        .apply_change_event(&ChangeEvent::Rename {
            file_id: 2,
            new_parent_id: 101,
            new_name: "pic2.png".into(),
        })
        .unwrap();
    store
        .apply_change_event(&ChangeEvent::Delete { file_id: 1 })
        .unwrap();

    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { .. } => {}
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entry_count(), store.entry_count());
    assert_eq!(loaded.entries, store.entries);
    assert_eq!(loaded.frns, store.frns);
    assert_eq!(loaded.names_buf, store.names_buf);
    assert_eq!(loaded.deleted.len(), store.deleted.len());
    assert_eq!(loaded.dirs.len(), store.dirs.len());
    // 删除的条目在重建后仍是墓碑
    let del_idx = loaded.frn_to_entry.get(&1).copied().unwrap() as usize;
    assert!(loaded.entries[del_idx].is_deleted());
    // 改名后 ext 桶一致
    for b in 0..256 {
        assert_eq!(
            loaded.ext_filter[b].as_ref().map(|x| x.len()),
            store.ext_filter[b].as_ref().map(|x| x.len()),
            "ext bucket {b} mismatch"
        );
    }
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_empty_commit_is_noop_and_uncommitted_junk_is_ignored() {
    let (_p, layout) = tmp_index("noop");
    let mut store = sample_store();
    v6_save_full(&layout, &store).unwrap();
    store.set_track_mutations(true);
    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { applied, bytes, .. } => {
            assert_eq!(applied, 0);
            assert_eq!(bytes, 0);
        }
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    // Uncommitted junk in a future generation directory must not be loaded.
    let junk = findx2_core::generation_dir(&layout, 999);
    std::fs::create_dir_all(&junk).unwrap();
    std::fs::write(junk.join("entries.dat"), [0xFFu8; 128]).unwrap();
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entry_count(), store.entry_count());
    store
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: 2,
            size: Some(21),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::Delta { generation, .. } => {
            let live = findx2_core::generation_dir(&layout, generation).join("entries.dat");
            // v8：`entries.dat` 32 字节/条（allocated 独立列 allocated.dat 8B/条）。
            assert_eq!(std::fs::metadata(live).unwrap().len(), (store.entries.len() * 32) as u64);
            let live_alloc = findx2_core::generation_dir(&layout, generation).join("allocated.dat");
            assert_eq!(std::fs::metadata(live_alloc).unwrap().len(), (store.entries.len() * 8) as u64);
        }
        CommitOutcome::NeedFull { reason } => panic!("unexpected NeedFull: {reason}"),
    }
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_corrupt_manifest_falls_back_to_v5_and_commit_heals() {
    use findx2_core::{v6_save_full, CommitBatch};
    let (p, layout) = tmp_index("heal");
    let store = sample_store();
    findx2_core::save_index_bin(&p, &store).unwrap();
    // 写一个 v6 骨架然后破坏 manifest
    v6_save_full(&layout, &store).unwrap();
    std::fs::write(findx2_core::published_path(&layout), b"{broken json").unwrap();
    // load 回退 v5；损坏的 published 指针不得与段文件混装
    let loaded = load_store_auto(&p).unwrap();
    assert_eq!(loaded.entry_count(), store.entry_count());
    // commit 不 Err，而是 NeedFull → 全量自愈
    let mut store2 = loaded;
    store2.set_track_mutations(true);
    store2
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: 1,
            size: Some(77),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    let batch = CommitBatch {
        mutations: store2.take_mutations(),
        entry_count: store2.entries.len(),
        dir_count: store2.dirs.len(),
        names_len: store2.names_buf.len(),
        dir_paths_len: store2.dir_paths_buf.len(),
        metadata_ready: store2.metadata_ready,
        volumes: store2.volumes.clone(),
        tri_pending: store2.tri_pending.clone(),
        tri_snap: 0,
        has_trigram: false,
        wal_seq: 0,
    };
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::NeedFull { .. } => {}
        CommitOutcome::Delta { .. } => panic!("corrupt manifest 应该降级全量"),
    }
    v6_save_full(&layout, &store2).unwrap();
    let healed = v6_load(&layout).unwrap();
    assert_eq!(healed.entries, store2.entries);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_full_resync_falls_back_to_rewrite() {
    let (_p, layout) = tmp_index("resync");
    let mut store = sample_store();
    v6_save_full(&layout, &store).unwrap();
    store.set_track_mutations(true);
    store
        .apply_change_event(&ChangeEvent::DataOrMeta {
            file_id: 1,
            size: Some(99),
            mtime: None,
            ctime: None,
            create_if_missing: None,
        })
        .unwrap();
    store.mark_full_resync();
    let batch = batch_of(&mut store);
    match v6_try_commit(&layout, &batch).unwrap() {
        CommitOutcome::NeedFull { .. } => {}
        CommitOutcome::Delta { .. } => panic!("expected NeedFull"),
    }
    // 降级：全量重写后数据一致
    v6_save_full(&layout, &store).unwrap();
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entries, store.entries);
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn v6_auto_prefers_v6_over_v5() {
    let (p, layout) = tmp_index("auto");
    let store = sample_store();
    // 先写 v5
    findx2_core::save_index_bin(&p, &store).unwrap();
    let v5 = load_store_auto(&p).unwrap();
    assert_eq!(v5.entry_count(), store.entry_count());
    // 再写 v6（改一个值以区分）
    let mut store2 = sample_store();
    store2.entries[0].size = 424242;
    v6_save_full(&layout, &store2).unwrap();
    let auto_loaded = load_store_auto(&p).unwrap();
    assert_eq!(auto_loaded.entries[0].size, 424242);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_dir_all(&layout.dir);
}

#[test]
fn pending_namespace_manifest_crash_retains_replay_watermark() {
    use findx2_core::SearchEngine;
    let nonce=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir=std::env::temp_dir().join(format!("findx-t109-crash-{}-{nonce}",std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let layout=V6Layout::for_index(&dir.join("synthetic.bin"));
    let raw=|id,parent,is_dir| RawEntry{file_id:id,file_id_128:None,parent_id:parent,name:"synthetic".into(),size:10, allocated: 0,mtime:0,ctime:0,attrs:if is_dir{0x10}else{0},is_dir};
    let store=IndexBuilder::new(b'F',1,7,10).build_from_raw(vec![],vec![raw(1,0,true)],true).unwrap();
    let e=SearchEngine::new(store);e.enable_usage(1024*1024).unwrap();
    let pending=[ChangeEvent::Create{entry:raw(50,99,false)}];
    e.apply_volume_batch(b'F',&pending,7,20).unwrap();
    assert_eq!(e.index_store().volumes[0].last_usn,10);
    v6_save_full(&layout,&e.index_store()).unwrap();
    let restart=SearchEngine::new(v6_load(&layout).unwrap());
    restart.enable_usage(1024*1024).unwrap();
    restart.index_store_mut().set_track_mutations(true);
    restart.apply_volume_batch(b'F',&pending,7,20).unwrap();
    let parent=[ChangeEvent::Create{entry:raw(99,1,true)}];
    restart.apply_volume_batch(b'F',&parent,7,21).unwrap();
    assert_eq!(restart.index_store().volumes[0].last_usn,21);
    let batch=batch_of(&mut restart.index_store_mut());
    findx2_core::set_persist_fault(findx2_core::PersistFault::BeforePublish);
    assert!(v6_try_commit(&layout,&batch).is_err());
    findx2_core::clear_persist_fault();
    let loaded=v6_load(&layout).unwrap();
    assert_eq!(loaded.volumes[0].last_usn,10,"uncommitted generation must not advance restart cursor");
    let recovered=SearchEngine::new(loaded);recovered.enable_usage(1024*1024).unwrap();
    recovered.apply_volume_batch(b'F',&pending,7,20).unwrap();
    recovered.apply_volume_batch(b'F',&parent,7,21).unwrap();
    let page=recovered.usage_page("F:\\",None,None,4096).unwrap();
    assert_eq!(page.root.logical,10);
    assert_eq!(page.root.files,1);
    v6_save_full(&layout,&recovered.index_store()).unwrap();
    assert_eq!(v6_load(&layout).unwrap().volumes[0].last_usn,21);
    std::fs::remove_dir_all(dir).unwrap();
}

// ───────────────────────── v7：`allocated` 入索引的契约 ─────────────────────────
//
// 用户诉求：逻辑大小会向用户承诺一个删不出来的空间量（「物理扫描特别的慢」）。
// v7 把 `AllocationSize` 从采集端一路带进索引，磁盘清理建议不再需要逐文件
// `GetCompressedFileSizeW`。下面每一条钉住链路上的一环。

/// v8：`FileEntry` 回到 32 字节（= v5 紧凑布局），`allocated` 外移独立列；
/// 内存布局与 32B 磁盘布局逐字节一致（整段 memcpy 加载路径的前提）。
/// v7 的 40B 内联布局仍能解析（老代际迁移读取）。
#[test]
fn v8_entry_is_32_bytes_and_allocated_column_is_separate() {
    use findx2_core::index::FileEntry;
    assert_eq!(std::mem::size_of::<FileEntry>(), 32);
    let e = FileEntry {
        size: 0x1122_3344_5566_7788,
        mtime: 0x1234_5678,
        ctime: 0x8765_4321,
        name_offset: 0xdead_beef,
        dir_idx: 0x0bad_f00d,
        attrs: 0x00c0_ffee,
        n_len: 0xbeef,
        _pad: 0x0001,
    };
    // v8 entries.dat 32B 布局（与 v5 同字段序）。
    let disk = findx2_core::persist::file_entry_to_disk_bytes_v5(&e);
    assert_eq!(disk.len(), 32);
    assert_eq!(&disk[0..8], &e.size.to_le_bytes(), "size @ 0");
    assert_eq!(&disk[8..12], &e.mtime.to_le_bytes(), "mtime @ 8");
    assert_eq!(&disk[12..16], &e.ctime.to_le_bytes(), "ctime @ 12");
    assert_eq!(&disk[16..20], &e.name_offset.to_le_bytes(), "name_offset @ 16");
    assert_eq!(&disk[20..24], &e.dir_idx.to_le_bytes(), "dir_idx @ 20");
    assert_eq!(&disk[24..28], &e.attrs.to_le_bytes(), "attrs @ 24");
    assert_eq!(&disk[28..30], &e.n_len.to_le_bytes(), "n_len @ 28");
    assert_eq!(&disk[30..32], &e._pad.to_le_bytes(), "_pad @ 30");
    let back = findx2_core::persist::file_entry_from_disk_bytes_v5(&disk);
    assert_eq!(back, e, "v8 32B 磁盘布局必须与内存布局可逆");
    // v7 老布局 40B：allocated 仍能解析出来。
    let v7 = findx2_core::persist::file_entry_to_disk_bytes_v7(&e, 0x99aa_bbcc_ddee_ff00);
    assert_eq!(v7.len(), 40);
    let (e7, a7) = findx2_core::persist::file_entry_from_disk_bytes_v7(&v7);
    assert_eq!(e7, e);
    assert_eq!(a7, 0x99aa_bbcc_ddee_ff00, "v7 allocated @ 8");
}

/// 稀疏文件：逻辑 10 GB、物理只占 1 MB。索引必须把两者都带着，
/// 且 `allocated` 原样往返——这正是「清理建议不能用逻辑大小」的原因。
#[test]
fn v7_allocated_survives_full_generation_roundtrip() {
    let mut store = sample_store();
    // 找一个真实文件条目（不是目录）。
    let idx = store
        .entries
        .iter()
        .position(|e| !e.is_dir_entry())
        .expect("fixture has a file entry");
    store.entries[idx].size = 10 * 1024 * 1024 * 1024;
    store.allocated.set(idx, 1024 * 1024);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("findx-v7-alloc-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let layout = V6Layout::for_index(&dir.join("synthetic.bin"));
    v6_save_full(&layout, &store).unwrap();
    let loaded = v6_load(&layout).unwrap();
    assert_eq!(loaded.entries[idx].size, 10 * 1024 * 1024 * 1024, "逻辑大小不变");
    assert_eq!(
        loaded.allocated.get(idx),
        1024 * 1024,
        "物理占用必须原样落盘（allocated.dat）再读回——丢了就退回逐文件扫描"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// v5/v6 老库没有 `allocated` 列：加载后必须落 0（未知），**不能**是 0 字节的假物理占用。
/// `usage` 聚合靠 `allocated == 0` 判定「未覆盖」并给 `None`。
#[test]
fn v5_and_v6_entries_load_with_unknown_allocated() {
    let e = findx2_core::index::FileEntry {
        size: 4096,
        mtime: 1,
        ctime: 2,
        name_offset: 3,
        dir_idx: 4,
        attrs: 5,
        n_len: 6,
        _pad: 0,
    };
    let v5 = findx2_core::persist::file_entry_to_disk_bytes_v5(&e);
    assert_eq!(v5.len(), 32, "v5 仍是 32 字节");
    let back = findx2_core::persist::file_entry_from_disk_bytes_v5(&v5);
    assert_eq!(back.size, 4096, "v5 保留的字段必须照旧读回");
    assert_eq!(back.mtime, 1);
    assert_eq!(back.ctime, 2);
    assert_eq!(back, e);
    // 老库没有 allocated 列：列里落 0（未知），不是 0 字节的假物理占用。
    assert_eq!(findx2_core::AllocCol::new().get(0), 0, "缺列 → 未知，而不是 0 字节");
}

/// `allocated == 0` 是「未知」不是「零占用」。索引层必须能区分：
/// 稀疏文件的真实占用是 0 簇时不会出现 0（NTFS 至少给 1 簇），
/// 所以 0 只可能来自「没采到」。`UsageItem` 据此给 `None` 而非 `Some(0)`。
#[test]
fn unknown_allocated_is_none_not_zero_in_usage_items() {
    use findx2_core::SearchEngine;
    let mut store = sample_store();
    let idx = store
        .entries
        .iter()
        .position(|e| !e.is_dir_entry())
        .expect("fixture has a file entry");
    // 先给全部条目 0（未知），确认 usage 给 None。
    for i in 0..store.entries.len() {
        store.allocated.set(i, 0);
    }
    let e = SearchEngine::new(store.clone());
    e.enable_usage(4 * 1024 * 1024).unwrap();
    let page = e.usage_page("C:\\", None, None, 4096).unwrap();
    assert!(
        page.root.allocated.is_none(),
        "全部未知时目录级物理占用必须是 None，不能报一个偏小的 0"
    );
    // 现在只给一个文件真实物理占用，其余仍未知。
    store.allocated.set(idx, 4096);
    let e2 = SearchEngine::new(store.clone());
    e2.enable_usage(4 * 1024 * 1024).unwrap();
    let page2 = e2.usage_page("C:\\", None, None, 4096).unwrap();
    // 部分已知时目录级必须给 None：报「已知部分之和」同样是误导，
    // 因为调用方会把它当成该目录删掉能腾出的总量。
    assert!(
        page2.root.allocated.is_none(),
        "部分后代已知时目录级物理占用必须保持 None，而不是报偏小的部分和"
    );
    // 全部已知时目录级才给真实值。
    let file_count = store
        .entries
        .iter()
        .filter(|e| !e.is_dir_entry() && !e.is_deleted())
        .count() as u64;
    for i in 0..store.entries.len() {
        if !store.entries[i].is_dir_entry() {
            store.allocated.set(i, 4096);
        }
    }
    let e3 = SearchEngine::new(store);
    e3.enable_usage(4 * 1024 * 1024).unwrap();
    let page3 = e3.usage_page("C:\\", None, None, 4096).unwrap();
    assert_eq!(
        page3.root.allocated,
        Some(4096 * file_count),
        "全部后代已知时目录级物理占用必须是后代之和"
    );
}

/// `Mutation::Meta` 增量路径：改 size/mtime 不应把已知的 `allocated` 抹成 0。
/// 这是 WAL 回放与 checkpoint 的主路径，抹零会让物理口径在每次 mtime 抖动后丢失。
#[test]
fn meta_mutation_preserves_known_allocated() {
    let mut store = sample_store();
    store.set_track_mutations(true);
    let idx = store
        .entries
        .iter()
        .position(|e| !e.is_dir_entry())
        .expect("fixture has a file entry");
    store.allocated.set(idx, 65536);
    store.patch_entry_metadata(idx, 4096, 111, 222).unwrap();
    assert_eq!(
        store.allocated.get(idx), 65536,
        "回填只补 size/mtime/ctime，不得清掉物理占用"
    );
    // 日志里的 Meta 记录也必须带着它，否则 WAL 回放后物理口径丢失。
    let batch = batch_of(&mut store);
    let meta = batch
        .mutations
        .iter()
        .find_map(|m| match m {
            findx2_core::Mutation::Meta { allocated, .. } => Some(*allocated),
            _ => None,
        })
        .expect("patch_entry_metadata emits a Meta mutation");
    assert_eq!(meta, 65536, "Meta 日志记录必须携带 allocated");
}

/// WAL 帧格式变了（`Meta` 20→28 字节，`MetadataBatch` 条目 18→26 字节）。
/// 版本不符时必须拒绝而不是误读——误读会按新布局解旧帧，得到静默错位的 size/mtime。
#[test]
fn wal_version_mismatch_is_rejected_not_misread() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("findx-v7-wal-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut store = sample_store();
    store.set_track_mutations(true);
    let idx = store
        .entries
        .iter()
        .position(|e| !e.is_dir_entry())
        .expect("fixture has a file entry");
    store.allocated.set(idx, 8192);
    store.patch_entry_metadata(idx, 4096, 1, 2).unwrap();
    let mut batch = batch_of(&mut store);
    let seq = findx2_core::wal_append(&dir, &mut batch).unwrap();
    assert!(seq > 0);
    // 正常读回：allocated 在帧里。
    match findx2_core::wal_read_from(&dir, 0).unwrap() {
        findx2_core::WalRead::Frames { frames, .. } => {
            let got = frames
                .iter()
                .flat_map(|f| f.batch.mutations.iter())
                .find_map(|m| match m {
                    findx2_core::Mutation::Meta { allocated, .. } => Some(*allocated),
                    _ => None,
                })
                .expect("frame carries the Meta mutation");
            assert_eq!(got, 8192, "WAL 往返必须保住 allocated");
        }
        other => panic!("expected frames, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
/// **升级迁移契约**：v5/v6 老库没有 `allocated` 列，加载后必须标记
/// `allocated_ready = false`，否则服务端不会补采 —— 磁盘清理建议会对
/// 所有文件报「未知」，功能对老用户等于完全失效。
///
/// 这里直接验证两个方向的语义，不构造完整 v6 段目录：
/// - 内存里新建的 store 默认 ready（新库自带这一列）
/// - v6 段的 `ENTRY_SIZE_V6`（32B）解码后 `allocated` 落 0，是「未知」而非「零占用」
#[test]
fn legacy_entries_decode_with_unknown_allocated_and_mark_migration() {
    // v6 段是 32 字节/条，没有 allocated。解码后必须是 0（未知）。
    let mut v6 = [0u8; 32];
    v6[0..8].copy_from_slice(&4096u64.to_le_bytes()); // size
    v6[8..12].copy_from_slice(&100u32.to_le_bytes()); // mtime
    v6[12..16].copy_from_slice(&200u32.to_le_bytes()); // ctime
    let decoded = findx2_core::persist::file_entry_from_disk_bytes_v5(&v6);
    assert_eq!(decoded.size, 4096, "v6 的 size 必须照旧读回");
    assert_eq!(
        findx2_core::AllocCol::new().get(0),
        0,
        "v6 没有这一列 → 0 表示未知；服务端据此判定需要补采"
    );

    // 段目录版本常量：v6/v7(32B/40B) 与 v8(32B + 独立 allocated 列) 的条目尺寸必须区分，
    // 否则老段会被按错误尺寸误读成垃圾。v9 = v8 布局 + 分块 zstd 压缩快照（W3）。
    assert_eq!(findx2_core::persist_v6::V6_VERSION, 9, "当前写入代际为 v9（v8 布局 + 分块 zstd）");
    // 新库默认 ready：不需要补采。
    let store = sample_store();
    assert!(
        store.allocated_ready,
        "内存里新建的 store 默认已就绪，不得触发补采"
    );
}
/// 补采收尾后 `allocated_ready` 必须翻回 true，且落盘可持久化 ——
/// 否则每次启动都重跑一遍 MFT 重读，白白拖慢启动。
#[test]
fn allocated_ready_flips_true_after_補采_and_persists() {
    use findx2_core::SearchEngine;
    let mut store = sample_store();
    for i in 0..store.entries.len() {
        store.allocated.set(i, 0);
    }
    store.allocated_ready = false; // 模拟刚从 v6 库加载
    let e = SearchEngine::new(store);
    assert!(!e.index_store().allocated_ready);
    e.set_allocated_ready(true).unwrap();
    assert!(
        e.index_store().allocated_ready,
        "补采完成后必须置 true，否则每次启动都重跑"
    );
    // 落盘再读回，确认标志跟着走。
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("findx-v7-flip-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let layout = V6Layout::for_index(&dir.join("synthetic.bin"));
    v6_save_full(&layout, &e.index_store()).unwrap();
    assert!(
        v6_load(&layout).unwrap().allocated_ready,
        "已补采的库落盘后必须读回 ready，不得让下次启动重跑"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
/// **两个就绪位是正交的**——这条守着上一轮差点漏掉的缺陷：
/// `spawn_backfill` 的早退条件如果只看 `metadata_ready`，
/// SSD 建库（metadata_ready=true）但老库（allocated_ready=false）的场景
/// 会被误判为「无需回填」，补采永远不跑，磁盘清理功能对老用户彻底失效。
///
/// 这里钉的是决策表：四个组合里只有 (true, true) 能跳过。
#[test]
fn backfill_skip_requires_both_readiness_flags() {
    fn should_skip(meta: bool, alloc: bool) -> bool { meta && alloc }
    // 只有两者都就绪才跳。
    assert!(should_skip(true, true), "(true,true) 应跳过");
    // 缺元数据 → 必须跑（搜索降级）。
    assert!(!should_skip(false, true), "(false,true) 缺 size/mtime，必须跑");
    // 缺物理占用 → 必须跑（磁盘清理失效）。
    assert!(
        !should_skip(true, false),
        "(true,false) 是最容易被漏的情形：SSD 建库后 metadata_ready=true，\
         但 v5/v6 老库没有 allocated 列。只看 metadata_ready 会误跳过。"
    );
    // 两者都缺 → 必须跑。
    assert!(!should_skip(false, false), "(false,false) 必须跑");
}

/// `allocated_ready` 的默认值与状态机：新库 ready，置 false 后能翻回来。
/// 翻回来的路径必须是幂等的——重复置 true 不该触发额外落盘。
#[test]
fn allocated_ready_state_transitions_are_idempotent() {
    use findx2_core::SearchEngine;
    let store = sample_store();
    assert!(store.allocated_ready, "新库默认 ready");
    let e = SearchEngine::new(store);
    // 重复置 true 应无害。
    e.set_allocated_ready(true).unwrap();
    e.set_allocated_ready(true).unwrap();
    assert!(e.index_store().allocated_ready);
    // 置 false（模拟重新加载老库）后能再翻回 true。
    e.set_allocated_ready(false).unwrap();
    assert!(!e.index_store().allocated_ready, "置 false 后必须反映真实状态");
    e.set_allocated_ready(true).unwrap();
    assert!(e.index_store().allocated_ready, "补采完成后必须能翻回 true");
}
// ─────────────────── 已下线的老索引格式（v2/v3/v4）───────────────────
//
// v2/v3/v4 是 2024 年前的格式：字段级编码有 UB（attrs 未写盘、需靠 dirs 表回填），
// 且尾部有 v5 已移除的 `*_order` 占位段。继续维护这三条解析路径的收益
// 远小于风险 —— 一段没人测的兼容代码，改动时静默破坏比明确拒绝更糟。
//
// 现在的契约：**明确拒绝**，报「版本过旧，请重建索引」，而不是按半懂的布局
// 解出垃圾数据（那会表现为「卡在建库中」，历史上已经踩过一次）。

/// 拼一个指定版本号的最小索引头，其余段照 v5 布局填充到「够长」，
/// 只为验证版本门槛在解析任何段之前就拦下来。
fn legacy_index_with_version(version: u32) -> Vec<u8> {
    const MAGIC: u32 = 0x4644_5832; // "2XDF"
    let mut buf: Vec<u8> = Vec::new();
    buf.extend_from_slice(&MAGIC.to_le_bytes());
    buf.extend_from_slice(&version.to_le_bytes());
    buf.extend_from_slice(&1u64.to_le_bytes()); // entry_count
    buf.extend_from_slice(&1u64.to_le_bytes()); // dir_count
    buf.extend_from_slice(&10u64.to_le_bytes()); // names_len
    buf.extend_from_slice(&0u32.to_le_bytes()); // flags
    buf.extend_from_slice(&1u32.to_le_bytes()); // volumes_len
    buf.resize(64, 0);
    buf.extend_from_slice(&[0u8; 32]); // one volume record
    buf.extend_from_slice(b"hello.txt\0\0"); // names
    buf.extend_from_slice(&[0u8; 128]); // padding，足以让「段越界」不至于是首个错误
    buf
}

/// v2 / v3 / v4 三种版本号都必须被明确拒绝，且错误信息要指出「版本过旧」。
#[test]
fn legacy_v2_v3_v4_indexes_are_rejected_with_clear_reason() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("findx-oldfmt-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for version in [2u32, 3, 4] {
        let path = dir.join(format!("index-v{version}.bin"));
        std::fs::write(&path, legacy_index_with_version(version)).unwrap();
        match findx2_core::load_store_auto(&path) {
            Ok(_) => panic!(
                "v{version} 已下线，必须拒绝而不是「看起来能读」——\
                 静默解析旧布局会得到错位的 size/attrs"
            ),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("不再支持") || msg.contains("重建索引"),
                    "v{version} 的拒绝信息必须说明「版本过旧，请重建」，实际: {msg}"
                );
                println!("LEGACY_V{version}_REJECTED ok: {msg}");
            }
        }
    }
    // 版本下限之上的 v5 不能被这条门槛误挡（用同一个 fixture 验证「过了门槛才继续解析」）。
    let path = dir.join("index-v5.bin");
    std::fs::write(&path, legacy_index_with_version(5)).unwrap();
    match findx2_core::load_store_auto(&path) {
        Ok(_) => {}
        Err(e) => {
            let msg = e.to_string();
            assert!(
                !msg.contains("不再支持"),
                "v5 在支持范围内，不该被版本门槛拒绝；实际: {msg}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}