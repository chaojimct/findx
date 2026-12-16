//! 快速首遍索引的后台元数据回填（size / mtime / ctime / allocated）。
//!
//! ## 核心思路（v4：Windows 走 $MFT 卷扫描）
//! - service 启动后如果索引 `metadata_ready=false`（首遍 fast 建库）或 `allocated_ready=false`，
//!   就在后台开一个线程补；
//! - Windows：逐盘符卷调用 `findx2_windows::scan_volume`（$MFT 顺序读，与全量建库同一快路径），
//!   带回每个文件的 `(frn, size, mtime, ctime, allocated)`，按 ≤2MiB 一批
//!   `commit_metadata_observation` 写进索引并更新占用树；
//!   （v3 的「逐目录 OpenFileById 批读 + ticket 兜底」在 190 万目录上要 20+ 小时，已废弃）
//! - Unix：走 `extend_metadata_overlay_batch` 紧凑 overlay；
//! - 完成后置 `metadata_ready=true`（残留 ≤2% 时接受残留）并最终落盘。

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;
#[cfg(unix)]
use std::time::Duration;

/// 防止启动时与 JournalGap 重建后重复拉起两条回填线程。
static BACKFILL_RUNNING: AtomicBool = AtomicBool::new(false);

struct BackfillRunningGuard;
impl Drop for BackfillRunningGuard {
    fn drop(&mut self) {
        BACKFILL_RUNNING.store(false, Ordering::SeqCst);
    }
}

use findx2_core::SearchEngine;
use tracing::{error, info, warn};

/// 是否启用后台元数据回填。默认 **on**；可用 `FINDX2_DISABLE_BACKFILL=1` 关掉
/// （diagnostic 场景或想完全保留 fast 索引语义时）。
fn backfill_enabled() -> bool {
    !matches!(
        std::env::var("FINDX2_DISABLE_BACKFILL").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

/// 单次往 overlay 灌入的批大小——纯内存操作，给个稍大点的值减少调度开销。
/// overlay.put 是 atomic store，无锁；这里大小只影响日志/进度更新粒度。
#[cfg(unix)]
const OVERLAY_BATCH: usize = 8_192;

pub(crate) fn spawn_backfill(engine: Arc<SearchEngine>, index_path: std::path::PathBuf, stop: Arc<AtomicBool>) {
    if !backfill_enabled() {
        info!("后台元数据回填已禁用（FINDX2_DISABLE_BACKFILL=1）");
        engine.set_backfill_error(Some(
            "元数据回填已关闭（FINDX2_DISABLE_BACKFILL）；时间与大小筛选可能不准".into(),
        ));
        return;
    }
    // 两个就绪位是**正交**的：
    // - `metadata_ready`：size/mtime 是否已回填（搜索排序/过滤依赖它）
    // - `allocated_ready`：`FileEntry::allocated`（物理占用）是否已采集
    //
    // 只有两者都就绪才能跳过。SSD 建库后 `metadata_ready == true` 但老库
    // `allocated_ready == false` 是升级后的常态——那种情况必须继续跑，
    // 否则磁盘清理建议会对所有文件报「未知」。
    let (meta_ok, alloc_ok) = {
        let g = engine.index_store();
        (g.metadata_ready, g.allocated_ready)
    };
    if meta_ok && alloc_ok {
        info!("索引 metadata_ready 与 allocated_ready 均已为 true，跳过后台回填");
        return;
    }
    if !meta_ok && alloc_ok {
        info!("索引需补元数据（metadata_ready=false），启动后台回填");
    } else if meta_ok && !alloc_ok {
        info!("索引缺物理占用列（allocated_ready=false，v7 之前的老库），启动一次补采");
    }
    if BACKFILL_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        info!("元数据回填已在运行，跳过重复启动");
        return;
    }
    let engine_err = engine.clone();
    // 停滞看门狗：目录批读阶段可能几十分钟不写任何条目，如果连“页/目录推进”
    // 都停了，就说明线程卡住。60 秒阈值必须放在独立线程里观察，因为主回填
    // 线程卡住时自己无法报告。
    let watchdog_stop = Arc::new(AtomicBool::new(false));
    {
        let stop_flag = watchdog_stop.clone();
        let wd_engine = engine.clone();
        let _ = std::thread::Builder::new()
            .name("findx2-backfill-stall".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_secs(15));
                    if stop_flag.load(Ordering::Acquire) { break; }
                    let Some(age) = wd_engine.backfill_progress_age_secs() else { continue };
                    let ours = wd_engine
                        .backfill_error_snapshot()
                        .is_none_or(|s| s.starts_with("文件信息补全已"));
                    if age >= 60 && ours {
                        let (done,total)=wd_engine.backfill_progress_snapshot();
                        let (scanned,dirs)=wd_engine.backfill_scan_snapshot();
                        let msg=format!(
                            "文件信息补全已 {age} 秒无进展（目录 {scanned}/{dirs}，已补全 {done}/{total}）；补采可能卡住，内容索引不再继续等待"
                        );
                        tracing::warn!("{msg}");
                        #[cfg(windows)]
                        crate::win_service::append_service_log(&msg);
                        wd_engine.set_backfill_error(Some(msg));
                    } else if age < 60 && !ours {
                        // 真实错误保留；只清理看门狗自己的提示。
                    } else if age < 60 {
                        wd_engine.set_backfill_error(None);
                    }
                }
            });
    }
    let lifecycle=match crate::runtime_lifecycle::reserve(&engine,"backfill") {Ok(v)=>v.map(|p|p.require_result()),Err(_)=>{watchdog_stop.store(true,Ordering::Release);BACKFILL_RUNNING.store(false,Ordering::SeqCst);return}};
    let watchdog_stop_inner = watchdog_stop.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("findx2-backfill".into())
        .spawn(move || {
            let mut lifecycle=lifecycle.map(|p|p.activate());
            let _guard = BackfillRunningGuard;
            #[cfg(windows)]
            let result = backfill_loop(engine.clone(), index_path, stop);
            #[cfg(unix)]
            let result = backfill_loop(engine.clone(), index_path);
            watchdog_stop_inner.store(true, Ordering::Release);
            match &result{Ok(())=>crate::runtime_lifecycle::success_optional(&mut lifecycle),Err(e)=>crate::runtime_lifecycle::error_optional(&mut lifecycle,e.to_string())}
            if let Err(e)=result {
                error!("元数据回填线程退出: {e}");
                engine.set_backfill_error(Some(format!("元数据回填异常：{e}")));
            }
        })
    {
        watchdog_stop.store(true, Ordering::Release);
        BACKFILL_RUNNING.store(false, Ordering::SeqCst);
        error!("无法启动回填线程: {e}");
        engine_err.set_backfill_error(Some(format!("无法启动回填线程：{e}")));
    }
}

/// 终态落盘：把 overlay 一次性 flush 进主索引并写盘（v6）。
/// **只在回填彻底跑完时调用一次**——回填中途绝不落盘，避免持写锁阻塞 search。
///
/// overlay flush 在 `bulk_apply` 里记一条 `FullResync`，`persist_index` 见到后走
/// v6 全量分段重写（与旧 v5 一次 549MB 同量级，但一生一次）。独立线程跑，不阻塞调用者。
#[cfg(unix)]
fn spawn_final_persist(engine: Arc<SearchEngine>, path: std::path::PathBuf) {
    spawn_final_persist_for_epoch(engine,path,None,false)
}
fn spawn_final_persist_for_epoch(engine:Arc<SearchEngine>,path:std::path::PathBuf,epoch:Option<u64>,force_ready:bool) {
    let lifecycle=match crate::runtime_lifecycle::reserve(&engine,"metadata-finalizer") {Ok(v)=>v.map(|p|p.require_result()),Err(_)=>return};
    std::thread::Builder::new()
        .name("findx2-final-persist".into())
        .spawn(move || {
            let mut lifecycle=lifecycle.map(|p|p.activate());
            let t0 = Instant::now();
            // 1) flush overlay 进主索引（写锁 ~2-5s @ 8.5M 全填）。
            //    这步发生时回填线程已退出，不会再有新 put；search 会被这次写锁阻塞数秒。
            //    虽然不完美，但只发生一次，可接受。
            let ready = if force_ready {
                // 残留低于阈值：接受现状并置 ready，
                // 避免每次重启都从零重跑 381 万条（实测残留 31,121 条 = 0.82%）。
                // 用 accept_residual_metadata：直接 set_metadata_ready(true) 会被核心层
                // 以 "unverified metadata remains; refusing ready" 拒绝（零残留永远达不成）。
                engine
                    .accept_residual_metadata()
                    .map(|n| {
                        info!("接受残留元数据 {} 条（无法验证，保留已有值），置 metadata_ready=true", n);
                    })
                    .map_err(anyhow::Error::from)
            } else if let Some(epoch)=epoch {
                engine.complete_metadata_if_covered(epoch).map_err(anyhow::Error::msg).and_then(|complete|if complete{Ok(())}else{Err(anyhow::anyhow!("metadata coverage changed before finalization"))})
            } else {
                engine.set_metadata_ready(true).map_err(anyhow::Error::from)
            };
            match ready {
                Ok(_) => info!(
                    "终态落盘：metadata_ready=true 已写入索引（耗时 {:?}）",
                    t0.elapsed()
                ),
                Err(e) => {
                    crate::runtime_lifecycle::error_optional(&mut lifecycle,e.to_string());
                    error!("终态落盘：set_metadata_ready 失败: {e}");
                    engine.set_backfill_error(Some(format!("元数据已补全但写入索引失败：{e}")));
                    return;
                }
            }
            // 2) 落盘（持读锁，HDD 上数秒；parking_lot 下 reader 共存，search 不受影响）。
            //    Windows 走 v6：FullResync → 全量分段重写。
            //    非 Windows（Unix 回填桩）走旧 v5 直写。
            let t1 = Instant::now();
            if epoch.is_some_and(|e| engine.metadata_epoch() != e) {
                crate::runtime_lifecycle::error_optional(&mut lifecycle,"obsolete metadata finalizer cannot prove current coverage".into());
                info!("obsolete metadata finalizer skipped");
                return;
            }
            #[cfg(windows)]
            match crate::run::persist_metadata_final(&engine, &path, epoch) {
                Ok(true) => {},
                Ok(false) => {
                    // Epoch replacement is cancellation, NOT successful durable
                    // completion or permission to remove the new epoch sidecar.
                    crate::runtime_lifecycle::success_optional(&mut lifecycle);
                    info!("obsolete metadata finalizer cancelled after writer wait");
                    return;
                },
                Err(e) => {
                    crate::runtime_lifecycle::error_optional(&mut lifecycle,format!("{e:#}"));
                    error!("terminal metadata persistence failed: {e:#}");
                    engine.set_backfill_error(Some(format!("metadata covered but terminal persistence failed: {e:#}")));
                    return;
                }
            }
            #[cfg(not(windows))]
            {
                let store = engine.index_store();
                if let Err(e) = findx2_core::save_index_bin(&path, &store) {
                    crate::runtime_lifecycle::error_optional(&mut lifecycle,e.to_string());
                    error!("终态落盘：save_index_bin 失败: {e}");
                    return;
                }
            }
            // 终态已落盘：断点边车使命完成，删除（下次回填从头也不怕，因为 ready=true 不会再回填）。
            // 边车本身是 Unix 回填路径的产物；Windows 走 `backfill_bounded`，没有边车要删。
            if epoch.is_some_and(|e| engine.metadata_epoch() != e) { return; }
            #[cfg(unix)]
            delete_overlay_sidecar(&path);
            crate::runtime_lifecycle::success_optional(&mut lifecycle);
            let msg = format!(
                "终态落盘：v6 已写盘（写盘耗时 {:?}，全程 {:?}）",
                t1.elapsed(),
                t0.elapsed()
            );
            info!("{msg}");
            #[cfg(windows)]
            crate::win_service::append_service_log(&msg);
        })
        .ok();
}

#[cfg(unix)]
fn backfill_loop(engine: Arc<SearchEngine>, index_path: std::path::PathBuf) -> anyhow::Result<()> {
    use findx2_core::index::unix_secs_to_filetime;
    use std::os::unix::fs::MetadataExt;

    let total_entries = engine.index_store().entry_count();
    engine.set_backfill_error(None);
    engine.set_backfill_total(total_entries as u64);
    info!("Unix 后台回填启动：索引共 {total_entries} 条，收集待补文件 …");

    let mut pending: Vec<(usize, String)> = Vec::new();
    const SCAN_CHUNK: usize = 65_536;
    let mut start = 0usize;
    while start < total_entries {
        let end = (start + SCAN_CHUNK).min(total_entries);
        {
            let g = engine.index_store();
            for i in start..end {
                let Some(e) = g.entries.get(i) else { break };
                if e.is_dir_entry() || e.size != 0 {
                    continue;
                }
                if let Some(path) = unix_entry_fs_path(&g, i) {
                    pending.push((i, path));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
        engine.touch_backfill_progress();
        start = end;
    }

    if load_overlay_sidecar(&engine, &index_path).unwrap_or(0) > 0 {
        pending.retain(|(idx, _)| !engine.metadata_overlay_has(*idx));
    }

    if pending.is_empty() {
        info!("Unix 回填：无需补元数据，触发终态落盘");
        delete_overlay_sidecar(&index_path);
        spawn_final_persist(engine, index_path);
        return Ok(());
    }

    let total_pending = pending.len();
    engine.set_backfill_total(total_pending as u64);
    info!("Unix 回填：待补 {total_pending} 条，按目录批量 stat");

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .saturating_sub(1)
        .clamp(2, 8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("findx2-unix-backfill-{i}"))
        .build()
        .map_err(|e| anyhow::anyhow!("创建 Unix 回填线程池失败：{e}"))?;

    let done = Arc::new(AtomicUsize::new(0));
    const BATCH: usize = 512;
    pool.install(|| {
        use rayon::prelude::*;
        pending.par_chunks(BATCH).for_each(|chunk| {
            let mut batch: Vec<(usize, u64, u64, u64)> = Vec::with_capacity(chunk.len());
            for &(idx, ref path) in chunk {
                let Ok(meta) = std::fs::symlink_metadata(path) else {
                    continue;
                };
                if meta.file_type().is_dir() {
                    continue;
                }
                batch.push((
                    idx,
                    meta.len(),
                    unix_secs_to_filetime(meta.mtime().max(0) as u32),
                    unix_secs_to_filetime(meta.ctime().max(0) as u32),
                ));
            }
            if !batch.is_empty() {
                let n = batch.len();
                engine.extend_metadata_overlay_batch(&batch);
                let d = done.fetch_add(n, Ordering::Relaxed) + n;
                engine.reset_backfill_done_to(d as u64);
            }
        });
    });

    if let Err(e) = save_overlay_sidecar(&engine, &index_path) {
        warn!("Unix 回填断点边车保存失败: {e:#}");
    }
    info!(
        "Unix 回填完成：{} / {total_pending} 条已写入 overlay",
        done.load(Ordering::Relaxed)
    );
    spawn_final_persist(engine, index_path);
    Ok(())
}

/// 用原始大小写名字沿父链拼 Unix 路径（小写物化路径在大小写敏感盘上打不开）。
#[cfg(unix)]
fn unix_entry_fs_path(store: &findx2_core::IndexStore, idx: usize) -> Option<String> {
    let prefix = store.volume_for_entry(idx)?.root_prefix.clone();
    let e = store.entries.get(idx)?;
    let mut segs: Vec<String> = Vec::new();
    if e.is_dir_entry() {
        let fr = store.frns.get(idx).copied().unwrap_or(0);
        let mut di = *store.dir_index.get(&fr)?;
        loop {
            let d = store.dirs.get(di as usize)?;
            if let Some(n) = unix_dir_name(store, d) {
                if !n.is_empty() {
                    segs.push(n.to_string());
                }
            }
            if d.parent_idx == 0 {
                break;
            }
            di = d.parent_idx;
        }
    } else {
        segs.push(store.name_str(e).ok()?.to_string());
        let mut di = e.dir_idx;
        while (di as usize) < store.dirs.len() {
            let d = store.dirs.get(di as usize)?;
            if let Some(n) = unix_dir_name(store, d) {
                if !n.is_empty() {
                    segs.push(n.to_string());
                }
            }
            if d.parent_idx == 0 {
                break;
            }
            di = d.parent_idx;
        }
    }
    segs.reverse();
    let rel = segs.join("/");
    let prefix = prefix.trim_end_matches('/');
    if rel.is_empty() {
        Some(if prefix.is_empty() {
            "/".into()
        } else {
            prefix.to_string()
        })
    } else if prefix.is_empty() || prefix == "/" {
        Some(format!("/{rel}"))
    } else {
        Some(format!("{prefix}/{rel}"))
    }
}

#[cfg(unix)]
fn unix_dir_name<'a>(
    store: &'a findx2_core::IndexStore,
    d: &findx2_core::index::DirEntry,
) -> Option<&'a str> {
    let start = d.name_offset as usize;
    let end = start + d.name_len as usize;
    let raw = store.names_buf.get(start..end)?;
    let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
    std::str::from_utf8(raw).ok()
}

/// 单卷待回填集合（P1-5 按卷画像独立建池时跨函数传递）。

// 断点边车整段只在 Unix 回填路径（`backfill_loop` 的 unix 版本）里用；
// Windows 走 `backfill_bounded`，不需要它，所以逐项标 `cfg(unix)`。
/// overlay 断点边车 `<index>.overlay.bin`（P2 回填续跑）。
/// 格式（LE）：magic "FXOV" u32 + version u32(1) + entry_count u64 + count u64 +
/// 每条 24B（idx u64, size u64, mtime_secs u32, ctime_secs u32）。
/// 原子落盘（tmp + rename）；entry_count 对不上直接丢弃（索引换过）。
#[cfg(unix)]
const OVERLAY_MAGIC: u32 = 0x4658_4F56;
#[cfg(unix)]
const OVERLAY_VERSION: u32 = 1;

#[cfg(unix)]
fn overlay_sidecar_path(index_path: &std::path::Path) -> std::path::PathBuf {
    let mut p = index_path.as_os_str().to_owned();
    p.push(".overlay.bin");
    std::path::PathBuf::from(p)
}

#[cfg(unix)]
fn save_overlay_sidecar(
    engine: &Arc<SearchEngine>,
    index_path: &std::path::Path,
) -> anyhow::Result<()> {
    let entry_count = engine.index_store().entry_count();
    let snap = engine.metadata_overlay_snapshot();
    let path = overlay_sidecar_path(index_path);
    let mut buf = Vec::with_capacity(24 + snap.len() * 24);
    buf.extend_from_slice(&OVERLAY_MAGIC.to_le_bytes());
    buf.extend_from_slice(&OVERLAY_VERSION.to_le_bytes());
    buf.extend_from_slice(&(entry_count as u64).to_le_bytes());
    buf.extend_from_slice(&(snap.len() as u64).to_le_bytes());
    for (idx, size, mtime, ctime) in &snap {
        buf.extend_from_slice(&(*idx as u64).to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&mtime.to_le_bytes());
        buf.extend_from_slice(&ctime.to_le_bytes());
    }
    let tmp = path.with_extension("overlay.tmp");
    std::fs::write(&tmp, &buf)?;
    std::fs::rename(&tmp, &path)?;
    info!(
        "回填断点已保存：{} 条 overlay（{}MB）",
        snap.len(),
        buf.len() / (1024 * 1024)
    );
    Ok(())
}
#[cfg(unix)]

/// 加载断点边车（entry_count 对不上就丢弃）；返回载入条数。
fn load_overlay_sidecar(
    engine: &Arc<SearchEngine>,
    index_path: &std::path::Path,
) -> anyhow::Result<usize> {
    let path = overlay_sidecar_path(index_path);
    let body = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Ok(0),
    };
    if body.len() < 24 {
        return Ok(0);
    }
    let magic = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let ver = u32::from_le_bytes(body[4..8].try_into().unwrap());
    let entry_count = u64::from_le_bytes(body[8..16].try_into().unwrap()) as usize;
    let count = u64::from_le_bytes(body[16..24].try_into().unwrap()) as usize;
    let current = engine.index_store().entry_count();
    if magic != OVERLAY_MAGIC || ver != OVERLAY_VERSION || entry_count != current {
        info!("断点边车版本/规模不符（已删），从头回填");
        let _ = std::fs::remove_file(&path);
        return Ok(0);
    }
    if body.len() < 24 + count * 24 {
        return Ok(0);
    }
    let mut batch: Vec<(usize, u64, u64, u64)> = Vec::with_capacity(8192);
    let mut loaded = 0usize;
    for i in 0..count {
        let o = 24 + i * 24;
        let idx = u64::from_le_bytes(body[o..o + 8].try_into().unwrap()) as usize;
        let size = u64::from_le_bytes(body[o + 8..o + 16].try_into().unwrap());
        let mtime = u32::from_le_bytes(body[o + 16..o + 20].try_into().unwrap());
        let ctime = u32::from_le_bytes(body[o + 20..o + 24].try_into().unwrap());
        // overlay 存 unix 秒；extend 接口吃 FILETIME，转回去（秒级无损）。
        batch.push((
            idx,
            size,
            findx2_core::index::unix_secs_to_filetime(mtime),
            findx2_core::index::unix_secs_to_filetime(ctime),
        ));
        if batch.len() >= 8192 {
            engine.extend_metadata_overlay_batch(&batch);
            loaded += batch.len();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        engine.extend_metadata_overlay_batch(&batch);
        loaded += batch.len();
    }
    info!("断点续跑：载入 overlay {} 条", loaded);
    Ok(loaded)
}

#[cfg(unix)]
fn delete_overlay_sidecar(index_path: &std::path::Path) {
    let _ = std::fs::remove_file(overlay_sidecar_path(index_path));
}

/// 把一批 MFT 观测记录提交进索引（内部自己取 observation stamp）。
#[cfg(windows)]
fn commit_metadata_chunk(
    engine:&SearchEngine,epoch:u64,volume:u8,records:&[(u64,u64,u64,u64,u64)],active_bytes:usize,
)->Result<usize,String> {
    let stamp=engine.begin_metadata_observation(epoch)?;
    engine.commit_metadata_observation(volume,stamp,records,active_bytes)
}

#[cfg(windows)]
fn backfill_loop(engine:Arc<SearchEngine>,index_path:std::path::PathBuf,stop:Arc<AtomicBool>)->anyhow::Result<()> {
    // v4（2026-12-16）：不再逐目录 OpenFileById 枚举。
    // - 旧的目录批读在 190 万目录上要跑 20+ 小时（单目录冷 open 30–90ms 实测），
    //   而且 `FILE_ID_128` 的 FRN 曾按 byte0|byte1<<32 错解，一页都命中不了索引条目，
    //   日志里「已补全 0/…」永远不动（已修，见 nt_dir_query::file_id_128_low64）。
    // - 元数据本来就全在 $MFT 里：`scan_volume` 顺序读一遍就带回每个文件的
    //   (frn, size, mtime, ctime, allocated)，与全量建库同一条快路径，分钟级完成。
    //   逐卷扫完即按 ≤2MiB 一批 `commit_metadata_observation`（会短暂持写锁）。
    let epoch=engine.metadata_epoch();
    let coverage=engine.metadata_coverage(epoch).map_err(anyhow::Error::msg)?;
    engine.set_backfill_error(None);engine.set_backfill_total(coverage.unknown as u64);
    // 只扫盘符卷（C:/D:/E:…）；\\wsl.localhost / 网络卷没有本地 $MFT 可读。
    let volumes:Vec<(u8,String)>={
        let g=engine.index_store();
        g.volumes.iter()
            .filter(|v|v.volume_letter.is_ascii_uppercase() && v.root_prefix.as_bytes().get(1)==Some(&b':'))
            .map(|v|(v.volume_letter,v.root_prefix.clone())).collect()
    };
    engine.set_backfill_scan_total(volumes.len() as u64);
    const OBSERVATION_ACTIVE_BYTES:usize=2*1024*1024;
    let chunk_cap=(OBSERVATION_ACTIVE_BYTES/40).max(1);
    let mut total_committed=0usize;
    for (vi,(letter,root)) in volumes.iter().enumerate() {
        if stop.load(Ordering::Acquire){info!("后台回填被停机请求中断，下次启动继续");return Ok(());}
        engine.set_backfill_scanned_dirs(vi as u64);
        engine.touch_backfill_progress();
        let t0=Instant::now();
        // $MFT 扫描本身可能要 1–3 分钟（C 盘 350 万文件实测 ~2.5 分钟）：期间没有 chunk
        // 提交可 touch，看门狗会误报「无进展」。挂一个 2 秒滴答的保活线程。
        let scan_result={
            let ticking=Arc::new(AtomicBool::new(false));
            let tk=ticking.clone();let tick_engine=engine.clone();
            std::thread::scope(|s|{
                let keeper=s.spawn(move||{
                    while !tk.load(Ordering::Acquire){
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        tick_engine.touch_backfill_progress();
                    }
                });
                let r=findx2_windows::scan_volume(root);
                ticking.store(true,Ordering::Release);
                let _=keeper.join();
                r
            })
        };
        let (files,dirs)=match scan_result {
            Ok(v)=>v,
            Err(e)=>{let msg=format!("元数据回填：扫描卷 {root} 失败（{e}）；该卷保持未补全");warn!("{msg}");engine.set_backfill_error(Some(msg));continue;}
        };
        let total_files=files.len();
        let mut chunk:Vec<(u64,u64,u64,u64,u64)>=Vec::with_capacity(chunk_cap.min(total_files));
        let mut committed=0usize;let mut failed=false;
        for f in files.into_iter() {
            if f.is_dir {continue;}
            chunk.push((f.file_id,f.size,f.mtime,f.ctime,f.allocated));
            if chunk.len()>=chunk_cap {
                match commit_metadata_chunk(&engine,epoch,*letter,&chunk,OBSERVATION_ACTIVE_BYTES) {
                    Ok(c)=>committed+=c,
                    Err(e) if e.contains("epoch changed")=>{info!("回填中止：索引代际已替换（{e}）；本批成果作废，等待重新触发");return Ok(());}
                    Err(e)=>{warn!("元数据回填提交失败（{root}）：{e}");failed=true;break;}
                }
                chunk.clear();
                engine.touch_backfill_progress();
            }
        }
        if !failed && !chunk.is_empty() {
            match commit_metadata_chunk(&engine,epoch,*letter,&chunk,OBSERVATION_ACTIVE_BYTES) {
                Ok(c)=>committed+=c,
                Err(e) if e.contains("epoch changed")=>{info!("回填中止：索引代际已替换（{e}）；本批成果作废，等待重新触发");return Ok(());}
                Err(e)=>{warn!("元数据回填提交失败（{root}）：{e}");failed=true;}
            }
        }
        drop(chunk);
        info!(volume=%root,files=total_files,directories=dirs.len(),committed,ms=t0.elapsed().as_millis() as u64,"元数据回填：卷扫描完成");
        engine.add_backfill_done(committed as u64);total_committed+=committed;
        engine.touch_backfill_progress();
    }
    engine.set_backfill_scanned_dirs(volumes.len() as u64);
    // 没有 $MFT 可读的伪卷（\\wsl.localhost 等）：元数据来自各自的扫描器，本身就带着
    // 可信的 size/mtime/allocated（metadata_unverified=false），只是在全局
    // metadata_ready=false 期间被 usage 一律记成 unknown。不显式接受它们的话，
    // 残留永远 >2%（本机 WSL 卷 263 万文件 = 37%），metadata_ready 永远起不来。
    {
        let all:Vec<u8>={let g=engine.index_store();g.volumes.iter().map(|v|v.volume_letter).collect()};
        for letter in all {
            if volumes.iter().any(|(l,_)|*l==letter){continue;}
            match engine.accept_volume_metadata_verified(letter) {
                Ok(n)=>{info!(volume=letter,accepted=n,"元数据回填：接受无 $MFT 伪卷的既有元数据");engine.add_backfill_done(n as u64);}
                Err(e)=>{warn!("元数据回填：接受伪卷 {letter} 元数据失败：{e}");}
            }
        }
    }
    let coverage = match engine.metadata_coverage(epoch) {
        Ok(c) => c,
        Err(e) if e.contains("epoch changed") => {
            info!("回填收尾跳过：索引代际已替换（{e}）");
            return Ok(());
        }
        Err(e) => return Err(anyhow::Error::msg(e)),
    };
    info!(committed=total_committed,unknown=coverage.unknown,"mft metadata pass complete");
    if coverage.unknown != 0 {
        // 残留接受阈值：遍历完成后仍有极少数条目无法验证（遍历期间被删/改、
        // 权限拒绝、或并发变更）。原逻辑只要 unknown != 0 就保持
        // metadata_ready=false，而重启后回填**从零重跑** 381 万条 ——
        // 实测残留 31,121 条（0.82%）就造成每次重启跑满 CPU 的死循环，
        // 还会和内容索引构建抢索引锁（把搜索卡死）。
        // 现在：残留低于 2% 就接受（记 warning 供诊断），只重试真正病态的情况。
        const RESIDUE_ACCEPT_PCT: usize = 2;
        let total = coverage.files.max(1);
        if coverage.unknown.saturating_mul(100) <= total.saturating_mul(RESIDUE_ACCEPT_PCT) {
            let msg = format!(
                "元数据回填遍历完成，残留 {} 条未验证（{:.2}%，低于 {}% 阈值，接受并置 ready）",
                coverage.unknown,
                coverage.unknown as f64 * 100.0 / total as f64,
                RESIDUE_ACCEPT_PCT
            );
            tracing::warn!("{msg}");
            engine.set_backfill_error(Some(msg));
            spawn_final_persist_for_epoch(engine, index_path, Some(epoch), true);
            return Ok(());
        }
        engine.set_backfill_error(Some(format!("元数据回填遍历完成但仍有 {} 条未验证（超过 {}% 阈值）；保持 metadata_ready=false，重启/重建后可重试", coverage.unknown, RESIDUE_ACCEPT_PCT)));
        return Ok(());
    }
    // 这一趟 `commit_metadata_observation` 已经把 `FILE_ID_EXTD_DIR_INFO.AllocationSize`
    // 写进了 `entries[i].allocated`，所以物理占用列到此采集完成。
    // 标记后落盘，下次启动不再重跑（v5/v6 老库升级靠的就是这一步）。
    if !engine.index_store().allocated_ready {
        engine.set_allocated_ready(true).map_err(anyhow::Error::msg)?;
        info!("物理占用列（allocated）采集完成，已标记落盘");
    }
    // No full overlay sidecar snapshot. The existing overlay is drained in bounded
    // pages at final persist; failure coverage never becomes metadata_ready=true.
    spawn_final_persist_for_epoch(engine,index_path,Some(epoch),false);
    Ok(())
}
