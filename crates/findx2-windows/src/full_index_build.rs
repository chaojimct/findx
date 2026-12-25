//! 多卷全盘建库（快速首遍或 full-stat），供 `findx2` CLI 与 `findx2-service` 共用。

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use findx2_core::{merge_index_stores, save_exclude_sidecar, IndexBuilder, IndexStore};
use rayon::prelude::*;

/// 与 CLI `index` 子命令一致的卷列表解析。
pub fn resolve_volume_list(volume: Option<String>, volumes: Option<Vec<String>>) -> Vec<String> {
    if let Some(ref vs) = volumes {
        if vs.is_empty() {
            vec![volume.unwrap_or_else(|| "C:".into())]
        } else {
            vs.clone()
        }
    } else if let Some(v) = volume {
        vec![v]
    } else {
        let mut v = crate::enumerate_local_drive_letters();
        if v.is_empty() {
            v.push("C:".into());
        }
        v
    }
}

fn write_index_progress(path: &Path, v: &serde_json::Value) -> std::io::Result<()> {
    let s = serde_json::to_string(v)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, s.as_bytes())
}

// A scan may take minutes and generate journal changes itself. The durable
// resume cursor must precede all scanning, never be sampled after metadata IO.
fn capture_before_scan<C, T, E>(
    capture: impl FnOnce() -> C,
    scan: impl FnOnce() -> std::result::Result<T, E>,
) -> std::result::Result<(C, T), E> {
    let checkpoint = capture();
    let data = scan()?;
    Ok((checkpoint, data))
}

fn index_one_volume(
    volume_trim: &str,
    full_stat: bool,
) -> findx2_core::Result<IndexStore> {
    let letter = volume_trim
        .chars()
        .find(|c| c.is_ascii_alphabetic())
        .unwrap_or('C')
        .to_ascii_uppercase() as u8;
    let serial = crate::get_volume_serial_number(volume_trim)?;
    let fs_name = crate::volume_filesystem_name(volume_trim).unwrap_or_default();
    let path_enumerated = crate::is_path_enumerated_filesystem(&fs_name);
    // FAT/exFAT 没有 USN journal，不要发必然失败的 journal ioctl；游标记 0 后，
    // service watch loop 会跳过实时监听并在健康状态中说明需重建。
    let ((journal_id, next_usn), (mut files, mut dirs)) = if path_enumerated {
        findx2_core::progress!(
            "卷 {} 为 {}：使用目录遍历全量扫描，无 USN 增量游标",
            volume_trim,
            fs_name
        );
        let scanned = if full_stat {
            crate::scan_volume(volume_trim)
        } else {
            crate::scan_volume_fast(volume_trim)
        }?;
        ((0, 0), scanned)
    } else {
        // ReFS/无 journal 卷：probe 失败不断整个建库（此前 `?` 直接让多卷构建全挂），
        // journal 游标记 0 = 该卷无增量（watch 线程会报错并进健康上报，由用户决定）。
        // P2 ReFS 审计结论：枚举有 walkdir 回退、metadata 有 OpenFileById，唯独 journal 体系
        // （USN 不可用）需要这层降级。
        // Establish a journal before capturing the pre-scan resume point, including first use.
        let _ = crate::ensure_usn_journal(volume_trim);
        capture_before_scan(
            || match crate::UsnJournalWatcher::new(volume_trim).probe() {
                Ok(usn) => (usn.journal_id, usn.next_usn),
                Err(e) => {
                    findx2_core::progress!(
                    "卷 {} USN journal 不可用（{e}，如 ReFS/未格式化 journal）：该卷建库后无增量更新",
                    volume_trim
                );
                    (0, 0)
                }
            },
            || {
                if full_stat {
                    crate::scan_volume(volume_trim)
                } else {
                    crate::scan_volume_fast(volume_trim)
                }
            },
        )?
    };
    // MFT 直读在文件属性外置（$ATTRIBUTE_LIST 指向扩展记录）或稀疏/压缩
    // 大文件上拿不到 $DATA 大小，会留下 size=0。典型：WSL 的 ext4.vhdx
    // （180GB）被记成 0，占用页整卷少算上百 GB。ATTRIBUTE_LIST 解析已经
    // 覆盖大部分，剩下的用 OpenFileById 兜底补齐（空文件会原样返回 0）。
    if path_enumerated {
        // 路径哈希不是可用于 OpenFileById 的卷文件 ID；空文件 size=0 也是合法值。
        findx2_core::progress!("卷 {} 目录元数据采集完成，跳过 FRN 兜底回填", volume_trim);
    } else {
        fill_missing_sizes(&mut files, volume_trim);
    }

    // W8 链接三态归一化：硬链接同 FRN 多路径去重；junction/symlink 目标存在则镜像、缺失降级。
    let indexed_vols: std::collections::HashSet<char> =
        [(letter as char).to_ascii_uppercase()].into_iter().collect();
    let link_stats = crate::edge::normalize_scan_links(&mut files, &mut dirs, &indexed_vols);
    if link_stats.hardlinks_dropped > 0
        || link_stats.junctions > 0
        || link_stats.symlinks > 0
    {
        findx2_core::progress!(
            "卷 {} 链接归一化：硬链接去重 {} / junction {} / symlink {}（镜像 {}，降级 {}）",
            volume_trim,
            link_stats.hardlinks_dropped,
            link_stats.junctions,
            link_stats.symlinks,
            link_stats.mirrored,
            link_stats.degraded
        );
    }
    // journal 保障已在上方 NTFS/USN 分支完成；FAT/exFAT 使用 (0,0) 游标。
    let builder = IndexBuilder::new(letter, serial, journal_id, next_usn);
    findx2_core::progress!(
        "正在构建卷 {} 的内存索引结构（百万级时排序可能需数分钟，请见下方进度）…",
        volume_trim
    );
    tracing::info!(
        "正在构建卷 {} 的内存索引结构（百万级时排序可能需数分钟）…",
        volume_trim
    );
    let _ = std::io::stderr().flush();

    let metadata_ready = metadata_is_complete(&files);
    if !metadata_ready {
        findx2_core::progress!(
            "卷 {volume_trim}：扫描未取到任何元数据（size/mtime 全 0），标记 metadata_ready=false，由 service 回填兜底"
        );
    }
    builder.build_from_raw(files, dirs, metadata_ready)
}

/// 对 MFT 直读拿不到大小（size=0）的文件按 FILE_ID 打开补齐。
///
/// 只补 size/mtime/ctime，不改变目录/拓扑；空文件打开后仍是 0，不算失败。
fn fill_missing_sizes(files: &mut [findx2_core::RawEntry], volume_trim: &str) {
    let zero: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.is_dir && e.size == 0)
        .map(|(i, _)| i)
        .collect();
    if zero.is_empty() {
        return;
    }
    let letter = volume_trim
        .chars()
        .find(|c| c.is_ascii_alphabetic())
        .unwrap_or('C')
        .to_ascii_uppercase();
    findx2_core::progress!("卷 {}：{} 个文件 size=0，OpenFileById 兜底补采…", volume_trim, zero.len());
    let ids: Vec<u64> = files.iter().map(|e| e.file_id).collect();
    let ids128: Vec<Option<[u8; 16]>> = files.iter().map(|e| e.file_id_128).collect();
    let path = format!("\\\\.\\{letter}:");
    let updates = crate::fill_metadata_by_id_pooled(&path, &ids, &ids128, &zero, None, None);
    let mut filled = 0usize;
    for (idx, size, mtime, ctime) in updates {
        if let Some(e) = files.get_mut(idx) {
            e.size = size;
            e.mtime = mtime;
            e.ctime = ctime;
            if size > 0 {
                filled += 1;
            }
        }
    }
    findx2_core::progress!("卷 {}：OpenFileById 补全 {} 个文件大小", volume_trim, filled);
}

/// 扫描结果里元数据是否完整（可直接交给搜索排序/过滤）。
///
/// ## 为什么不再是 `full_stat`
///
/// 早期 `scan_volume_fast` 只枚举 FRN/名字，size/mtime 是占位 0，所以要靠
/// `metadata_ready = full_stat` 标记「后台回填还没跑完」。
///
/// 现在 `mft.rs::scan_volume_inner` 的**两条路径都同步填满**元数据：
/// SSD 走 `NtQueryDirectoryFile` + `OpenFileById` 兜底，HDD 走 `$MFT` 直读 +
/// 未命中兜底。没有任何一条把缺口留给后台。旧等式会让「元数据已全」的索引
/// 对外报 false，连带拉起无用的回填线程、分配 overlay 内存、并让搜索走降级路径。
///
/// ## 判定语义
///
/// 「有没有取到元数据」而不是「有没有缺元数据」——空文件（size=0）是合法的，
/// 一个全是空文件的卷不该被判成未就绪。只在**一个非零值都没有**时才算缺口，
/// 那种情况才真的需要 service 回填兜底。
pub fn metadata_is_complete(files: &[findx2_core::RawEntry]) -> bool {
    files.iter().any(|f| f.size != 0 || f.mtime != 0)
}

/// 并行扫描、合并、写入 `output`；`progress_file` 与 GUI 轮询格式一致（`.indexing.json`）。
///
/// `excluded_dirs`：用户配置的排除目录（任意书写形式，内部会归一为小写反斜杠不带尾 `\`）。
/// 扫描后会按前缀剔除 `entries`（含目录），并把规范化结果写入 `<output>.exclude.json` 边车，
/// service 启动时与运行时增量都会复用同一份。
pub fn build_full_disk_index(
    output: &Path,
    full_stat: bool,
    max_scan_threads: usize,
    progress_file: Option<&Path>,
    volume: Option<String>,
    volumes: Option<Vec<String>>,
    policy: findx2_policy::IndexPolicy,
) -> findx2_core::Result<()> {
    let vol_list = resolve_volume_list(volume, volumes);
    // 元数据完整性**不再**等于 `full_stat`。
    //
    // 历史：早期 `scan_volume_fast` 只枚举 FRN/名字，size/mtime 是占位 0，
    // 所以需要 `metadata_ready = full_stat` 来标记「后台回填还没跑完」。
    //
    // 现状（`mft.rs::scan_volume_inner`）：fast 与 full-stat **两条路径都同步
    // 填满** size/mtime/ctime——SSD 走 `NtQueryDirectoryFile` + `OpenFileById`
    // 兜底，HDD 走 `$MFT` 直读 + 未命中兜底。没有任何一条把缺口留给后台。
    //
    // 所以旧等式会让「元数据已全」的索引对外报 `metadata_ready=false`，
    // 连带三处浪费：
    //   1. service 仍然拉起后台回填线程（`run.rs` 无条件 spawn）；
    //   2. `meta_overlay` 仍按 `16B × entry_count` 分配（460 万条 ≈ 74 MB）；
    //   3. 搜索走降级路径（`search.rs` 的 `if store.metadata_ready || sort_explicit`），
    //      明明数据是全的却按「可能过期」处理。
    //
    // 这里改为由扫描结果如实判定（见 `index_one_volume`）。
    let legacy_excludes = policy.legacy_excluded_dirs();
    // W8：同物理盘多卷串行（避免多卷同时扫描抢同一块磁盘 IO），不同物理盘可并行。
    // 底层盘号拿不到时各自独立成组。
    let disk_groups: Vec<Vec<String>> = crate::edge::group_volumes_by_disk(&vol_list, |v| {
        crate::physical_disk_number(v)
    });
    if vol_list.len() > 1 {
        findx2_core::progress!(
            "建库画像：{} 卷 / {} 个物理盘分组（同盘串行，跨盘并行，最大线程 {}）",
            vol_list.len(),
            disk_groups.len(),
            max_scan_threads.max(1)
        );
    }
    let threads = max_scan_threads.max(1).min(disk_groups.len().max(1));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .map_err(|e| findx2_core::Error::Platform(e.to_string()))?;

    let progress_path: std::path::PathBuf = progress_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output.with_extension("indexing.json"));

    let total_vols = vol_list.len();
    let _ = write_index_progress(
        &progress_path,
        &serde_json::json!({
            "phase": "starting",
            "volumes_total": total_vols,
            "volumes_completed": 0,
            "entries_indexed": 0u64,
            "message": format!("准备扫描 {} 个卷…", total_vols),
        }),
    );

    let progress_path = Arc::new(progress_path);
    let completed = Arc::new(AtomicUsize::new(0));
    let entries_accumulated = Arc::new(AtomicU64::new(0));

    // 启动一个进度采样线程：每 500ms 把 mft::SCAN_LIVE_ENTRIES 的实时值写入 .indexing.json，
    // 让 GUI 在卷扫描中途也能看到"已索引 X 条"持续递增。
    // SCAN_LIVE_ENTRIES 是单进程全局，本函数对一次建库唯一调用，重置后再起跑安全。
    crate::SCAN_LIVE_ENTRIES.store(0, Ordering::Relaxed);
    let ticker_stop = Arc::new(AtomicBool::new(false));
    let ticker = {
        let path_for_tick = progress_path.clone();
        let stop = ticker_stop.clone();
        let completed = completed.clone();
        let total_vols = total_vols;
        std::thread::Builder::new()
            .name("findx2-index-progress".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let live = crate::SCAN_LIVE_ENTRIES.load(Ordering::Relaxed);
                    let c = completed.load(Ordering::Relaxed);
                    let _ = write_index_progress(
                        path_for_tick.as_ref(),
                        &serde_json::json!({
                            "phase": "scanning",
                            "volumes_total": total_vols,
                            "volumes_completed": c,
                            "entries_indexed": live,
                            "message": format!(
                                "MFT 枚举中…已收录 {} 条（{}/{} 卷已完成）",
                                live, c, total_vols
                            ),
                        }),
                    );
                }
            })
            .ok()
    };

    let scan_one = |v: &String| -> findx2_core::Result<IndexStore> {
        let vol_s = v.trim();
        let r = index_one_volume(vol_s, full_stat);
        if let Ok(ref store) = r {
            let added = store.entry_count() as u64;
            let entries_so_far = entries_accumulated.fetch_add(added, Ordering::Relaxed) + added;
            let c = completed.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = write_index_progress(
                progress_path.as_ref(),
                &serde_json::json!({
                    "phase": "scanning",
                    "volumes_total": total_vols,
                    "volumes_completed": c,
                    "current_volume": vol_s,
                    "entries_indexed": entries_so_far,
                    "message": format!(
                        "卷 {} 已入索引（{}/{} 卷，累计约 {} 条）",
                        vol_s, c, total_vols, entries_so_far
                    ),
                }),
            );
        }
        r
    };

    let part: Vec<findx2_core::Result<IndexStore>> = pool.install(|| {
        disk_groups
            .par_iter()
            .flat_map_iter(|group| group.iter().map(|v| scan_one(v)))
            .collect()
    });

    // 扫描全部完成，停 ticker；后续 merging/writing 阶段进度由各自显式 write_index_progress 推送。
    ticker_stop.store(true, Ordering::Relaxed);
    if let Some(handle) = ticker {
        let _ = handle.join();
    }

    let mut stores: Vec<IndexStore> = Vec::with_capacity(part.len());
    for r in part {
        stores.push(r?);
    }

    let pre_merge_entries: u64 = stores.iter().map(|s| s.entry_count() as u64).sum();
    let _ = write_index_progress(
        progress_path.as_ref(),
        &serde_json::json!({
            "phase": "merging",
            "volumes_total": total_vols,
            "volumes_completed": total_vols,
            "entries_indexed": pre_merge_entries,
            "message": if stores.len() > 1 {
                "合并多卷索引…"
            } else {
                "整理内存索引…"
            },
        }),
    );

    let mut store = if stores.len() == 1 {
        stores.into_iter().next().expect("one volume")
    } else {
        merge_index_stores(stores)?
    };
    // 统一策略：编译并注入 store（后续 USN 增量也用它），再对已扫到的条目打策略墓碑。
    store.excluded_dirs = legacy_excludes.clone();
    store
        .set_policy(policy.clone())
        .map_err(findx2_core::Error::Platform)?;
    let marked = store.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex);
    if marked > 0 {
        findx2_core::progress!(
            "排除策略命中：{} 条已标记为已删除（共 {} 条规则）",
            marked,
            policy.rules.len()
        );
    }
    let entry_count = store.entry_count();
    let _ = write_index_progress(
        progress_path.as_ref(),
        &serde_json::json!({
            "phase": "writing",
            "volumes_total": total_vols,
            "volumes_completed": total_vols,
            "entries_indexed": entry_count,
            "message": format!("写入 {}（{} 条）…", output.display(), entry_count),
        }),
    );
    findx2_core::progress!("正在写入 {} …", output.display());
    tracing::info!("正在写入 {} …", output.display());
    // F2：首建直写 v7 分段目录，不再「写 v5 单文件 → 服务 v6_load 失败 → 读 v5 → 全量转 v7」三趟。
    // F4：先把 trigram 边车建到经典路径再挂回 store，随首个 v7 代一起发布——首启第一次
    // 搜索（含拼音）即走剪枝，不用等后台补建。
    if store.trigram.is_none() {
        match findx2_core::build_trigram_sidecar(&store, output) {
            Ok(()) => match findx2_core::TrigramIndex::load(&findx2_core::tri_sidecar_path(output)) {
                Ok(Some(t)) => store.trigram = Some(std::sync::Arc::new(t)),
                Ok(None) => {}
                Err(e) => findx2_core::progress!("trigram 边车加载失败（搜索将回退全表扫描）: {e}"),
            },
            // 剪枝层缺失只影响性能（回退全表扫描），不阻断建库主流程。
            Err(e) => findx2_core::progress!("trigram 边车构建失败（搜索将回退全表扫描）: {e}"),
        }
    }
    let layout = findx2_core::V6Layout::for_index(output);
    let generation = findx2_core::v6_save_full(&layout, &store)?;
    findx2_core::progress!(
        "v7 分段目录已发布（generation {generation}，{} 条，trigram={}）",
        store.entry_count(),
        if store.trigram.is_some() { "已内嵌" } else { "无" }
    );
    // 新策略边车是权威；旧 `.exclude.json` 继续写一份，兼容旧版 GUI/回滚。
    findx2_core::policy_io::save(output, &policy)?;
    findx2_core::policy_io::mark_applied(output, &policy, store.policy_excluded.len());
    save_exclude_sidecar(output, &legacy_excludes)?;
    let volumes: Vec<String> = store
        .volumes
        .iter()
        .map(|v| ((v.volume_letter as char).to_ascii_uppercase()).to_string())
        .collect();
    findx2_core::build_id::write_new(output, "full", volumes)?;
    let _ = std::fs::remove_file(progress_path.as_ref());
    tracing::info!("已写入 {}，条目 {}", output.display(), entry_count);
    println!("已写入 {}，条目 {}", output.display(), entry_count);
    Ok(())
}

#[cfg(test)]
mod watermark_tests {
    use super::capture_before_scan;
    use super::metadata_is_complete;
    use std::cell::{Cell, RefCell};
    #[test]
    fn checkpoint_precedes_scan_and_its_journal_mutations() {
        let journal = Cell::new(100u64);
        let order = RefCell::new(Vec::new());
        let (checkpoint, data) = capture_before_scan(
            || {
                order.borrow_mut().push("checkpoint");
                journal.get()
            },
            || {
                order.borrow_mut().push("scan");
                journal.set(500);
                Ok::<_, &str>(42)
            },
        )
        .unwrap();
        assert_eq!(
            checkpoint, 100,
            "using post-scan 500 silently skips the scan interval"
        );
        assert_eq!(data, 42);
        assert_eq!(*order.borrow(), vec!["checkpoint", "scan"]);
    }
    #[test]
    fn failed_scan_does_not_yield_a_committable_result() {
        let result = capture_before_scan(|| 100u64, || Err::<(), _>("scan failed"));
        assert_eq!(result, Err("scan failed"));
    }

    fn raw(size: u64, mtime: u64) -> findx2_core::RawEntry {
        findx2_core::RawEntry {
     allocated: 0,
            file_id: 1,
            file_id_128: None,
            parent_id: 0,
            name: "f".into(),
            size,
            mtime,
            ctime: 0,
            attrs: 0x20,
            is_dir: false,
        }
    }

    #[test]
    fn fast_scan_that_filled_metadata_is_ready() {
        // 回归钉子：曾经的实现是 `metadata_ready = full_stat`，fast 模式会误报 false，
        // 导致白拉回填线程 + 搜索降级。现在按扫描结果如实判定。
        let files = vec![raw(4096, 1_700_000_000), raw(0, 1_700_000_000)];
        assert!(metadata_is_complete(&files));
    }

    #[test]
    fn scan_with_only_mtime_is_still_ready() {
        // 空文件 size=0 是合法的；只要时间戳取到就算元数据完整。
        let files = vec![raw(0, 1_700_000_000)];
        assert!(metadata_is_complete(&files));
    }

    #[test]
    fn scan_with_only_size_is_still_ready() {
        let files = vec![raw(1234, 0)];
        assert!(metadata_is_complete(&files));
    }

    #[test]
    fn completely_unfilled_scan_is_not_ready() {
        // 只有全 0 才是真缺口（扫描降级彻底失败），此时需要 service 回填兜底。
        let files = vec![raw(0, 0), raw(0, 0)];
        assert!(!metadata_is_complete(&files));
    }

    #[test]
    fn empty_scan_is_not_ready() {
        assert!(!metadata_is_complete(&[]));
    }

    #[test]
    fn a_single_real_file_makes_the_whole_volume_ready() {
        // 一个卷里混着大量未取到元数据的条目时仍判 ready：
        // 少量缺口由 service 回填补齐，不该让整卷搜索降级。
        let mut files = vec![raw(0, 0); 100];
        files.push(raw(1, 1));
        assert!(metadata_is_complete(&files));
    }
}
